# agent-clip Benchmark Suite

Reproducible end-to-end latency, memory footprint (RSS / `phys_footprint`), and OSA/AppleScript non-load benchmarks for the Rust CLI and `Agent Clip.app`.

## Guarantees

- **Strict isolation**: Synthetic `200`, `2,000`, and `10,000` clip stores (95% archived, 5% active) are generated deterministically inside temporary directories with `AGENT_CLIP_DIR` and `XDG_CONFIG_HOME` isolated and `HERDR_SOCKET_PATH` / `HERDR_PANE_ID` / `HC_TERMINAL_ID` stripped.
- **Home store guard**: `~/.agent-clip` stat metadata (`ino`, `size`, `mtime_ns`) is snapshotted before and after every run; the suite fails if anything changes.
- **No-op resistance**: Mutating CLI commands (`add`, `copy`, `pull`, `done`, `archive`) reset to a pristine N-clip fixture before every timed iteration so idempotency/dedupe skips cannot mask real load + atomic rewrite + `fsync` cost.
- **Clipboard preservation**: The macOS pasteboard text is saved before `agent-clip copy` benchmarks and restored afterward.
- **OSA/AppleScript verification**: Audits both static link dependencies (`otool -L`) and live dyld loaded images (`_dyld_image_count` / `_dyld_get_image_name`) on idle launch and picker open (`togglePicker()`), failing non-zero if `AppleScript.component`, `AppleScriptObjC`, `OSAKit`, `JavaScript.component`, or `.osax` bundles load.

## Quick Start

Run the full CLI + `Agent Clip.app` suite and regenerate checked-in baselines:

```bash
python3 bench/run.py --json-out bench/baseline.json --md-out bench/BASELINE.md
```

Run only the CLI benchmarks:

```bash
python3 bench/cli_bench.py --sizes 200,2000,10000 --iterations 25 --warmup 3
```

Run only the `Agent Clip.app` refresh, RSS, and OSA/AppleScript benchmarks:

```bash
python3 bench/app_bench.py --sizes 200,2000,10000 --iterations 25 --warmup 3
```

Run benchmark harness self-tests:

```bash
python3 -W error::ResourceWarning bench/test_bench.py -v
```

## Files

- [`store_fixture.py`](store_fixture.py): Deterministic synthetic store generator, percentile/RSS summary stats, environment isolation, and `~/.agent-clip` stat guard.
- [`cli_bench.py`](cli_bench.py): Release CLI latency (`median`, `p95`, `mean`) and peak child RSS (`os.wait4`) benchmark for `add`, `ls`, `show`, `copy`, `pull`, `done`, and `archive`.
- [`app_bench.py`](app_bench.py): Compiles an optimized (`swiftc -O`) Swift probe from production `app/AgentClip.swift` to measure dirty/unchanged `ClipStore.refresh()`, `PickerModel.load()`, Mach `phys_footprint` / RSS, and static + runtime OSA/AppleScript non-loading on idle and picker open.
- [`run.py`](run.py): Unified end-to-end runner producing JSON + Markdown reports.
- [`baseline.json`](baseline.json) & [`BASELINE.md`](BASELINE.md): Checked-in pre-overhaul baseline measurements.
- [`test_bench.py`](test_bench.py): Unit tests for fixture generation, stats, isolation, OSA detectors, and Markdown rendering.
