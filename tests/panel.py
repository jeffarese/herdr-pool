#!/usr/bin/env python3
"""cargo build --locked && python3 tests/panel.py

Drive the actual command in pipes and PTYs. The only hc is a disposable
read-only JSON-RPC stand-in. Pass --cores for a separate, optional comparison
with disposable hc sessions. No SSH, actual agents, accounts or user settings.
"""

import base64
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess as sp
import sys
import tempfile
import termios
import time

POOL = Path(os.environ.get("HERDR_POOL_BIN", Path(__file__).resolve().parents[1] / "target/debug/herdr-pool")).resolve()
CONFIG = """# Keep this note
[defaults]
max_agents = 4
max_jobs = 2
[machine.local]
tags = ["swift"]
[machine.studio]
max_agents = 6
max_jobs = 4
tags = ["swift", "metal"]
[machine.mini]
max_jobs = 3
tags = ["ci"]
[repo."team/shop"]
setup = "echo PRIVATE_REPO_CANARY"
"""


def fake_hc():
    scenario = os.environ.get("SCENARIO")
    machines = [{"name": n, "id": n, "state": state, "host": "PRIVATE_HOST_CANARY",
                 "target": "PRIVATE_SSH_CANARY", "why": "PRIVATE_ERROR_CANARY"}
                for n, state in [("studio", "connected"), ("mini", "connected"), ("office", "unreachable")]]
    terminals = [{"state": "live", "address": a, "status": {"state": "working"},
                  "labels": {"herdr-pool": "PRIVATE_JOB_CANARY", "herdr-pool.kind": kind}}
                 for a, kind in [("t1", "agent"), ("studio/t2", "agent"), ("studio/t3", "agent"),
                                 ("studio/t4", "cmd")]]
    if scenario == "first":
        machines, terminals = [], []
    if scenario == "login":
        machines[-1]["state"] = "needs_login"
    if scenario == "names":
        machines += [{"name": "開発-" + "x" * 100 + "\033[2J", "id": "dev", "state": "unreachable"}]
    for line in sys.stdin:
        request = json.loads(line)
        method, p = request["method"], request["params"]
        on = p.get("on", "local")
        if method == "server.status":
            result = {"core": {"id": "laptop", "name": "PRIVATE_CORE_CANARY"}}
        elif method in ("terminal.list", "machine.list"):
            if scenario == "stuck-list" or (scenario == "sleeping-peer" and method == "terminal.list"):
                signal.pause()
            result = {"machines": machines, "terminals": terminals}
        elif method == "events.subscribe":
            result = {"seq": 1, "terminals": terminals}
        elif method == "doc.get" and p["name"] == "herdr-pool-slots":
            result = {"version": 0, "value": None}
            if scenario == "missing-usage" and on == "mini":
                del result["value"]
        elif method == "machine.exec":
            argv = p["argv"]
            code, text = 0, ""
            if scenario in ("sleeping-peer", "hung-load") and on == "mini":
                signal.pause()
            if scenario == "hung" and on == "studio":
                with open(Path.home() / "hung", "w") as pipe:
                    print(os.getpid(), file=pipe)
                signal.pause()
            if "input" in p and b"events.subscribe" in base64.b64decode(p["input"]):
                own = [dict(t, address=t["address"].split("/")[1]) for t in terminals
                       if t["address"].startswith(on + "/")]
                text = '123 100\n' + json.dumps({"id": 1, "result": {"core": {"id": on}, "pid": 123}}) + '\n'
                text += json.dumps({"id": 2, "result": {"seq": 1, "terminals": own}}) + '\n'
            elif len(argv) > 2 and "hw.ncpu" in argv[2]:
                text = {"local": "8 1.92 51 17179869184 M3", "studio": "16 6.56 52 68719476736 M2 Max",
                        "mini": "10 0.9 79 34359738368 M4"}[on]
            elif "exec uname -sm" in argv[2]:
                text = "Linux x86_64\n" if on == "mini" and scenario == "mixed" else "Darwin arm64\n"
            elif "__HERDR_POOL_PATH__" in argv[2]:
                text = "__HERDR_POOL_PATH__/usr/bin:/bin__\n"
            elif argv[-1] == "--for-agent":
                code = 1
            elif argv[-1] == "login":
                if scenario == "stuck-login" and on == "local" and argv[-2] == "claude":
                    signal.pause()
                code = {"local": [20, 10], "studio": [20, 20], "mini": [10, 11]}[on][["codex", "claude"].index(argv[-2])]
                if scenario == "billing" and on == "mini":
                    code = 21
                if scenario == "unknown" and on == "local":
                    code = 12
                text = "PRIVATE_AUTH_CANARY"
            else:
                raise AssertionError(argv)
            result = {"code": code, "stdout": base64.b64encode(text.encode()).decode()}
        elif method == "templates.list":
            result = {"templates": [{"name": "custom", "command": "PRIVATE_TEMPLATE_CANARY"}]}
        else:
            (Path.home() / "unexpected").write_text(method)
            raise AssertionError(method)
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)


def fixture(root):
    hc = root / "hc"
    hc.write_text(f"#!{sys.executable}\n" + Path(__file__).read_text().split("\n", 1)[1])
    hc.chmod(0o700)
    path = root / "config.toml"
    path.write_text(CONFIG)
    env = dict(HOME=str(root), XDG_CONFIG_HOME=str(root / "xdg"), XDG_STATE_HOME=str(root / "state"),
               PATH="/usr/bin:/bin", TERM="xterm-256color", LANG="en_US.UTF-8", HERDR_POOL_HC=str(hc),
               HERDR_POOL_CONFIG=str(path), GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")
    return env, path


def run(env, *args, status=0):
    result = sp.run([POOL, "config", *args], cwd=env["HOME"], env=env, stdin=sp.DEVNULL,
                    capture_output=True, timeout=16)
    assert result.returncode == status, (result.returncode, result.stdout, result.stderr)
    for stream in [result.stdout, result.stderr]:
        assert b"PRIVATE_" not in stream and b"\033" not in stream, stream
    return result.stdout.decode()


def readonly_tty(env, *args):
    with Terminal(env, args=args) as term:
        out = b""
        # Darwin's PTY can fill before even one JSON record has been written.
        end = b"\n" if "--json" in args else b"herdr-pool doctor."
        while end not in out:
            assert select.select([term.master], [], [], 8)[0], out[-200:]
            out += os.read(term.master, 65536)
        assert term.p.wait(timeout=2) == 0
        while select.select([term.master], [], [], 0)[0]:
            out += os.read(term.master, 65536)
        assert termios.tcgetattr(term.slave) == term.original
        assert b"\033" not in out and b"PRIVATE_" not in out and b"Quit" not in out
        return out


class Terminal:
    """Each frame below is exactly what the terminal program wrote."""
    def __init__(self, env, cols=80, rows=24, args=()):
        self.master, self.slave = pty.openpty()
        self.original = termios.tcgetattr(self.slave)
        self.resize(cols, rows)
        self.data = b""
        self.output = b""
        self.p = sp.Popen([POOL, "config", *args], stdin=self.slave, stdout=self.slave, stderr=self.slave,
                          env=env, cwd=env["HOME"], start_new_session=True)

    def resize(self, cols, rows):
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        if hasattr(self, "p"):
            self.p.send_signal(signal.SIGWINCH)

    def frame(self, expected, keys=b"", timeout=7):
        if keys:
            os.write(self.master, keys)
        end = time.monotonic() + timeout
        last = ""
        while time.monotonic() < end:
            while b"\033[J" in self.data:
                frame, self.data = self.data.split(b"\033[J", 1)
                frame = frame.rsplit(b"\033[H", 1)[-1].replace(b"\033[K", b"")
                assert b"PRIVATE_" not in frame
                last = re.sub(r"\x1b\[[\d;]*m", "", frame.decode())
                if expected in last:
                    return frame.decode()
            if not select.select([self.master], [], [], max(0, end - time.monotonic()))[0]:
                break
            block = os.read(self.master, 65536)
            self.data += block
            self.output += block
        raise AssertionError((expected, last or self.output[-2000:]))

    def close(self, keys=b"q", code=0):
        if keys:
            os.write(self.master, keys)
        assert self.p.wait(timeout=2) == code
        while select.select([self.master], [], [], 0)[0]:
            self.output += os.read(self.master, 65536)
        assert termios.tcgetattr(self.slave) == self.original, "raw mode left on"
        assert b"\033[?1049l" in self.output and self.output.endswith(b"\033[?25h"), self.output[-120:]
        assert b"PRIVATE_" not in self.output

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        try:
            if self.p.poll() is None:
                self.p.terminate()
                try:
                    self.p.wait(timeout=3)
                except sp.TimeoutExpired:
                    self.p.kill()
                    self.p.wait(timeout=2)
        finally:
            os.close(self.master)
            os.close(self.slave)


def slow_checks(env):
    with Terminal(dict(env, SCENARIO="hung-load", NO_COLOR="1"), 120, 36) as term:
        # Discovery returned instantly, but mini hasn't answered a probe.
        active = term.frame("Checking logins", timeout=2)
        assert any("mini" in s and "Checking" in s for s in active.splitlines()), active
        assert "No reply" in term.frame("2 of 4 connected", timeout=5)
        term.close()
        for line in term.output.decode().splitlines():
            if "mini" in line:
                assert not re.search(r"\d+/\d+|free slot|Compatible worker", line), line
    missing = json.loads(run(dict(env, SCENARIO="missing-usage"), "--json"))
    assert missing["machines"][2]["state"] == "usage_unknown" and missing["machines"][2]["jobs"] is None
    assert missing["preview"]["build_from_here"]["machine"] == "studio"
    sleepy = dict(env, SCENARIO="sleeping-peer")
    snapshot = json.loads(run(sleepy, "--json"))
    assert snapshot["core_available"] is True
    assert [m["state"] for m in snapshot["machines"]] == ["connected", "connected", "unresponsive", "offline"]
    assert snapshot["machines"][2]["jobs"] is None
    assert snapshot["preview"]["build_from_here"]["machine"] == "studio"
    with Terminal(sleepy) as term:
        term.frame("Finding computers", timeout=1)
        term.frame("Edit local", b"\r", timeout=1)
        term.frame("2 of 4 connected", timeout=9)
        term.close()
    timed = json.loads(run(dict(env, SCENARIO="stuck-login"), "--json"))
    local = timed["machines"][0]
    assert local["codex"]["verified"]
    assert "timed out" in local["claude"]["status"] and "connection" not in local["claude"]["remedy"]
    assert timed["preview"]["claude"]["machine"] == "studio"
    stuck = json.loads(run(dict(env, SCENARIO="stuck-list"), "--json", status=1))
    assert stuck["core_available"] is None and "timed out" in stuck["hint"] and "init" not in stuck["hint"]
    assert stuck["preview"]["codex"]["machine"] is None
    missing = json.loads(run(dict(env, HERDR_POOL_HC="/nonexistent/hc"), "--json", status=1))
    assert missing["core_available"] is False and "init" in missing["hint"]
    print("ok  sleeping peer, responsive discovery, hung list vs missing core, login timeout")


def editing_checks(env, config):
    with Terminal(dict(env, NO_COLOR="1"), 200, 60) as term:
        screen = term.frame("3 of 4 connected")
        row = next(line for line in screen.splitlines() if "> local" in line)
        assert row.index("24%") < 50, row
        term.frame("Edit studio", b"j\r")
        term.frame("Unsaved changes", b" ")
        restored = term.frame("3 of 4 connected", b" ")
        assert "Automatic" in restored and "Unsaved changes" not in restored
        term.close()
    assert config.read_text() == CONFIG
    for settings in ["", "local = false # global\n", "local = true\n[machine.local]\ndisabled = true # local\n",
                     "local = false\n[machine.local]\ndisabled = true\n"]:
        before = "[defaults]\n" + settings
        config.write_text(before)
        with Terminal(env) as term:
            term.frame("3 of 4 connected")
            term.frame("Edit local", b"\r")
            term.frame("Unsaved changes", b" ")
            term.frame("3 of 4 connected", b" ")
            term.close()
        assert config.read_text() == before
    config.write_text(CONFIG)
    config.chmod(0o400)
    try:
        with Terminal(env) as term:
            term.frame("3 of 4 connected")
            term.frame("Unsaved changes", b"d+")
            failure = term.frame("Settings not saved.", b"s")
            assert "read-only" in failure and "Unsaved changes" in failure and "was 4" in failure
            term.frame("Discard unsaved changes?", b"q")
            term.close(b"y")
        assert config.read_text() == CONFIG and config.stat().st_mode & 0o777 == 0o400
    finally:
        config.chmod(0o600)
    print("ok  200 columns, double toggle honours original placement, read-only save keeps draft")


def exercise(root):
    env, config = fixture(root)
    slow_checks(env)
    editing_checks(env, config)
    assert run(env) == run(env, "--plain")
    result = json.loads(run(env, "--json"))
    assert [m["name"] for m in result["machines"]] == ["local", "studio", "mini", "office"]
    assert result["machines"][0]["codex"]["method"] == "subscription"
    assert result["machines"][0]["jobs"] == 0
    assert result["machines"][3]["agents"] is None
    assert [result["preview"][job]["machine"] for job in ("codex", "claude", "build_from_here")] == ["local", "studio", "mini"]
    assert result["preview"]["remote_agent_worker"] is None
    mixed = json.loads(run(dict(env, SCENARIO="mixed"), "--json"))
    assert mixed["preview"]["build_from_here"]["machine"] == "studio"
    assert "hc machine login office" in run(dict(env, SCENARIO="login"))
    assert "API usage charges" in run(dict(env, SCENARIO="billing"))
    assert "Unverified" in run(dict(env, SCENARIO="unknown"))
    assert "開発-" in run(dict(env, SCENARIO="names"))
    assert b"Subscription" in readonly_tty(env, "--plain")
    assert json.loads(readonly_tty(env, "--json")) == result
    for automatic_plain in [dict(env, TERM="dumb"), dict(env, HERDR_POOL_PLAIN="1")]:
        assert b"Subscription" in readonly_tty(automatic_plain)
    assert not (root / "unexpected").exists() and not (root / "state").exists()
    assert "defaults" in run(env, "--help") and "max_agents" in sp.check_output(
        [POOL, "help", "config"], env=env, text=True)
    print("ok  plain, JSON, login methods, redaction, placement, no cache writes")

    with Terminal(env) as term:
        term.frame("3 of 4 connected")
        term.frame("codex login --device-auth", b"jj")
        term.frame("herdr-pool doctor", b"j")
        term.frame("Checking", b"r")
        term.frame("3 of 4 connected")
        term.frame("Edit local", b"\033[H\r")
        term.frame("whole number", b"j\r\x15-1\r")
        term.frame("Unsaved changes", b"\x151\r")
        term.frame("Keep editing", b"q")
        term.close(b"y")
    assert config.read_text() == CONFIG
    print("ok  keyboard, refresh, validation, discard and terminal restoration")

    with Terminal(dict(env, NO_COLOR="1"), 120, 36) as term:
        term.frame("3 of 4 connected")
        changed = term.frame("local → studio", b"\rj1\r")
        assert "Override" in changed and "was 4" in changed
        term.frame("Settings saved", b"s")
        term.frame("Inherited", b"x")
        term.frame("Settings saved", b"s")
        term.frame("Pool settings", b"\033")
        term.frame("Pool defaults", b"d")
        term.frame("Unsaved changes", b"j+")
        term.frame("Settings saved", b"s")
        term.frame("Pool settings", b"\033")
        term.frame("Laptop weight", b"p")
        term.frame("Settings saved", b"s")
        term.resize(45, 18)
        term.frame("CPU")
        term.resize(80, 24)
        term.frame("Spare laptop")
        term.close()
        assert not re.search(rb"\x1b\[[\d;]*m", term.output)
    saved = config.read_text()
    assert "max_jobs = 3" in saved and "weight = 0.25" in saved and "PRIVATE_REPO_CANARY" in saved
    assert "max_agents = 1" not in saved and "# Keep this note" in saved
    reread = json.loads(run(env, "--json"))
    assert reread["machines"][0]["weight"] == 0.25 and reread["defaults"]["max_jobs"] == 3
    print("ok  changed preview, save and reopen, reset, defaults, spare laptop, resize, NO_COLOR")

    with Terminal(dict(env, LANG="C")) as term:
        term.frame("3 of 4 connected")
        term.frame("Edit studio", b"j\r")
        term.frame("Manual only", b" ")
        term.frame("Weight", b"jjj")
        term.frame("finite weight", b"\r\x15nan\r")
        term.frame("finite weight", b"\x150\r")
        term.frame("1.75", b"\x151.75\r")
        term.frame("Separate tags", b"j")
        term.frame("swift, linux", b"\r\x15swift,linux,swift\r")
        term.frame("Settings saved", b"s")
        term.close()
    studio = json.loads(run(env, "--json"))["machines"][1]
    assert not studio["automatic"] and studio["tags"] == ["swift", "linux"] and studio["weight"] == 1.75
    assert "PRIVATE_REPO_CANARY" in config.read_text()
    print("ok  manual placement, invalid and fractional weights, tag edits, ASCII fallback")

    with Terminal(env) as term:
        term.frame("3 of 4 connected")
        term.frame("Manual only", b"\r ")
        config.write_text("# external edit\n")
        assert "Settings not saved." in term.frame("changed on disk", b"s")
        term.close(b"\x03", 130)
    assert config.read_text() == "# external edit\n"
    config.write_text("invalid PRIVATE_FILE_CANARY")
    assert "error" in json.loads(run(env, "--json", status=1))
    assert config.read_text() == "invalid PRIVATE_FILE_CANARY"
    config.unlink()
    first = dict(env, SCENARIO="first")
    first.pop("HERDR_POOL_CONFIG")
    with Terminal(first) as term:
        term.frame("herdr-pool init")
        term.close()
    assert not (root / "xdg").exists()
    with Terminal(first) as term:
        term.frame("1 of 1 connected")
        term.frame("Manual only", b"\r ")
        term.frame("Settings saved", b"s")
        term.close()
    assert "local = false" in (root / "xdg/herdr-pool/config.toml").read_text()
    assert not config.exists()
    with Terminal(dict(first, HERDR_POOL_HC=str(root / "missing"))) as term:
        term.frame("Cannot reach herdr-core")
        term.close()
    print("ok  external edits, invalid TOML, Ctrl-C, XDG first use, missing core")

    os.mkfifo(root / "hung")
    reader = os.open(root / "hung", os.O_RDONLY | os.O_NONBLOCK)
    with sp.Popen(["/bin/cat"], stdin=sp.PIPE, stdout=sp.DEVNULL) as other:
        try:
            with Terminal(dict(env, SCENARIO="hung")) as term:
                term.frame("Pool settings", timeout=1)
                assert select.select([reader], [], [], 2)[0]
                probe = int(os.read(reader, 100))
                term.frame("Edit local", b"\r", timeout=1)
                start = time.monotonic()
                term.p.send_signal(signal.SIGTERM)
                term.close(b"", 130)
                assert time.monotonic() - start < 1
                try:
                    os.kill(probe, 0)
                    raise AssertionError("left a probe running")
                except ProcessLookupError:
                    pass
                assert other.poll() is None
        finally:
            os.close(reader)
            other.stdin.close()
    print("ok  immediate navigation and SIGTERM during hung probe, reaped only own child")


@contextmanager
def paused(lab, worker="mini"):
    """Freeze only the disposable worker just created by this Lab."""
    env = lab.env[worker]
    home = lab.base / worker
    identity = lab.run("hc", "exec", "--", "sh", "-c", 'echo "$PPID:$HOME:$HC_SESSION"', host=worker)
    request = b'{"jsonrpc":"2.0","id":1,"method":"server.status","params":{}}\n'
    replies = sp.run(["hc", "connect"], cwd=home, env=env, input=request, timeout=5,
                     check=True, capture_output=True).stdout.splitlines()
    status = next(r["result"] for r in map(json.loads, replies) if r.get("id") == 1)
    linked = json.loads(lab.run("hc", "machine", "ls").stdout)["machines"]
    if not any(m["name"] == worker and m["id"] == status["core"]["id"] for m in linked):
        raise RuntimeError("worker does not match the linked test core")
    pid = status["pid"]
    if not isinstance(pid, int) or pid <= 1:
        raise RuntimeError("invalid test core PID")
    if identity.stdout.decode().strip() != f"{pid}:{home}:{env['HC_SESSION']}":
        raise RuntimeError("expected the disposable worker's parent, home and session")
    try:
        os.kill(pid, signal.SIGSTOP)
        yield
    finally:
        os.kill(pid, signal.SIGCONT)


def sleeping_worker(lab):
    lab.config.write_text("")
    with paused(lab):
        start = time.monotonic()
        snapshot = json.loads(lab.run("herdr-pool", "config", "--json").stdout)
        elapsed = time.monotonic() - start
        assert elapsed < 5 and snapshot["core_available"] is True, snapshot
        assert {m["name"] for m in snapshot["machines"]} == {"local", "studio", "mini"}
        mini = next(m for m in snapshot["machines"] if m["name"] == "mini")
        assert mini["state"] in ("unresponsive", "offline") and mini["jobs"] is None, mini
        assert snapshot["preview"]["build_from_here"]["machine"] == "studio", snapshot
        print(f"ok  frozen scratch mini kept local and studio visible, build on studio ({elapsed:.1f}s)")


def live_preview():
    """Compare two directions against the real scheduler on disposable hc cores."""
    from exec import Lab, script
    with tempfile.TemporaryDirectory(prefix="hpconf.", dir="/tmp") as work:
        lab = Lab(Path(work))
        try:
            for host in ("studio", "laptop"):
                script(lab.base / host / "bin/codex", """#!/bin/sh
if [ "$1" = login ]; then
    if [ -f "$HOME/signed-in" ]; then echo "Logged in using ChatGPT"; exit 0; fi
    echo "Not logged in"; exit 1
fi
echo "agent $(basename "$HOME")"
""")
            lab.add("laptop", "studio")
            lab.add("laptop", "mini")
            lab.config.write_text("[machine.studio]\nmax_jobs = 0\n")
            for host in ("studio", "laptop"):
                signed_in = lab.base / host / "signed-in"
                signed_in.touch()
                snap = json.loads(lab.run("herdr-pool", "config", "--json").stdout)
                preview = snap["preview"]
                assert snap["machines"][0]["jobs"] == 0
                expected = "local" if host == "laptop" else "studio"
                assert preview["codex"]["machine"] == expected, snap
                worker = lab.run("herdr-pool", "exec", "--check").stdout.decode().strip()
                assert worker == preview["build_from_here"]["machine"] == "mini", snap
                build = lab.run("herdr-pool", "exec", "--no-setup", "--", "sh", "-c", 'basename "$HOME"')
                assert build.stdout.strip() == worker.encode(), build
                lab.run("herdr-pool", "run", "--name", "preview", "--no-setup", "codex", "Report host")
                status = lab.run("herdr-pool", "wait", "preview", "--timeout", "20").stdout
                addr = "preview" if expected == "local" else "studio/preview"
                output = lab.run("hc", "read", addr).stdout.decode()
                assert b"exited (0)" in status and f"agent {host}" in output, (status, output)
                lab.run("herdr-pool", "rm", "--force", "preview")
                lab.clean()
                signed_in.unlink()
                print(f"ok  preview matched run on {host} and exec on mini with local job slots free")
            sleeping_worker(lab)
        finally:
            lab.stop()


if __name__ == "__main__":
    if sys.argv[1:] == ["connect"]:
        fake_hc()
    elif sys.argv[1:] == ["--cores"]:
        live_preview()
    else:
        with tempfile.TemporaryDirectory(prefix="pool-panel-") as work:
            exercise(Path(work))
