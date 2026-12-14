#!/usr/bin/env python3
"""End-to-end reproducible latency, memory, and OSA/AppleScript benchmark suite for agent-clip.

Runs completely isolated against synthetic 200, 2,000, and 10,000 clip stores in temporary
directories and verifies ~/.agent-clip is never touched.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import subprocess
import sys

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import app_bench  # noqa: E402
import cli_bench  # noqa: E402
from store_fixture import (  # noqa: E402
    DEFAULT_ARCHIVED_RATIO,
    DEFAULT_SIZES,
    assert_home_store_untouched,
    snapshot_home_store,
)


def _cmd_out(argv: list[str], cwd: Path | None = None) -> str:
    try:
        res = subprocess.run(
            argv,
            cwd=str(cwd) if cwd is not None else None,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0:
            return res.stdout.strip()
    except OSError:
        pass
    return "unknown"


def collect_environment(repo_root: Path) -> dict:
    """Capture hardware, OS, toolchain, and git metadata for reproducible baselines."""
    mem_bytes = _cmd_out(["sysctl", "-n", "hw.memsize"])
    mem_gb = round(int(mem_bytes) / (1024**3), 1) if mem_bytes.isdigit() else None
    git_head = _cmd_out(["git", "rev-parse", "--short", "HEAD"], cwd=repo_root)
    git_status = _cmd_out(["git", "status", "--porcelain"], cwd=repo_root)
    return {
        "timestamp_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "os": f"macOS {platform.mac_ver()[0]}" if sys.platform == "darwin" else platform.platform(),
        "machine": platform.machine(),
        "cpu": _cmd_out(["sysctl", "-n", "machdep.cpu.brand_string"]),
        "logical_cpus": os.cpu_count(),
        "memory_gb": mem_gb,
        "rustc": _cmd_out(["rustc", "--version"]),
        "swift": _cmd_out(["swiftc", "--version"]).splitlines()[0] if _cmd_out(["swiftc", "--version"]) != "unknown" else "unknown",
        "python": platform.python_version(),
        "git_head": git_head,
        "git_dirty": bool(git_status and git_status != "unknown"),
    }


def render_markdown(report: dict) -> str:
    """Render the full end-to-end benchmark report as GitHub-flavored Markdown."""
    env = report["environment"]
    dirty_note = " (with local working-tree changes)" if env.get("git_dirty") else ""
    config = report["config"]
    archived = config["archived_ratio"] * 100
    mode = config.get("fixture_format", "legacy")
    flags = f"--fixture-format {mode} --iterations {config['iterations']} --warmup {config['warmup']}"
    flags += " --sizes " + ",".join(map(str, config["sizes"]))
    flags += f" --archived-ratio {config['archived_ratio']}"
    if config.get("refresh_only"):
        flags += " --refresh-only"
    if not report.get("app"):
        flags += " --skip-app"
    if not report.get("cli"):
        flags += " --skip-cli"
    lines = [
        "# agent-clip Performance Baseline",
        "",
        "Reproducible latency, peak RSS / memory footprint, and OSA/AppleScript non-load measurements",
        f"generated from synthetic {mode} records with a target of {archived:g}% archived.",
        "",
        "## Environment",
        "",
        f"- **Captured (UTC)**: `{env['timestamp_utc']}`",
        f"- **Machine**: `{env['cpu']}` ({env['machine']}, {env['logical_cpus']} logical CPUs, {env['memory_gb']} GB RAM)",
        f"- **OS**: `{env['os']}`",
        f"- **Toolchains**: `{env['rustc']}` | `{env['swift']}` | Python `{env['python']}`",
        f"- **Git HEAD**: `{env['git_head']}`{dirty_note}",
        f"- **Config**: sizes `{','.join(str(s) for s in report['config']['sizes'])}`, warmup `{report['config']['warmup']}`, iterations `{report['config']['iterations']}`",
        f"- **Home store (`~/.agent-clip`) untouched**: `{'PASS' if report['home_store_untouched'] else 'FAIL'}`",
        "",
    ]

    if "cli" in report and report["cli"] is not None:
        lines.extend(
            [
                "## CLI Latency & Peak RSS (Release Build)",
                "",
                "Each write starts from a fresh fixture. Adds append a row, while pull, done and archive rewrite the store.",
                "These timings exclude clipboard access.",
                "",
                cli_bench.format_cli_table(report["cli"]),
                "",
            ]
        )

    if "app" in report and report["app"] is not None:
        lines.extend(
            [
                "## Agent Clip.app Store Refresh, Memory, & OSA/AppleScript Check",
                "",
                app_bench.format_app_tables(report["app"]),
                "",
            ]
        )

    lines.extend(
        [
            "## Reproduce",
            "",
            "```bash",
            f"python3 bench/run.py {flags} --json-out bench/baseline.json --md-out bench/BASELINE.md",
            "```",
            "",
        ]
    )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Run the full isolated agent-clip CLI + Agent Clip.app benchmark suite."
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=BENCH_DIR.parent,
        help="Path to the agent-clip repository checkout to benchmark.",
    )
    parser.add_argument("--cli-bin", type=Path, default=None, help="Explicit release CLI binary path.")
    parser.add_argument("--app-swift", type=Path, default=None, help="Explicit path to app/AgentClip.swift.")
    parser.add_argument("--no-build", action="store_true", help="Skip cargo release build.")
    parser.add_argument(
        "--sizes",
        default=",".join(str(s) for s in DEFAULT_SIZES),
        help="Comma-separated store sizes (default: 200,2000,10000).",
    )
    parser.add_argument("--iterations", type=int, default=25, help="Measured iterations per benchmark (default: 25).")
    parser.add_argument("--warmup", type=int, default=3, help="Warmup iterations per benchmark (default: 3).")
    parser.add_argument(
        "--archived-ratio",
        type=float,
        default=DEFAULT_ARCHIVED_RATIO,
        help="Fraction of archived clips in synthetic stores (default: 0.95).",
    )
    parser.add_argument("--fixture-format", choices=("current", "legacy"), default="current")
    parser.add_argument("--refresh-only", action="store_true", help="Skip the GUI and runtime OSA checks.")
    parser.add_argument("--skip-cli", action="store_true", help="Skip CLI benchmarks.")
    parser.add_argument("--skip-app", action="store_true", help="Skip Agent Clip.app benchmarks.")
    parser.add_argument("--json-out", type=Path, default=None, help="Write machine-readable JSON results.")
    parser.add_argument("--md-out", type=Path, default=None, help="Write Markdown baseline summary.")
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    sizes = tuple(int(s.strip()) for s in args.sizes.split(",") if s.strip())

    before_home = snapshot_home_store()

    cli_report = None
    if not args.skip_cli:
        if args.cli_bin is not None:
            cli_bin = args.cli_bin.resolve()
        elif args.no_build:
            cli_bin = (repo_root / "cli" / "target" / "release" / "agent-clip").resolve()
        else:
            cli_bin = cli_bench.build_release_cli(repo_root)
        cli_report = cli_bench.run_cli_benchmarks(
            cli_bin=cli_bin,
            sizes=sizes,
            iterations=args.iterations,
            warmup=args.warmup,
            archived_ratio=args.archived_ratio,
            fixture_format=args.fixture_format,
        )

    app_report = None
    if not args.skip_app:
        app_swift = (args.app_swift or (repo_root / "app" / "AgentClip.swift")).resolve()
        app_report = app_bench.run_app_benchmarks(
            app_swift=app_swift,
            sizes=sizes,
            iterations=args.iterations,
            warmup=args.warmup,
            archived_ratio=args.archived_ratio,
            fixture_format=args.fixture_format,
            require_osa_absent=True,
            refresh_only=args.refresh_only,
        )

    after_home = snapshot_home_store()
    assert_home_store_untouched(before_home, after_home)

    if cli_report is not None:
        try:
            cli_report["cli_binary"] = str(Path(cli_report["cli_binary"]).relative_to(repo_root))
        except ValueError:
            pass
    if app_report is not None:
        try:
            app_report["app_source"] = str(Path(app_report["app_source"]).relative_to(repo_root))
        except ValueError:
            pass

    report = {
        "schema_version": 2,
        "environment": collect_environment(repo_root),
        "config": {
            "sizes": list(sizes),
            "iterations": args.iterations,
            "warmup": args.warmup,
            "archived_ratio": args.archived_ratio,
            "fixture_format": args.fixture_format,
            "refresh_only": args.refresh_only,
        },
        "home_store_untouched": True,
        "cli": cli_report,
        "app": app_report,
    }

    markdown = render_markdown(report)
    print(markdown)

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.md_out is not None:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(markdown, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
