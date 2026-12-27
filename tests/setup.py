"""A laptop, an agent host and a helper. Only hc and installed tools are stand-ins."""
import base64
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile

MARKER = "uYt78LrZn5fd9Fg"
VERSION = "0.1.23"
NAMES = ["laptop", "studio", "mini"]
SETUP = ["init", "--share", "--host", "studio=codex,claude", "--helper", "mini"]


def clean(data):
    if MARKER.encode() in data:
        raise AssertionError("private marker escaped its home")


def environment(home):
    return {
        "HOME": str(home), "PATH": str(home / "bin"), "SHELL": str(home / "login"),
        "TMPDIR": str(home), "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".state"), "PRIVATE_INPUT": MARKER,
        "LANG": "en_US.UTF-8", "GIT_CONFIG_NOSYSTEM": "1",
    }


def network(home):
    return json.loads((home / "peers").read_text())


def peers(home, **targets):
    (home / "peers").write_text(json.dumps(targets))


def read(home):
    file = home / "capacity"
    return json.loads(file.read_text()) if file.exists() else {"version": 0, "value": None}


def put(home, doc):
    (home / "capacity").write_text(json.dumps(doc))


def log(root, line):
    with (root / "events").open("a") as out:
        print(line, file=out)


def rpc(source, method, params):
    root = source.parent
    targets = network(source)
    home = root / targets[params["on"]] if "on" in params else source
    if method == "server.status":
        name = "wrong" if (home / "wrong").exists() else home.name
        return {"core": {"id": name + "-id", "name": name}, "version": VERSION}
    if method in ("terminal.list", "machine.list"):
        machines = []
        for alias, name in targets.items():
            dest = root / name
            if method == "machine.list" and (source / "incoming").exists():
                continue
            core = "other" if method == "machine.list" and (source / "stale").exists() else name
            machines.append({
                "id": core + "-id", "name": alias, "host": name, "target": name + ".local",
                "state": "needs_login" if (source / ("login-" + alias)).exists() else "connected",
                "version": "0.1.1" if (dest / "old").exists() else VERSION,
            })
        return {"machines": machines, "terminals": []}
    if method == "templates.list":
        return {"templates": [{"name": "review", "command": "claude"}]}
    if method in ("doc.get", "doc.set"):
        assert params["name"] == "herdr-pool-capacity"
        doc = read(home)
        if method == "doc.set":
            assert source.name == "laptop" and params["version"] == doc["version"]
            assert params["value"]["core_id"] == home.name + "-id"
            doc = {"version": doc["version"] + 1, "value": params["value"]}
            put(home, doc)
            log(root, "save " + home.name)
        return doc
    if method == "file.write":
        # Roles for all three must already be in place at transfer time.
        assert home.name == "studio"
        assert all(read(root / n)["value"]["policy"] is not None for n in NAMES)
        assert "claude" in read(home)["value"]["policy"]["agents"]
        file = Path(params["path"])
        assert file == home / ".config/herdr-core/templates/review.md"
        data = base64.b64decode(params["data"])
        clean(data)
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(data)
        log(root, "template " + home.name)
        return {}
    assert method == "machine.exec", method
    assert set(params["env"]) <= {"PATH"}
    env = environment(home)
    env.update(params["env"])
    assert env["PATH"] == str(home / "bin")
    data = base64.b64decode(params.get("input", ""))
    clean(data)
    args = params["argv"]
    if (home / "stub").exists():
        args[2] = args[2].replace("/usr/bin/python3", str(home / "bin/python3"))
    if home.name == "mini" and read(home)["value"] and read(home)["value"]["policy"]:
        assert "auth status --json" not in args[2] and "login status" not in args[2]
        if "--version" in args[2]:
            assert args[4:] == ["git"]
    if source.name == "studio" and home.name == "mini":
        log(root, "direct " + params["on"])
    proc = subprocess.run(args, cwd=home, env=env, input=data, capture_output=True, timeout=10)
    clean(proc.stdout)
    clean(proc.stderr)
    return {"code": proc.returncode, "stdout": base64.b64encode(proc.stdout).decode(),
            "stderr": base64.b64encode(proc.stderr).decode()}


def hc(home, args):
    if args == ["--version"]:
        print("hc " + VERSION)
        return
    if args[:2] == ["machine", "add"]:
        assert "--json" in args
        if home.name == "studio":
            assert args[2:] == ["--json", "--name", "mini", "build@mini.local"]
            peers(home, mini="mini")
        log(home.parent, "connect " + home.name + (" install" if "--install" in args else ""))
        print("{}")
        return
    assert args == ["connect"], args
    for line in sys.stdin.buffer:
        try:
            clean(line)
            req = json.loads(line)
            reply = rpc(home, req["method"], req["params"])
            response = json.dumps({"id": req["id"], "jsonrpc": "2.0", "result": reply})
            clean(response.encode())
            print(response, flush=True)
        except Exception as error:
            with (home.parent / "failures").open("a") as out:
                print(home.name, type(error).__name__, file=out)
            raise


def script(path, body):
    path.write_text("#!/bin/sh\n" + body + "\n")
    path.chmod(0o700)


def fixture(root, binary):
    for name in NAMES:
        home = root / name
        folder = home / "bin"
        folder.mkdir(parents=True)
        for cmd in ["sh", "awk", "grep", "cut"]:
            (folder / cmd).symlink_to(shutil.which(cmd))
        (folder / "python3").symlink_to(sys.executable)
        script(folder / "herdr-core", "exec " + shlex.quote(sys.executable) + " -I -S "
               + shlex.quote(str(Path(__file__).resolve())) + ' --hc "$@"')
        script(home / "login", 'echo "$PRIVATE_INPUT"\nexec /bin/sh -c "$2"')
        script(folder / "uname", 'case $1 in -s) echo Darwin;; -m) echo arm64;; esac')
        script(folder / "xcode-select", "exit 0")
        script(folder / "sysctl", """case "$2" in
            hw.ncpu) echo 10;; vm.loadavg) echo '{ 2.0 0 0 }';;
            kern.memorystatus_level) echo 54;; hw.memsize) echo 34359738368;;
            machdep.cpu.brand_string) echo 'Apple M2 Pro';; esac""")
        script(folder / "df", 'printf "Filesystem 1024-blocks Used Available\\ndisk 999000000 125000 372244480\\n"')
        script(folder / "git", """case "$*" in
            --version) echo 'git version 2.52.0';;
            'config --global user.email')
                if test -f "$HOME/no-author-probes"; then echo 'helper identity probe' >> "$HOME/../failures"; fi
                test -f "$HOME/author" && echo "$PRIVATE_INPUT@example.invalid";;
            *) exit 1;; esac""")
    laptop, studio, mini = (root / n for n in NAMES)
    peers(laptop, studio="studio", mini="mini")
    peers(studio, workhorse="mini")
    peers(mini, office="studio")
    (studio / "bin/herdr-pool").symlink_to(binary)
    script(mini / "bin/cargo", "exit 0")
    for home in (laptop, studio):
        (home / "author").touch()
        script(home / "bin/codex", """case "$*" in
          --version) echo "codex 0.180.0 $PRIVATE_INPUT";;
          'login status')
            if test -f "$HOME/codex-in"; then
              echo "Logged in using an API key - $PRIVATE_INPUT" >&2
            else echo "Not logged in" >&2; exit 1; fi;;
          *) exit 2;; esac""")
    (studio / "codex-in").touch()
    script(studio / "bin/claude", r"""case "$*" in
        --version) echo 'claude 2.1.358';;
        'auth status --json')
          if test -f "$HOME/expired"; then
            echo '{"loggedIn":false,"error":"expired"}'; exit 1
          fi
          printf '{"loggedIn":true,"email":"%s"}\n' "$PRIVATE_INPUT";;
        *) exit 2;; esac""")
    templates = laptop / ".config/herdr-core/templates"
    templates.mkdir(parents=True)
    (templates / "review.md").write_text("---\ncommand: claude\n---\nReview these edits.\n")
    (templates / "other.md").write_text("---\ncommand: gemini\n---\nReview the API.\n")
    (root / "events").touch()
    return laptop, studio, mini


def cli(binary, laptop, *args, expected=0):
    proc = subprocess.run([binary, *args], cwd=laptop, env=environment(laptop),
                          input=b"", stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=15)
    clean(proc.stdout)
    failures = laptop.parent / "failures"
    if failures.exists():
        raise AssertionError(failures.read_text())
    output = proc.stdout.decode()
    if proc.returncode != expected:
        raise AssertionError(" ".join(args) + " exited " + str(proc.returncode) + "\n" + output)
    return output


def terminal(binary, laptop, args, columns, rows, answers=(), expected=0):
    """Drive the real confirmation UI with a private controlling terminal."""
    import errno
    import fcntl
    import pty
    import signal
    import struct
    import termios

    env = environment(laptop)
    env.update(TERM="xterm-256color", COLUMNS=str(columns), LINES=str(rows))
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        os.chdir(laptop)
        os.execve(binary, [str(binary)] + args, env)
    data = b""
    step = 0
    start = 0

    def expired(signum, frame):
        raise TimeoutError("terminal interaction stalled at step " + str(step))

    handler = signal.signal(signal.SIGALRM, expired)
    signal.alarm(20)
    try:
        while True:
            try:
                buf = os.read(fd, 16384)
            except OSError as err:
                if err.errno == errno.EIO:
                    break
                raise
            if not buf:
                break
            data += buf
            clean(data)
            if step < len(answers) and answers[step][0] in data[start:]:
                os.write(fd, answers[step][1])
                step += 1
                start = len(data)
        _, code = os.waitpid(pid, 0)
        pid = None
        assert step == len(answers) and os.waitstatus_to_exitcode(code) == expected, data[-1200:]
        return data
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM, handler)
        os.close(fd)
        if pid:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)


def repairs(root, binary):
    """Every mutation needs its own yes. Neither repair grants sharing."""
    laptop, studio, mini = fixture(root, binary)
    peers(studio)
    (studio / "bin/herdr-pool").rename(studio / "compatible")
    script(studio / "bin/brew", """
        test "$*" = "install jeffarese/tap/herdr-pool" || exit 1
        echo "install studio" >> "$HOME/../events"
        /bin/ln -s "$HOME/compatible" "$HOME/bin/herdr-pool"
    """)

    def changes():
        return [line for line in (root / "events").read_text().splitlines() if not line.startswith("direct ")]

    no = (b" No", b"\r")
    yes = (b" No", b"y")
    target = (b"enter to go on", b"build@mini.local\r")
    out = terminal(binary, laptop, SETUP, 80, 24, [no], expected=1)
    assert b"brew install jeffarese/tap/herdr-pool" in out and changes() == []
    out = terminal(binary, laptop, SETUP, 80, 24, [yes, no], expected=1)
    assert b"Add a direct connection from studio to mini" in out and changes() == ["install studio"]
    out = terminal(binary, laptop, SETUP, 80, 24, [yes, target, no], expected=1)
    assert b"hc machine add --json --name mini build@mini.local" in out and changes() == ["install studio"]
    out = terminal(binary, laptop, SETUP, 120, 36, [yes, target, yes, no], expected=130)
    assert b"direct hc link" in out and b"Save these participation settings?" in out
    assert changes() == ["install studio", "connect studio"]
    assert network(studio) == {"mini": "mini"} and read(mini)["value"] is None
    assert not (root / "failures").exists()
    print("ok  separate approval for host install, direct connection and role changes")


def exercise(root, binary):
    laptop, studio, mini = fixture(root, binary)

    def run(*args, expected=0):
        return cli(binary, laptop, *args, expected=expected)

    def events():
        return (root / "events").read_text().splitlines()

    def untouched():
        assert not any(line.startswith(("save ", "template ")) for line in events())
        assert not (mini / ".config").exists()

    run("init", "--yes")
    assert "--host" in run("init", "--share", "--yes", expected=2)
    assert "preview only" in run(*SETUP, expected=2)
    assert "name" in run("init", "--unshare", "--on=", "--yes", expected=2)
    assert "reserved" in run("add", "--via", "sh -c", "--name", "local", "--yes", expected=2)
    assert "Connected only" in run("add", "--via", "sh -c", "--name", "mini", "--defer")
    # The laptop's own account is a candidate. Cancel at the final default
    # No, after checking the disclosure and the selected direct route.
    (laptop / "codex-in").touch()
    screens = terminal(binary, laptop, ["init", "--share"], 80, 24, [
        (b"enter go on", b"\r"), (b"enter go on", b"jj \r"), (b" No", b"\r"),
    ], expected=130)
    assert b"codex on local (laptop)" in screens and b"compute only" in screens
    assert screens.index(b"direct pool commands") < screens.index(b"Save these participation settings?")
    (laptop / "codex-in").unlink()
    untouched()
    assert events().count("connect laptop") == 1
    assert "missing uninstalled" in run(*SETUP, "--require", "uninstalled", "--yes", expected=1)
    python = mini / "bin/python3"
    python.unlink()
    assert "Install Python 3" in run(*SETUP, "--require", "python3,cargo", "--yes", expected=1)
    assert "Commands and test lanes only" in run(*SETUP, expected=2)
    script(python, "exit 1")
    assert "Install Python 3" in run(*SETUP, "--require", "python3,cargo", "--yes", expected=1)
    script(python, "exit 0")
    assert "Install Python 3" in run(*SETUP, "--require", "python3", "--yes", expected=1)
    python.unlink()
    python.symlink_to(sys.executable)
    untouched()
    (studio / "bin/herdr-pool").unlink()
    assert "brew install" in run(*SETUP, "--yes", expected=1)
    script(studio / "bin/herdr-pool", 'echo "$PRIVATE_INPUT"')
    assert "incompatible herdr-pool" in run(*SETUP, "--yes", expected=1)
    (studio / "bin/herdr-pool").unlink()
    (studio / "bin/herdr-pool").symlink_to(binary)
    for file, text in [
        (studio / "wrong", "different core ID"),
        (studio / "old", "hc machine update studio"),
        (studio / "incoming", "no direct link"),
        (studio / "stale", "no direct link"),
        (studio / "login-workhorse", "hc machine login"),
        (laptop / "login-studio", "hc machine login studio"),
        (studio / "expired", "claude auth login"),
    ]:
        file.touch()
        message = run(*SETUP, "--yes", expected=1)
        assert text in message, (text, message)
        file.unlink()
    peers(studio, mini="laptop")
    assert "no direct link" in run(*SETUP, "--yes", expected=1)
    peers(studio, workhorse="mini")
    (mini / "bin/git").rename(mini / "bin/unused")
    assert "missing git" in run(*SETUP, "--yes", expected=1)
    (mini / "bin/unused").rename(mini / "bin/git")
    put(studio, {"version": 1, "value": {"schema": 99}})
    assert "update herdr-pool" in run(*SETUP, "--yes", expected=1)
    assert "update herdr-pool" in run("refresh", "--on", "studio", expected=1)
    untouched()
    assert events().count("connect laptop") == 1
    print("ok  preview, deferred add, helper tools, host compatibility, core IDs, one-way links, logins and unknown schema")

    active = {"setup-42": {"repo": "kept"}}
    put(studio, {"version": 2, "value": {"schema": 1, "core_id": "studio-id", "policy": None, "reservations": active}})
    settings = SETUP + ["--require", "cargo", "--yes"]
    result = run(*settings)
    assert "direct hc link" in result and "agent host + compute" in result and "compute only" in result
    assert "codex (signed in)" in result and "claude (signed in)" in result
    assert result.index("What you share") < result.index("Saved participation")
    assert events()[-4:] == ["save mini", "save studio", "save laptop", "template studio"], events()[-6:]
    assert "direct workhorse" in events()
    host = read(studio)["value"]
    assert host["reservations"] == active
    assert host["policy"]["agents"] == ["claude", "codex"] and host["policy"]["lend_compute"]
    assert host["policy"]["helpers"] == ["mini-id"]
    assert read(mini)["value"]["policy"]["lend_compute"] and not read(mini)["value"]["policy"]["agents"]
    assert not read(laptop)["value"]["policy"]["lend_compute"]
    assert "Already configured" in run(*settings)
    assert events().count("save studio") == events().count("template studio") == 1
    (mini / "no-author-probes").touch()
    # A coordinator can later host an agent. Cancelling leaves the first
    # plan intact and the dedicated helper is never asked about any login.
    (laptop / "codex-in").touch()
    screens = terminal(binary, laptop, ["init", "--share"], 80, 24, [(b"enter go on", b"\x03")], expected=130)
    assert b"codex on local (laptop)" in screens
    (laptop / "codex-in").unlink()
    assert events().count("save laptop") == 1
    saved_caller = read(laptop)
    put(laptop, {"version": 1, "value": {"schema": 99}})
    assert "update herdr-pool" in run("refresh", "--on", "studio", expected=1)
    assert events().count("template studio") == 1
    put(laptop, saved_caller)
    assert "compute only, no templates copied" in run("add", "--via", "sh -c", "--name", "mini", "--yes")
    assert events().count("connect laptop install") == 1 and events().count("save mini") == 1
    doctor = run("doctor")
    assert "helper mini (direct)" in doctor and "compute only" in doctor and "signed in" in doctor
    assert "all good" in run("doctor", "--on", "mini", "--fix", "--yes")
    # A macOS launcher on either the helper or the Claude host must
    # never run, even while checking login or opening the panel.
    for home in (mini, studio):
        (home / "bin/python3").unlink()
        (home / "stub").touch()
        script(home / "bin/python3", 'echo started >> "$HOME/started-stub"; exit 1')
        script(home / "bin/xcode-select", "exit 1")
    assert "Install Python 3" in run(*SETUP, "--require", "python3,cargo", "--yes", expected=1)
    assert "Install Python 3" in run(*settings)
    doctor = run("doctor", expected=1)
    assert "Install Python 3" in doctor and "claude 2.1.358 (signed in)" in doctor, doctor
    panel = run("panel", "--once")
    assert "Needs Python 3" in panel and "Install Python 3" in panel, panel
    helper, = [r for r in json.loads(run("panel", "--json"))["machines"] if r["name"] == "mini"]
    assert helper["state"] == "Needs Python 3" and helper["python3"] is False
    for home in (mini, studio):
        assert not (home / "started-stub").exists()
        (home / "stub").unlink()
        (home / "bin/python3").unlink()
        (home / "bin/python3").symlink_to(sys.executable)
    print("ok  missing and broken Python, inert Darwin launcher, install guidance and role-specific readiness")
    assert "compute only, no templates copied" in run("refresh", "--on", "mini")
    assert not (mini / ".config").exists() and not (mini / ".claude").exists()
    (studio / "codex-in").unlink()
    out = run("doctor", "--on", "studio", expected=1)
    assert "codex login" in out and "signed out" in out and "hc machine login" not in out
    (studio / "codex-in").touch()
    (studio / "bin/codex").rename(studio / "bin/unused")
    assert "codex (missing)" in run("doctor", "--on", "studio", expected=1)
    (studio / "bin/unused").rename(studio / "bin/codex")
    (studio / "login-workhorse").touch()
    out = run("doctor", "--on", "studio", expected=1)
    assert "hc machine login" in out and "codex login" not in out
    (studio / "login-workhorse").unlink()
    (studio / "incoming").touch()
    out = run("doctor", "--on", "studio", expected=1)
    assert "no direct link" in out and "hc machine add" in out
    (studio / "incoming").unlink()
    print("ok  direct checks by alias, roles before templates, repeat setup, profile-free helper and distinct remedies")

    for enabled in (False, True):
        previous = read(studio)
        policy = previous["value"]["policy"]
        policy["lend_compute"] = enabled
        policy["paused"] = True
        policy["limits"]["max_jobs"] = 0 if enabled else 3
        put(studio, previous)
        repeated = run(*settings)
        assert ("max_jobs is 0" if enabled else "Compute is off") in repeated
        assert "Ready trees" in repeated and read(studio) == previous
    assert "Restore native" in run("init", "--unshare", "--yes")
    for home in (laptop, studio, mini):
        assert read(home)["value"]["policy"] is None
        clean((home / "capacity").read_bytes())
    assert read(studio)["value"]["reservations"] == active
    assert "Already configured" in run("init", "--unshare", "--yes")
    (laptop / "codex-in").touch()
    assert "signed in" in run("init", "--share", "--host", "local=codex", "--helper", "mini", "--yes")
    assert read(laptop)["value"]["policy"]["helpers"] == ["mini-id"]
    assert "Restore native" in run("init", "--unshare", "--on", "mini", "--yes")
    assert read(mini)["value"]["policy"] is None and read(laptop)["value"]["policy"] is not None
    print("ok  retained opt-outs, pauses, zero job caps, reservations, native mode and a signed-in laptop")


if __name__ == "__main__":
    if sys.argv[1] == "--hc":
        hc(Path(os.environ["HOME"]), sys.argv[2:])
    else:
        with tempfile.TemporaryDirectory(prefix="pool-repairs-") as work:
            repairs(Path(work).resolve(), Path(sys.argv[1]).resolve())
        with tempfile.TemporaryDirectory(prefix="pool-setup-") as work:
            exercise(Path(work).resolve(), Path(sys.argv[1]).resolve())
