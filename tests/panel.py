"""Exercise the actual panel, including cancellation, with synthetic hc data."""
import base64
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("activity", Path(__file__).with_name("activity.py"))
activity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(activity)
pool = activity.pool
ALTERNATE = b"\x1b[?1049h"
LEAVE = b"\x1b[?1049l"
HIDE = b"\x1b[?25l"
SHOW = b"\x1b[?25h"


def rpc(method, args):
    case = os.environ.get("CASE")
    name = args.get("on", "local")
    probe = method == "machine.exec" and "hp_login=" in args["argv"][2]
    stopped = (case == "slow-list" and method == "terminal.list") or (case == "slow-mini" and probe and name == "mini")
    if stopped:
        os.write(int(os.environ["PANEL_GATE"]), b"+")
        sys.stdin.read()  # No reply. The panel must close this connection.
        sys.exit(0)
    if case == "broken" and method == "terminal.list":
        raise pool.Refused(activity.PRIVATE)
    if method == "doc.set":
        raise AssertionError("opening the panel must never edit participation")
    response = activity.rpc(method, args)
    if probe:
        programs = args["argv"][5::2]
        if name != "studio":
            assert set(programs) <= {"python3"} and "login status" not in args["argv"][2]
        elif case == "login" and "claude" in programs:
            lines = base64.b64decode(response["stdout"]).decode().splitlines()
            lines[2 + programs.index("claude")] = "signed_out"
            response["stdout"] = base64.b64encode(("\n".join(lines) + "\n").encode()).decode()
    return response


def setup(root, binary):
    activity.setup(root, binary)
    activity.populate()
    with pool.state() as s:
        # Keep a second eligible destination for participation tests.
        pool.policy(s, "local")["lend_compute"] = True
        pool.policy(s, "studio")["helpers"].append("local-id")
    (root / "hc").write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S "
                             + shlex.quote(str(Path(__file__).resolve())) + ' "$@"\n')


def check_private(data):
    for text in (activity.PRIVATE, activity.PROMPT, pool.MARKER, "private@example.invalid"):
        assert text.encode() not in data, "private data reached the terminal"


def resize(fd, cols, rows):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def settings(fd):
    # After raw mode, the macOS kernel sets PENDIN until the next program
    # looks for input. It is not a setting that a program leaves behind.
    values = termios.tcgetattr(fd)
    values[3] &= ~getattr(termios, "PENDIN", 0)
    return values


class Screen:
    """Hold the slave open so termios can be compared after process exit."""
    def __init__(self, case="", cols=80, rows=24, args=(), terminal_input=True, command="panel", **env):
        self.master, self.slave = pty.openpty()
        self.gate, sender = os.pipe()
        resize(self.slave, cols, rows)
        self.initial = settings(self.slave)
        variables = dict(pool.env, LANG="en_US.UTF-8", TERM="xterm-256color", CASE=case, PANEL_GATE=str(sender))
        variables.pop("HERDR_POOL_PLAIN", None)
        variables.update(env)
        self.data = b""
        self.start = time.monotonic()
        try:
            self.child = subprocess.Popen([pool.binary, command, *args], cwd=pool.repo, env=variables,
                                          stdin=self.slave if terminal_input else subprocess.DEVNULL,
                                          stdout=self.slave, stderr=self.slave, start_new_session=True, pass_fds=(sender,))
        finally:
            os.close(sender)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self.child.returncode is None:
            self.child.send_signal(signal.SIGINT)
            try:
                self.child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=2)
        for fd in (self.gate, self.slave, self.master):
            os.close(fd)

    def until(self, text, start=0, timeout=4):
        end = time.monotonic() + timeout
        needle = text if isinstance(text, bytes) else text.encode()
        while needle not in self.data[start:]:
            available = select.select([self.master], [], [], max(0, end-time.monotonic()))[0]
            assert available, (text, self.data[start:][-800:])
            part = os.read(self.master, 65536)
            assert part
            self.data += part
        check_private(self.data)
        return time.monotonic() - self.start

    def send(self, keys, expect):
        pos = len(self.data)
        os.write(self.master, keys)
        self.until(expect, pos)
        # What the panel shows after this text is newer than its answer.
        return self.data.index(expect.encode(), pos)

    def blocked(self):
        assert select.select([self.gate], [], [], 3)[0] and os.read(self.gate, 1) == b"+"

    def quit(self, key=b"q", code=0, interactive=True):
        started = time.monotonic()
        if key == "signal":
            self.child.send_signal(signal.SIGINT)
        elif key:
            os.write(self.master, key)
        if interactive:
            self.until(SHOW, timeout=1)
        result = self.child.wait(timeout=1)
        elapsed = time.monotonic() - started
        assert result == code, (result, self.data[-500:])
        assert elapsed < 1, elapsed
        assert settings(self.slave) == self.initial, "raw mode left enabled"
        if interactive:
            assert ALTERNATE + HIDE in self.data and self.data.index(LEAVE) < self.data.index(SHOW)
        return elapsed


def snapshots():
    before = pool.snapshot()["docs"]
    for args in [[], ["--once"], ["--json"]]:
        result = subprocess.run([pool.binary, "panel", *args], env=dict(pool.env, HERDR_POOL_PLAIN="0", TERM="xterm"),
                                cwd=pool.repo, capture_output=True, input=b"", check=True, timeout=5)
        check_private(result.stdout + result.stderr)
        assert b"\x1b" not in result.stdout + result.stderr and not result.stderr
        if "--json" in args:
            info = json.loads(result.stdout)
            assert len(info["machines"]) == 3 and info["machines"][1]["readiness"]["codex"] == "signed_in"
            assert info["machines"][2]["reserved_jobs"] == 1 and len(info["tasks"][0]["activity"]) == 3
        else:
            assert b"codex signed in" in result.stdout and result.stdout.count(b"mini/t7") == 1
    for env in [dict(TERM="dumb"), dict(HERDR_POOL_PLAIN="1"), dict(terminal_input=False),
                dict(args=["--once"]), dict(args=["--json"])]:
        with Screen(**env) as term:
            term.until("mini/t9")
            term.quit(None, interactive=False)
            assert b"\x1b" not in term.data
    assert pool.snapshot()["docs"] == before
    print("ok  pipes, non-TTY input, --once, --json, TERM=dumb and HERDR_POOL_PLAIN return one private, read-only snapshot")


def capabilities():
    before = pool.snapshot()["docs"]
    opts = dict(command="capabilities", NO_COLOR="1")
    with Screen(cols=140, **opts) as term:
        term.until("herdr-pool capabilities --tui")
        term.child.wait(timeout=2)
        assert term.child.returncode == 0 and ALTERNATE not in term.data
        assert b"AVD 35" in term.data and b"tool=" not in term.data
    with Screen(cols=120, args=["--tui"], **opts) as term:
        term.until("AVD 35")
        term.send(b"/java", "java_")
        term.send(b"\r", "Enter details")
        term.send(b"\r", "Esc back")
        term.until("Android AVDs")
        resize(term.slave, 42, 14)
        term.child.send_signal(signal.SIGWINCH)
        term.send(b"r", "Refreshing")
        term.quit()
        assert b"Pixel_35" not in term.data and b"/opt/java" not in term.data
        assert not re.search(rb"\x1b\[[0-9;]*m", term.data)
    with Screen("slow-mini", args=["--tui"], **opts) as term:
        term.until("Checking computers")
        term.blocked()
        term.quit(b"\x03", 130)
    assert pool.snapshot()["docs"] == before
    print("ok  capabilities comparison, search, details, resize and cancellation")


def exercise():
    snapshots()
    capabilities()
    with Screen(NO_COLOR="1") as term:
        term.until("Live")
        term.until("check on mini/t7")
        term.send(b"j", "> mini")
        with pool.state() as s:
            probes = len(s["probes"])
            s["terminals"]["mini/t7"].update(state="exited", exit_code=4, finished_ms=time.time_ns()//1_000_000)
        # A normal refresh keeps mini selected and uses the short-lived
        # login cache. A manual refresh must observe the new sign-out.
        pos = len(term.data)
        term.until("check on mini/t7", pos, timeout=5)
        term.until("exit 4", pos, timeout=5)
        term.until("Live", pos, timeout=5)  # discovery can publish the exit before login probes finish
        assert b"> studio" not in term.data[pos:]
        with pool.state() as s:
            assert ["studio", "tool", "codex"] in s["probes"][probes:], s["probes"][probes:]
            s["logins"]["studio"] = "signed_out"
        term.send(b"k", "> studio")
        term.send(b"r", "codex login")
        term.quit()
    with pool.state() as s:
        s["logins"].clear()
        s["terminals"]["mini/t7"].update(state="live", exit_code=None)
        del s["terminals"]["mini/t7"]["finished_ms"]
    print("ok  automatic live-to-exit refresh, stable selection, warm login cache and immediate sign-out")

    with Screen("login", NO_COLOR="1") as term:
        term.until("Live")
        term.until("claude auth login")
        term.until("check on mini/t7")
        term.send(b"j", "> mini")
        term.send(b"\r", "Left/Right")
        term.send(b"\x1b[D", "studio  agent host")
        term.send(b"?", "Keyboard controls")
        term.send(b"\x1b", "> studio")
        resize(term.slave, 120, 36)
        term.child.send_signal(signal.SIGWINCH)
        term.until("WORK")
        term.send(b"r", "Checking")
        term.quit()
        assert not re.search(rb"\x1b\[[0-9;]*m", term.data), "NO_COLOR received a style"
    with Screen("broken") as term:
        term.until("Couldn't reach hc")
        term.quit("signal", 130)
    print("ok  navigation, resize, forced refresh, no color, transport error and SIGINT restore the terminal")

    with Screen("slow-list") as term:
        first = term.until("Reading computers and work")
        term.blocked()
        term.send(b"?", "Keyboard controls")
        ctrl = term.quit(b"\x03", 130)
    with Screen("slow-mini", NO_COLOR="1") as term:
        term.blocked()
        term.until("codex signed in")
        term.until("check on mini/t7")
        term.send(b"j", "> mini")
        normal = term.quit()
    assert first < 1.0, first
    print(f"ok  first frame {first:.3f}s, quit during a blocked peer {normal:.3f}s, Ctrl-C during discovery {ctrl:.3f}s")

    assert not (pool.root / "errors").exists(), (pool.root / "errors").read_text()
    check_connections()


def check_connections():
    for pid in set((pool.root / "connections").read_text().splitlines()):
        try:
            os.kill(int(pid), 0)
        except ProcessLookupError:
            continue
        raise AssertionError("hc fixture process left behind")
    print("ok  all hc fixture processes stopped")


def serve(handler):
    pool.root = Path(os.environ["FIXTURE"])
    with (pool.root / "connections").open("a") as out:
        print(os.getpid(), file=out)
    pool.rpc = handler
    pool.connect()


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        serve(rpc)
    else:
        with tempfile.TemporaryDirectory(prefix="pool-panel-") as work:
            setup(Path(work).resolve(), Path(sys.argv[1]).resolve())
            exercise()
