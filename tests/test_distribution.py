"""Unpack and install the release in a throwaway home using a stub launchctl."""
from __future__ import annotations

import hashlib
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import unittest


DIST = None


class Distribution(unittest.TestCase):
    def test_archive_and_installer(self):
        if DIST is None:
            self.skipTest("Run tests/test_distribution.py with the directory containing the release archive")
        [archive] = list(DIST.glob("agent-clip-*.zip"))
        checksum = Path(str(archive) + ".sha256").read_text().split()
        self.assertEqual(checksum, [hashlib.sha256(archive.read_bytes()).hexdigest(), archive.name])
        with tempfile.TemporaryDirectory(prefix="ac-release-") as temp:
            root = Path(temp).resolve()
            subprocess.run(["ditto", "-x", "-k", archive, root], check=True)
            stage = root / archive.stem
            app = stage / "Agent Clip.app"
            cli = stage / "agent-clip"
            info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
            version = info["CFBundleShortVersionString"]
            self.assertEqual(info["CFBundleVersion"], version)
            self.assertEqual(info["LSMinimumSystemVersion"], "14.0")
            self.assertEqual(info["CFBundleURLTypes"][0]["CFBundleURLSchemes"], ["agent-clip"])
            self.assertTrue((app / "Contents/Resources/AppIcon.icns").is_file())
            self.assertIn(f"agent-clip-v{version}-macos-", archive.name)
            plugin = stage / "herdr/herdr-plugin.toml"
            manifest = plugin.read_text()
            self.assertIn(f'version = "{version}"', manifest.splitlines())
            target = archive.stem.rsplit("-", 1)[1]
            architectures = {"arm64", "x86_64"} if target == "universal" else {target}
            self.assertLessEqual(architectures, {"arm64", "x86_64"})
            for signed in [app, cli]:
                subprocess.run(["codesign", "--verify", "--strict", "--all-architectures", signed], check=True)
            for binary in [app / "Contents/MacOS/AgentClip", cli]:
                found = subprocess.check_output(["lipo", "-archs", binary], text=True).split()
                self.assertEqual(set(found), architectures)
                for arch in found:
                    output = subprocess.check_output(["otool", "-arch", arch, "-l", binary], text=True)
                    minimum = re.search(r"\bminos\s+([\d.]+)", output)
                    self.assertIsNotNone(minimum)
                    self.assertLessEqual(tuple(map(int, minimum[1].split(".")[:2])), (14, 0))
            for ext in ("zsh", "bash", "fish"):
                self.assertTrue((stage / f"shell/agent-clip.{ext}").is_file())

            home = root / "isolated & temporary home"
            home.mkdir()
            fake = root / "stubs"
            fake.mkdir()
            launch = fake / "launchctl"
            launch.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$HOME/launch.log"\n')
            launch.chmod(0o755)
            env = dict(PATH=f"{fake}:/usr/bin:/bin:/usr/sbin:/sbin", HOME=str(home), TMPDIR=str(root),
                       AGENT_CLIP_DIR=str(home / ".agent-clip"), XDG_CONFIG_HOME=str(home / "xdg"))
            # A preexisting JSONL file must survive both installation and an upgrade.
            store = home / ".agent-clip" / "clips.jsonl"
            store.parent.mkdir()
            original = b'{"id":1,"cmd":"echo existing"}\n'
            store.write_bytes(original)
            # A mixed download must fail before the installer stops a running app.
            plugin.write_text(manifest.replace(f'version = "{version}"', 'version = "0.0.0"', 1))
            rejected = subprocess.run([stage / "install.sh"], cwd=stage, env=env,
                                      capture_output=True, text=True, timeout=30)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn("same release", rejected.stderr)
            self.assertFalse((home / "launch.log").exists())
            self.assertEqual(store.read_bytes(), original)
            plugin.write_text(manifest)
            for _ in range(2):
                subprocess.run([stage / "install.sh"], cwd=stage, env=env, check=True, timeout=30)
                self.assertEqual(store.read_bytes(), original)
            log = (home / "launch.log").read_text()
            self.assertEqual(log.count("bootstrap "), 2)
            plist = plistlib.loads((home / "Library/LaunchAgents/com.agent-clip.plist").read_bytes())
            installed = home / "Applications/Agent Clip.app"
            self.assertEqual(plist["ProgramArguments"], [str(installed / "Contents/MacOS/AgentClip")])
            subprocess.run(["codesign", "--verify", "--strict", installed], check=True)
            binary = home / ".local/bin/agent-clip"
            self.assertEqual(subprocess.check_output([binary, "--version"], env=env, text=True).strip(), f"agent-clip {version}")
            self.assertEqual(subprocess.check_output([binary, "show", "@1"], env=env, text=True), "echo existing\n")


if __name__ == "__main__":
    DIST = Path(sys.argv.pop(1)).resolve()
    unittest.main()
