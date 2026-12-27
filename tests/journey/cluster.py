"""Build three scratch homes. Only the hc transport differs between runs."""
import collections
import contextlib
import importlib.util
import json
import os
from pathlib import Path
import secrets
import select
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

from core import CAP, LINKS, NODES, Controller, Simulation

HERE = Path(__file__).resolve().parent
ACTOR = shlex.quote(sys.executable) + " -I -S " + shlex.quote(str(HERE / "actor.py"))
TOOLS = "/usr/bin:/bin:/usr/sbin:/sbin"
spec = importlib.util.spec_from_file_location("panel", HERE.parent / "panel.py")
panel = importlib.util.module_from_spec(spec)
spec.loader.exec_module(panel)


def script(path, body):
    path.write_text("#!/bin/sh\nset -eu\n" + body.strip() + "\n")
    path.chmod(0o700)


def load_tools(folder):
    """Fixed readings, including a busy laptop, without burning actual CPU."""
    if sys.platform == "darwin":
        script(folder / "sysctl", """
case "$2" in
  hw.ncpu) echo load >> "$HOME/probes"; echo 8;;
  vm.loadavg) echo "{ $(cat "$HOME/load") 0 0 }";;
  kern.memorystatus_level) echo 65;;
  hw.memsize) echo 17179869184;;
  machdep.cpu.brand_string) echo 'Apple M2';;
  *) exit 1;;
esac""")
    else:
        script(folder / "nproc", 'echo load >> "$HOME/probes"; echo 8')
        script(folder / "cut", """
case "$*" in *" /proc/loadavg") cat "$HOME/load";; *) exec /usr/bin/cut "$@";; esac""")
        script(folder / "awk", """
case "$*" in *" /proc/meminfo") echo "11166914970 17179869184";; *) exec /usr/bin/awk "$@";; esac""")


def install_agent(home, name):
    script(home / "bin" / name, r'''
case "$*" in
  --version) echo version >> "$HOME/probes"; echo "agent 1.0.0";;
  "login status")
    echo login >> "$HOME/probes"
    test -f "$HOME/signed-in" || { echo "Not logged in" >&2; exit 1; }
    echo "Logged in using an API key - $(cat "$HOME/signed-in")" >&2;;
  "auth status --json")
    echo login >> "$HOME/probes"
    test -f "$HOME/signed-in" || { echo '{"loggedIn":false}'; exit 1; }
    printf '{"loggedIn":true,"email":"%s@example.invalid"}\n' "$(cat "$HOME/signed-in")";;
  *) echo launch >> "$HOME/probes"
     exec ''' + ACTOR + ' agent ' + name + ' "$@";;\nesac')


def populate(home, pool, actual, marker, session, agents):
    folder = home / "bin"
    folder.mkdir()
    for path in (".config/herdr-core/templates", ".local/bin", ".state", "tmp"):
        (home / path).mkdir(parents=True, exist_ok=True)
    (home / "load").write_text("0.8\n")
    (home / "probes").touch()
    (home / "checks").touch()
    (home / ".gitconfig").write_text("[user]\n\tname = Fixture\n\temail = test@example.invalid\n")
    if home.name != "mini":
        (folder / "herdr-pool").symlink_to(pool)
    if actual:
        (folder / "herdr-core").symlink_to(actual)
    else:
        script(folder / "herdr-core", "exec " + ACTOR + ' hc "$@"')
    (home / ".local/bin/herdr-core").symlink_to(folder / "herdr-core")
    (folder / "python3").symlink_to(sys.executable)
    load_tools(folder)
    # A real hc asks the account's own login shell for PATH, not $SHELL.
    for profile in (".profile", ".zprofile"):
        (home / profile).write_text('PATH="$HOME/bin:$PATH"\n')
    script(folder / "login", '''
case "$1" in -lic|-lc) ;; *) exec /bin/sh "$@";; esac
echo shell >> "$HOME/probes"
echo "${PRIVATE_INPUT-}" # hc doesn't pass this on
exec /bin/sh -c "$2"''')
    script(folder / "where-am-i", 'cat "$HOME/core-id" > "$HOME/$1.location"')
    for tool in ("cargo", "pytest"):
        script(folder / tool, "exec " + ACTOR + ' check ' + tool + ' "$@"')
    if agents:
        (home / "signed-in").write_text(marker)
        (home / ".claude.json").write_text(json.dumps({"projects": {}, "unrelated": marker}))
        for name in agents:
            install_agent(home, name)
    if home.name == "laptop":
        script(folder / "fixture-parent", "exec " + ACTOR + ' parent "$@"')
        (home / ".config/herdr-core/templates/review.md").write_text(
            "---\ndescription: Check a parser\ncommand: claude\n---\nReview guideline\n")
    config = home / ".config/herdr-pool"
    config.mkdir()
    (config / "config.toml").write_text("[defaults]\nmax_agents=1\nmax_jobs=1\n")
    # Use an allowlist even when invoked by a CI runner with agent-related
    # environment variables. No actual user config or account is in scope.
    return dict(HOME=str(home), PATH=str(folder) + ":" + TOOLS, LANG="en_US.UTF-8",
                XDG_STATE_HOME=str(home / ".state"), XDG_CONFIG_HOME=str(home / ".config"),
                GIT_CONFIG_NOSYSTEM="1", SHELL=str(folder / "login"), TMPDIR=str(home / "tmp"),
                PRIVATE_INPUT=marker, HC_SESSION=session, HERDR_POOL_HC=str(folder / "herdr-core"))


class Cluster:
    def __init__(self, root, binary, actual, host, agents):
        self.binary, self.actual, self.host = binary, actual, host
        self.root, self.repo = root, root / "orchard"
        self.homes = {name: root / name for name in NODES}
        self.env, self.markers, self.ids, self.started = {}, {}, {}, []
        prefix = "j" + secrets.token_hex(3)
        for node, home in self.homes.items():
            home.mkdir()
            marker = self.markers[node] = secrets.token_hex(16)
            self.env[node] = populate(home, binary, actual, marker, prefix + node[0],
                                      agents if node == host else ())
        self.repo.mkdir()
        panel.pool.binary, panel.pool.repo, panel.pool.env = str(binary), self.repo, self.env["laptop"]
        self.control = Controller(self.homes, self.markers.values())
        self.sim = None if actual else Simulation(self)
        self.control.sim = self.sim

    def private(self, data):
        assert not any(m.encode() in data for m in self.markers.values()), "private marker escaped its home"

    def run(self, *args, node="laptop", cwd=None, expected=0, timeout=50):
        proc = subprocess.run(args, cwd=cwd or self.repo, env=self.env[node], stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=timeout)
        self.control.clean()
        self.private(proc.stdout + proc.stderr)
        if proc.returncode != expected:
            if self.sim:
                self.sim.diagnose()
            raise AssertionError((Path(args[0]).name, args[1:3], proc.returncode,
                                  proc.stdout[-400:], proc.stderr[-600:]))
        # Git tree objects contain raw object IDs. Privacy checks above
        # always inspect the original bytes, before display decoding.
        return (proc.stderr + proc.stdout if expected else proc.stdout).decode(errors="replace")

    def cli(self, *args, **kwargs):
        return self.run(self.binary, *args, **kwargs)

    def call(self, method, node="laptop", **params):
        # Match hc.rs. Hold stdin open until the reply and skip any
        # notifications. EOF on the request side ends hc connect.
        req = json.dumps(dict(id=1, jsonrpc="2.0", method=method, params=params)) + "\n"
        with subprocess.Popen(["herdr-core", "connect"], cwd=self.repo, env=self.env[node],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as client:
            try:
                client.stdin.write(req.encode())
                client.stdin.flush()
                result = self.reply(client.stdout, method)
            finally:
                try:
                    out, err = client.communicate(timeout=4)
                except subprocess.TimeoutExpired:
                    client.kill()
                    client.communicate()
                    raise
                self.private(out + err)
                self.control.clean()
        assert "result" in result, (node, method, result.get("error", {}).get("message"))
        return result["result"]

    def reply(self, stream, method):
        deadline = time.monotonic() + 8
        pending = b""
        while select.select([stream], [], [], max(0, deadline - time.monotonic()))[0]:
            data = os.read(stream.fileno(), 65536)
            assert data, "hc closed before answering " + method
            lines = (pending + data).split(b"\n")
            pending = lines.pop()
            for line in lines:
                self.private(line)
                response = json.loads(line)
                if response.get("id") == 1:
                    return response
        raise TimeoutError("no response from hc for " + method)

    def document(self, node, key):
        return self.call("doc.get", node, name=key).get("value") or {}

    def boot(self):
        for node, home in self.homes.items():
            self.started.append(node)
            self.ids[node] = self.call("server.status", node)["core"]["id"]
            (home / "core-id").write_text(self.ids[node] + "\n")
        assert len(set(self.ids.values())) == 3 and all(self.ids.values())
        # Local --via links like integration.sh. Verify the destination
        # environment in both modes before adding any real connection.
        for src, dst, alias in LINKS:
            bridge = self.homes[dst] / "via"
            env = self.env[dst]
            if not bridge.exists():
                # Private settings belong only to the destination process,
                # never to a machine command line or connection record.
                settings = "\n".join("export " + k + "=" + shlex.quote(v) for k, v in env.items())
                profile = self.homes[dst] / "session"
                script(profile, settings + '\nexec /bin/sh -c "$@"')
                script(bridge, 'exec /usr/bin/env -i ' + shlex.quote(str(profile)) + ' "$@"')
            seen = self.run(bridge, 'echo "$HC_SESSION"; cat "$HOME/core-id"', node=src)
            assert seen.splitlines() == [env["HC_SESSION"], self.ids[dst]]
            if self.actual:
                self.run("herdr-core", "machine", "add", "--json", "--name", alias, "--via",
                         str(bridge), "--session", env["HC_SESSION"], node=src)
            peers = self.call("machine.list", src)["machines"]
            assert any(m["name"] == alias for m in peers), alias
            live = self.call("terminal.list", src, all=True)["machines"]
            assert any(m["name"] == alias and m["id"] == self.ids[dst] for m in live), alias
        self.repository()

    def repository(self):
        (self.repo / ".gitignore").write_text(".cache/\n")
        (self.repo / ".herdr-pool.toml").write_text('setup="sh bootstrap"\nsetup_when=["deps.lock"]\n')
        (self.repo / "deps.lock").write_text("1\n")
        (self.repo / "bootstrap").write_text(
            'set -eu\nmkdir -p .cache\ncat "$HOME/core-id" > .cache/ready\necho setup >> "$HOME/probes"\n')
        (self.repo / "parser.py").write_text("def parse(value): return value\n")
        (self.repo / "test_parser.py").write_text("""import unittest
from runpy import run_path
parse = run_path("parser.py")["parse"]
class ParserTests(unittest.TestCase):
    def test_spaces(self):
        self.assertEqual(parse("  PEAR  "), "pear")
unittest.main()
""")
        self.run("git", "init", "-q", "-b", "main")
        self.run("git", "add", ".")
        self.run("git", "commit", "-qm", "Start the parser")
        (self.repo / "draft").write_text("untracked on the laptop\n")

    def share(self, agents):
        target = "local" if self.host == "laptop" else self.host
        self.cli("init", "--share", "--yes", "--host", target + "=" + ",".join(agents),
                 "--helper", "mini", "--require", "pytest,cargo")
        host = self.document(self.host, CAP)["policy"]
        assert set(host["agents"]) == set(agents) and host["helpers"] == [self.ids["mini"]]
        helper = self.document("mini", CAP)["policy"]
        assert not helper["agents"] and helper["lend_compute"]
        for program in (*agents, "herdr-pool"):
            assert not shutil.which(program, path=self.env["mini"]["PATH"]), program

    def counters(self, node=None):
        names = [node] if node else NODES
        return collections.Counter(item for n in names for item in (self.homes[n] / "probes").read_text().splitlines())

    def screen(self, width=80, height=24):
        return panel.Screen(cols=width, rows=height, NO_COLOR="1")

    def check_private(self):
        for node, home in self.homes.items():
            for path in home.rglob("*"):
                if not path.is_symlink() and path.is_file():
                    data = path.read_bytes()
                    for owner, marker in self.markers.items():
                        # Only the owner's synthetic login and profile can
                        # contain its marker. Real hc owns its session files.
                        if owner == node and (path in (home / "signed-in", home / ".claude.json", home / "session")
                                              or self.actual and home / ".state/herdr-core" in path.parents):
                            continue
                        assert marker.encode() not in data, (node, path.name)
        # Also inspect the contents of compressed Git objects that crossed
        # the boundary, including unreachable blobs and unsent index files.
        for node, home in self.homes.items():
            for mirror in (home / ".herdr-pool/repos").glob("*.git"):
                self.run("git", "cat-file", "--batch", "--batch-all-objects", cwd=mirror, node=node)
        self.run("git", "cat-file", "--batch", "--batch-all-objects")

    def stop(self):
        try:
            if self.actual:
                # The laptop and studio can reconnect to the destination.
                # Stop callers first, then the worker-only scratch session.
                errors = []
                for node in self.started:
                    try:
                        subprocess.run([self.actual, "server", "stop"], env=self.env[node], check=True,
                                       cwd=self.root, capture_output=True, timeout=10)
                    except (OSError, subprocess.SubprocessError):
                        errors.append(node)
                assert not errors, ("could not stop scratch cores", errors)
        finally:
            self.control.stop()


@contextlib.contextmanager
def cluster(binary, actual, host, agents):
    # Keep real hc socket paths short even on macOS. Fixture mode uses
    # the sandbox's own temporary directory.
    with tempfile.TemporaryDirectory(prefix="hpj-", dir="/tmp" if actual else None) as directory:
        group = Cluster(Path(directory).resolve(), binary, actual, host, agents)
        try:
            group.boot()
            yield group
            group.control.clean()
        finally:
            group.stop()
