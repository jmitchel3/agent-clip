#!/usr/bin/env python3
"""Compile the production app with an AppKit interaction driver. Requires a GUI login."""

import json
import plistlib
from pathlib import Path
import subprocess
import tempfile


def main():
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
        failures = []
        for surface in ("picker", "toast", "menu"):
            log = root / f"{surface}.log"
            errors = root / f"{surface}.err"
            subprocess.run(["open", "-g", "-n", "-W", "--stdout", str(log), "--stderr", str(errors),
                            "--env", f"AGENT_CLIP_DIR={store}", "--env", f"HERDR_SOCKET_PATH={root}/absent.sock",
                            str(bundle), "--args", surface], check=True, timeout=45)
            output = log.read_text()
            print(output, end="", flush=True)
            if "Interaction gate passed" not in output:
                failures.append(f"{surface}: {errors.read_text() or output.splitlines()[-1]}")
        if failures:
            raise RuntimeError("\n".join(failures))


if __name__ == "__main__":
    main()
