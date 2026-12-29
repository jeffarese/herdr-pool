"""Run the actual agent argv, PATH, login shell, Git and check processes.
Only hc, agent logins and the installed tools are stand-ins in this fixture.
"""
import base64
import importlib.util
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import time

sys.dont_write_bytecode = True
SCRIPT = Path(__file__).resolve()
spec = importlib.util.spec_from_file_location("checks", SCRIPT.with_name("exec.py"))
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)
pool, prepare = checks.pool, checks.prepare
TOOLS = "cargo go pytest make npm pnpm yarn bun tsc ruff".split()
PREFIX = ".herdr-pool-checks-"


def rpc(method, args):
    source = os.environ.get("CORE", "local")
    if os.environ.get("HC_TERMINAL_ID", "").startswith("t") and source == "studio":
        with pool.state() as s:
            s["requests"] = s.get("requests", 0) + 1
        for key in ("PATH", "ZDOTDIR", "BASH_ENV", "HERDR_POOL_SHELL_DIR"):
            assert PREFIX not in os.environ.get(key, ""), key
    if method == "machine.exec" and args.get("on") == "studio" and "__wrappers" in args["argv"][2]:
        if (pool.root / "studio/existing.env").exists():
            args["argv"][2] = 'export BASH_ENV="$HOME/existing.env" ZDOTDIR="$HOME/dots"\n' + args["argv"][2]
    if method == "machine.exec" and args.get("on") in ("workhorse", "mini"):
        script = args["argv"][2]
        if "__HERDR_POOL_PATH__" in script and "hp_login=" not in script:
            path = str(pool.root / "mini/bin") + ":" + pool.TOOLS
            return {"code": 0, "stdout": base64.b64encode(("__HERDR_POOL_PATH__" + path + "__\n").encode()).decode()}
    if method in ("terminal.run", "machine.exec") and args.get("labels", {}).get(pool.KIND) != "agent":
        assert PREFIX not in args.get("env", {}).get("PATH", "")
    if method == "terminal.wait" and source == "studio" and "/" not in args["terminal"]:
        parent = "studio/" + args["terminal"]
        row = pool.snapshot()["terminals"].get(parent)
        if row and row["labels"].get(pool.KIND) == "shard":
            return prepare.activity.placement_rpc(method, dict(args, terminal=parent))
        if args.get("timeout") == 600 and pool.snapshot().get("watch"):
            assert os.environ["HC_TERMINAL_ID"].startswith("w")
            assert prepare.exchange("gate", number=2)
            return {"reason": "exit"}
    return checks.rpc(method, args)


# Keep the original cwd, arguments, environment and streams observable even
# for a failed command. Nothing from this log is available to the other core.
def tool():
    home = Path.home()
    name = Path(sys.argv[2]).name
    argv = [name, *sys.argv[3:]]
    record = dict(argv=argv, cwd=os.getcwd(), path=os.environ["PATH"], core=home.name,
                  override=os.environ.get("RUSTFLAGS"), marker=os.environ.get("PRIVATE_INPUT") == pool.MARKER)
    with (home / "starts").open("a") as out:
        print(json.dumps(record), file=out)
    for key in ("PATH", "ZDOTDIR", "BASH_ENV", "HERDR_POOL_SHELL_DIR"):
        assert PREFIX not in os.environ.get(key, ""), key
    if home.name == "mini":
        for key in ("BASH_ENV", "ZDOTDIR", "NODE_DISABLE_COMPILE_CACHE", "npm_config_cache", "YARN_CACHE_FOLDER",
                    "RUSTFLAGS", "NODE_OPTIONS"):
            assert key not in os.environ, key
    if (home / "hold").exists():
        subprocess.run([home / "gate", (home / "hold").read_text()], check=True)
    if argv == ["npm", "run", "build"]:
        Path(".cache").mkdir(exist_ok=True)
        Path(".cache/app.js").write_text("built on " + home.name)
    if (home / "read").exists():
        sys.stdout.buffer.write(sys.stdin.buffer.read())
    if Path("src.txt").is_file():
        sys.stdout.buffer.write(Path("src.txt").read_bytes())
    sys.stderr.buffer.write(b"compiler note\n")
    if (home / "code").exists():
        code = int((home / "code").read_text())
        if code < 0:
            sys.stdout.flush()
            sys.stderr.flush()
            os.kill(os.getpid(), -code)
        sys.exit(code)


def script(path, body):
    path.write_text("#!/bin/sh\n" + body + "\n")
    path.chmod(0o700)


def setup(host):
    checks.setup(host)
    runner = "exec " + shlex.quote(sys.executable) + " -I -S " + shlex.quote(str(SCRIPT))
    script(pool.root / "hc", runner + ' "$@"')
    (pool.root / "mini/bin").mkdir()
    for folder in (pool.root / "bin", pool.root / "mini/bin"):
        for name in TOOLS:
            script(folder / name, runner + ' tool "$0" "$@"')
    for agent in ("codex", "claude", "custom"):
        script(pool.root / "bin" / agent, r'''set -eu
printf 'Allow this check? [y/N] ' >&2
read -r answer && test "$answer" = y || exit 83
exec /bin/bash "$STARTUP" "$CHECK" </dev/null''')
    boot = pool.repo / "bootstrap.sh"
    boot.write_text('case "$PATH:${BASH_ENV-}:${ZDOTDIR-}:${HERDR_POOL_SHELL_DIR-}" in *'
                    + PREFIX + '*) exit 95;; esac\n' + boot.read_text())
    pool.cfg.write_text(pool.cfg.read_text().replace("trust=false", "trust=true"))
    # Pre-existing, isolated login settings. A shell may put tools ahead of
    # the inherited PATH. No product code reads or rewrites this profile.
    home = pool.root / "studio"
    (home / "login").mkdir()
    script(home / "login/make", 'echo local >> "$HOME/precedence"; echo installed-make')
    host.profile = home / ".bash_profile"
    # macOS path_helper changes precedence. Linux /etc/profile may discard
    # the inherited search path entirely. Model a user retaining the
    # session PATH there, still putting their own make first.
    path_var = "PATH" if sys.platform == "darwin" else "SESSION_PATH"
    host.profile.write_text('export PATH="$HOME/login:$' + path_var + '"\n')
    host.profile_bytes = host.profile.read_bytes()
    (home / ".claude.json").write_text('{"projects": {}, "unrelated": "unchanged"}\n')


def launch(host, *argv, parent=False, watch=False, source="studio"):
    if watch:
        with pool.state() as s:
            s["watch"] = True
    host.job, = json.loads(pool.cli("run", "--json", *argv, tree=True, parent=parent))
    assert host.job["machine"] == source
    row = pool.snapshot()["terminals"][host.job["address"]]
    host.labels = row["labels"]
    host.params, = [r for r in pool.snapshot()["runs"] if r["labels"].get(pool.OP) == host.labels[pool.OP]
                    and r["labels"].get(pool.KIND) == "agent"]
    host.agent = Path(host.job["dir"])
    host.key = host.agent.parent.name
    host.build = pool.root / "mini/build pool"
    host.trees = host.build / "trees" / host.key
    host.path = host.params["env"]["PATH"]
    host.commands = Path(host.path.split(":")[0])
    assert host.commands.name == PREFIX + host.labels[pool.OP], host.path
    assert host.commands.stat().st_mode & 0o777 == 0o700
    assert set(p.name for p in host.commands.iterdir() if p.is_symlink()) == set(TOOLS)
    assert pool.MARKER not in (host.commands / ".job").read_text()
    if watch:
        assert host.arrived[2].wait(12)
    else:
        assert prepare.joined(host, host.labels)["outcome"] == "success"
    assert host.params["cwd"] == str(host.agent)
    return host.params["argv"]


def codex(host, *argv):
    """Codex is told to trust this one work tree, and nothing else, and may
    write its Git folder: the pool's mirror of the repository."""
    tree = Path(host.agent)
    mirror = tree.parents[2] / "repos" / (tree.parent.name + ".git")
    return ["codex", "--no-daemon", "-c", 'projects={"%s"={trust_level="trusted"}}' % host.agent,
            "-c", 'sandbox_workspace_write.writable_roots=["%s"]' % mirror, *argv]


def start(host, command, *, login=False, interactive=False, shell="/bin/bash", agent=False, cwd=None,
          stdin=subprocess.DEVNULL, **extra):
    source = host.job["machine"]
    home = pool.root / source
    env = dict(pool.env, CORE=source, HOME=str(home), HC_TERMINAL_ID=host.job["address"].split("/")[-1],
               HERDR_POOL_CONFIG=str(home / "config.toml"), HERDR_POOL_STATE=str(home / "cache"))
    env.update(host.params["env"])
    env.update(STARTUP="-" + ("i" if interactive else "") + ("l" if login else "") + "c", CHECK=command)
    if login and sys.platform != "darwin":
        env["SESSION_PATH"] = env["PATH"]
    env.update(extra)
    args = host.params["argv"] if agent else [shell, env["STARTUP"], command]
    proc = subprocess.Popen(args, cwd=cwd or host.agent, env=env, stdin=subprocess.PIPE if agent else stdin,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    pool.processes.append(proc)
    return proc


def starts(core):
    log = pool.root / core / "starts"
    return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []


def counts():
    return (pool.snapshot().get("requests", 0), len(checks.checks()), len(starts("mini")), len(starts("studio")))


PROMPT = b"Allow this check? [y/N] "
NOTE = b"compiler note\n"


def ordinary(host):
    # Where installed, also run a genuine project test target. Do not
    # invoke the macOS developer-tools launcher on an unconfigured host.
    make = shutil.which("make", path=pool.TOOLS)
    if make == "/usr/bin/make" and sys.platform == "darwin":
        selector = shutil.which("xcode-select", path=pool.TOOLS)
        if not selector or subprocess.run([selector, "-p"], env=pool.env, capture_output=True, timeout=3).returncode:
            make = None
    if make:
        for directory in ("bin", "mini/bin"):
            program = pool.root / directory / "make"
            program.unlink()
            program.symlink_to(make)
        (pool.repo / "Makefile").write_text(
            '.PHONY: test\ntest:\n'
            '\t@test "$$(basename "$$HOME")" = mini\n'
            '\t@grep -qx "edited by the agent" src.txt\n'
            '\t@printf "parser tests passed\\n"\n')
    # No routing flags, task, prompt hint or manual exec. The selected
    # shell proves every name after login startup, not just a unique probe.
    assert launch(host, "codex") == codex(host)
    before = counts()
    command = 'for n in ' + ' '.join(TOOLS) + '; do command -v "$n"; done; make --version'
    out, err = checks.finish(start(host, command, login=True, agent=True), data=b"y\n")
    expected = [str(host.commands / n) for n in TOOLS]
    assert out.decode().splitlines() == expected + ["installed-make"], out
    assert (pool.root / "studio/precedence").read_text() == "local\n"
    assert err == PROMPT and counts() == before
    proc = start(host, "cargo test --locked", agent=True)
    assert checks.finish(proc, 83, b"n\n") == (b"", PROMPT)
    assert counts() == before
    (host.agent / "src.txt").write_text("edited by the agent\n")
    proc = start(host, "cargo test --locked", agent=True, login=True)
    assert checks.finish(proc, data=b"y\n") == (b"edited by the agent\n", PROMPT + NOTE)
    assert host.profile.read_bytes() == host.profile_bytes
    row, = starts("mini")
    assert row["argv"] == ["cargo", "test", "--locked"] and not row["marker"] and not starts("studio")
    event, = checks.entries(host)
    assert event["kind"] == "check" and event["execution_id"] == "mini-id" and event["outcome"] == {"exit": 0}, event
    check, = checks.checks()
    assert check["labels"][pool.PARENT] == host.labels[pool.PARENT]
    assert check["labels"][pool.OP] == event["operation_id"]
    if make:
        # Without login startup the shell resolves make to the job
        # directory. The earlier login preference remains unchanged.
        # Without a limit of its own, a check has 2.4 seconds to find a slot.
        proc = start(host, "make test", agent=True, HERDR_POOL_COMMAND_TIMEOUT_MS="15000")
        assert checks.finish(proc, data=b"y\n") == (b"parser tests passed\n", PROMPT)
        assert len(checks.checks()) == 2 and checks.entries(host)[-1]["execution_id"] == "mini-id"
        assert (pool.root / "studio/precedence").read_text() == "local\n"
        print("installed Make verified the helper HOME and the latest agent edit")
    checks.idle(host)


def shells(host):
    home = pool.root / "studio"
    folder = home / ".cargo/bin"
    folder.mkdir(parents=True)
    script(folder / "tool-manager", r'''set -eu
test "${0##*/}" = cargo
test "$BASH_ENV" = "$HOME/existing.env"
test "$ZDOTDIR" = "$HOME/dots"
test -z "${HERDR_POOL_SHELL_DIR-}"
case "$PATH" in *.herdr-pool-checks-*) exit 85;; esac
echo "$0" >> "$HOME/selected"
printf 'native cargo %s\n' "$*"''')
    (folder / "cargo").symlink_to("tool-manager")
    dots = home / "dots"
    dots.mkdir()
    initial = "" if sys.platform == "darwin" else 'export PATH="$SESSION_PATH"\n'
    prepend = 'export PATH="$HOME/.cargo/bin:$PATH"\n'
    existing = home / "existing.env"
    profiles = {
        host.profile: initial + 'echo profile >> "$HOME/startup"\n' + prepend,
        existing: 'echo env >> "$HOME/startup"\n' + 'if ! shopt -q login_shell; then\n' + prepend + 'fi\n',
    }
    for name in ("zshenv", "zprofile", "zshrc", "zlogin"):
        text = '[[ $ZDOTDIR = "$HOME/dots" ]] || exit 87\necho ' + name + ' >> "$HOME/startup"\n'
        if name == "zshenv":
            text += 'if [[ ! -o login ]]; then\n' + prepend + 'fi\n'
        elif name == "zprofile":
            text += initial + prepend
        elif name == "zshrc":
            text += prepend
        profiles[dots / ("." + name)] = text
    for path, text in profiles.items():
        path.write_text(text)
    launch(host, "codex")
    startup, selected = home / "startup", home / "selected"
    blocked = home / "no-exec"
    blocked.touch(mode=0o600)
    original = dict(BASH_ENV=str(existing), ZDOTDIR=str(dots), PATH=host.path.split(":", 1)[1])
    command = "cargo test --locked"
    bash = "/bin/bash"
    zsh = shutil.which("zsh", path=pool.TOOLS)
    for shell in filter(None, (bash, zsh)):
        for login in (False, True):
            options = dict(shell=shell, login=login)
            expected = (["profile", "env"] if login else ["env"]) if shell == bash else (
                ["zshenv", "zprofile", "zlogin"] if login else ["zshenv"])
            startup.write_text("")
            before = counts()
            reference = checks.finish(start(host, command, **options, **original, SESSION_PATH=original["PATH"]))
            assert reference == (b"native cargo test --locked\n", b"")
            assert startup.read_text().splitlines() == expected
            assert selected.read_text().splitlines() == [str(folder / "cargo")]
            selected.unlink()
            startup.write_text("")
            out, err = checks.finish(start(host, 'echo "$PATH"; command -v cargo; ' + command, **options))
            path, selected_tool, content = out.splitlines()
            assert path.split(b":").count(os.fsencode(host.commands)) == 1, path
            assert selected_tool == os.fsencode(host.commands / "cargo") and content == b"current" and err == NOTE, (out, err)
            assert startup.read_text().splitlines() == expected and not selected.exists()
            assert len(starts("mini")) == before[2] + 1 and starts("mini")[-1]["argv"] == shlex.split(command)
            before = counts()
            startup.write_text("")
            assert checks.finish(start(host, command, **options, HERDR_POOL_HC=str(blocked))) == reference
            assert selected.read_text().splitlines() == [str(folder / "cargo")]
            assert startup.read_text().splitlines() == expected and counts() == before
            selected.unlink()
            print("helper and native symlink verified", shell, "-lc" if login else "-c")
    if zsh:
        # A session snapshot can restore PATH *after* normal login startup.
        startup.write_text("")
        save = r"""printf 'export PATH=%q\n' "$PATH" > "$HOME/saved" """
        checks.finish(start(host, save, shell=zsh, login=True, interactive=True, TERM="dumb"))
        assert startup.read_text().splitlines() == ["zshenv", "zprofile", "zshrc", "zlogin"]
        before = counts()
        replay = '. "$HOME/saved"; eval "cargo test --locked"'
        assert checks.finish(start(host, replay, shell=zsh, login=True)) == (b"current\n", NOTE)
        assert len(starts("mini")) == before[2] + 1 and not selected.exists()
        assert checks.finish(start(host, replay, shell=zsh, login=True, RUSTFLAGS="-Dwarnings")) == reference
        assert selected.read_text().splitlines() == [str(folder / "cargo")]
        selected.unlink()
    else:
        print("zsh unavailable. Skipped zsh and saved interactive PATH checks")
    with pool.state() as s:
        pool.policy(s, "mini")["paused"] = True
    result = checks.finish(start(host, command, login=True))
    assert result == reference, (result, reference, checks.entries(host)[-1])
    assert selected.read_text().splitlines() == [str(folder / "cargo")]
    assert checks.entries(host)[-1]["execution_id"] == "studio-id"
    assert all(path.read_text() == text for path, text in profiles.items())
    assert not starts("studio")
    checks.idle(host)
    remove(host)


def stub(host):
    # Simulate the launcher taking precedence after a positive probe.
    # Both automatic trust and the supervisor must check again.
    checks.apple_stub()
    launch(host, "claude")
    assert checks.finish(start(host, "cargo test --locked")) == (b"current\n", NOTE)
    assert {"trust", "stage"} <= set(pool.snapshot()["stub_calls"])
    assert not any((pool.root / n / "started-stub").exists() for n in ("mini", "studio"))
    assert not json.loads((pool.root / "studio/.claude.json").read_text())["projects"]
    assert len(starts("studio")) == 1 and not starts("mini") and not checks.checks()
    assert checks.entries(host)[-1]["reason"] == "missing_python"
    checks.idle(host)


def shadow(host):
    home = pool.root / "studio"
    folder = home / ".cargo/bin"
    folder.mkdir(parents=True)
    script(folder / "cargo", 'echo local >> "$HOME/selected"; echo installed-cargo')
    original = 'export PATH="$HOME/.cargo/bin:$SESSION_PATH"\n'
    (home / ".profile").write_text(original)
    launch(host, "codex")
    before = counts()
    diag = "herdr-pool doctor --checks"
    command = diag + "; cargo test --locked"
    session = dict(SESSION_PATH=host.path)
    out, err = checks.finish(start(host, command, shell="/bin/sh", login=True, **session))
    assert not err and b"cargo  local. The shell finds another executable first" in out, (out, err)
    assert out.endswith(b"installed-cargo\n") and (home / "selected").read_text() == "local\n"
    # Aliases and functions win even when the job directory is first.
    host.profile.write_text(original + 'cargo() { echo function; }\n')
    assert checks.finish(start(host, "cargo test --locked", login=True, **session)) == (b"function\n", b"")
    host.profile.write_text(original + "shopt -s expand_aliases\nalias cargo='echo alias'\n")
    assert checks.finish(start(host, "cargo test --locked", login=True, **session)) == (b"alias test --locked\n", b"")
    # A full replacement of PATH is deliberate. Do not insert anything.
    host.profile.write_text('export PATH="$HOME/.cargo/bin:$PLAIN"\n')
    out, err = checks.finish(start(host, command, login=True, PLAIN=host.path.split(":", 1)[1]))
    assert b"cargo  local. The shell removed the job directory from PATH" in out and not err, (out, err)
    assert (home / "selected").read_text() == "local\nlocal\n"
    cached = shlex.quote(str(host.commands / "cargo")) + " test --locked"
    assert checks.finish(start(host, cached, login=True, PLAIN=host.path.split(":", 1)[1])) == (b"installed-cargo\n", b"")
    assert (home / "selected").read_text() == "local\n" * 3
    assert counts() == before and not checks.entries(host)
    # A user-supplied startup setting can replace the temporary hook.
    # Honor it even if the command still finds the job link first.
    other = home / "other.env"
    other.write_text('echo custom >> "$HOME/startup"\n')
    out, err = checks.finish(start(host, command, BASH_ENV=str(other)))
    assert err == NOTE and b"cargo  local. Custom shell startup settings" in out, (out, err)
    assert (home / "startup").read_text() == "custom\n"
    assert counts() == (*before[:3], 1)
    zsh = shutil.which("zsh", path=pool.TOOLS)
    if zsh:
        # With no prior ZDOTDIR, its absence is visible to .zshenv.
        # If that file redirects startup, let zsh read the new profile.
        (home / ".zshenv").write_text('[[ -z ${ZDOTDIR+x} ]] || exit 87\nexport ZDOTDIR="$HOME/dots"\n')
        (home / "dots").mkdir()
        (home / "dots/.zprofile").write_text(original)
        out, err = checks.finish(start(host, command, shell=zsh, login=True, **session))
        assert not err and b"cargo  local. The shell finds another executable first" in out, (out, err)
        assert (home / "selected").read_text() == "local\n" * 4
        assert counts() == (*before[:3], 1)
    remove(host)


def discovery(host):
    launch(host, "codex")
    home = pool.root / "studio"
    folder = home / ".cargo/bin"
    folder.mkdir(parents=True)
    script(folder / "tool-manager", 'printf "%s %s\\n" "$0" "$*" >> "$HOME/selected"')
    (folder / "cargo").symlink_to("tool-manager")
    host.profile.write_text(host.profile_bytes.decode() + 'export PATH="$HOME/.cargo/bin:$PATH"\n')
    fake = home / "disconnected"
    command = "cargo test --locked"
    before = counts()
    for read in (False, True):
        body = 'echo start >> "$HOME/transport"\n'
        if read:
            body += 'IFS= read -r line && echo read >> "$HOME/transport"\n'
        script(fake, body + 'echo "connect: Operation not permitted" >&2\nexit 1')
        out, err = checks.finish(start(host, command, login=True, HERDR_POOL_HC=str(fake)), 1)
        assert not out and b"check never ran" in err and b"sandbox may be blocking hc" in err, err
        assert b"normal approval" in err and b"Operation not permitted" not in err, err
        direct = err.decode().splitlines()[-1]
        assert ".cargo/bin/cargo" in direct and "tool-manager" not in direct and str(home) not in direct
        assert counts() == before and not (home / "selected").exists()
    assert (home / "transport").read_text() == "start\nstart\nread\n"
    script(fake, 'IFS= read -r line\ncat >/dev/null')
    out, err = checks.finish(start(host, command, login=True, HERDR_POOL_HC=str(fake),
                                    HERDR_POOL_COMMAND_TIMEOUT_MS="900"), 1)
    assert not out and b"deadline" in err and b"run directly" not in err, err
    assert b"contacting hc" in err and b"no slot" not in err, err
    assert counts() == before and not (home / "selected").exists()
    assert checks.finish(start(host, direct, login=True)) == (b"", b"")
    assert (home / "selected").read_text() == str(folder / "cargo") + " test --locked\n"
    assert counts() == before and not checks.entries(host)


def environment(host):
    launch(host, "codex", "Review the parser")
    cache = dict(NODE_DISABLE_COMPILE_CACHE="1", npm_config_cache="/tmp/npm-cache", YARN_CACHE_FOLDER="/tmp/yarn")
    for command, unrelated in (("cargo test --locked", dict(NODE_OPTIONS="--no-warnings")),
                               ("pytest -q", dict(NODE_OPTIONS="--no-warnings", RUSTFLAGS="-Dwarnings")),
                               ("npm run lint", dict(RUSTFLAGS="-Dwarnings"))):
        assert checks.finish(start(host, command, **cache, **unrelated)) == (b"current\n", NOTE)
        assert starts("mini")[-1]["argv"] == shlex.split(command)
    before = counts()
    assert before[1:] == (3, 3, 0), before
    for command, override in (("cargo test --locked", dict(RUSTFLAGS="-Dwarnings")),
                              ("npm run lint", dict(NODE_OPTIONS="--no-warnings"))):
        assert checks.finish(start(host, command, **cache, **override)) == (b"current\n", NOTE)
        assert starts("studio")[-1]["argv"] == shlex.split(command)
    assert counts() == (*before[:3], 2)
    view = pool.cli("status", "--json")
    assert "-Dwarnings" not in view and "--no-warnings" not in view
    task, = json.loads(view)["tasks"]
    local = [r for r in task["activity"] if r["kind"] == "fallback"]
    assert len(local) == 2, local
    for row in local:
        assert row["reason"] == "environment" and row["execution_id"] == "studio-id"
        assert row["outcome"] == {"exit": 0}
    assert "local environment override" in pool.cli("panel", "--once")
    checks.idle(host)


def native(host):
    launch(host, "codex", "Review the parser")
    before = counts()
    home = pool.root / "studio"
    outside = home / "other"
    outside.mkdir()
    assert checks.finish(start(host, "cargo check", HOME=str(outside))) == (b"current\n", NOTE)
    assert len(starts("studio/other")) == 1 and counts() == before
    inner = host.agent / "inner"
    inner.mkdir()
    (inner / ".git").mkdir()
    cases = [
        ("cargo test --locked", dict(RUSTFLAGS="-Dwarnings")),
        ("npm test", dict(NODE_OPTIONS="--no-warnings")),
        ("cargo test", dict(cwd=outside)),
        ("go test ./...", dict(cwd=inner)),
        ("npm test --watch", {}),
        ("cargo test --config '../private.toml'", {}),
        ("pytest --pdb", {}),
        ("npm run login", {}),
        ("npm test -- --token=synthetic", {}),
        ("tsc --watch", {}),
        ("cargo check", dict(PATH=host.path + ":.")),
        ("pytest -q", dict(HC_TERMINAL_ID="")),
    ]
    for command, args in cases:
        out, err = checks.finish(start(host, command, **args))
        assert err == NOTE and starts("studio")[-1]["argv"] == shlex.split(command), (command, err)
    assert starts("studio")[0]["override"] == "-Dwarnings"
    master, slave = os.openpty()
    try:
        assert checks.finish(start(host, "cargo check", stdin=slave)) == (b"current\n", NOTE)
    finally:
        os.close(slave)
        os.close(master)
    (home / "read").touch()
    data = b"input from an agent\n\x00\xff"
    proc = start(host, "pytest -q", stdin=subprocess.PIPE)
    assert checks.finish(proc, data=data) == (data + b"current\n", NOTE)
    proc = start(host, "npm test < src.txt")
    assert checks.finish(proc) == (b"current\ncurrent\n", NOTE)
    # A missing execute bit on the original is not an hc permission
    # failure. Do not send a request or find another copy on the helper.
    (pool.root / "bin/cargo").chmod(0o600)
    proc = start(host, "cargo test", PATH=str(host.commands) + ":" + str(pool.root / "bin"))
    out, err = checks.finish(proc, 126)
    assert not out and b"ermission denied" in err, err
    assert counts() == (*before[:3], len(cases) + 3), counts()
    assert not checks.entries(host)


def sandbox(host):
    launch(host, "codex", "Review the parser")
    before = counts()
    home = pool.root / "studio"
    blocked = home / "no-exec"
    blocked.touch(mode=0o600)
    (home / "code").write_text("37")
    sub = host.agent / "parser tests"
    sub.mkdir()
    data = b"uncommitted edit\n\x00\xff"
    (sub / "src.txt").write_bytes(data)
    # No shared temp folder or hc connection is needed to report.
    env = dict(HERDR_POOL_HC=str(blocked), TMPDIR=str(sub / "no-access"))
    command = "cargo test --locked -q"
    report = host.agent / (".herdr-pool-activity-" + host.labels[pool.PARENT]) / "report.json"
    (home / "hold").write_text("1")
    proc = start(host, command, cwd=sub, agent=True, **env)
    proc.stdin.write(b"y\n")
    proc.stdin.flush()
    assert host.arrived[1].wait(4)
    running, = json.loads(report.read_text())
    assert running["outcome"] is None
    host.allow[1].set()
    assert checks.finish(proc, 37) == (data, PROMPT + NOTE)
    (home / "hold").unlink()
    assert counts() == (*before[:3], 1), counts()
    row, = starts("studio")
    assert row["argv"] == shlex.split(command) and row["cwd"] == str(sub) and row["marker"]
    assert row["path"] == host.path.split(":", 1)[1]
    saved, = json.loads(report.read_text())
    assert running["operation_id"] == saved["operation_id"]
    assert saved["outcome"] == {"exit": 37}
    assert not checks.entries(host), "attempted to write through hc"
    task, = json.loads(pool.cli("ls", "--all", "--json"))
    fallback, = [r for r in task["activity"] if r["kind"] == "fallback"]
    assert fallback["operation_id"] == saved["operation_id"] and fallback["state"] == "finished"
    assert fallback["host_id"] == fallback["execution_id"] == "studio-id"
    assert fallback["reason"] == "sandbox_blocked" and fallback["outcome"] == {"exit": 37}
    (home / "code").write_text(str(-signal.SIGTERM))
    proc = start(host, "exec " + command, cwd=sub, **env)
    assert checks.finish(proc, -signal.SIGTERM) == (data, NOTE)
    assert {"signal": signal.SIGTERM} in [row["outcome"] for row in json.loads(report.read_text())]
    (home / "code").write_text("37")
    # A denied report write cannot break the actual command or write
    # through a link in its place.
    report.rename(report.with_suffix(".old"))
    report.symlink_to(sub / "src.txt")
    assert checks.finish(start(host, command, cwd=sub, **env), 37) == (data, NOTE)
    assert counts() == (*before[:3], 3) and (sub / "src.txt").read_bytes() == data


def faults(host):
    launch(host, "claude", "Review the parser")
    command = "npm run lint"
    (pool.root / "mini/code").write_text("19")
    out, err = checks.finish(start(host, command, agent=True), 19, b"y\n")
    assert out == b"current\n" and err.startswith(PROMPT + NOTE) and b"workhorse" in err and b"19" in err, err
    assert len(starts("mini")) == len(checks.checks()) == 1 and not starts("studio")
    assert checks.entries(host)[-1]["outcome"] == {"exit": 19}
    (pool.root / "mini/code").unlink()
    with pool.state() as s:
        s["fault"] = "deny"
    out, err = checks.finish(start(host, command), 1)
    assert not out and b"permission denied" in err and b"sandbox" not in err, err
    assert checks.entries(host)[-1]["reason"] == "denied" and len(starts("mini")) == 1 and not starts("studio")
    # The helper did start but the caller has neither its reply nor a
    # visible terminal. It must not be replayed anywhere.
    with pool.state() as s:
        s["fault"] = "hidden"
    out, err = checks.finish(start(host, command), 1)
    assert not out and b"outcome unknown" in err and b"sandbox" not in err and b"run directly" not in err, err
    assert checks.entries(host)[-1]["reason"] == "lost_reply"
    address, proc = list(host.installs.items())[-1]
    assert proc.wait(timeout=4) == 0
    assert len(starts("mini")) == len(checks.checks()) == 2 and not starts("studio")
    with pool.state() as s:
        s["terminals"][address].update(state="exited", exit_code=0, hidden=False)
    pool.cli("gc", tree=True)
    checks.idle(host)


def rules(host):
    launch(host, "codex", "Run tests")
    rules = host.agent / ".herdr-pool.shared.toml"
    rules.write_text('local_commands = ["pytest"]\n')
    assert checks.finish(start(host, "pytest -q")) == (b"current\n", NOTE)
    assert checks.entries(host)[-1]["reason"] == "local_only"
    rules.write_text("local_only = true\n")
    assert checks.finish(start(host, "npm test")) == (b"current\n", NOTE)
    rules.unlink()
    assert checks.finish(start(host, "npm run build")) == (b"current\n", NOTE)
    output = host.agent / ".cache/app.js"
    assert output.read_text() == "built on studio"
    assert len(starts("studio")) == 3 and not checks.checks()
    output.unlink()
    rules.write_text('outputs = [".cache/app.js"]\n')
    assert checks.finish(start(host, "npm run build")) == (b"current\n", NOTE)
    assert output.read_text() == "built on mini"
    assert len(starts("studio")) == 3 and len(starts("mini")) == 1
    assert all(PREFIX not in r["path"] for r in starts("studio") + starts("mini"))
    checks.idle(host)


def saturation(host):
    launch(host, "codex", "Review the parser")
    deps = host.agent / "deps.lock"
    deps.write_text("changed after preparation\n")
    assert checks.finish(start(host, "cargo check")) == (b"current\n", NOTE)
    first, = checks.entries(host)
    assert first["kind"] == "fallback" and first["execution_id"] == "studio-id" and first["reason"] == "cold", first
    assert len(starts("studio")) == 1 and not starts("mini")
    assert len(pool.snapshot()["history"]) == 1
    assert pool.snapshot()["history"][first["operation_id"]][-1] == "finished"
    deps.write_text("v1\n")
    for number, name in enumerate(("mini", "studio")):
        (pool.root / name / "hold").write_text(str(number))
    helper = start(host, "cargo test")
    assert host.arrived[0].wait(7), checks.finish(helper)
    local = start(host, "npm test")
    assert host.arrived[1].wait(5), checks.finish(local)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert [r["kind"] for r in pool.reservations(pool.snapshot(), "studio").values()].count("job") == 1
    assert counts()[1:] == (1, 1, 2)
    began = time.monotonic()
    proc = start(host, "pytest -q", HERDR_POOL_COMMAND_TIMEOUT_MS="4000")
    out, err = checks.finish(proc, 1)
    elapsed = time.monotonic() - began
    assert elapsed < 4.3 and host.queued.is_set(), (elapsed, err)
    assert not out and b"check never ran" in err and b"deadline" in err, err
    assert counts()[1:] == (1, 1, 2)
    event = checks.entries(host)[-1]
    assert event["state"] == "never_started" and event["reason"] == "timed_out" and event["execution_id"] is None
    host.allow[0].set()
    host.allow[1].set()
    assert checks.finish(helper) == checks.finish(local) == (b"current\n", NOTE)
    checks.idle(host)
    print(f"cold fallback reserved, both slots full, 4000 ms budget stopped at {elapsed:.3f}s with zero launches")


def nested(host):
    launch(host, "codex", "Run tests")
    out, err = checks.finish(start(host, "herdr-pool test --on local --shards 1 --no-setup --json -- cargo test"))
    data = json.loads(out)
    assert data["passed"] and len(data["shards"]) == 1, (data, err)
    assert not checks.entries(host) and not checks.checks()
    lane, = [r for r in pool.snapshot()["runs"] if r["labels"].get(pool.KIND) == "shard"]
    assert PREFIX not in lane["env"]["PATH"] and lane["labels"][pool.OP] != host.labels[pool.OP]
    assert len(starts("studio")) == 1 and starts("studio")[0]["argv"] == ["cargo", "test"]


def remove(host):
    pool.cli("rm", "--force", host.labels[pool.JOB], tree=True)
    assert not host.commands.exists()
    assert pool.snapshot()["docs"]["studio"]["hpjob-" + pool.document_id(host.labels[pool.OP])]["value"] is None


def agents(host):
    text = "Check parser behavior"
    original = pool.cfg.read_text()
    pool.cfg.write_text(original.replace("trust=true", "trust=false"))
    assert launch(host, "--raw", "codex", text) == ["codex", "--no-daemon", text]
    remove(host)
    pool.cfg.write_text(original)
    raw = launch(host, "--raw", "codex", "--no-daemon", text)
    assert raw == codex(host, text)
    assert checks.finish(start(host, "go test ./...", agent=True), data=b"y\n") == (b"current\n", PROMPT + NOTE)
    remove(host)
    argv = launch(host, "reviewer", text, parent=True)
    assert len(argv) == 2 and argv[0] == "reviewer" and argv[1].startswith(text + "\n\n[herdr-pool]")
    assert "hc send laptop/t9" in argv[1] and "hp exec" in argv[1]
    assert host.params["caller"] == "t9" and host.job["reports_to"] == "laptop/t9"
    profile = json.loads((pool.root / "studio/.claude.json").read_text())
    project, = profile["projects"].values()
    assert project["hasTrustDialogAccepted"] and profile["unrelated"] == "unchanged"
    assert not (pool.root / "mini/.claude.json").exists()
    remove(host)
    pool.cfg.write_text(pool.cfg.read_text().replace("[defaults]", '[defaults]\nagents=["custom"]'))
    with pool.state() as s:
        pool.policy(s, "studio")["agents"] = ["custom"]
    argv = launch(host, "custom", text)
    assert len(argv) == 2 and argv[0] == "custom" and argv[1].startswith(text)
    assert checks.finish(start(host, "tsc --noEmit", agent=True), data=b"y\n") == (b"current\n", PROMPT + NOTE)
    assert len(starts("mini")) == 2 and not starts("studio")
    remove(host)


def lifecycle(host):
    # The worker is an uncounted terminal and never watches the helper
    # after its slot has been released. Interactive idle keeps the links.
    launch(host, "codex", "Check parser behavior", watch=True)
    assert host.commands.is_dir()
    assert not pool.reservations(pool.snapshot(), "mini")
    assert [r["kind"] for r in pool.reservations(pool.snapshot(), "studio").values()] == ["agent"]
    neighbor = host.commands.with_name(host.commands.name + "-user")
    neighbor.mkdir()
    with pool.state() as s:
        s["terminals"][host.job["address"]].update(state="exited", exit_code=0)
        s.pop("watch")
    host.allow[2].set()
    assert prepare.joined(host, host.labels)["outcome"] == "success"
    assert not host.commands.exists() and neighbor.is_dir()
    pool.cli("gc", tree=True)
    # An early preparation veto must not skip the job lifetime cleanup.
    host.arrived[2].clear()
    host.allow[2].clear()
    with pool.state() as s:
        s["missing"] = "python3"
    launch(host, "codex", watch=True)
    assert (host.commands / ".bash_env").is_file() and (host.commands / ".zprofile").is_file()
    with pool.state() as s:
        s["terminals"][host.job["address"]].update(state="exited", exit_code=0)
        s.pop("watch")
        s.pop("missing")
    host.allow[2].set()
    assert prepare.joined(host, host.labels)["reason"] == "missing_python"
    assert not host.commands.exists() and neighbor.is_dir()
    pool.cli("gc", tree=True)
    launch(host, "codex")
    with pool.state() as s:
        s["terminals"][host.job["address"]].update(state="exited", exit_code=0)
    pool.cli("gc", "--force", tree=True)
    assert not host.commands.exists() and neighbor.is_dir()
    assert pool.snapshot()["docs"]["studio"]["hpjob-" + pool.document_id(host.labels[pool.OP])]["value"] is None
    before = set(neighbor.parent.iterdir())
    pool.cli("run", "--no-setup", "codex", case="rejected", tree=True, expected=1)
    assert set(neighbor.parent.iterdir()) == before


def laptop(host):
    with pool.state() as s:
        pool.policy(s, "local").update(agents=["codex"], lend_compute=True, helpers=["mini-id"])
        pool.policy(s, "studio").update(agents=[])
    pool.env["PATH"] = str(pool.root / "bin") + ":" + pool.TOOLS
    original = pool.env["PATH"]
    flags = ["--model", "local-model", "--ask-for-approval", "on-request"]
    assert launch(host, "codex", *flags, source="local") == codex(host, *flags)
    assert host.path.split(":", 1)[1] == original
    assert checks.finish(start(host, "pytest -q", agent=True), data=b"y\n") == (b"current\n", PROMPT + NOTE)
    assert len(starts("mini")) == 1 and not starts("local")
    pool.cli("rm", "--force", host.labels[pool.JOB], tree=True)
    assert not host.commands.exists()
    # No approved helper, no wrapper interception.
    with pool.state() as s:
        pool.policy(s, "local")["helpers"] = []
    pool.cli("run", "codex", "Review the parser", tree=True)
    last = pool.snapshot()["runs"][-1]
    assert last["env"]["PATH"] == original and "hp exec" not in last["argv"][-1]


def fixture(binary, scenario):
    def run(host):
        setup(host)
        scenario(host)
    checks.fixture(binary, run)


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        pool.root = Path(os.environ["FIXTURE"])
        pool.rpc = rpc
        pool.connect()
    elif sys.argv[1] == "tool":
        tool()
    else:
        fixture(Path(sys.argv[1]).resolve(), globals()[sys.argv[2]])
