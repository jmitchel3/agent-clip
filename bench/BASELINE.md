# agent-clip Performance Baseline

Reproducible latency, peak RSS / memory footprint, and OSA/AppleScript non-load measurements
generated from synthetic current records with a target of 95% archived.

## Environment

- **Captured (UTC)**: `2026-12-14T17:18:36Z`
- **Machine**: `Apple M1 Max` (arm64, 10 logical CPUs, 64.0 GB RAM)
- **OS**: `macOS 26.6.2`
- **Toolchains**: `rustc 1.92.0 (ded5c06cf 2025-12-08) (Homebrew)` | `Apple Swift version 6.4 (swiftlang-6.4.0.34.1 clang-2100.3.34.1)` | Python `3.14.0`
- **Git HEAD**: `c163bc5`
- **Config**: sizes `200,2000,10000`, warmup `3`, iterations `25`
- **Home store (`~/.agent-clip`) untouched**: `PASS`

## CLI Latency & Peak RSS (Release Build)

Each write starts from a fresh fixture. Adds append a row, while pull, done and archive rewrite the store.
These timings exclude clipboard access.

| Store Size | File Size | Operation | Median (ms) | p95 (ms) | Mean (ms) | Peak RSS Med (MB) | Peak RSS Max (MB) |
| ---: | ---: | :--- | ---: | ---: | ---: | ---: | ---: |
| 200 | 154.4 KB | `add` | 5.49 | 6.02 | 5.51 | 2.72 | 2.75 |
| 200 | 154.4 KB | `ls` | 4.99 | 7.50 | 5.37 | 2.62 | 2.66 |
| 200 | 154.4 KB | `show` | 4.68 | 5.47 | 4.77 | 2.42 | 2.45 |
| 200 | 154.4 KB | `pull` | 12.61 | 15.70 | 12.41 | 2.50 | 2.69 |
| 200 | 154.4 KB | `done` | 12.18 | 15.09 | 12.57 | 2.53 | 2.73 |
| 200 | 154.4 KB | `archive` | 11.72 | 17.25 | 12.58 | 2.50 | 2.70 |
| 2,000 | 1.51 MB | `add` | 9.61 | 11.38 | 9.95 | 6.45 | 6.48 |
| 2,000 | 1.51 MB | `ls` | 9.52 | 10.24 | 9.56 | 6.47 | 6.50 |
| 2,000 | 1.51 MB | `show` | 8.40 | 9.02 | 8.42 | 6.06 | 6.11 |
| 2,000 | 1.51 MB | `pull` | 24.50 | 40.77 | 27.13 | 6.27 | 7.84 |
| 2,000 | 1.51 MB | `done` | 22.09 | 36.56 | 23.69 | 6.27 | 7.83 |
| 2,000 | 1.51 MB | `archive` | 26.37 | 39.35 | 29.93 | 6.12 | 7.69 |
| 10,000 | 7.59 MB | `add` | 26.07 | 34.18 | 27.43 | 24.72 | 24.78 |
| 10,000 | 7.59 MB | `ls` | 25.68 | 29.61 | 26.45 | 24.72 | 24.80 |
| 10,000 | 7.59 MB | `show` | 23.95 | 30.70 | 24.98 | 24.14 | 24.16 |
| 10,000 | 7.59 MB | `pull` | 62.53 | 73.03 | 63.48 | 24.62 | 24.70 |
| 10,000 | 7.59 MB | `done` | 66.03 | 77.16 | 66.00 | 24.56 | 24.61 |
| 10,000 | 7.59 MB | `archive` | 53.68 | 95.77 | 69.97 | 24.23 | 24.28 |

## Agent Clip.app Store Refresh, Memory, & OSA/AppleScript Check

### Agent Clip.app Store Refresh & Picker Model

| Store Size | File Size | Active Rows | Cold Med / p95 (ms) | One-row Edit Med / p95 (ms) | Unchanged Refresh Med / p95 (ms) | `PickerModel.load()` Med / p95 (ms) | Footprint / RSS (MB) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 200 | 154.4 KB | 10 | 4.14 / 4.40 | 1.01 / 1.05 | 0.002 / 0.003 | 0.018 / 0.021 | 4.67 / 13.06 |
| 2,000 | 1.51 MB | 100 | 41.74 / 45.55 | 8.32 / 8.54 | 0.002 / 0.003 | 0.088 / 0.097 | 17.61 / 26.11 |
| 10,000 | 7.59 MB | 500 | 203.85 / 219.85 | 40.07 / 40.53 | 0.003 / 0.003 | 0.315 / 0.322 | 37.84 / 62.88 |

### Agent Clip.app Lifecycle RSS & OSA/AppleScript Verification (N=10,000)

| Phase | Loaded Images | OSA/AppleScript Loaded | Phys Footprint (MB) | Resident RSS (MB) | Notes |
| :--- | ---: | :--- | ---: | ---: | :--- |
| Static link (`otool -L`) | - | None (PASS) | - | - | binary 1329.9 KB |
| Idle (store loaded) | 625 | None (PASS) | 35.72 | 61.67 | background process |
| Picker open (background panel) | 1039 | None (PASS) | 51.84 | 124.20 | visible=True, open=95.78 ms |

## Reproduce

```bash
python3 bench/run.py --fixture-format current --iterations 25 --warmup 3 --sizes 200,2000,10000 --archived-ratio 0.95 --json-out bench/baseline.json --md-out bench/BASELINE.md
```
