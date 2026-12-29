"""Optional offline check of actual hc document, terminal and routing contracts.

Run python3 -I -S tests/isolated_cores.py path/to/herdr-pool on macOS or
Linux with herdr-core, Git, Make and Python 3 installed. No login required.
"""
import json
import os
from pathlib import Path
import secrets
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def run(env, cwd, *argv, timeout=30):
    proc = subprocess.run(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=timeout)
    if proc.returncode:
        # Keep machine data and raw diagnostics private.
        raise RuntimeError(f"{Path(argv[0]).name} {argv[1]} exited {proc.returncode}")
    return proc.stdout.decode().strip()


def core(env, cwd, *argv):
    return json.loads(run(env, cwd, "hc", *argv, "--json"))


def settings(root, hc, hp=None):
    root.mkdir(mode=0o700)
    bin_dir = root / "bin"
    bin_dir.mkdir()
    for alias in ("herdr-core", "hc"):
        (bin_dir / alias).symlink_to(hc)
    (bin_dir / "python3").symlink_to(sys.executable)
    if hp:
        (bin_dir / "herdr-pool").symlink_to(hp)
        cli = bin_dir / "codex"
        cli.write_text("""#!/bin/sh
if [ "$*" = "login status" ]; then echo "Logged in using ChatGPT"; exit 0; fi
[ "$*" = "--no-daemon" ] || exit 1
exec make test </dev/null
""")
        cli.chmod(0o700)
        # Claude Code's stand-in reads and adds to the project memory where
        # Claude Code keeps it: keyed by the repository's main folder.
        cli = bin_dir / "claude"
        cli.write_text("""#!/bin/sh
if [ "$1 $2" = "auth status" ]; then echo '{"loggedIn": true}'; exit 0; fi
common=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1
dir="$HOME/.claude/projects/$(printf %s "$common" | sed 's/[^A-Za-z0-9]/-/g')/memory"
grep -q seeded "$dir/MEMORY.md" && grep -q seeded "$dir/seeded.md" || exit 3
me=$(basename "$HOME")
echo learned > "$dir/learned-$me.md"
echo "- [Learned on $me](learned-$me.md)" >> "$dir/MEMORY.md"
echo "work of $me" > "agent-$me.txt"
""")
        cli.chmod(0o700)
    env = dict(HOME=str(root), SHELL="/bin/sh", TMPDIR=str(root),
               PATH=f"{bin_dir}:/usr/bin:/bin:/usr/sbin:/sbin",
               HC_SESSION="pool" + secrets.token_hex(5), HC_SOCKET=str(root / "core.sock"),
               HERDR_POOL_CONFIG=str(root / "config.toml"), HERDR_POOL_STATE=str(root / "cache.json"),
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    for key in ("CONFIG_HOME", "STATE_HOME", "DATA_HOME", "CACHE_HOME", "RUNTIME_DIR"):
        folder = root / key.lower()
        folder.mkdir(mode=0o700)
        env["XDG_" + key] = str(folder)
    return env


def exercise(temp, host, helper, helper_id):
    # A local pipe connects two actual, separately addressed cores.
    link = shlex.join(["/usr/bin/env", "-i", *(k + "=" + v for k, v in helper.items()), "/bin/sh", "-c"])
    run(host, temp, "hc", "machine", "add", "--temp", "--name", "mini",
        "--session", helper["HC_SESSION"], "--via", link)
    for _ in range(24):
        nodes = core(host, temp, "machine", "ls")["machines"]
        if len(nodes) == 1 and nodes[0]["state"] == "connected" and nodes[0]["id"] == helper_id:
            break
        time.sleep(0.25)
    else:
        raise RuntimeError("private helper did not connect")
    Path(host["HERDR_POOL_CONFIG"]).write_text(
        f'[defaults]\ntrust=false\n[machine.local]\nroot="{temp}/host/pool"\n'
        f'[machine.mini]\nroot="{temp}/mini/pool"\n')
    Path(helper["HOME"], "helper").touch()
    run(host, temp, "herdr-pool", "init", "--share", "--host", "local=codex,claude",
        "--host", "mini=claude", "--helper", "mini", "--require", "make,python3", "--yes")
    project = temp / "project"
    project.mkdir()
    source = project / "input.txt"
    source.write_text("before\n")
    (project / "Makefile").write_text(
        '.PHONY: test\ntest:\n\t@test -f "$$HOME/helper"\n\t@cat input.txt >> receipt.txt\n')
    run(host, project, "git", "init", "-q", "-b", "main")
    run(host, project, "git", "add", ".")
    run(host, project, "git", "-c", "user.name=Demo", "-c", "user.email=demo@example.invalid",
        "commit", "-qm", "Start fixture")
    source.write_text("after\n")
    name = "probe"
    job, = json.loads(run(host, project, "herdr-pool", "run", "--name", name,
                          "--json", "--no-setup", "codex"))
    assert job["job"] == name and job["machine"] == "local"
    try:
        for _ in range(120):
            status = core(host, project, "get", job["address"])
            terminal = status.get("terminal", status)
            if terminal["state"] != "live":
                break
            time.sleep(0.25)
        assert terminal.get("exit_code") == 0, "the check did not succeed on the helper"
        run(host, project, "herdr-pool", "pull", name)
        assert run(host, project, "git", "show", "pool/probe:receipt.txt") == "after"
        assert not (project / "receipt.txt").exists()
        assert source.read_text() == "after\n"
        print("PASS real hc, isolated agent stand-in, one helper check, dirty snapshot, result and pull")
    finally:
        run(host, project, "herdr-pool", "rm", name, "--force", "--purge")
    recall(host, project)


def recall(host, project):
    """What an agent learns about a project reaches the pool tree and comes back."""
    key = "".join(c if c.isascii() and c.isalnum() else "-" for c in str(project))
    memory = Path(host["HOME"], ".claude", "projects", key, "memory")
    memory.mkdir(parents=True)
    (memory / "MEMORY.md").write_text("- [Seeded](seeded.md) — seeded\n")
    (memory / "seeded.md").write_text("seeded\n")
    name = "recall"
    job, = json.loads(run(host, project, "herdr-pool", "run", "--name", name,
                          "--json", "--no-setup", "claude"))
    try:
        for _ in range(120):
            status = core(host, project, "get", job["address"])
            terminal = status.get("terminal", status)
            if terminal["state"] != "live":
                break
            time.sleep(0.25)
        assert terminal.get("exit_code") == 0, "the agent did not find the memory in its tree"
        run(host, project, "herdr-pool", "pull", name)
        assert (memory / "learned-host.md").read_text() == "learned\n"
        index = (memory / "MEMORY.md").read_text()
        assert "seeded" in index and "learned-host.md" in index, "the index lost a side"
        print("PASS project memory reaches the pool tree and what the agent learned comes back")
    finally:
        run(host, project, "herdr-pool", "rm", name, "--force", "--purge")
    go(host, project, memory)


def go(host, project, memory):
    """hp go at a terminal: the agent runs on the other machine, shown here
    through hc attach, and its work and what it learned land here."""
    env = dict(host, TERM="xterm-256color")
    # Not at a terminal: start it here, at once.
    here = subprocess.run(["herdr-pool", "go", "--", "claude"], env=env, cwd=project,
                          stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    assert here.returncode == 3 and not here.stdout, "a script must get its own claude"
    # Typed in a folder of the project: it starts in the same folder there.
    sub = project / "docs"
    sub.mkdir()
    (sub / "guide.md").write_text("guide\n")
    master, slave = os.openpty()
    proc = subprocess.Popen(["herdr-pool", "go", "--on", "mini", "--", "claude"], env=env, cwd=sub,
                            stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)
    seen, end = b"", time.monotonic() + 120
    try:
        while time.monotonic() < end:
            ready, _, _ = select.select([master], [], [], 0.25)
            if ready:
                try:
                    data = os.read(master, 65536)
                except OSError:
                    data = b""
                seen += data
                if not data and proc.poll() is not None:
                    break
            elif proc.poll() is not None:
                break
        else:
            proc.kill()
            raise RuntimeError("hp go did not come back")
    finally:
        os.close(master)
    proc.wait(timeout=10)
    assert proc.returncode == 0, f"hp go exited {proc.returncode}: " + seen.decode(errors="replace")[-400:]
    assert (sub / "agent-mini.txt").read_text() == "work of mini\n", "its work did not land where it worked"
    assert run(host, project, "git", "status", "--porcelain", "docs/agent-mini.txt").startswith("??")
    assert (memory / "learned-mini.md").read_text() == "learned\n", "what it learned did not come back"
    branches = run(host, project, "git", "branch", "--list", "pool/*").split()
    assert sorted(branches) == ["pool/probe", "pool/recall"], f"a landed branch stays: {branches}"
    assert not json.loads(run(host, project, "herdr-pool", "ls", "--json") or "[]"), "its tree was not given back"
    print("PASS hp go: a terminal's agent runs elsewhere, shown here, and its work and memory land here")


def main():
    if len(sys.argv) != 2 or not (hc := shutil.which("herdr-core")):
        sys.exit("needs herdr-core on PATH and the path of a built herdr-pool")
    hp = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="hp-cores-", dir="/tmp") as work:
        temp = Path(work).resolve()
        host = settings(temp / "host", hc, hp)
        helper = settings(temp / "mini", hc, hp)
        started = []
        try:
            for env in (helper, host):
                run(env, temp, "hc", "server", "start")
                st = core(env, temp, "server", "status")
                started.append((env, st["pid"], st["core"]["id"]))
                assert not core(env, temp, "machine", "ls").get("machines")
            assert started[0][2] != started[1][2]
            exercise(temp, host, helper, started[0][2])
        finally:
            failed = False
            for env, pid, core_id in reversed(started):
                try:
                    current = core(env, temp, "server", "status")
                    if current["pid"] != pid or current["core"]["id"] != core_id:
                        raise RuntimeError("session identity changed")
                    run(env, temp, "hc", "server", "stop")
                except (RuntimeError, subprocess.SubprocessError, KeyError, ValueError):
                    failed = True
            if failed:
                sys.exit("could not confirm shutdown of private hc sessions")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
