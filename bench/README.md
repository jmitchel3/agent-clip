# Agent Clip benchmarks

Run `python3 bench/run.py` from the repository root on macOS. The standard run builds the locked release CLI and an optimized Swift driver from the app source. It measures synthetic JSONL stores with 200, 2,000 and 10,000 clips, three warm-ups and 25 measured iterations. The default mix is 95% archived.

## What the timings mean

- CLI timings include launching the process. Each mutation starts with a fresh copy of the same fixture. The reset happens outside the timed interval. `add` appends a row. `pull`, `done` and `archive` rewrite the store.
- Cold refresh creates a new `ClipStore` with an empty cache. The operating system can still cache the file.
- A one-row edit alternates the final active note with an atomic file replacement. The timer measures the refresh of a reused store. Assertions check the changed note and confirm that the first unchanged row retains object identity.
- Unchanged refresh checks the file stamp. Picker-model loading uses the already decoded rows. Refresh work runs off the main thread, and autorelease pools drain between samples.
- The GUI probe measures a loaded store and the production picker in a background, nonactivating panel. It skips hotkey registration and terminal queries. It checks both linked libraries and runtime images for AppleScript and OSA frameworks. The `--refresh-only` option skips the GUI and runtime checks while retaining the static link check.

The drivers set `AGENT_CLIP_DIR` and `XDG_CONFIG_HOME` to temporary paths, remove Herdr context, and compare the home store’s metadata before and after each run. Concurrent changes to your real queue can trip this guard. The default benchmarks never use the general pasteboard. Explicitly selecting `--ops copy` in `cli_bench.py` writes to it and can only restore plain text.

## Results for v0.3.0

The [current baseline](BASELINE.md) and the JSON reports for [current](baseline.json) and [legacy](legacy.json) rows come from the same clean source revision. Current fixtures include monthly IDs and periods. Legacy fixtures omit those two fields. All times below are medians in milliseconds on an Apple M1 Max, outside the workspace sandbox.

| Rows | Current add | Legacy add | Current cold refresh | Current one-row edit | Current unchanged |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 200 | 5.49 | 5.90 | 4.14 | 1.01 | 0.002 |
| 2,000 | 9.61 | 9.07 | 41.74 | 8.32 | 0.002 |
| 10,000 | 26.07 | 24.29 | 203.85 | 40.07 | 0.003 |

Local time conversion for legacy rows is especially sensitive to sandbox restrictions. Monthly ID allocation computes the month boundaries once, then compares timestamps. The small differences in these ordinary shell runs do not establish a speedup.

## Reproduce

```bash
python3 bench/run.py --json-out bench/baseline.json --md-out bench/BASELINE.md
python3 bench/run.py --fixture-format legacy --json-out bench/legacy.json
python3 bench/run.py --refresh-only --warmup 1 --iterations 3
python3 bench/cli_bench.py --ops add,show,pull --sizes 2000,10000
python3 -W error::ResourceWarning bench/test_bench.py -v
```

The self-test that invokes the CLI expects a release binary. Build it first with `cargo build --release --locked --manifest-path cli/Cargo.toml` or supply `AGENT_CLIP_BENCH_CLI_BIN`.

## Click latency

`python3 app/tests/test_interactions.py` drives the picker, toast and menu using AppKit mouse events on a private pasteboard. The driver checks the exact payload, optimistic update, lock contention, window reuse, status changes, archive and undo. Each surface uses 2,000 active clips and 40 clicks by default.

The strict diagnostic fails when any release-to-pasteboard time reaches 2 ms. It reports the median, p95 and maximum for total time, input delivery, event routing, pasteboard write and overall handling. `--samples 12` reproduces the original sample count. At 12 observations the nearest-rank p95 is the maximum. The hosted workflow uses `--functional-only` so it still checks every action and reports timing without treating runner scheduling as a correctness failure.
