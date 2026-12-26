"""Two disposable hc cores and fake agents. Build first with cargo build --locked.

    python3 tests/readiness.py

No SSH, existing sessions, developer credentials or real agent executables.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

POOL = Path(os.environ.get("HERDR_POOL_BIN", Path(__file__).resolve().parents[1] / "target/debug/herdr-pool")).resolve()
HC = Path(shutil.which("herdr-core") or Path.home() / ".local/bin/herdr-core").resolve()

FAKE = r'''#!/bin/sh
root=${0%/bin/*}
tool=${0##*/}
case $HC_SESSION in *studio) host=studio ;; *) host=local ;; esac
case "$*" in
  --version) echo "1.2.3 PRIVATE_VERSION_CANARY"; exit 0 ;;
  "login status"|"auth status")
    printf '%s|%s|%s|%s|%s\n' "$host" "$tool" "$*" "${CODEX_HOME:-}" "${CLAUDE_CONFIG_DIR:-}" >> "$root/checks"
    echo PRIVATE_LOGIN_CANARY
    echo PRIVATE_STDERR_CANARY >&2
    mode="$root/$host.$tool"
    case $(cat "$mode") in
      ready) exit 0 ;;
      once) echo out > "$mode"; exit 0 ;;
      slow) exec sleep 2.5 ;;
      unknown) exit 2 ;;
      broken) echo 'Error loading configuration' >&2; exit 1 ;;
      out)
        if [ "$tool" = codex ]; then echo 'Not logged in' >&2
        else echo '{"loggedIn": false}'; fi
        exit 1 ;;
      *) exit 3 ;;
    esac ;;
esac
printf '%s|%s|%s|%s|%s\n' "$host" "$tool" "${CODEX_HOME:-}" "${CLAUDE_CONFIG_DIR:-}" "$*" >> "$root/launches"
printf '\033]7501;state=idle\033\\'
case "$*" in *--model*|"--no-daemon hold"*) read -r line ;; esac
exit 0
'''


def exercise(root):
    bin_dir = root / "bin"
    bin_dir.mkdir()
    (bin_dir / "herdr-core").symlink_to(HC)
    for name in ("codex", "claude", "helper"):
        f = bin_dir / name
        f.write_text(FAKE)
        f.chmod(0o700)
    shell = bin_dir / "login-shell"
    shell.write_text(r'''#!/bin/sh
root=${0%/bin/*}
if [ -f "$root/no-path" ]; then
  echo PRIVATE_SHELL_CANARY
  exit "$(cat "$root/no-path")"
fi
if [ -f "$root/slow-shell" ]; then
  # Count PATH probes. A shell killed during -lic may briefly enter
  # its -lc fallback before the core finishes cancelling the command.
  if [ "$1" = -lic ]; then echo "$HC_SESSION" >> "$root/lookups"; fi
  sleep "$(cat "$root/slow-shell")"
fi
while [ $# -gt 1 ]; do shift; done
exec /bin/sh -c "$1"
''')
    shell.chmod(0o700)
    for name in ("local", "studio", "work profile"):
        home = root / name
        home.mkdir()
        (home / ".claude.json").write_text('{"projects":{}}')
        (home / ".gitconfig").write_text("[user]\nname = Sam\nemail = sam@example.test\n")
    session = f"l{os.getpid()}"
    env = dict(HOME=str(root / "local"), PATH=f"{bin_dir}:/usr/bin:/bin:/usr/sbin:/sbin",
               SHELL=str(shell), XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"),
               HERDR_POOL_STATE=str(root / "cache.json"), HERDR_POOL_HC=str(bin_dir / "herdr-core"),
               HC_SESSION=session, LC_ALL="C", TERM="dumb")
    repo = root / "repo"
    repo.mkdir()
    config = root / "config/herdr-pool/config.toml"
    config.parent.mkdir(parents=True)
    config.write_text(f'''[defaults]
agents = ["codex", "claude", "helper"]
max_agents = 2
[machine.local]
root = "{root}/local-trees"
[machine.studio]
root = "{root}/studio-trees"
tags = ["big"]
weight = 200.0
''')
    templates = root / "config/herdr-core/templates"
    templates.mkdir(parents=True)
    for name, command in [
        ("review", f"exec env CLAUDE_CONFIG_DIR='{root}/work profile' '{bin_dir}/claude' --model sonnet"),
        ("plan", f"CODEX_HOME={root}/work exec {bin_dir}/codex --model fast"),
        ("model", f"ANTHROPIC_MODEL=opus {bin_dir}/claude"),
        ("comment", f"{bin_dir}/claude # a plain login"),
        ("dynamic", f"CLAUDE_CONFIG_DIR=$HOME/other {bin_dir}/claude"),
        ("compound", f"printf x >> {root}/marker; {bin_dir}/claude --model fast"),
    ]:
        (templates / f"{name}.md").write_text(f"---\ndescription: test\ncommand: {command}\n---\nTest\n")
    checks, launches = root / "checks", root / "launches"
    checks.touch()
    launches.touch()

    def call(*args, success=True, overrides=None, timeout=15, warning=None):
        result = subprocess.run(args, cwd=repo, env={**env, **(overrides or {})}, text=True,
                                capture_output=True, timeout=timeout)
        output = result.stdout + result.stderr
        assert "PRIVATE_" not in output, "status escaped the target"
        assert (result.returncode == 0) == success, (args, result.returncode, output)
        if warning:
            assert result.stderr.count(warning) == 1 and warning not in result.stdout, output
        return result.stdout if success else output

    def run(*args, **kw):
        return call(POOL, "run", *args, **kw)

    def state(tool, local, studio):
        for host, mode in [("local", local), ("studio", studio)]:
            (root / f"{host}.{tool}").write_text(mode)
        checks.write_text("")

    def place(name, *args, **kw):
        jobs = json.loads(run("--json", "--name", name, *args, **kw))
        return [j["machine"] for j in jobs]

    def core(*args):
        return call(bin_dir / "herdr-core", *args)

    call("git", "init", "-q")
    (repo / ".herdr-pool.toml").write_text(f'setup = "touch {root}/setup"\n')
    call("git", "add", ".herdr-pool.toml")
    call("git", "commit", "-qm", "Start")
    state("codex", "out", "out")
    state("claude", "out", "out")
    try:
        core("server", "start")
        core("machine", "add", "--name", "studio", "--session", session + "-studio",
             "--via", f"env HOME={root}/studio XDG_CONFIG_HOME={root}/studio-config sh -c")
        call(POOL, "refresh")
        out = run("--wait-slot=60", "--count", "2", "codex", "Check pricing", success=False, timeout=8)
        assert "local signed out" in out and "studio signed out" in out and "codex login" in out, out
        assert "no machine has room" not in out
        assert "claude auth login" in run("--on", "studio", "review", "Review", success=False)
        assert "local signed out" in run("--here", "claude", "Review", success=False)
        assert "missing" in run("--on", "local", root / "missing/codex", "Task", success=False)
        assert "no eligible" in run("--wait-slot=60", "--needs", "gpu", "codex", "Task", success=False, timeout=8)
        assert not call("git", "for-each-ref", "refs/herdr-pool")
        assert not any((root / p).exists() for p in ("local-trees", "studio-trees", "setup"))
        assert launches.read_text() == "" and not json.loads(core("ls", "--all", "--json"))["terminals"]
        assert (root / "work profile/.claude.json").read_text() == '{"projects":{}}'
        print("ok  pins, tags, missing and signed out stop before side effects", flush=True)

        cache_file = root / "cache.json"
        studio_id = next(iter(json.loads(cache_file.read_text())["machines"]))

        def forget_path():
            cache = json.loads(cache_file.read_text())
            cache["machines"][studio_id]["path"] = None
            cache_file.write_text(json.dumps(cache))

        def saved_path():
            return json.loads(cache_file.read_text())["machines"][studio_id]["path"]

        # A shell that can't answer doesn't prevent the core from running
        # programs. Test both a failed command and output without a PATH.
        forget_path()
        state("claude", "out", "ready")
        (root / "no-path").write_text("1")
        assert place("fallback", "--on", "studio", "--cwd", repo, "claude", "Check") == ["studio"]
        assert place("absolute", "--on", "studio", "--cwd", repo, bin_dir / "claude", "Check") == ["studio"]
        assert place("only-login", "--cwd", repo, "claude", "Check") == ["studio"]
        (root / "no-path").write_text("0")
        assert place("no-marker", "--cwd", repo, "claude", "Check") == ["studio"]
        assert checks.read_text().count("studio|claude|auth status") == 4 and saved_path() is None
        state("claude", "ready", "out")
        assert "studio signed out" in run("--on", "studio", "claude", "Check", success=False)
        (root / "no-path").unlink()
        print("ok  no PATH from the shell uses the core environment and still checks login", flush=True)

        # Cold PATH discovery runs to completion even with a ready peer.
        # The next automatic placement is fast and can use the favoured host.
        state("claude", "ready", "ready")
        (root / "slow-shell").write_text("5")
        assert place("cold", "--cwd", repo, "claude", "Check") in (["local"], ["studio"])
        assert "studio|claude|auth status" in checks.read_text() and str(bin_dir) in saved_path()
        assert place("cached", "--cwd", repo, "claude", "Check", timeout=4) == ["studio"]
        assert (root / "lookups").read_text().splitlines() == [session + "-studio"]

        # An over-budget shell is skipped once per batch. A pin gives it
        # longer, and saves the result for future automatic placement.
        forget_path()
        (root / "slow-shell").write_text("11")
        checks.write_text("")
        warning = "studio skipped: its login shell is slow. Run herdr-pool refresh --on studio"
        assert place("skip", "--count", "2", "--cwd", repo, "claude", "Check", warning=warning) == ["local", "local"]
        assert saved_path() is None and "studio|" not in checks.read_text()
        assert len((root / "lookups").read_text().splitlines()) == 2, (root / "lookups").read_text()
        assert place("long-pin", "--on", "studio", "--cwd", repo, "claude", "Check") == ["studio"]
        assert str(bin_dir) in saved_path()
        assert place("after-pin", "--cwd", repo, "claude", "Check", timeout=4) == ["studio"]
        assert len((root / "lookups").read_text().splitlines()) == 3
        (root / "slow-shell").unlink()
        print("ok  cold PATH cached once, slow shell skipped with remedy, longer pin saves PATH", flush=True)

        state("codex", "ready", "out")
        assert place("pricing", "--cwd", repo, bin_dir / "codex", "Check pricing") == ["local"]
        assert len(checks.read_text().splitlines()) == 2 and "claude" not in checks.read_text()
        assert "signed out" in run("--needs", "big", "codex", "Task", success=False)
        # A stale login PATH can lack the agent altogether. Refresh restores it.
        cache = json.loads((root / "cache.json").read_text())
        next(iter(cache["machines"].values()))["path"] = "/usr/bin:/bin"
        (root / "cache.json").write_text(json.dumps(cache))
        assert place("absent", "--cwd", repo, "codex", "Check") == ["local"]
        assert "missing" in run("--on", "studio", "codex", "Check", success=False)
        call(POOL, "refresh")
        assert place("multi", "--count", "2", "--cwd", repo, "--raw", "codex", "Raw task") == ["local", "local"]
        assert "job pricing on local" in launches.read_text() and "--no-daemon Raw task\n" in launches.read_text()
        checks.write_text("")
        run("--on", "local", "--cwd", repo, "codex", "Choose account", overrides={"CODEX_HOME": str(root / "personal")})
        assert str(root / "personal") in checks.read_text(), checks.read_text()
        checks.write_text("")
        run("--on", "studio", "codex", "Do not copy", success=False, overrides={"CODEX_HOME": str(root / "personal")})
        assert str(root / "personal") not in checks.read_text()
        assert str(root / "personal") in launches.read_text(), launches.read_text()
        state("claude", "out", "ready")
        assert place("style", "--cwd", repo, bin_dir / "claude", "Check style") == ["studio"]
        assert "local signed out" in run("--here", "claude", "Task", success=False)
        state("codex", "ready", "unknown")
        assert place("verified", "--cwd", repo, "codex", "Check") == ["local"]
        assert place("legacy", "--on", "studio", "--cwd", repo, "codex", "Check") == ["studio"]
        assert place("wrapper", "--cwd", repo, "helper", "Check") == ["studio"]
        assert place("ordinary", "--cwd", repo, "true") == ["studio"]
        print("ok  direct, count, raw, footer, verified before unknown, configured wrapper, ordinary job", flush=True)

        state("claude", "out", "ready")
        # A trust record in the default profile must not suppress a different
        # profile's first use, or make it rewrite the default.
        assert place("default-profile", "claude", "Review") == ["studio"]
        default = (root / "studio/.claude.json").read_text()
        assert "hasTrustDialogAccepted" in default
        assert place("review", "review", "Review") == ["studio"]
        assert str(root / "work profile") in checks.read_text()
        assert "hasTrustDialogAccepted" in (root / "work profile/.claude.json").read_text()
        assert (root / "studio/.claude.json").read_text() == default
        assert (root / "setup").exists()
        state("codex", "out", "ready")
        assert place("plan", "--cwd", repo, "plan", "Plan") == ["studio"]
        assert str(root / "work") in checks.read_text()
        assert "work profile" not in (root / "cache.json").read_text()
        stale = root / "studio-config/herdr-core/templates/review.md"
        stale.write_text(stale.read_text().replace("work profile", "old profile"))
        checks.write_text("")
        assert "refresh" in run("--on", "studio", "review", "Task", success=False)
        assert checks.read_text() == ""
        shadow = stale.with_name("codex.md")
        shadow.write_text(stale.read_text())
        assert "absolute path" in run("--on", "studio", "codex", "Task", success=False)
        shadow.unlink()
        assert place("opaque", "--cwd", repo, "compound", "Task") == ["studio"]
        assert (root / "marker").read_text() == "x" and checks.read_text() == ""
        print("ok  profiles, trust, stale template, no evaluation of compound command during checks", flush=True)

        # Clear both the default profile and its trust cache between launches
        # so each command has to establish trust itself.
        state("claude", "ready", "out")
        profile = root / "local/.claude.json"
        for name, args in [
            ("model", ["model", "Review"]),
            ("comment", ["comment", "Review"]),
            ("settings", ["--on", "local", "claude", "--settings", "x.json", "Review"]),
            ("dynamic", ["--on", "local", "dynamic", "Review"]),
        ]:
            profile.write_text('{"projects":{}}')
            cache = json.loads(cache_file.read_text())
            for known in cache["machines"].values():
                known["trusted"] = []
            cache_file.write_text(json.dumps(cache))
            checks.write_text("")
            assert place(name, *args) == ["local"]
            if name in ("model", "comment"):
                assert len(checks.read_text().splitlines()) == 2, checks.read_text()
            else:
                assert checks.read_text() == ""
            assert ("hasTrustDialogAccepted" in profile.read_text()) == (name != "dynamic"), name
            call(POOL, "rm", "--force", name)
        print("ok  literal models and comments route, settings retain trust, dynamic profiles stay untouched", flush=True)

        state("codex", "ready", "slow")
        assert place("slow", "--cwd", repo, "codex", "Check") == ["local"]
        state("codex", "unknown", "slow")
        assert place("unknown", "--cwd", repo, "codex", "Check") == ["local"]
        state("codex", "broken", "out")
        assert place("broken", "--cwd", repo, "codex", "Check") == ["local"]
        state("codex", "slow", "out")
        assert place("delayed", "--cwd", repo, "codex", "Check", warning="starting unverified") == ["local"]
        assert place("here", "--here", "codex", "Check", warning="timed out") == ["local"]
        state("codex", "slow", "slow")
        assert place("pinned", "--on", "studio", "--cwd", repo, "codex", "Check", warning="timed out") == ["studio"]
        start = time.monotonic()
        out = run("--wait-slot=60", "--cwd", repo, "codex", "Check", timeout=8, warning="starting unverified")
        assert "on studio" in out and time.monotonic() - start < 3.9, out
        config.write_text(config.read_text().replace("max_agents = 2", "max_agents = 1"))
        state("codex", "ready", "out")
        assert place("held", "--on", "local", "--cwd", repo, "codex", "hold") == ["local"]
        assert "no machine has room" in run("--cwd", repo, "codex", "Task", success=False)
        # A full host still leaves a cold spare eligible.
        forget_path()
        (root / "slow-shell").write_text("5")
        state("codex", "ready", "ready")
        assert place("cold-spare", "--cwd", repo, "codex", "Check") == ["studio"]
        (root / "slow-shell").unlink()
        state("codex", "once", "out")
        # A changed login must end the wait on the second probe, well
        # before the slot deadline. capacity.py covers late slot replies.
        out = run("--wait-slot=60", "--cwd", repo, "codex", "Check", success=False, timeout=8)
        assert "local signed out" in out and checks.read_text().count("local|") == 2, out
        call(POOL, "rm", "--force", "held")
        state("codex", "ready", "out")
        assert place("reloaded", "--cwd", repo, "codex", "Check") == ["local"]
        out = call(POOL, "doctor", success=False)
        assert "codex signed out" in out and "run codex login" in out, out
        assert "PRIVATE_" not in (root / "cache.json").read_text()
        print("ok  parallel timeouts, full versus signed out, wait refresh, doctor, privacy", flush=True)

        # A connection which never answers machine.exec cannot be helped by
        # the remote execution timeout. Exercise the local watchdog too.
        stuck = bin_dir / "stuck"
        stuck.write_text(f'#!{sys.executable}\n' + r'''import json, os, sys
from pathlib import Path
home = Path(os.environ["HOME"])
doc = home / "slots"
for line in sys.stdin:
    r = json.loads(line)
    method, params = r["method"], r["params"]
    result = {}
    if method == "terminal.list":
        result["terminals"] = []
        result["machines"] = []
        if os.getenv("DROP_PATH"):
            result["machines"] = [{"name":"studio","id":"uncached","state":"connected"}]
    elif method == "machine.exec":
        if "__HERDR_POOL_PATH__" in line:
            sys.exit(1)
        if os.getenv("DROP_PATH") or (os.getenv("HANG_LOAD") and r["id"] == 1):
            result["code"] = 0
        else:
            (home / "stuck-pid").write_text(str(os.getpid()))
            sys.stdin.read()
            sys.exit(1)
    elif method == "doc.get":
        result = {"version": 0, "value": None}
        if params["name"] == "herdr-pool-slots" and doc.exists():
            result = json.loads(doc.read_text())
    elif method == "doc.set":
        result = {"version":params["version"] + 1, "value":params["value"]}
        doc.write_text(json.dumps(result))
    elif method == "terminal.run":
        result["address"] = "t1"
    print(json.dumps({"id":r["id"], "result":result}),flush=True)
''')
        stuck.chmod(0o700)
        out = run("--on", "studio", "--cwd", repo, "claude", "Check", success=False,
                  overrides={"HERDR_POOL_HC": str(stuck), "DROP_PATH": "yes"})
        assert "check unavailable" in out and "login shell is slow" not in out, out
        for hang_load in ("", "yes"):
            overrides = {"HERDR_POOL_HC": str(stuck), "HANG_LOAD": hang_load}
            if hang_load:
                assert place("no-load", "--cwd", repo, "codex", "Check", timeout=7, overrides=overrides) == ["local"]
            else:
                out = run("--here", "codex", "Check", success=False, timeout=7, overrides=overrides)
                assert "check unavailable" in out, out
            recorded = root / "local/stuck-pid"
            pid = int(recorded.read_text())
            recorded.unlink()
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError("probe connection still running")
        print("ok  dead connections refuse, a stuck load keeps verified login, both probes reaped", flush=True)
    finally:
        for name in (session, session + "-studio"):
            subprocess.run([bin_dir / "herdr-core", "server", "stop"], cwd=repo, env={**env, "HC_SESSION": name},
                           capture_output=True, timeout=10)


if __name__ == "__main__":
    assert POOL.is_file() and HC.is_file(), "build herdr-pool and install herdr-core first"
    with tempfile.TemporaryDirectory(prefix="hpa.", dir="/tmp") as work:
        exercise(Path(work))
