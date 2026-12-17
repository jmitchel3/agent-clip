#!/usr/bin/env python3
"""Isolated Agent Clip.app store refresh, memory (RSS), and OSA/AppleScript non-load benchmark.

Compiles an optimized (`swiftc -O`) benchmark binary from production `app/AgentClip.swift`
declarations (omitting only the `NSApplication.shared` entry point) and runs against isolated
temporary stores without touching ~/.agent-clip.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from store_fixture import (
    DEFAULT_ARCHIVED_RATIO,
    DEFAULT_SIZES,
    assert_home_store_untouched,
    generate_store,
    isolated_env,
    reset_store_from_fixture,
    snapshot_home_store,
    summarize_latency,
)


# Dynamic images loaded when NSAppleScript / OSAScript initializes an OSA scripting interpreter.
# Note: Carbon.framework (imported solely for Carbon.HIToolbox global hotkeys) passively re-exports
# the tiny OpenScripting stub sub-framework; the heavy OSA/AppleScript interpreter (~15 MB / 50 ms
# and 180+ transitive frameworks) loads AppleScript.component, AppleScriptObjC, OSAKit, etc.
PROHIBITED_RUNTIME_OSA_NEEDLES: tuple[str, ...] = (
    "applescript.component",
    "applescriptobjc.framework",
    "applescriptkit.framework",
    "osakit.framework",
    "javascript.component",
    "javascriptosa",
    ".osax",
)

# Direct link targets that must never appear in `otool -L` of the compiled AgentClip binary.
PROHIBITED_LINKED_OSA_NEEDLES: tuple[str, ...] = (
    "osakit.framework",
    "applescriptobjc.framework",
    "applescriptkit.framework",
    "openscripting.framework",
)

APP_ENTRY_MARKER = "let app = NSApplication.shared"


SWIFT_BENCH_DRIVER = r'''
// MARK: - Benchmark Driver (appended by bench/app_bench.py)

struct BenchMemorySnapshot: Codable {
    let phys_footprint_mb: Double
    let resident_size_mb: Double
}

struct BenchRefreshOutput: Codable {
    let cold_refresh_ms: [Double]
    let incremental_refresh_ms: [Double]
    let unchanged_refresh_ms: [Double]
    let picker_model_load_ms: [Double]
    let active_rows: Int
    let memory: BenchMemorySnapshot
}

struct BenchLifecyclePhase: Codable {
    let loaded_image_count: Int
    let osa_images: [String]
    let osa_absent: Bool
    let memory: BenchMemorySnapshot
    let picker_visible: Bool?
    let open_latency_ms: Double?
}

struct BenchLifecycleOutput: Codable {
    let active_rows: Int
    let idle: BenchLifecyclePhase
    let picker_open: BenchLifecyclePhase
}

func benchMemory() -> BenchMemorySnapshot {
    var vmInfo = task_vm_info_data_t()
    var vmCount = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<natural_t>.size)
    let vmKr = withUnsafeMutablePointer(to: &vmInfo) { ptr in
        ptr.withMemoryRebound(to: integer_t.self, capacity: Int(vmCount)) { intPtr in
            task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), intPtr, &vmCount)
        }
    }
    let physMB = vmKr == KERN_SUCCESS ? Double(vmInfo.phys_footprint) / (1024.0 * 1024.0) : 0.0

    var basicInfo = mach_task_basic_info()
    var basicCount = mach_msg_type_number_t(MemoryLayout<mach_task_basic_info>.size / MemoryLayout<natural_t>.size)
    let basicKr = withUnsafeMutablePointer(to: &basicInfo) { ptr in
        ptr.withMemoryRebound(to: integer_t.self, capacity: Int(basicCount)) { intPtr in
            task_info(mach_task_self_, task_flavor_t(MACH_TASK_BASIC_INFO), intPtr, &basicCount)
        }
    }
    let rssMB = basicKr == KERN_SUCCESS ? Double(basicInfo.resident_size) / (1024.0 * 1024.0) : 0.0
    return BenchMemorySnapshot(
        phys_footprint_mb: (physMB * 100.0).rounded() / 100.0,
        resident_size_mb: (rssMB * 100.0).rounded() / 100.0
    )
}

func benchLoadedImages() -> [String] {
    let count = _dyld_image_count()
    return (0..<count).compactMap { idx in
        guard let cstr = _dyld_get_image_name(idx) else { return nil }
        return String(cString: cstr)
    }
}

func benchFindOSAImages(_ images: [String]) -> [String] {
    let needles = [
        "applescript.component",
        "applescriptobjc.framework",
        "applescriptkit.framework",
        "osakit.framework",
        "javascript.component",
        "javascriptosa",
        ".osax",
    ]
    return images.filter { path in
        let lower = path.lowercased()
        return needles.contains { lower.contains($0) }
    }.sorted()
}

func benchNowNs() -> UInt64 {
    clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
}

func benchArg(_ flag: String, default fallback: String) -> String {
    let args = CommandLine.arguments
    if let i = args.firstIndex(of: flag), i + 1 < args.count {
        return args[i + 1]
    }
    return fallback
}

func benchPrintJSON<T: Encodable>(_ value: T) {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys]
    guard let data = try? encoder.encode(value),
          let text = String(data: data, encoding: .utf8) else {
        fputs("AgentClipBench: failed to encode JSON output\n", stderr)
        exit(2)
    }
    print(text)
}

func runBenchRefresh() {
    let warmup = Int(benchArg("--warmup", default: "3")) ?? 3
    let iterations = Int(benchArg("--iterations", default: "25")) ?? 25
    let expectedActive = Int(benchArg("--expected-active", default: "-1")) ?? -1

    // The input is deterministic and has an active final row. Alternate the
    // last note so every single-row update invalidates exactly one cache entry.
    let original = try! Data(contentsOf: storeURL)
    let rows = original.split(separator: UInt8(ascii: "\n"))
    let last = rows.last!
    var record = (try! JSONSerialization.jsonObject(with: last)) as! Clip
    let originalNote = record["note"] as? String ?? ""
    let updatedNote = originalNote + " (changed)"
    record["note"] = updatedNote
    var updated = Data(original[..<last.startIndex])
    updated.append(try! JSONSerialization.data(withJSONObject: record))
    updated.append(UInt8(ascii: "\n"))

    var coldSamples = [Double]()
    var incrementalSamples = [Double]()
    var unchangedSamples = [Double]()
    var modelSamples = [Double]()
    var lastStore = ClipStore()

    for i in 0..<(warmup + iterations) {
        autoreleasepool {
            lastStore = ClipStore()
            let t0 = benchNowNs()
            let changed = lastStore.refresh()
            let elapsed = Double(benchNowNs() - t0) / 1_000_000.0
            precondition(changed && lastStore.rows.count == expectedActive, "cold refresh missed rows")
            if i >= warmup { coldSamples.append(elapsed) }
        }
    }

    for i in 0..<(warmup + iterations) {
        autoreleasepool {
            let edited = i.isMultiple(of: 2)
            try! (edited ? updated : original).write(to: storeURL, options: .atomic)
            let unchanged = lastStore.rows.first!
            let t0 = benchNowNs()
            let changed = lastStore.refresh()
            let elapsed = Double(benchNowNs() - t0) / 1_000_000.0
            precondition(changed && lastStore.rows.count == expectedActive, "incremental refresh missed rows")
            precondition(lastStore.rows.first === unchanged, "incremental refresh lost its cache")
            precondition(lastStore.rows.last?.note == (edited ? updatedNote : originalNote), "edit was not loaded")
            if i >= warmup { incrementalSamples.append(elapsed) }
        }
    }

    for i in 0..<(warmup + iterations) {
        let t0 = benchNowNs()
        let changed = lastStore.refresh()
        let elapsed = Double(benchNowNs() - t0) / 1_000_000.0
        precondition(!changed, "unchanged refresh reloaded the file")
        if i >= warmup { unchangedSamples.append(elapsed) }
    }

    let waiters = loadActiveWaiters()
    let rowsReversed = Array(lastStore.rows.reversed())
    let model = PickerModel()
    for i in 0..<(warmup + iterations) {
        let t0 = benchNowNs()
        model.load(rowsReversed, waiters: waiters)
        let t1 = benchNowNs()
        if i >= warmup {
            modelSamples.append(Double(t1 - t0) / 1_000_000.0)
        }
    }

    benchPrintJSON(BenchRefreshOutput(
        cold_refresh_ms: coldSamples,
        incremental_refresh_ms: incrementalSamples,
        unchanged_refresh_ms: unchangedSamples,
        picker_model_load_ms: modelSamples,
        active_rows: lastStore.rows.count,
        memory: benchMemory()
    ))
}

func runBenchLifecycle() {
    let expectedActive = Int(benchArg("--expected-active", default: "-1")) ?? -1
    let settleSeconds = Double(benchArg("--settle-sec", default: "0.25")) ?? 0.25

    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    // Use the real store and picker, with no global hotkeys, foreground
    // activation, terminal queries or general pasteboard in a benchmark process.
    let store = AppStore { _, _ in fatalError("unexpected clipboard write") }
    let delegate = AppDelegate(store: store)
    store.refresh()
    let deadline = Date().addingTimeInterval(30)
    while store.rows.count != expectedActive && Date() < deadline {
        RunLoop.main.run(until: Date().addingTimeInterval(0.01))
    }
    RunLoop.main.run(until: Date().addingTimeInterval(settleSeconds))

    if expectedActive >= 0 && delegate.store.rows.count != expectedActive {
        fputs("AgentClipBench: lifecycle expected \(expectedActive) active rows, got \(delegate.store.rows.count)\n", stderr)
        exit(1)
    }

    let idleImages = benchLoadedImages()
    let idleOSA = benchFindOSAImages(idleImages)
    let idlePhase = BenchLifecyclePhase(
        loaded_image_count: idleImages.count,
        osa_images: idleOSA,
        osa_absent: idleOSA.isEmpty,
        memory: benchMemory(),
        picker_visible: nil,
        open_latency_ms: nil
    )

    let tOpen0 = benchNowNs()
    let panel = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 660, height: 500),
                        styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
    panel.ignoresMouseEvents = true
    delegate.picker.reload()
    panel.contentView = delegate.picker.window.contentView
    panel.orderBack(nil)
    panel.displayIfNeeded()
    let tOpen1 = benchNowNs()
    RunLoop.main.run(until: Date().addingTimeInterval(settleSeconds))

    let pickerVisible = panel.isVisible
    precondition(pickerVisible, "picker was not displayed")
    let pickerImages = benchLoadedImages()
    let pickerOSA = benchFindOSAImages(pickerImages)
    let openMs = ((Double(tOpen1 - tOpen0) / 1_000_000.0) * 1000.0).rounded() / 1000.0
    let pickerPhase = BenchLifecyclePhase(
        loaded_image_count: pickerImages.count,
        osa_images: pickerOSA,
        osa_absent: pickerOSA.isEmpty,
        memory: benchMemory(),
        picker_visible: pickerVisible,
        open_latency_ms: openMs
    )

    panel.orderOut(nil)
    RunLoop.main.run(until: Date().addingTimeInterval(0.05))

    benchPrintJSON(BenchLifecycleOutput(
        active_rows: delegate.store.rows.count,
        idle: idlePhase,
        picker_open: pickerPhase
    ))
}

let benchMode = benchArg("--mode", default: "refresh")
switch benchMode {
case "refresh":
    let finished = DispatchSemaphore(value: 0)
    DispatchQueue.global(qos: .userInitiated).async {
        runBenchRefresh()
        finished.signal()
    }
    finished.wait()
case "lifecycle":
    runBenchLifecycle()
default:
    fputs("AgentClipBench: unknown --mode \(benchMode)\n", stderr)
    exit(2)
}
'''


def find_linked_osa_libraries(otool_output: str) -> list[str]:
    """Return any directly linked prohibited OSA/AppleScript libraries from `otool -L` output."""
    matches: list[str] = []
    for raw_line in otool_output.splitlines()[1:]:
        line = raw_line.strip().split(" (", 1)[0].strip()
        lower = line.lower()
        if any(needle in lower for needle in PROHIBITED_LINKED_OSA_NEEDLES):
            matches.append(line)
    return sorted(matches)


def find_runtime_osa_images(images: list[str]) -> list[str]:
    """Return any loaded runtime OSA/AppleScript framework or component images."""
    return sorted(
        img
        for img in images
        if any(needle in img.lower() for needle in PROHIBITED_RUNTIME_OSA_NEEDLES)
    )


def build_app_bench_binary(app_swift: Path, build_dir: Path) -> tuple[Path, dict]:
    """Compile an optimized Swift benchmark binary from production app/AgentClip.swift."""
    if not app_swift.is_file():
        raise FileNotFoundError(f"AgentClip.swift not found at {app_swift}")
    source = app_swift.read_text(encoding="utf-8")
    if APP_ENTRY_MARKER not in source:
        raise RuntimeError(f"Could not locate entry marker {APP_ENTRY_MARKER!r} in {app_swift}")

    prefix = source[: source.rindex(APP_ENTRY_MARKER)]
    header = "import MachO\n" if "import MachO" not in prefix else ""
    combined = header + prefix + "\n" + SWIFT_BENCH_DRIVER

    build_dir.mkdir(parents=True, exist_ok=True)
    swift_file = build_dir / "AgentClipBench.swift"
    bin_file = build_dir / "AgentClipBench"
    module_cache = build_dir / "module-cache"
    swift_file.write_text(combined, encoding="utf-8")

    t0 = os.times()
    subprocess.run(
        [
            "swiftc",
            "-O",
            "-module-cache-path",
            str(module_cache),
            "-o",
            str(bin_file),
            str(swift_file),
        ],
        check=True,
    )
    _ = t0

    otool = subprocess.run(
        ["otool", "-L", str(bin_file)],
        capture_output=True,
        text=True,
        check=True,
    )
    linked_osa = find_linked_osa_libraries(otool.stdout)
    link_audit = {
        "binary_bytes": bin_file.stat().st_size,
        "linked_osa_libraries": linked_osa,
        "static_link_osa_absent": len(linked_osa) == 0,
    }
    return bin_file, link_audit


def _run_probe_json(bin_file: Path, args: list[str], env: dict[str, str]) -> dict:
    res = subprocess.run(
        [str(bin_file), *args],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"AgentClipBench failed (rc={res.returncode}): {args}\n"
            f"stdout={res.stdout}\nstderr={res.stderr}"
        )
    lines = [line.strip() for line in res.stdout.splitlines() if line.strip()]
    if not lines:
        raise RuntimeError(f"AgentClipBench produced no output for {args}\nstderr={res.stderr}")
    return json.loads(lines[-1])


def run_app_benchmarks(
    *,
    app_swift: Path,
    sizes: tuple[int, ...] = DEFAULT_SIZES,
    iterations: int = 25,
    warmup: int = 3,
    archived_ratio: float = DEFAULT_ARCHIVED_RATIO,
    require_osa_absent: bool = True,
    refresh_only: bool = False,
    fixture_format: str = "current",
    temp_root: Path | None = None,
) -> dict:
    """Benchmark Agent Clip.app store refresh latency, memory footprint, and OSA non-loading."""
    if iterations < 1 or warmup < 0 or not sizes:
        raise ValueError("provide store sizes, positive iterations and nonnegative warmup")
    before_home = snapshot_home_store()

    def _execute(work_root: Path) -> dict:
        bin_file, link_audit = build_app_bench_binary(app_swift, work_root / "build")
        if require_osa_absent and not link_audit["static_link_osa_absent"]:
            raise RuntimeError(
                f"Prohibited OSA/AppleScript libraries statically linked: {link_audit['linked_osa_libraries']}"
            )

        stores_report: dict[str, dict] = {}
        largest_fixture = None
        largest_store_dir = None

        for n in sorted(sizes):
            size_dir = work_root / f"n_{n}"
            template_file = size_dir / "template" / "clips.jsonl"
            active_store_dir = size_dir / "store"
            fixture = generate_store(
                template_file,
                total_clips=n,
                archived_ratio=archived_ratio,
                fixture_format=fixture_format,
            )
            reset_store_from_fixture(fixture, active_store_dir)
            env = isolated_env(active_store_dir)

            raw = _run_probe_json(
                bin_file,
                [
                    "--mode",
                    "refresh",
                    "--warmup",
                    str(warmup),
                    "--iterations",
                    str(iterations),
                    "--expected-active",
                    str(fixture.active_clips),
                ],
                env=env,
            )
            stores_report[str(n)] = {
                "total_clips": fixture.total_clips,
                "archived_clips": fixture.archived_clips,
                "active_clips": raw["active_rows"],
                "bytes": fixture.bytes_size,
                "kb": round(fixture.bytes_size / 1024.0, 1),
                "clip_store_refresh_cold": summarize_latency(raw["cold_refresh_ms"]),
                "clip_store_refresh_incremental": summarize_latency(raw["incremental_refresh_ms"]),
                "clip_store_refresh_unchanged": summarize_latency(raw["unchanged_refresh_ms"]),
                "picker_model_load": summarize_latency(raw["picker_model_load_ms"]),
                "memory": raw["memory"],
            }
            largest_fixture = fixture
            largest_store_dir = active_store_dir

        assert largest_fixture is not None and largest_store_dir is not None
        lifecycle = None
        osa_verified = None
        if not refresh_only:
            lifecycle_env = isolated_env(largest_store_dir)
            lifecycle = _run_probe_json(
                bin_file,
                [
                    "--mode",
                    "lifecycle",
                    "--expected-active",
                    str(largest_fixture.active_clips),
                ],
                env=lifecycle_env,
            )

            osa_verified = (
                link_audit["static_link_osa_absent"]
                and lifecycle["idle"]["osa_absent"]
                and lifecycle["picker_open"]["osa_absent"]
            )
            if require_osa_absent and not osa_verified:
                raise RuntimeError(
                    "OSA/AppleScript framework was loaded unexpectedly!\n"
                    f"link_audit={link_audit}\n"
                    f"idle_osa={lifecycle['idle']['osa_images']}\n"
                    f"picker_open_osa={lifecycle['picker_open']['osa_images']}"
                )

        return {
            "app_source": str(app_swift),
            "iterations": iterations,
            "warmup": warmup,
            "archived_ratio": archived_ratio,
            "fixture_format": fixture_format,
            "link_audit": link_audit,
            "stores": stores_report,
            "lifecycle_store_size": largest_fixture.total_clips if lifecycle else None,
            "lifecycle": lifecycle,
            "osa_absent_verified": osa_verified,
        }

    if temp_root is not None:
        result = _execute(temp_root)
    else:
        with tempfile.TemporaryDirectory(prefix="agent-clip-app-bench-") as tmp:
            result = _execute(Path(tmp))

    after_home = snapshot_home_store()
    assert_home_store_untouched(before_home, after_home)
    result["home_store_untouched"] = True
    return result


def format_app_tables(report: dict) -> str:
    """Format Agent Clip.app refresh latency and lifecycle/OSA checks as Markdown."""
    lines = [
        "### Agent Clip.app Store Refresh & Picker Model",
        "",
        "| Store Size | File Size | Active Rows | Cold Med / p95 (ms) | One-row Edit Med / p95 (ms) | Unchanged Refresh Med / p95 (ms) | `PickerModel.load()` Med / p95 (ms) | Footprint / RSS (MB) |",
        "| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for size_key in sorted(report["stores"].keys(), key=int):
        st = report["stores"][size_key]
        kb = st["kb"]
        size_label = f"{kb / 1024.0:.2f} MB" if kb >= 1024.0 else f"{kb:.1f} KB"
        d = st.get("clip_store_refresh_cold") or st["clip_store_refresh_dirty"]
        edit = st.get("clip_store_refresh_incremental")
        edit_text = f"{edit['median_ms']:.2f} / {edit['p95_ms']:.2f}" if edit else "n/a"
        u = st["clip_store_refresh_unchanged"]
        m = st["picker_model_load"]
        mem = st["memory"]
        lines.append(
            f"| {st['total_clips']:,} | {size_label} | {st['active_clips']:,} | "
            f"{d['median_ms']:.2f} / {d['p95_ms']:.2f} | "
            f"{edit_text} | "
            f"{u['median_ms']:.3f} / {u['p95_ms']:.3f} | "
            f"{m['median_ms']:.3f} / {m['p95_ms']:.3f} | "
            f"{mem['phys_footprint_mb']:.2f} / {mem['resident_size_mb']:.2f} |"
        )

    lc = report["lifecycle"]
    if lc is None:
        link = "passed" if report["link_audit"]["static_link_osa_absent"] else "failed"
        return "\n".join(lines + ["", f"The static OSA check {link}. Runtime checks were skipped in headless mode."])
    idle = lc["idle"]
    picker = lc["picker_open"]
    link = report["link_audit"]
    lines.extend(
        [
            "",
            f"### Agent Clip.app Lifecycle RSS & OSA/AppleScript Verification (N={report['lifecycle_store_size']:,})",
            "",
            "| Phase | Loaded Images | OSA/AppleScript Loaded | Phys Footprint (MB) | Resident RSS (MB) | Notes |",
            "| :--- | ---: | :--- | ---: | ---: | :--- |",
            f"| Static link (`otool -L`) | - | {'None (PASS)' if link['static_link_osa_absent'] else 'FAIL: ' + ', '.join(link['linked_osa_libraries'])} | - | - | binary {link['binary_bytes'] / 1024.0:.1f} KB |",
            f"| Idle (store loaded) | {idle['loaded_image_count']} | {'None (PASS)' if idle['osa_absent'] else 'FAIL: ' + ', '.join(idle['osa_images'])} | {idle['memory']['phys_footprint_mb']:.2f} | {idle['memory']['resident_size_mb']:.2f} | background process |",
            f"| Picker open (background panel) | {picker['loaded_image_count']} | {'None (PASS)' if picker['osa_absent'] else 'FAIL: ' + ', '.join(picker['osa_images'])} | {picker['memory']['phys_footprint_mb']:.2f} | {picker['memory']['resident_size_mb']:.2f} | visible={picker['picker_visible']}, open={picker['open_latency_ms']:.2f} ms |",
        ]
    )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Run isolated Agent Clip.app store refresh latency, RSS, and OSA/AppleScript verification."
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="Path to the agent-clip checkout containing app/AgentClip.swift.",
    )
    parser.add_argument(
        "--app-swift",
        type=Path,
        default=None,
        help="Explicit path to AgentClip.swift.",
    )
    parser.add_argument(
        "--sizes",
        default=",".join(str(s) for s in DEFAULT_SIZES),
        help="Comma-separated clip counts (default: 200,2000,10000).",
    )
    parser.add_argument("--iterations", type=int, default=25, help="Measured iterations per size (default: 25).")
    parser.add_argument("--warmup", type=int, default=3, help="Warmup iterations per size (default: 3).")
    parser.add_argument(
        "--archived-ratio",
        type=float,
        default=DEFAULT_ARCHIVED_RATIO,
        help="Fraction of archived clips in generated stores (default: 0.95).",
    )
    parser.add_argument("--refresh-only", action="store_true", help="Skip the GUI and runtime OSA checks.")
    parser.add_argument("--fixture-format", choices=("current", "legacy"), default="current")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path.")
    args = parser.parse_args(argv)

    app_swift = (args.app_swift or (args.repo_root / "app" / "AgentClip.swift")).resolve()
    sizes = tuple(int(s.strip()) for s in args.sizes.split(",") if s.strip())

    report = run_app_benchmarks(
        app_swift=app_swift,
        sizes=sizes,
        iterations=args.iterations,
        warmup=args.warmup,
        archived_ratio=args.archived_ratio,
        fixture_format=args.fixture_format,
        refresh_only=args.refresh_only,
    )
    print(format_app_tables(report))
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
