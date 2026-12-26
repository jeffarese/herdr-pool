#!/usr/bin/env python3
"""cargo build --locked && python3 tests/exec.py [agents|fallback|streams|pipes|paths|recovery|placement]

Real hc cores, disposable homes, no ssh. Before running the second agent,
the laptop has no route to mini. Only studio does. Neither agent is real.
"""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import select
import shlex
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
POOL = Path(os.environ.get("HERDR_POOL_BIN", ROOT / "target/debug/herdr-pool")).resolve()
HC = Path(shutil.which("herdr-core") or Path.home() / ".local/bin/herdr-core").resolve()
assert POOL.is_file() and HC.is_file(), "build herdr-pool and install herdr-core first"

AGENT = r"""#!/bin/sh
set -eu
if [ "$1" = login ]; then
  if [ -e "$HOME/signed-in" ]; then echo "Logged in using ChatGPT"; exit 0; fi
  echo "Not logged in"; exit 1
fi
test -e "$HOME/signed-in"
echo "agent $(basename "$HOME")"
# Simulate the launch handoff in this real leased agent checkout. The caller
# used run --no-setup so the launcher did not already install dependencies.
root=$(pwd -P)
key=$(basename "$(dirname "$root")")
export HERDR_POOL_REPO=$(printf '["%s","%s",["shop"]]' "$root" "$key")
export HERDR_POOL_AGENT_SETUP='["agent",true]'
if [ -e "$HOME/fallback" ]; then
  # A different worktree with inherited hints has no right to local setup.
  git init -q build/nested
  (cd build/nested && herdr-pool exec -- test ! -e build/setup)
  cd src
  herdr-pool exec --no-setup -- test ! -e ../build/setup
  HERDR_POOL_AGENT_SETUP='["agent",false]' herdr-pool exec -- test ! -e ../build/setup
  herdr-pool exec -- test -f ../build/setup
  herdr-pool exec -- test "$(cat ../build/setup)" = "$HC_SESSION"
  echo "installed once on $HC_SESSION"
  exit
fi
test ! -e build/setup
echo edit >> item
cd src
echo untracked > draft
test "$(unset HC_TERMINAL_ID HC_TERMINAL_SOCKET; herdr-pool exec --check)" = mini
herdr-pool exec -- sh check.sh
test ! -e ../build/setup
cat report
"""

CHECK = r"""#!/bin/sh
set -eu
test "$(basename "$HOME")" = mini
test ! -e "$HOME/signed-in"
test ! -e "$HOME/bin/codex"
test ! -e "$HOME/bin/herdr-pool"
grep -qx staged ../item
grep -qx dirty ../item
grep -qx edit ../item
grep -qx untracked draft
test "$(cat ../build/setup)" = "$HC_SESSION"
test "$(cat ../build/project)" = shop
echo "worker mini passed"
echo "report returned" > report
"""

# Relay one real hc line, losing the reply to terminal.run *after* launch.
# The other calls (including probes on their own lines) pass through.
DISCONNECT = r"""
import json, subprocess, sys
with subprocess.Popen(["hc", "connect"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as hc:
    for line in sys.stdin.buffer:
        hc.stdin.write(line)
        hc.stdin.flush()
        req = json.loads(line)
        for reply in hc.stdout:
            if json.loads(reply).get("id") == req["id"]:
                if req["method"] == "terminal.run":
                    sys.exit(0)
                sys.stdout.buffer.write(reply)
                sys.stdout.buffer.flush()
                break
"""


def script(path, body):
    path.write_text(body)
    path.chmod(0o700)


class Lab:
    def __init__(self, base, extra=()):
        self.base = base
        self.repo = base / "laptop/shop"
        self.repo.mkdir(parents=True)
        self.config = base / "laptop/.config/herdr-pool/config.toml"
        self.worker = base / "mini/.herdr-pool"
        self.env = {}
        for m in ("laptop", *extra, "studio", "mini"):
            home = base / m
            (home / "bin").mkdir(parents=True)
            (home / ".config/herdr-pool").mkdir(parents=True)
            (home / ".gitconfig").write_text("[user]\nname = Scratch\nemail = test@example.com\n")
            for name in ("herdr-core", "hc"):
                (home / "bin" / name).symlink_to(HC)
            if m != "mini":
                (home / "bin/herdr-pool").symlink_to(POOL)
                script(home / "bin/codex", AGENT)
            self.env[m] = dict(HOME=str(home), PATH=f"{home}/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                               SHELL=str(base / "login-shell"), LANG="en_US.UTF-8",
                               HC_SESSION=f"x{os.getpid()}{m[0]}")
        script(base / "login-shell", (ROOT / "docs/demo/bin/login-shell").read_text())
        self.run("git", "init", "-qb", "main")
        (self.repo / "src").mkdir()
        (self.repo / "src/check.sh").write_text(CHECK)
        (self.repo / ".gitignore").write_text("build/\n")
        (self.repo / ".herdr-pool.toml").write_text(
            'setup = "mkdir -p build && echo $HC_SESSION >>build/setup"\nsetup_when = ["deps.lock"]\n')
        (self.repo / "deps.lock").write_text("1")
        (self.repo / "item").write_text("start\n")
        self.run("git", "add", "-A")
        self.run("git", "commit", "-qm", "start")
        (self.repo / "item").write_text("staged\n")
        self.run("git", "add", "item")
        (self.repo / "item").write_text("staged\ndirty\n")
        self.index = (self.repo / ".git/index").read_bytes()
        self.key = "shop-" + self.run("git", "rev-parse", "HEAD").stdout.decode()[:7]

    def run(self, *args, host="laptop", code=0, extra=None, cwd=None):
        p = sp.run(args, cwd=cwd or self.repo, env={**self.env[host], **(extra or {})},
                   capture_output=True, timeout=45)
        assert p.returncode == code, (args, p.returncode, p.stdout[-500:], p.stderr[-1500:])
        return p

    def add(self, source, dest):
        via = shlex.join(["env", "-i", *(f"{k}={v}" for k, v in self.env[dest].items()), "sh", "-c"])
        self.run("hc", "machine", "add", "--via", via, "--name", dest, "--session",
                 self.env[dest]["HC_SESSION"], host=source)
        self.run("hc", "exec", "--on", dest, "--", "true", host=source)

    def clean(self):
        assert self.run("herdr-pool", "ls", "--all", "--json").stdout.strip() == b"[]"
        assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
        assert (self.repo / ".git/index").read_bytes() == self.index
        assert not list((self.worker / "tmp").glob("*")), "worker retained output or a bundle"
        for mirror in (self.worker / "repos").glob("*.git"):
            assert not self.run("git", "-C", mirror, "for-each-ref", "refs/herdr-pool").stdout
        sessions = json.loads(self.run("hc", "ls", "--all", "--json", host="mini").stdout)
        assert not sessions["terminals"], sessions

    def stop(self):
        # Stop the dialing cores first, or they would restart their workers.
        failures = []
        for m in self.env:
            try:
                sp.run(["hc", "server", "stop"], env=self.env[m], cwd=self.base, timeout=15,
                       check=True, stdout=sp.DEVNULL)
            except sp.SubprocessError as e:
                failures.append((m, e))
        assert not failures, failures

    def agents(self):
        self.add("laptop", "studio")
        self.add("studio", "mini")
        hosts = json.loads(self.run("hc", "machine", "ls").stdout)["machines"]
        assert [m["name"] for m in hosts] == ["studio"]
        (self.base / "studio/signed-in").touch()
        # A mirror has a different origin and folder. Only the original
        # project name selects the signed-in host's setup override.
        project = '[repo.shop]\nsetup = "mkdir -p build && echo $HC_SESSION >>build/setup && echo shop >build/project"\n'
        (self.base / "studio/.config/herdr-pool/config.toml").write_text(project)
        self.config.write_text("[defaults]\nlocal = false\n" + project)
        for host in ("studio", "laptop"):
            if host == "laptop":
                (self.base / "studio/signed-in").rename(self.base / "laptop/signed-in")
                self.add("laptop", "mini")
                self.config.write_text("[machine.studio]\ndisabled = true\n[machine.mini]\nmax_agents = 0\n" + project)
            self.run("herdr-pool", "run", "--name", "agent", "--no-setup", "codex", "Check the current edits")
            status = self.run("herdr-pool", "wait", "agent", "--timeout", "30").stdout
            address = "studio/agent" if host == "studio" else "agent"
            output = self.run("hc", "read", address).stdout.decode()
            assert b"exited (0)" in status and f"agent {host}" in output, (status, output)
            assert "worker mini passed" in output and "report returned" in output, output
            self.run("herdr-pool", "rm", "--force", "agent")
            setup = (self.worker / "trees" / self.key / "1/build/setup").read_text()
            assert setup == self.env["mini"]["HC_SESSION"] + "\n", setup
            self.clean()
            print(f"ok  {host} signed in, mini ({setup.strip()}) installed once and returned the report from src/", flush=True)
        self.run("herdr-pool", "repos", "rm", "--on", "mini")
        self.run("hc", "machine", "rm", "studio")
        self.config.write_text("")

    def fallback(self):
        (self.base / "laptop/signed-in").touch()
        (self.base / "laptop/fallback").touch()
        (self.base / "mini/blocked").write_text("cannot create a mirror here")
        for reason in ('root = "~/blocked"', "disabled = true"):
            self.config.write_text("[machine.studio]\ndisabled = true\n[machine.mini]\nmax_agents = 0\n" + reason)
            self.run("herdr-pool", "run", "--name", "agent", "--no-setup", "codex", "Build the shop")
            status = self.run("herdr-pool", "wait", "agent", "--timeout", "30").stdout
            output = self.run("hc", "read", "agent").stdout.decode()
            assert b"exited (0)" in status, (status, output)
            assert "installed once on " + self.env["laptop"]["HC_SESSION"] in output, output
            assert ("could not prepare" in output) == reason.startswith("root"), output
            self.run("herdr-pool", "rm", "--purge", "--force", "agent")
            self.clean()
        self.config.write_text("[machine.studio]\ndisabled = true\n")
        print("ok  deferred setup once after pre-launch failure or no worker, skip and nested repository", flush=True)

    def streams(self):
        # No origin fetch or caller environment is needed even on cold start.
        marker = "synthetic-only"
        self.run("git", "remote", "add", "origin", f"https://{marker}@example.invalid/shop/cart.git")
        p = self.run("herdr-pool", "exec", "--no-setup", "--", "sh", "-ec",
                     'test -z "$TEST_ACCOUNT"; test -z "$(git remote)"; echo "$HERDR_POOL_REPO"',
                     extra={"TEST_ACCOUNT": marker})
        assert marker.encode() not in p.stdout + p.stderr and b"shop-cart" in p.stdout, p
        self.run("git", "remote", "remove", "origin")
        # A fresh working directory has no Git entry until the build writes
        # its first file. It must still be the command's cwd on the worker.
        empty = self.repo / "src/new output"
        empty.mkdir()
        self.run("herdr-pool", "exec", "--", "sh", "-ec",
                 'test "$(basename "$HOME")" = mini; echo generated > result', cwd=empty)
        assert (empty / "result").read_text() == "generated\n"
        arg = "space ' $HOME ; $(false)\n--literal"
        p = self.run("herdr-pool", "exec", "--", "sh", "-c",
                     'test "$#" = 2 && test -z "$2" || exit 1; printf "%s" "$1"; echo error >&2; '
                     'echo written > failed.txt; echo ignored > build/cache; exit 37', "test", arg, "", code=37)
        assert p.stdout == arg.encode() and p.stderr == b"error\n", p
        assert (self.repo / "failed.txt").read_text() == "written\n"
        assert not (self.repo / "build").exists()
        p = self.run("herdr-pool", "exec", "--", "sh", "-ec",
                     'test -f build/cache; test "$(cat build/setup)" = "$HC_SESSION"; '
                     'head -c 9000123 /dev/zero; head -c 8500321 /dev/zero >&2; printf end; printf done >&2')
        assert p.stdout == bytes(9000123) + b"end", len(p.stdout)
        assert p.stderr == bytes(8500321) + b"done", len(p.stderr)
        settings = self.repo / ".herdr-pool.toml"
        original = settings.read_text()
        settings.write_text('setup = "echo setup-failed >&2 && exit 7"\n')
        p = self.run("herdr-pool", "exec", "--", "touch", "never", code=1)
        assert b"setup-failed" in p.stderr and not (self.repo / "never").exists()
        settings.write_text(original)
        self.run("herdr-pool", "exec", "--", "sh", "-c", "kill -TERM $$", code=143)
        self.clean()
        print("ok  exact argv, exit 37, failed command edits, warm cache, >8 MB per stream", flush=True)

    @contextmanager
    def blocked(self, body, *, stderr=sp.PIPE):
        # A FIFO makes the test deterministic. The child cannot finish until
        # its caller sees live output and releases it or sends a signal.
        gate = self.base / "mini/gate"
        gate.unlink(missing_ok=True)
        os.mkfifo(gate)
        with sp.Popen(["herdr-pool", "exec", "--", "sh", "-ec", 'echo ready; ' + body],
                      env=self.env["laptop"], cwd=self.repo, stdout=sp.PIPE, stderr=stderr, bufsize=0) as p:
            try:
                assert select.select([p.stdout], [], [], 20)[0], "no live output"
                assert p.stdout.readline() == b"ready\n", "missing worker readiness line"
                yield p
            finally:
                if p.returncode is None:
                    p.terminate()
                    p.communicate(timeout=15)

    def pipes(self):
        def branches():
            return set(self.run("git", "for-each-ref", "--format=%(refname)", "refs/heads/pool/exec-*").stdout.splitlines())

        for stream in ("stdout", "stderr"):
            for close in (False, True):
                before = branches()
                out = "" if stream == "stdout" else " >&2"
                body = ('echo once >> "$HOME/starts"; echo partial > interrupted; '
                        'head -c 500000 /dev/zero' + out + '; exec cat "$HOME/gate"')
                with self.blocked(body) as p:
                    pipe = getattr(p, stream)
                    assert select.select([pipe], [], [], 10)[0], "no command output"
                    if close:
                        pipe.close()
                    else:
                        p.terminate()
                    # Do not drain even stderr until exec has stopped the
                    # worker and exited. A blocking write would hang here.
                    assert p.wait(timeout=5) == (141 if close else 130), (stream, close, p.returncode)
                starts = self.base / "mini/starts"
                assert starts.read_text() == "once\n" and not (self.base / "laptop/starts").exists()
                starts.unlink()
                assert not (self.repo / "interrupted").exists()
                branch, = branches() - before
                assert self.run("git", "show", branch.decode() + ":interrupted").stdout == b"partial\n"
                self.clean()
        # A reader like head can exit after the first line of an otherwise
        # silent command. Detect the hangup even with no further writes.
        with self.blocked('exec cat "$HOME/gate"') as p:
            p.stdout.close()
            assert p.wait(timeout=5) == 141
        self.clean()
        # A slow stdout reader can see stderr first and resume without
        # losing a byte. bufsize=0 keeps readline from reading ahead.
        with self.blocked('head -c 500000 /dev/zero; echo diagnostic >&2; cat "$HOME/gate"; exit 23') as p:
            assert select.select([p.stderr], [], [], 5)[0] and p.stderr.readline() == b"diagnostic\n"
            (self.base / "mini/gate").write_text("end\n")
            out, err = p.communicate(timeout=15)
            assert p.returncode == 23 and out == bytes(500000) + b"end\n" and not err, (p.returncode, len(out), err)
        self.clean()
        # 2>&1 shares the same limited buffer, including for the final
        # interruption notice. The parent still has not drained either fd.
        both = 'head -c 500000 /dev/zero; head -c 500000 /dev/zero >&2; exec cat "$HOME/gate"'
        with self.blocked(both, stderr=sp.STDOUT) as p:
            assert select.select([p.stdout], [], [], 10)[0]
            p.terminate()
            assert p.wait(timeout=5) == 130
        self.clean()
        print("ok  full and closed stdout/stderr stop the worker once without draining", flush=True)

    def paths(self):
        exclude = self.repo / ".git/info/exclude"
        original = exclude.read_text()
        for ignored in (False, True):
            notes = self.repo / ("hidden" if ignored else "visible")
            notes.mkdir()
            (notes / "old").write_text("original\n")
            if ignored:
                exclude.write_text(original + "\nhidden/new\n")
            body = (f'rm {notes.name}/old; rmdir {notes.name}; echo worker > {notes.name}; '
                    'cat "$HOME/gate" > independent')
            with self.blocked(body) as p:
                (notes / "new").write_text("caller\n")
                (self.base / "mini/gate").write_text(notes.name + "\n")
                _, err = p.communicate(timeout=20)
                assert p.returncode == 0 and b"concurrent edits" in err, err
                branch = re.search(rb"pool/exec-[0-9a-f]+", err)[0].decode()
                assert self.run("git", "show", f"{branch}:{notes.name}").stdout == b"worker\n"
                assert (notes / "old").read_text() == "original\n"
                assert (notes / "new").read_text() == "caller\n"
                assert (self.repo / "independent").read_text() == notes.name + "\n"
            self.clean()
        exclude.write_text(original + "\nprivate\n")
        (self.repo / "private").write_text("local only\n")
        p = self.run("herdr-pool", "exec", "--", "sh", "-ec",
                     "echo worker > private; echo safe > independent; exit 23", code=23)
        assert b"concurrent edits" in p.stderr and b"private" in p.stderr, p
        branch = re.search(rb"pool/exec-[0-9a-f]+", p.stderr)[0].decode()
        assert self.run("git", "show", f"{branch}:private").stdout == b"worker\n"
        assert (self.repo / "private").read_text() == "local only\n"
        assert (self.repo / "independent").read_text() == "safe\n"
        exclude.write_text(original)
        self.clean()
        print("ok  directory replacements and ignored collisions preserve local paths and return safe files", flush=True)

    def recovery(self):
        with self.blocked('cat "$HOME/gate" > item; echo safe > generated') as p:
            (self.repo / "item").write_text("concurrent edit\n")
            (self.base / "mini/gate").write_text("worker\n")
            _, err = p.communicate(timeout=20)
            assert p.returncode == 0 and b"concurrent edits" in err, err
            branch = re.search(rb"pool/exec-[0-9a-f]+", err)[0].decode()
            assert self.run("git", "show", f"{branch}:item").stdout == b"worker\n"
            assert (self.repo / "generated").read_text() == "safe\n"
            assert (self.repo / "item").read_text() == "concurrent edit\n"
        self.clean()
        print("ok  live output, concurrent edit saved, clean path applied and conflict recoverable", flush=True)
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.blocked('echo partial > interrupted; exec cat "$HOME/gate"') as p:
                p.send_signal(sig)
                _, err = p.communicate(timeout=15)
                assert p.returncode == 130 and b"interrupted" in err, (p.returncode, err)
                assert not (self.repo / "interrupted").exists() and b"changes saved" in err, err
            self.clean()
        print("ok  interrupt and termination stop the worker and keep partial changes off the caller", flush=True)
        settings = self.repo / ".herdr-pool.toml"
        original = settings.read_text()
        notice = self.base / "mini/notice"
        os.mkfifo(notice)
        marker = os.open(notice, os.O_RDWR | os.O_NONBLOCK)
        try:
            settings.write_text('setup = "echo installing > $HOME/notice && cat $HOME/gate"\n')
            with sp.Popen(["herdr-pool", "exec", "--", "touch", "should-not-run"], env=self.env["laptop"],
                          cwd=self.repo, stdout=sp.PIPE, stderr=sp.PIPE) as p:
                try:
                    assert select.select([marker], [], [], 20)[0], "worker setup never started"
                    assert os.read(marker, 32) == b"installing\n"
                finally:
                    p.terminate()
                    _, err = p.communicate(timeout=15)
                assert p.returncode == 130 and b"interrupted" in err, (p.returncode, err)
                assert not (self.repo / "should-not-run").exists()
        finally:
            os.close(marker)
            settings.write_text(original)
        self.clean()
        print("ok  termination during worker setup leaves no terminal, job, output or pin", flush=True)
        proxy = self.base / "disconnect"
        script(proxy, f"#!{sys.executable}\n" + DISCONNECT)
        lost = self.run("herdr-pool", "exec", "--", "sh", "-c",
                        'echo once >> "$HOME/count"; echo result > lost.txt; echo output; echo diagnostics >&2',
                        code=1, extra={"HERDR_POOL_HC": str(proxy)})
        assert b"not retried" in lost.stderr, lost.stderr
        assert b"approval" not in lost.stderr and b"No command started" not in lost.stderr, lost.stderr
        job = re.search(rb"exec-[0-9a-f]+", lost.stderr)[0].decode()
        self.run("herdr-pool", "wait", job, "--timeout", "15")
        # Execute the printed recovery commands for both output files.
        logs = [shlex.split(line)[-1] for line in lost.stderr.decode().splitlines()
                if line.strip().startswith("herdr-pool cat ")]
        assert [self.run("herdr-pool", "cat", job, path).stdout for path in logs] == [b"output\n", b"diagnostics\n"]
        self.run("herdr-pool", "pull", job)
        assert self.run("git", "show", f"pool/{job}:lost.txt").stdout == b"result\n"
        assert (self.base / "mini/count").read_text() == "once\n"
        assert not (self.base / "laptop/count").exists()
        self.run("herdr-pool", "rm", job)
        self.clean()
        print("ok  dropped launch reply, exactly one execution and ordinary wait/pull/rm recovery", flush=True)

    def placement(self):
        assert self.run("herdr-pool", "exec", "--check").stdout == b"mini\n"
        self.clean()
        # A nested invocation must reuse the current slot without scheduling
        # again. Even a worker with no other route and local disabled succeeds.
        nested = self.base / "mini/bin/herdr-pool"
        nested.symlink_to(POOL)
        (self.base / "mini/.config/herdr-pool/config.toml").write_text("[defaults]\nlocal = false\n")
        try:
            p = self.run("herdr-pool", "exec", "--", "herdr-pool", "exec", "--", "sh", "-c", 'basename "$HOME"')
            assert p.stdout == b"mini\n", p
        finally:
            nested.unlink()
        # A core that reads requests but never replies. EOF stops it.
        stuck = self.base / "stuck"
        script(stuck, "#!/bin/sh\nwhile IFS= read -r line; do :; done\n")
        start = time.monotonic()
        p = self.run("herdr-pool", "exec", "--check", code=1, extra={"HERDR_POOL_HC": str(stuck)})
        assert time.monotonic() - start < 8 and b"timed out" in p.stderr, p
        for config in ('tags = ["test"]\ndisabled = true', 'tags = ["test"]\nmax_jobs = 0', 'tags = ["other"]'):
            self.config.write_text('[machine.local]\ntags = ["test"]\n[machine.mini]\n' + config)
            p = self.run("herdr-pool", "exec", "--needs", "test", "--", "pwd")
            assert Path(p.stdout.decode().strip()).samefile(self.repo)
        self.config.write_text("[defaults]\nlocal = false\n")
        # macOS hc can put /usr/bin first on the worker, so vary the caller.
        script(self.base / "laptop/bin/uname", '#!/bin/sh\necho "other architecture"\n')
        p = self.run("herdr-pool", "exec", "--", "true", code=1)
        assert b"architecture" in p.stderr and b"local disabled" in p.stderr, p
        (self.base / "laptop/bin/uname").unlink()
        self.run("hc", "machine", "rm", "mini")
        p = self.run("herdr-pool", "exec", "--", "true", code=1)
        assert b"local disabled" in p.stderr
        self.config.write_text("")
        self.run("herdr-pool", "exec", "--check", code=1)
        p = self.run("herdr-pool", "exec", "--", "herdr-pool", "exec", "--", "pwd")
        assert Path(p.stdout.decode().strip()).samefile(self.repo)
        self.clean()
        print("ok  exclusions, job limits, tags, architecture, no worker, local fallback, nested exec", flush=True)


def main():
    parts = sys.argv[1:] or ["agents", "fallback", "streams", "pipes", "paths", "recovery", "placement"]
    with tempfile.TemporaryDirectory(prefix="hpex.", dir="/tmp") as work:
        lab = Lab(Path(work))
        try:
            if "agents" in parts:
                lab.agents()
            else:
                lab.add("laptop", "mini")
            if "fallback" in parts:
                lab.fallback()
            if "streams" in parts:
                lab.streams()
            if "pipes" in parts:
                lab.pipes()
            if "paths" in parts:
                lab.paths()
            if "recovery" in parts:
                lab.recovery()
            if "placement" in parts:
                lab.placement()
        finally:
            lab.stop()


if __name__ == "__main__":
    main()
