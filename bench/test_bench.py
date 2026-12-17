#!/usr/bin/env python3
"""Self-tests for the agent-clip benchmark harness (isolation, stats, fixture generation)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import store_fixture  # noqa: E402
import cli_bench  # noqa: E402
import app_bench  # noqa: E402
import run as bench_run  # noqa: E402


class TestStoreFixtureAndStats(unittest.TestCase):
    def test_percentile_and_summary(self) -> None:
        self.assertEqual(store_fixture.percentile([5.0], 50.0), 5.0)
        self.assertEqual(store_fixture.percentile([1.0, 2.0, 3.0, 4.0, 5.0], 50.0), 3.0)
        self.assertAlmostEqual(
            store_fixture.percentile([1.0, 2.0, 3.0, 4.0, 5.0], 95.0),
            4.8,
            places=6,
        )
        summary = store_fixture.summarize_latency([2.0, 4.0, 1.0, 3.0], [1024.0, 2048.0, 2048.0, 4096.0])
        self.assertEqual(summary["count"], 4)
        self.assertEqual(summary["min_ms"], 1.0)
        self.assertEqual(summary["median_ms"], 2.5)
        self.assertEqual(summary["max_ms"], 4.0)
        self.assertEqual(summary["rss_median_kb"], 2048.0)
        self.assertEqual(summary["rss_max_mb"], 4.0)

    def test_generate_store_deterministic_and_valid_jsonl(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agent-clip-bench-test-") as tmp:
            p1 = Path(tmp) / "a.jsonl"
            p2 = Path(tmp) / "b.jsonl"
            info1 = store_fixture.generate_store(p1, total_clips=200, archived_ratio=0.95)
            info2 = store_fixture.generate_store(p2, total_clips=200, archived_ratio=0.95)
            self.assertEqual(p1.read_bytes(), p2.read_bytes())
            self.assertEqual(info1.total_clips, 200)
            self.assertEqual(info1.archived_clips, 190)
            self.assertEqual(info1.active_clips, 10)
            self.assertEqual(len(info1.active_ids), 10)
            self.assertGreaterEqual(len(info1.queued_primary_ids), 5)

            lines = p1.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 200)
            parsed = [json.loads(line) for line in lines]
            self.assertTrue(all("period" in row and row["display_id"] == row["id"] for row in parsed))
            store_fixture.generate_store(p2, total_clips=200, fixture_format="legacy")
            legacy = [json.loads(line) for line in p2.read_text().splitlines()]
            for row in parsed:
                del row["period"], row["display_id"]
            self.assertEqual(parsed, legacy)
            archived_count = sum(1 for row in parsed if row.get("archived") is True)
            self.assertEqual(archived_count, 190)
            # First active clip includes a nested history entry with archived:true to test top-level scanners.
            first_active = parsed[190]
            self.assertFalse(first_active["archived"])
            self.assertTrue(first_active["history"][0]["archived"])

    def test_home_store_untouched_detects_mutation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agent-clip-home-test-") as tmp:
            fake_home = Path(tmp)
            store_dir = fake_home / ".agent-clip"
            store_dir.mkdir()
            clips = store_dir / "clips.jsonl"
            clips.write_text('{"id":1,"cmd":"true"}\n', encoding="utf-8")

            before = store_fixture.snapshot_home_store(fake_home)
            after_same = store_fixture.snapshot_home_store(fake_home)
            store_fixture.assert_home_store_untouched(before, after_same)

            clips.write_text('{"id":1,"cmd":"true"}\n{"id":2,"cmd":"false"}\n', encoding="utf-8")
            after_changed = store_fixture.snapshot_home_store(fake_home)
            with self.assertRaises(RuntimeError):
                store_fixture.assert_home_store_untouched(before, after_changed)

    def test_isolated_env_strips_herdr_and_sets_dirs(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agent-clip-env-test-") as tmp:
            store_dir = Path(tmp) / "isolated"
            old_pane = os.environ.get("HERDR_PANE_ID")
            os.environ["HERDR_PANE_ID"] = "pane-99"
            try:
                env = store_fixture.isolated_env(store_dir)
            finally:
                if old_pane is None:
                    os.environ.pop("HERDR_PANE_ID", None)
                else:
                    os.environ["HERDR_PANE_ID"] = old_pane
            self.assertEqual(env["AGENT_CLIP_DIR"], str(store_dir))
            self.assertEqual(env["XDG_CONFIG_HOME"], str(store_dir / "xdg"))
            self.assertEqual(env["XDG_STATE_HOME"], str(store_dir / "state"))
            self.assertNotIn("HERDR_PANE_ID", env)
            self.assertNotIn("HERDR_SOCKET_PATH", env)
            self.assertNotIn("HC_TERMINAL_ID", env)

    @patch.object(cli_bench, "preserve_clipboard", side_effect=AssertionError("unexpected clipboard access"))
    def test_cli_smoke_without_copy_if_release_bin_exists(self, _clipboard) -> None:
        self.assertNotIn("copy", cli_bench.CLI_OPERATIONS)
        # Look for release binary in either this checkout or an explicit override.
        candidate = os.environ.get("AGENT_CLIP_BENCH_CLI_BIN")
        cli_bin = Path(candidate) if candidate else BENCH_DIR.parent / "cli" / "target" / "release" / "agent-clip"
        if not cli_bin.is_file():
            self.skipTest(f"Release CLI binary not built at {cli_bin}")

        # Verify read/write ops (excluding copy so this test passes even inside a pasteboard-less sandbox).
        ops = ("add", "ls", "show", "pull", "archive")
        # Include `done` when supported by this binary.
        probe = cli_bench._run_child_with_rusage([str(cli_bin), "--help"], env=dict(os.environ))
        help_text = (probe[1] + probe[2]).decode("utf-8", errors="replace")
        if "done" in help_text:
            ops = ("add", "ls", "show", "pull", "done", "archive")

        report = cli_bench.run_cli_benchmarks(
            cli_bin=cli_bin,
            sizes=(40,),
            iterations=2,
            warmup=1,
            operations=ops,
        )
        self.assertTrue(report["home_store_untouched"])
        for op in ops:
            stats = report["stores"]["40"]["operations"][op]
            self.assertEqual(stats["count"], 2)
            self.assertGreater(stats["median_ms"], 0.0)
            self.assertGreaterEqual(stats["p95_ms"], stats["median_ms"])
            self.assertGreater(stats["rss_median_kb"], 0.0)


class TestAppBenchAndRunner(unittest.TestCase):
    def test_static_link_osa_detector_positive_and_negative(self) -> None:
        clean_otool = """
/tmp/AgentClipBench:
\t/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit (compatibility version 45.0.0)
\t/System/Library/Frameworks/Carbon.framework/Versions/A/Carbon (compatibility version 2.0.0)
\t/System/Library/Frameworks/SwiftUI.framework/Versions/A/SwiftUI (compatibility version 1.0.0)
"""
        self.assertEqual(app_bench.find_linked_osa_libraries(clean_otool), [])

        dirty_otool = clean_otool + "\t/System/Library/Frameworks/OSAKit.framework/Versions/A/OSAKit (compatibility version 1.0.0)\n"
        self.assertEqual(
            app_bench.find_linked_osa_libraries(dirty_otool),
            ["/System/Library/Frameworks/OSAKit.framework/Versions/A/OSAKit"],
        )

    def test_runtime_osa_detector_catches_applescript_components(self) -> None:
        clean_images = [
            "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit",
            "/System/Library/Frameworks/Carbon.framework/Versions/A/Frameworks/OpenScripting.framework/Versions/A/OpenScripting",
            "/System/Library/Frameworks/SwiftUI.framework/Versions/A/SwiftUI",
        ]
        self.assertEqual(app_bench.find_runtime_osa_images(clean_images), [])

        leaked_images = clean_images + [
            "/System/Library/Components/AppleScript.component/Contents/MacOS/AppleScript",
            "/System/Library/Frameworks/AppleScriptObjC.framework/Versions/A/AppleScriptObjC",
            "/System/Library/ScriptingAdditions/StandardAdditions.osax/Contents/MacOS/StandardAdditions",
        ]
        found = app_bench.find_runtime_osa_images(leaked_images)
        self.assertEqual(len(found), 3)
        self.assertIn(
            "/System/Library/Components/AppleScript.component/Contents/MacOS/AppleScript",
            found,
        )

    def test_render_markdown_includes_cli_and_app_sections(self) -> None:
        sample_report = {
            "schema_version": 1,
            "environment": {
                "timestamp_utc": "2026-12-01T00:00:00Z",
                "os": "macOS 26.0",
                "machine": "arm64",
                "cpu": "Apple M3",
                "logical_cpus": 8,
                "memory_gb": 16.0,
                "rustc": "rustc 1.85.0",
                "swift": "Apple Swift version 6.0",
                "python": "3.14.0",
                "git_head": "abc1234",
                "git_dirty": False,
            },
            "config": {"sizes": [200], "iterations": 5, "warmup": 1, "archived_ratio": 0.95},
            "home_store_untouched": True,
            "cli": {
                "stores": {
                    "200": {
                        "total_clips": 200,
                        "kb": 140.0,
                        "operations": {
                            "add": {"median_ms": 4.5, "p95_ms": 5.2, "mean_ms": 4.6, "rss_median_mb": 2.5, "rss_max_mb": 2.6}
                        },
                    }
                }
            },
            "app": {
                "link_audit": {"binary_bytes": 512000, "linked_osa_libraries": [], "static_link_osa_absent": True},
                "stores": {
                    "200": {
                        "total_clips": 200,
                        "kb": 140.0,
                        "active_clips": 10,
                        "clip_store_refresh_dirty": {"median_ms": 0.8, "p95_ms": 1.1},
                        "clip_store_refresh_unchanged": {"median_ms": 0.01, "p95_ms": 0.02},
                        "picker_model_load": {"median_ms": 0.2, "p95_ms": 0.3},
                        "memory": {"phys_footprint_mb": 8.0, "resident_size_mb": 18.0},
                    }
                },
                "lifecycle_store_size": 200,
                "lifecycle": {
                    "frontmost_app": "dev.herdr.app",
                    "active_rows": 10,
                    "idle": {
                        "loaded_image_count": 620,
                        "osa_images": [],
                        "osa_absent": True,
                        "memory": {"phys_footprint_mb": 12.0, "resident_size_mb": 34.0},
                    },
                    "picker_open": {
                        "loaded_image_count": 1030,
                        "osa_images": [],
                        "osa_absent": True,
                        "memory": {"phys_footprint_mb": 24.0, "resident_size_mb": 58.0},
                        "picker_visible": True,
                        "open_latency_ms": 18.5,
                    },
                },
            },
        }
        md = bench_run.render_markdown(sample_report)
        self.assertIn("CLI Latency & Peak RSS", md)
        self.assertIn("Agent Clip.app Store Refresh", md)
        self.assertIn("None (PASS)", md)


if __name__ == "__main__":
    unittest.main()
