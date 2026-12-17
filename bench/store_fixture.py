#!/usr/bin/env python3
"""Deterministic synthetic clip store generator and isolation helpers for agent-clip benchmarks."""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import random
import shutil
import sys
from typing import Iterable


DEFAULT_SIZES: tuple[int, ...] = (200, 2000, 10000)
DEFAULT_ARCHIVED_RATIO: float = 0.95
DEFAULT_SEED: int = 20261201

PROJECTS: tuple[str, ...] = (
    "bench-alpha",
    "bench-beta",
    "bench-gamma",
    "bench-delta",
    "bench-epsilon",
)
AGENTS: tuple[str, ...] = ("claude", "codex", "antigravity", "cursor")
BRANCHES: tuple[str, ...] = ("main", "feat/perf", "fix/store-lock", "refactor/picker")

SAMPLE_COMMANDS: tuple[tuple[str, str], ...] = (
    (
        "cargo test --manifest-path cli/Cargo.toml -- --nocapture",
        "Run Rust CLI unit and integration tests with full stdout",
    ),
    (
        "git status --short --branch && git diff --stat HEAD",
        "Inspect current working tree status and diff summary",
    ),
    (
        "python3 -m pytest tests/unit/test_pipeline.py -k 'not slow' -v",
        "Run fast unit test slice for pipeline changes",
    ),
    (
        "docker compose exec web python manage.py migrate --noinput",
        "Apply pending database migrations in local container",
    ),
    (
        "swiftc -O -o /tmp/AgentClipProbe app/AgentClip.swift && ls -lh /tmp/AgentClipProbe",
        "Compile optimized Swift menu bar binary and check size",
    ),
    (
        "rg -n 'loadLines|ClipStore' app/AgentClip.swift cli/src/main.rs",
        "Search store read paths across Swift app and Rust CLI",
    ),
    (
        "npm run lint && npm run typecheck && npm test -- --watch=false",
        "Verify lint, types, and unit tests before opening PR",
    ),
    (
        "printf 'step 1\\n'\ngh pr checks --watch",
        "Watch CI checks on current pull request until green",
    ),
)


@dataclass(frozen=True)
class FixtureInfo:
    """Metadata describing a generated canonical clips.jsonl fixture."""

    total_clips: int
    archived_clips: int
    active_clips: int
    bytes_size: int
    template_path: Path
    primary_project: str
    primary_cwd: str
    active_ids: tuple[int, ...]
    queued_primary_ids: tuple[int, ...]


def percentile(sorted_values: list[float], p: float) -> float:
    """Linear-interpolated percentile (0.0 <= p <= 100.0) on a non-empty sorted list."""
    if not sorted_values:
        raise ValueError("cannot compute percentile of empty sample list")
    if len(sorted_values) == 1:
        return float(sorted_values[0])
    pos = (p / 100.0) * (len(sorted_values) - 1)
    lo = math.floor(pos)
    hi = math.ceil(pos)
    if lo == hi:
        return float(sorted_values[lo])
    frac = pos - lo
    return float(sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * frac)


def summarize_latency(samples_ms: Iterable[float], rss_kb_samples: Iterable[float] | None = None) -> dict:
    """Return summary latency (ms) and optional RSS (KB/MB) statistics."""
    vals = sorted(float(x) for x in samples_ms)
    if not vals:
        raise ValueError("no samples recorded")
    result: dict[str, float | int] = {
        "count": len(vals),
        "min_ms": round(vals[0], 3),
        "median_ms": round(percentile(vals, 50.0), 3),
        "mean_ms": round(sum(vals) / len(vals), 3),
        "p95_ms": round(percentile(vals, 95.0), 3),
        "max_ms": round(vals[-1], 3),
    }
    if rss_kb_samples is not None:
        rss = sorted(float(x) for x in rss_kb_samples if x > 0)
        if rss:
            med_kb = percentile(rss, 50.0)
            p95_kb = percentile(rss, 95.0)
            max_kb = rss[-1]
            result["rss_median_kb"] = round(med_kb, 1)
            result["rss_p95_kb"] = round(p95_kb, 1)
            result["rss_max_kb"] = round(max_kb, 1)
            result["rss_median_mb"] = round(med_kb / 1024.0, 2)
            result["rss_max_mb"] = round(max_kb / 1024.0, 2)
    return result


def rusage_maxrss_kb(ru_maxrss: int) -> float:
    """Convert rusage.ru_maxrss to KiB (bytes on macOS, KiB on Linux)."""
    if sys.platform == "darwin":
        return float(ru_maxrss) / 1024.0
    return float(ru_maxrss)


def _stat_path(path: Path) -> dict | None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return None
    except PermissionError:
        # In restricted sandboxes ~/.agent-clip may be unreadable; record sentinel so we can still compare.
        return {"inaccessible": True}
    return {
        "ino": st.st_ino,
        "size": st.st_size,
        "mtime_ns": st.st_mtime_ns,
    }


def snapshot_home_store(home: Path | None = None) -> dict:
    """Capture non-intrusive stat metadata for ~/.agent-clip without reading or modifying it."""
    base = (home if home is not None else Path.home()) / ".agent-clip"
    return {
        "path": str(base),
        "dir": _stat_path(base),
        "clips_jsonl": _stat_path(base / "clips.jsonl"),
        "lock": _stat_path(base / ".lock"),
    }


def assert_home_store_untouched(before: dict, after: dict) -> None:
    """Fail if ~/.agent-clip metadata changed during a benchmark run."""
    if before != after:
        raise RuntimeError(
            f"Home store {before.get('path')} changed during benchmark!\n"
            f"before={before}\nafter={after}"
        )


def isolated_env(store_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    """Build a subprocess environment isolated from ~/.agent-clip and any live Herdr session."""
    env = dict(os.environ)
    env["AGENT_CLIP_DIR"] = str(store_dir)
    env["XDG_CONFIG_HOME"] = str(store_dir / "xdg")
    env["XDG_STATE_HOME"] = str(store_dir / "state")
    for var in ("HERDR_SOCKET_PATH", "HERDR_PANE_ID", "HC_TERMINAL_ID"):
        env.pop(var, None)
    if extra:
        env.update(extra)
    return env


def generate_store(
    template_path: Path,
    total_clips: int,
    archived_ratio: float = DEFAULT_ARCHIVED_RATIO,
    seed: int = DEFAULT_SEED,
    fixture_format: str = "current",
) -> FixtureInfo:
    """Generate a deterministic, realistic clips.jsonl file with ~550 B/clip (default 95% archived)."""
    if fixture_format not in ("current", "legacy"):
        raise ValueError("fixture_format must be current or legacy")
    if total_clips < 20:
        raise ValueError(f"total_clips must be >= 20, got {total_clips}")
    if not (0.0 <= archived_ratio < 1.0):
        raise ValueError(f"archived_ratio must be in [0.0, 1.0), got {archived_ratio}")

    rng = random.Random(seed + total_clips)
    archived_clips = int(round(total_clips * archived_ratio))
    active_clips = total_clips - archived_clips
    if active_clips < 5:
        active_clips = 5
        archived_clips = total_clips - active_clips

    base_ts = 1796000000.0 - (total_clips * 120.0)
    primary_project = PROJECTS[0]
    primary_cwd = f"/tmp/agent-clip-bench-work/{primary_project}"

    template_path.parent.mkdir(parents=True, exist_ok=True)
    active_ids: list[int] = []
    queued_primary_ids: list[int] = []
    monthly: dict[str, int] = {}

    with template_path.open("w", encoding="utf-8") as fh:
        for idx in range(1, total_clips + 1):
            is_archived = idx <= archived_clips
            ts = round(base_ts + idx * 119.37, 3)

            if not is_archived and idx > total_clips - max(5, active_clips // 2):
                # Ensure plenty of unblocked queued clips in primary_project/primary_cwd.
                project = primary_project
            else:
                project = PROJECTS[idx % len(PROJECTS)]

            cwd = f"/tmp/agent-clip-bench-work/{project}"
            branch = BRANCHES[idx % len(BRANCHES)]
            agent = AGENTS[idx % len(AGENTS)]
            base_cmd, base_note = SAMPLE_COMMANDS[idx % len(SAMPLE_COMMANDS)]
            cmd = f"{base_cmd} # clip-{idx}"
            note = f"{base_note} (item {idx})"

            clip: dict = {
                "id": idx,
                "ts": ts,
                "project": project,
                "cwd": cwd,
                "repo": cwd,
                "worktree": cwd,
                "branch": branch,
                "agent": agent,
                "note": note,
                "cmd": cmd,
                "copies": [],
                "archived": is_archived,
                "status": "queued",
                "revision": 0,
            }

            if fixture_format == "current":
                period = datetime.fromtimestamp(ts, timezone.utc).strftime("%Y-%m")
                monthly[period] = monthly.get(period, 0) + 1
                clip.update(period=period, display_id=monthly[period])

            if is_archived:
                copy_ts = round(ts + 12.5, 3)
                done_ts = round(ts + 25.0, 3)
                arch_ts = round(ts + 30.0, 3)
                clip["copies"] = [copy_ts]
                clip["status"] = "succeeded" if (idx % 5 != 0) else "copied"
                clip["updated_at"] = arch_ts
                history = [
                    {"ts": copy_ts, "action": "copy", "from": "queued", "to": "copied"},
                    {
                        "ts": arch_ts,
                        "action": "archive",
                        "from": clip["status"],
                        "to": clip["status"],
                        "archived": False,
                    },
                ]
                if clip["status"] == "succeeded":
                    clip["exit_code"] = 0
                    clip["completed_at"] = done_ts
                    history.insert(
                        1,
                        {
                            "ts": done_ts,
                            "action": "succeeded",
                            "from": "copied",
                            "to": "succeeded",
                            "exit_code": 0,
                        },
                    )
                clip["history"] = history
            else:
                active_ids.append(idx)
                # Include one restored clip with nested archived:true in history to exercise top-level scanner.
                if len(active_ids) == 1:
                    clip["history"] = [
                        {
                            "ts": round(ts + 5.0, 3),
                            "action": "restore",
                            "from": "queued",
                            "to": "queued",
                            "archived": True,
                        }
                    ]
                    clip["updated_at"] = round(ts + 5.0, 3)
                # Add a realistic two-step group on a secondary project so GroupBlockers does real work
                # without blocking primary_project targets.
                elif project != primary_project and rng.random() < 0.15:
                    clip["group"] = f"deploy-{project}"

                if project == primary_project and "group" not in clip:
                    queued_primary_ids.append(idx)

            fh.write(json.dumps(clip, separators=(",", ":")) + "\n")

    size_bytes = template_path.stat().st_size
    return FixtureInfo(
        total_clips=total_clips,
        archived_clips=archived_clips,
        active_clips=active_clips,
        bytes_size=size_bytes,
        template_path=template_path,
        primary_project=primary_project,
        primary_cwd=primary_cwd,
        active_ids=tuple(active_ids),
        queued_primary_ids=tuple(queued_primary_ids),
    )


def reset_store_from_fixture(fixture: FixtureInfo, store_dir: Path) -> Path:
    """Replace store_dir/clips.jsonl with a pristine copy of fixture.template_path."""
    store_dir.mkdir(parents=True, exist_ok=True)
    dst = store_dir / "clips.jsonl"
    shutil.copy2(fixture.template_path, dst)
    # Remove any leftover waiters or lock artifacts from prior steps.
    lock_file = store_dir / ".lock"
    if lock_file.exists():
        lock_file.unlink()
    return dst
