#!/usr/bin/env python3
"""Isolated CLI latency and peak-RSS benchmark suite for agent-clip.

Benchmarks the release CLI binary against synthetic 200, 2,000, and 10,000 clip stores
in temporary directories without ever touching ~/.agent-clip.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager, nullcontext
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import tempfile
import time
from typing import Iterator

from store_fixture import (
    DEFAULT_ARCHIVED_RATIO,
    DEFAULT_SIZES,
    FixtureInfo,
    assert_home_store_untouched,
    generate_store,
    isolated_env,
    reset_store_from_fixture,
    rusage_maxrss_kb,
    snapshot_home_store,
    summarize_latency,
)


CLI_OPERATIONS: tuple[str, ...] = (
    "add",
    "ls",
    "show",
    "pull",
    "done",
    "archive",
)


def _run_child_with_rusage(
    argv: list[str],
    *,
    env: dict[str, str],
    cwd: Path | None = None,
    stdin_bytes: bytes | None = None,
) -> tuple[int, bytes, bytes, float, float]:
    """Run a subprocess, capturing stdout/stderr without deadlock, elapsed ms, and peak RSS (KiB)."""
    t0 = time.perf_counter_ns()
    proc = subprocess.Popen(
        argv,
        env=env,
        cwd=str(cwd) if cwd is not None else None,
        stdin=subprocess.PIPE if stdin_bytes is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None and proc.stderr is not None

    if stdin_bytes is not None:
        assert proc.stdin is not None
        try:
            proc.stdin.write(stdin_bytes)
        except BrokenPipeError:
            pass
        finally:
            proc.stdin.close()

    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []

    sel = selectors.DefaultSelector()
    os.set_blocking(proc.stdout.fileno(), False)
    os.set_blocking(proc.stderr.fileno(), False)
    sel.register(proc.stdout, selectors.EVENT_READ, data=out_chunks)
    sel.register(proc.stderr, selectors.EVENT_READ, data=err_chunks)

    try:
        while sel.get_map():
            for key, _ in sel.select():
                stream = key.fileobj
                chunk = os.read(stream.fileno(), 65536)
                if not chunk:
                    sel.unregister(stream)
                else:
                    key.data.append(chunk)
    finally:
        sel.close()
        proc.stdout.close()
        proc.stderr.close()

    _, wait_status, rusage = os.wait4(proc.pid, 0)
    elapsed_ms = (time.perf_counter_ns() - t0) / 1_000_000.0
    # Mark subprocess.Popen as reaped so __del__ does not warn.
    rc = os.waitstatus_to_exitcode(wait_status)
    proc.returncode = rc

    rss_kb = rusage_maxrss_kb(rusage.ru_maxrss)
    return rc, b"".join(out_chunks), b"".join(err_chunks), elapsed_ms, rss_kb


@contextmanager
def preserve_clipboard() -> Iterator[None]:
    """Save and restore the macOS pasteboard text around `agent-clip copy` benchmarks."""
    if sys.platform != "darwin":
        yield
        return
    saved: bytes | None = None
    try:
        res = subprocess.run(
            ["/usr/bin/pbpaste"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if res.returncode == 0:
            saved = res.stdout
    except OSError:
        saved = None

    try:
        yield
    finally:
        if saved is not None:
            try:
                subprocess.run(
                    ["/usr/bin/pbcopy"],
                    input=saved,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
            except OSError:
                pass


def build_release_cli(repo_root: Path) -> Path:
    """Compile the release CLI binary and return its path."""
    manifest = repo_root / "cli" / "Cargo.toml"
    if not manifest.is_file():
        raise FileNotFoundError(f"Cargo.toml not found at {manifest}")
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--quiet", "--manifest-path", str(manifest)],
        check=True,
    )
    binary = repo_root / "cli" / "target" / "release" / "agent-clip"
    if not binary.is_file():
        raise FileNotFoundError(f"Expected release CLI binary at {binary}")
    return binary


def _bench_operation(
    cli_bin: Path,
    fixture: FixtureInfo,
    store_dir: Path,
    op: str,
    *,
    warmup: int,
    iterations: int,
) -> dict:
    """Benchmark a single CLI operation on a given fixture."""
    env = isolated_env(store_dir)
    target_id = str(fixture.queued_primary_ids[-1])
    target_ref = "@" + target_id
    with fixture.template_path.open(encoding="utf-8") as src:
        target = next(record for record in map(json.loads, src) if record["id"] == int(target_id))
    display = target.get("display_id", target_id)
    mutating = op in ("add", "copy", "pull", "done", "archive")

    # Initialize pristine store once for read-only ops (mutating ops reset per iteration).
    store_file = reset_store_from_fixture(fixture, store_dir)

    latencies_ms: list[float] = []
    rss_kb_samples: list[float] = []

    total_runs = warmup + iterations
    for run_idx in range(total_runs):
        if mutating:
            store_file = reset_store_from_fixture(fixture, store_dir)

        if op == "add":
            argv = [
                str(cli_bin),
                "add",
                "-p",
                fixture.primary_project,
                "-n",
                "benchmark add",
                "--cwd",
                fixture.primary_cwd,
                "--",
                "echo",
                f"bench-add-{fixture.total_clips}-{run_idx}",
            ]
        elif op == "ls":
            argv = [str(cli_bin), "ls"]
        elif op == "show":
            argv = [str(cli_bin), "show", target_ref]
        elif op == "copy":
            argv = [str(cli_bin), "copy", target_ref]
        elif op == "pull":
            argv = [
                str(cli_bin),
                "pull",
                "-p",
                fixture.primary_project,
                "--cwd",
                fixture.primary_cwd,
            ]
        elif op == "done":
            argv = [str(cli_bin), "done", target_ref, "--exit-code", "0"]
        elif op == "archive":
            argv = [str(cli_bin), "archive", target_ref]
        else:
            raise ValueError(f"Unknown CLI operation: {op}")

        rc, stdout, stderr, elapsed_ms, rss_kb = _run_child_with_rusage(argv, env=env)
        if rc != 0:
            err_text = stderr.decode("utf-8", errors="replace").strip()
            out_text = stdout.decode("utf-8", errors="replace").strip()
            raise RuntimeError(
                f"CLI command failed (rc={rc}) for op={op} N={fixture.total_clips}: "
                f"{argv}\nstdout={out_text}\nstderr={err_text}"
            )

        # Validate behavioral invariants on the first measured iteration so no-op bugs are impossible.
        if run_idx == warmup:
            out_text = stdout.decode("utf-8", errors="replace")
            if op == "add":
                if "(already queued)" in out_text:
                    raise RuntimeError(f"add hit dedupe unexpectedly: {out_text!r}")
                with store_file.open("rb") as fh:
                    actual_lines = sum(1 for _ in fh)
                if actual_lines != fixture.total_clips + 1:
                    raise RuntimeError(
                        f"add did not append a line: expected {fixture.total_clips + 1}, got {actual_lines}"
                    )
            elif op == "ls":
                if f"clip-{target_id}" not in out_text and f"#{target_id}" not in out_text:
                    raise RuntimeError(f"ls output missing expected active clip #{target_id}")
            elif op == "show":
                if f"clip-{target_id}" not in out_text:
                    raise RuntimeError(f"show output missing expected command for #{target_id}")
            elif op == "copy":
                if not out_text.startswith("copied ") or (f"#{display}" not in out_text and f"-{display}" not in out_text):
                    raise RuntimeError(f"copy output unexpected: {out_text!r}")
            elif op == "pull":
                if "clip-" not in out_text:
                    raise RuntimeError(f"pull output missing command: {out_text!r}")
            elif op == "done":
                if (f"#{display}" not in out_text and f"-{display}" not in out_text) or "succeeded" not in out_text:
                    raise RuntimeError(f"done output unexpected: {out_text!r}")
            elif op == "archive":
                if "archived 1 clip(s)" not in out_text:
                    raise RuntimeError(
                        f"archive did not archive 1 clip (possible no-op): {out_text!r}"
                    )

        if run_idx >= warmup:
            latencies_ms.append(elapsed_ms)
            rss_kb_samples.append(rss_kb)

    return summarize_latency(latencies_ms, rss_kb_samples)


def run_cli_benchmarks(
    *,
    cli_bin: Path,
    sizes: tuple[int, ...] = DEFAULT_SIZES,
    iterations: int = 25,
    warmup: int = 3,
    archived_ratio: float = DEFAULT_ARCHIVED_RATIO,
    operations: tuple[str, ...] = CLI_OPERATIONS,
    fixture_format: str = "current",
    temp_root: Path | None = None,
) -> dict:
    """Run all CLI benchmarks across requested store sizes inside isolated temp directories."""
    if iterations < 1 or warmup < 0 or not sizes or not operations:
        raise ValueError("provide sizes, operations, positive iterations and nonnegative warmup")
    before_home = snapshot_home_store()

    def _execute(work_root: Path) -> dict:
        stores_report: dict[str, dict] = {}
        with preserve_clipboard() if "copy" in operations else nullcontext():
            for n in sizes:
                size_dir = work_root / f"n_{n}"
                template_file = size_dir / "template" / "clips.jsonl"
                active_store_dir = size_dir / "store"
                fixture = generate_store(
                    template_file,
                    total_clips=n,
                    archived_ratio=archived_ratio,
                    fixture_format=fixture_format,
                )
                ops_report: dict[str, dict] = {}
                for op in operations:
                    ops_report[op] = _bench_operation(
                        cli_bin,
                        fixture,
                        active_store_dir,
                        op,
                        warmup=warmup,
                        iterations=iterations,
                    )
                stores_report[str(n)] = {
                    "total_clips": fixture.total_clips,
                    "archived_clips": fixture.archived_clips,
                    "active_clips": fixture.active_clips,
                    "bytes": fixture.bytes_size,
                    "kb": round(fixture.bytes_size / 1024.0, 1),
                    "operations": ops_report,
                }
        return {
            "cli_binary": str(cli_bin),
            "iterations": iterations,
            "warmup": warmup,
            "archived_ratio": archived_ratio,
            "fixture_format": fixture_format,
            "stores": stores_report,
        }

    if temp_root is not None:
        result = _execute(temp_root)
    else:
        with tempfile.TemporaryDirectory(prefix="agent-clip-cli-bench-") as tmp:
            result = _execute(Path(tmp))

    after_home = snapshot_home_store()
    assert_home_store_untouched(before_home, after_home)
    result["home_store_untouched"] = True
    return result


def format_cli_table(report: dict) -> str:
    """Format CLI benchmark results as a Markdown table."""
    lines = [
        "| Store Size | File Size | Operation | Median (ms) | p95 (ms) | Mean (ms) | Peak RSS Med (MB) | Peak RSS Max (MB) |",
        "| ---: | ---: | :--- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for size_key in sorted(report["stores"].keys(), key=int):
        store = report["stores"][size_key]
        kb = store["kb"]
        size_label = f"{kb / 1024.0:.2f} MB" if kb >= 1024.0 else f"{kb:.1f} KB"
        for op, stats in store["operations"].items():
            lines.append(
                f"| {store['total_clips']:,} | {size_label} | `{op}` | "
                f"{stats['median_ms']:.2f} | {stats['p95_ms']:.2f} | {stats['mean_ms']:.2f} | "
                f"{stats.get('rss_median_mb', 0.0):.2f} | {stats.get('rss_max_mb', 0.0):.2f} |"
            )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run isolated agent-clip CLI latency and RSS benchmarks.")
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="Path to the agent-clip checkout to build/benchmark.",
    )
    parser.add_argument(
        "--cli-bin",
        type=Path,
        default=None,
        help="Use an existing release CLI binary instead of building with cargo.",
    )
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="Skip `cargo build --release` and expect cli/target/release/agent-clip to exist.",
    )
    parser.add_argument(
        "--sizes",
        default=",".join(str(s) for s in DEFAULT_SIZES),
        help="Comma-separated clip counts (default: 200,2000,10000).",
    )
    parser.add_argument("--iterations", type=int, default=25, help="Measured iterations per op (default: 25).")
    parser.add_argument("--warmup", type=int, default=3, help="Warmup iterations per op (default: 3).")
    parser.add_argument(
        "--archived-ratio",
        type=float,
        default=DEFAULT_ARCHIVED_RATIO,
        help="Fraction of archived clips in generated stores (default: 0.95).",
    )
    parser.add_argument(
        "--ops",
        default=",".join(CLI_OPERATIONS),
        help="Comma-separated operations. Explicitly adding copy uses the general pasteboard.",
    )
    parser.add_argument("--fixture-format", choices=("current", "legacy"), default="current")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON output file path.")
    args = parser.parse_args(argv)

    sizes = tuple(int(s.strip()) for s in args.sizes.split(",") if s.strip())
    ops = tuple(o.strip() for o in args.ops.split(",") if o.strip())

    if args.cli_bin is not None:
        cli_bin = args.cli_bin.resolve()
    elif args.no_build:
        cli_bin = (args.repo_root / "cli" / "target" / "release" / "agent-clip").resolve()
    else:
        cli_bin = build_release_cli(args.repo_root.resolve())

    if not cli_bin.is_file():
        print(f"error: CLI binary not found at {cli_bin}", file=sys.stderr)
        return 1

    report = run_cli_benchmarks(
        cli_bin=cli_bin,
        sizes=sizes,
        iterations=args.iterations,
        warmup=args.warmup,
        archived_ratio=args.archived_ratio,
        operations=ops,
        fixture_format=args.fixture_format,
    )
    print(format_cli_table(report))
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
