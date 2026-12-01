#!/usr/bin/env python3
"""Compile the production app with an AppKit interaction driver. Requires a GUI login."""

import json
import os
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
        binary = root / "interactions"
        subprocess.run(["swiftc", "-O", "-g", "-module-cache-path", str(root / "modules"),
                        str(harness), "-o", str(binary)], check=True)
        env = dict(os.environ, AGENT_CLIP_DIR=str(store), HERDR_SOCKET_PATH=str(root / "absent.sock"))
        subprocess.run([str(binary)], env=env, check=True)


if __name__ == "__main__":
    main()
