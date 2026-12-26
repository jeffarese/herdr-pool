"""Two disposable hc cores and fake agents. Build first with cargo build --locked.

    python3 tests/readiness.py

No SSH, existing sessions, developer credentials or real agent executables.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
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
      slow) exec sleep 60 ;;
      unknown) exit 2 ;;
      *) exit 1 ;;
    esac ;;
esac
printf '%s|%s|%s|%s|%s\n' "$host" "$tool" "${CODEX_HOME:-}" "${CLAUDE_CONFIG_DIR:-}" "$*" >> "$root/launches"
printf '\033]7501;state=idle\033\\'
case "$*" in *--model*) read -r line ;; *hold*) read -r line ;; esac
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
    shell.write_text('#!/bin/sh\nwhile [ $# -gt 1 ]; do shift; done\nexec /bin/sh -c "$1"\n')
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
        ("compound", f"printf x >> {root}/marker; {bin_dir}/claude --model fast"),
    ]:
        (templates / f"{name}.md").write_text(f"---\ndescription: test\ncommand: {command}\n---\nTest\n")
    checks, launches = root / "checks", root / "launches"
    checks.touch()
    launches.touch()

    def call(*args, success=True, overrides=None, timeout=15):
        result = subprocess.run(args, cwd=repo, env={**env, **(overrides or {})}, text=True,
                                capture_output=True, timeout=timeout)
        output = result.stdout + result.stderr
        assert "PRIVATE_" not in output, "status escaped the target"
        assert (result.returncode == 0) == success, (args, result.returncode, output)
        return result.stdout if success else output

    def run(*args, **kw):
        return call(POOL, "run", *args, **kw)

    def state(tool, local, studio):
        for host, mode in [("local", local), ("studio", studio)]:
            (root / f"{host}.{tool}").write_text(mode)
        checks.write_text("")

    def place(name, *args):
        jobs = json.loads(run("--json", "--name", name, *args))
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

        state("codex", "ready", "slow")
        assert place("slow", "--cwd", repo, "codex", "Check") == ["local"]
        state("codex", "slow", "slow")
        start = time.monotonic()
        out = run("--wait-slot=60", "--cwd", repo, "codex", "Check", success=False, timeout=8)
        assert "unavailable" in out and time.monotonic() - start < 3.9, out
        config.write_text(config.read_text().replace("max_agents = 2", "max_agents = 1"))
        state("codex", "ready", "out")
        assert place("held", "--on", "local", "--cwd", repo, "codex", "hold") == ["local"]
        assert "no machine has room" in run("--cwd", repo, "codex", "Task", success=False)
        state("codex", "once", "out")
        out = run("--wait-slot=1", "--cwd", repo, "codex", "Check", success=False)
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
        stuck.write_text(r'''#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *server.status*) id=1 ;;
    *terminal.list*) id=2 ;;
    *templates.list*) id=3 ;;
    *machine.exec*) echo "$$" > "$HOME/stuck-pid"; exec cat >/dev/null ;;
    *) exit 2 ;;
  esac
  printf '{"id":%d,"result":{}}\n' "$id"
done
''')
        stuck.chmod(0o700)
        out = run("--here", "codex", "Check", success=False, timeout=7, overrides={"HERDR_POOL_HC": str(stuck)})
        assert "check unavailable" in out, out
        pid = int((root / "local/stuck-pid").read_text())
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError("probe connection still running")
        print("ok  stuck probe connection bounded and reaped", flush=True)
    finally:
        for name in (session, session + "-studio"):
            subprocess.run([bin_dir / "herdr-core", "server", "stop"], cwd=repo, env={**env, "HC_SESSION": name},
                           capture_output=True, timeout=10)


if __name__ == "__main__":
    assert POOL.is_file() and HC.is_file(), "build herdr-pool and install herdr-core first"
    with tempfile.TemporaryDirectory(prefix="hpa.", dir="/tmp") as work:
        exercise(Path(work))
