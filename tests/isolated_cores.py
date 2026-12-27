"""Optional offline check of actual hc document, terminal and routing contracts.

Run python3 -I -S tests/isolated_cores.py path/to/herdr-pool on macOS or
Linux with herdr-core, Git, Make and Python 3 installed. No login required.
"""
import json
import os
from pathlib import Path
import secrets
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
    run(host, temp, "herdr-pool", "init", "--share", "--host", "local=codex",
        "--helper", "mini", "--require", "make,python3", "--yes")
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


def main():
    if len(sys.argv) != 2 or not (hc := shutil.which("herdr-core")):
        sys.exit("needs herdr-core on PATH and the path of a built herdr-pool")
    hp = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="hp-cores-", dir="/tmp") as work:
        temp = Path(work).resolve()
        host = settings(temp / "host", hc, hp)
        helper = settings(temp / "mini", hc)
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
