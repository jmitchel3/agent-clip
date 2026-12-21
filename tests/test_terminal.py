"""Run the compiled CLI under a real controlling PTY, isolated from the user's store."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time
import unittest


BIN = Path(os.environ.get("AGENT_CLIP_BIN", Path(__file__).resolve().parents[1] / "cli/target/debug/agent-clip")).resolve()
FRAME = b"\033[?2026l"
PROMPT = b"cancel: "


class Terminal:
    def __init__(self, root, env, args, check_restore=False):
        self.buffer = b""
        self.pid, self.fd = pty.fork()
        if not self.pid:
            try:
                os.chdir(root)
                fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack("HHHH", 35, 200, 0, 0))
                if check_restore:
                    # Keep a shell-like parent on the slave side. The master can
                    # lose its attributes as soon as the last slave closes.
                    saved = termios.tcgetattr(1)
                    child = os.fork()
                    if child:
                        _, status = os.waitpid(child, 0)
                        actual = termios.tcgetattr(1)
                        # Darwin sets PENDIN when switching back to canonical
                        # mode. This is pending input state, not a user option.
                        for state in (saved, actual):
                            state[3] &= ~termios.PENDIN
                        if actual != saved:
                            diff = [(i, a, b) for i, (a, b) in enumerate(zip(saved, actual)) if a != b]
                            os.write(1, f"terminal settings changed: {diff}\n".encode())
                            os._exit(99)
                        os.write(1, b"terminal restored\n")
                        os._exit(os.waitstatus_to_exitcode(status) & 255)
                    (root / "terminal-child").write_text(str(os.getpid()))
                os.execve(BIN, [str(BIN), *args], env)
            finally:
                os._exit(127)

    def close(self):
        if self.pid:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
        os.close(self.fd)

    def read(self, until=None, timeout=6):
        deadline = time.monotonic() + timeout
        while until is None or until not in self.buffer:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                raise AssertionError(f"timeout waiting for {until!r}, saw {self.buffer[-500:]!r}")
            try:
                data = os.read(self.fd, 16384)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                data = b""
            if not data:
                if until is not None:
                    raise AssertionError(f"terminal closed before {until!r}, saw {self.buffer[-500:]!r}")
                break
            self.buffer += data
        end = self.buffer.index(until) + len(until) if until else len(self.buffer)
        data, self.buffer = self.buffer[:end], self.buffer[end:]
        return data

    def send(self, data):
        os.write(self.fd, data)

    def finish(self):
        output = self.read()
        _, status = os.waitpid(self.pid, 0)
        self.pid = None
        return os.waitstatus_to_exitcode(status), output.replace(b"\r\n", b"\n")


class TerminalTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="ac-pty-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.env = dict(HOME=str(self.root), TMPDIR=str(self.root), SHELL="/bin/sh",
                        PATH="/usr/bin:/bin", TERM="xterm-256color", LC_ALL="en_US.UTF-8",
                        XDG_CONFIG_HOME=str(self.root / "xdg"), AGENT_CLIP_DIR=str(self.root / "store"))

    def terminal(self, *args, check_restore=False):
        term = Terminal(self.root, self.env, args, check_restore=check_restore)
        self.addCleanup(term.close)
        return term

    def cli(self, *args, text=""):
        return subprocess.run([BIN, *args], input=text, capture_output=True, check=True, text=True,
                              cwd=self.root, env=self.env, timeout=5).stdout

    def status(self, ident="@1"):
        return json.loads(self.cli("status", ident, "--json"))

    def test_review_renders_invisible_characters_without_changing_payload(self):
        command = "echo café\u202eone\u200ftwo"
        self.cli("add", "-n", "draft\u200bnote", text=command)
        for args, marker in ((("run", "@1"), PROMPT), (("pick",), FRAME)):
            term = self.terminal(*args)
            display = term.read(marker)
            self.assertIn(br"\u{202e}one\u{200f}two", display)
            self.assertIn(br"draft\u{200b}note", display)
            self.assertNotIn("\u202e".encode(), display)
            if args[0] == "run":
                term.send(b"q")
                self.assertEqual(term.finish()[0], 0)
            else:
                term.send(b"\r")
                status, output = term.finish()
                self.assertEqual(status, 0, output)
                self.assertTrue(output.endswith(command.encode() + b"\n"), output)

    def test_pick_search_backspace_enter_and_cancel(self):
        self.cli("add", text="echo selected")
        self.cli("add", text="echo other")
        term = self.terminal("pick", "--with-token")
        self.assertIn(b"echo other", term.read(FRAME))
        term.send(b"selected~")
        self.assertNotIn(b"echo selected", term.read(FRAME))
        term.send(b"\x7f")
        self.assertIn(b"echo selected", term.read(FRAME))
        term.send(b"\r")
        status, out = term.finish()
        self.assertEqual(status, 0, out)
        self.assertTrue(out.endswith(b"1:0\necho selected\n"), out)
        self.assertEqual(len(self.status()["copies"]), 1)
        term = self.terminal("pick")
        term.read(FRAME)
        term.send(b"\x03")
        self.assertEqual(term.finish()[0], 1)
        self.assertEqual(self.status("@2")["copies"], [])

    def test_stale_run_and_skip_leave_replacement_queued(self):
        for number, key in enumerate([b"\r", b"s"], 1):
            ident = f"@{number}"
            self.cli("add", text="printf original > marker")
            term = self.terminal("run", ident)
            term.read(PROMPT)
            self.cli("replace", ident, text="printf replacement > marker")
            term.send(key)
            status, out = term.finish()
            self.assertNotEqual(status, 0, out)
            self.assertIn(b"changed", out)
            self.assertFalse((self.root / "marker").exists())
            clip = self.status(ident)
            self.assertEqual((clip["revision"], clip["status"], clip["copies"], clip["archived"]),
                             (1, "queued", [], False))

    def test_editor_requires_fresh_confirmation(self):
        self.env["EDITOR"] = """sh -c 'echo "echo modified > marker" > "$1"' sh"""
        self.cli("add", text="echo original > marker")
        term = self.terminal("run", "@1")
        term.read(PROMPT)
        term.send(b"e")
        self.assertIn(b"modified", term.read(PROMPT))
        term.send(b"q")
        self.assertEqual(term.finish()[0], 0)
        self.assertFalse((self.root / "marker").exists())
        self.assertEqual(self.status()["status"], "queued")

    def test_rechecks_group_prerequisite(self):
        self.cli("add", "--group", "build", text="echo first")
        self.cli("add", "--group", "build", text="echo second > marker")
        self.cli("done", "@1")
        term = self.terminal("run", "@2")
        term.read(PROMPT)
        self.cli("retry", "@1")
        term.send(b"\r")
        self.assertNotEqual(term.finish()[0], 0)
        self.assertFalse((self.root / "marker").exists())
        self.assertEqual(self.status("@2")["copies"], [])

    def test_replaced_while_running_never_records_the_old_outcome(self):
        self.cli("add", text="printf 'running! '; read -r answer")
        term = self.terminal("run", "@1", "--yes")
        term.read(b"running! ")
        self.cli("replace", "@1", text="echo revised")
        term.send(b"finished\r")
        status, out = term.finish()
        self.assertNotEqual(status, 0, out)
        self.assertIn(b"result not recorded", out)
        record = self.status()
        self.assertEqual(record["status"], "queued")
        self.assertNotIn("exit_code", record)

    def test_group_yes_does_not_execute_a_late_step(self):
        self.cli("add", "--group", "batch", text="printf 'ready! '; read -r answer")
        term = self.terminal("run", "--group", "batch", "--yes")
        term.read(b"ready! ")
        self.cli("add", "--group", "batch", text="echo late > marker")
        term.send(b"finished\r")
        status, output = term.finish()
        self.assertNotEqual(status, 0, output)
        self.assertIn(b"group changed", output)
        self.assertFalse((self.root / "marker").exists())
        self.assertEqual(self.status()["status"], "succeeded")
        self.assertEqual(self.status("@2")["copies"], [])

    def test_shutdown_restores_idle_picker_prompt_and_running_terminal(self):
        self.cli("add", text="printf 'waiting for input! '; read -r answer")
        for args, marker, sig in [
            (("pick",), FRAME, signal.SIGHUP),
            (("run", "@1"), PROMPT, signal.SIGTERM),
            (("run", "@1", "--yes"), b"waiting for input! ", signal.SIGTERM),
        ]:
            with self.subTest(args=args):
                term = self.terminal(*args, check_restore=True)
                term.read(marker)
                target = int((self.root / "terminal-child").read_text())
                os.kill(target, sig)
                code, output = term.finish()
                self.assertIn(b"terminal restored", output)
                self.assertEqual(code, 128 + sig, output)
                if args[0] == "pick":
                    self.assertIn(b"\x1b[?25h\x1b[?1049l", output)
                self.assertNotIn("exit_code", self.status())

    def test_shell_lookup_and_full_pty_output(self):
        self.env["SHELL"] = "sh"
        self.cli("add", text="printf '%060000d' 0")
        term = self.terminal("run", "@1", "--yes")
        code, output = term.finish()
        self.assertEqual(code, 0, output[-200:])
        self.assertIn(b"0" * 60000, output)

    def test_runner_forwards_interactive_input(self):
        self.cli("add", text='printf "name? "; read -r name; echo "hello $name"')
        term = self.terminal("run", "@1", "--capture")
        term.read(PROMPT)
        term.send(b"\r")
        term.read(b"name? ")
        term.send(b"world\r")
        status, output = term.finish()
        self.assertEqual(status, 0, output)
        self.assertIn("hello world", self.status()["output_tail"])

    def test_capture_keeps_only_scrubbed_tail_across_pty_reads(self):
        self.cli("add", text=r"printf 'Bearer %09000d\nlast line\n' 1")
        term = self.terminal("run", "@1", "--yes", "--capture")
        code, output = term.finish()
        self.assertEqual(code, 0, output[-100:])
        self.assertIn(b"0" * 8999, output)
        self.assertEqual(self.status()["output_tail"], "Bearer <redacted>\nlast line")

    def test_run_inside_pty(self):
        self.cli("add", text="test -t 1 && printf done")
        term = self.terminal("run", "@1", "--capture")
        term.read(PROMPT)
        term.send(b"\r")
        status, output = term.finish()
        self.assertEqual(status, 0, output)
        self.assertEqual(self.status()["output_tail"], "done")

    def test_waiter_and_expiry_redraw_without_clip_writes(self):
        self.cli("add", "--ttl", "3s", text="echo countdown")
        term = self.terminal("pick")
        self.assertIn(b"countdown", term.read(FRAME))
        waiter = self.terminal("wait", "@1", "--agent", "badge", "--timeout", "1.3")
        self.assertIn(b"badge waiting", term.read(FRAME))
        self.assertEqual(waiter.finish()[0], 124)
        # The marker deadline and its removal can cause separate redraws.
        # Require both transitions, without assuming one frame per transition.
        unpinned = term.read(FRAME)
        self.assertNotIn(b"badge waiting", unpinned)
        self.assertIn(b"countdown", unpinned)
        redacted = term.read(b"[redacted]", timeout=4) + term.read(FRAME)
        self.assertNotIn(b"badge waiting", redacted)
        self.assertNotIn(b"countdown", redacted.split(b"[redacted]")[-1])
        term.send(b"\r")
        self.assertNotEqual(term.finish()[0], 0)
        self.assertEqual(self.status()["copies"], [])


if __name__ == "__main__":
    unittest.main()
