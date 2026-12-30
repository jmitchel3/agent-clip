#!/usr/bin/env python3
"""Compile the production app with an AppKit interaction driver. Requires a GUI login."""

import argparse
import json
import plistlib
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=40, help="Clicks per surface (default 40)")
    parser.add_argument("--functional-only", action="store_true", help="Report latency without enforcing the 2 ms maximum")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    tests = Path(__file__).resolve().parent
    source = (tests.parent / "AgentClip.swift").read_text()
    with tempfile.TemporaryDirectory(prefix="agent-clip-interactions-") as temp:
        root = Path(temp)
        store = root / "store"
        store.mkdir()
        with (store / "clips.jsonl").open("w") as fixture:
            for clip_id in range(1, 2001):
                record = dict(id=clip_id, cmd=f"echo test-{clip_id}", cwd="/tmp",
                              project="interaction", status="queued")
                if clip_id == 1997:
                    record.update(key="3f9a2c417be0d5e8", hc_terminal="t8")
                if clip_id == 2000:
                    record.update(agent="codex", session_id="detached-thread")
                elif clip_id == 1999:
                    record.update(hc_terminal="t7")
                elif clip_id == 1998:
                    record.update(herdr_pane="p4")
                fixture.write(json.dumps(record) + "\n")
        harness = root / "main.swift"
        harness.write_text(source[:source.rindex("let app = NSApplication.shared")] +
                           (tests / "interactions.swift").read_text())
        bundle = root / "Agent Clip Interaction Test.app"
        contents = bundle / "Contents"
        binary = contents / "MacOS" / "interactions"
        binary.parent.mkdir(parents=True)
        (contents / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "interactions",
            "CFBundleIdentifier": "com.agent-clip.interaction-test",
            "CFBundleName": "Agent Clip Interaction Test",
            "CFBundlePackageType": "APPL",
            "LSUIElement": True,
        }))
        subprocess.run(["swiftc", "-O", "-g", "-module-cache-path", str(root / "modules"),
                        str(harness), "-o", str(binary)], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", str(bundle)], check=True)
        template = (store / "clips.jsonl").read_bytes()
        failures = []
        for surface in ("picker", "toast", "menu"):
            (store / "clips.jsonl").write_bytes(template)
            log = root / f"{surface}.log"
            errors = root / f"{surface}.err"
            subprocess.run(["open", "-g", "-n", "-W", "--stdout", str(log), "--stderr", str(errors),
                            "--env", f"AGENT_CLIP_DIR={store}", "--env", f"HERDR_SOCKET_PATH={root}/absent.sock",
                            str(bundle), "--args", surface, str(args.samples),
                            "functional" if args.functional_only else "strict"],
                           check=True, timeout=max(45, args.samples))
            output = log.read_text()
            print(output, end="", flush=True)
            marker = "Interaction checks passed" if args.functional_only else "Interaction gate passed"
            if marker not in output:
                detail = errors.read_text() or (output.splitlines() or ["no output"])[-1]
                failures.append(f"{surface}: {detail}")
        if failures:
            raise RuntimeError("\n".join(failures))


if __name__ == "__main__":
    main()
