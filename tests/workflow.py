#!/usr/bin/env python3
"""cargo build --locked && python3 -B tests/workflow.py [studio|laptop|access|refs|reftable|state|isolation|fallback|billing]

One ordinary run from a parent terminal, with an unsigned build worker and a
stand-in for the agent. Each core has its own disposable home and PATH.
Optional on macOS: python3 -B tests/workflow.py sandbox runs inert commands
in the installed Codex sandbox with an empty profile and networking off.
"""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

from capacity import Pool, event, pipe, script
from panel import Terminal

# Nothing in the checkout specifies a machine or supplies the agent hints.
# Only the [repo.shop] override on the agent can select "shop".
INSTALL = r"""set -eu
test -z "${HERDR_POOL_REPO-}${HERDR_POOL_AGENT_SETUP-}"
mkdir -p build
echo "$HC_SESSION" >> "$HOME/installs"
echo "$HC_SESSION $1" > build/setup
"""

CHECK = r"""set -eu
test "$(basename "$HOME")" = mini
test ! -e "$HOME/bin/herdr-pool" && test ! -e "$HOME/bin/codex"
test ! -e "$HOME/signed-in"
test -z "${HERDR_POOL_AGENT_SETUP-}${CODEX_HOME-}${OPENAI_API_KEY-}"
case "$HERDR_POOL_REPO" in *"$(cd .. && pwd -P)"*) ;; *) exit 1 ;; esac
grep -qx staged ../item
grep -qx dirty ../item
grep -qx edit ../item
grep -qx untracked draft
grep -qx local ../notes
grep -q "^$HC_SESSION " ../build/setup
echo "$HC_SESSION $1" >> "$HOME/steps"
if [ "$1" = build ]; then
  echo "Build passed on mini"
  echo "bundle ready" > ../build/bundle
  echo "compiled" > report
else
  test -f ../build/bundle
  grep -qx compiled report
  echo "Test ran on mini"
  echo "Checkout total was 49, expected 50" >&2
  echo "total mismatch" >> report
  exit 23
fi
"""

# The installed stand-in, never part of the checkout sent to mini.
AGENT = r"""#!/bin/sh
set -eu
case "$*" in
  --version) echo "codex 0.1"; exit ;;
  "login status"|"auth status")
    if [ -e "$HOME/provider" ]; then
      case "$1" in
        login) echo "API key configured - PRIVATE_CANARY" ;;
        auth) echo '{"loggedIn":true,"authMethod":"api_key","email":"PRIVATE_CANARY"}' ;;
      esac
      exit
    fi
    echo PRIVATE_CANARY >&2
    if [ -e "$HOME/signed-in" ]; then
      if [ "$1" = auth ]; then echo '{"loggedIn":true,"authMethod":"claude.ai"}'
      else echo "Logged in using ChatGPT"; fi
      exit
    fi
    echo "Not logged in"
    exit 1 ;;
esac
test -e "$HOME/signed-in" || test -e "$HOME/provider"
printf '%s\n' "$*" > "$HOME/prompt"
echo "Agent on $(basename "$HOME")"
if [ -f "$HOME/mode" ]; then
  case "$(cat "$HOME/mode")" in
    verify)
      test ! -f build/setup
      herdr-pool exec --check > "$HOME/checked"
      grep -qx mini "$HOME/checked"
      herdr-pool exec -- sh -ec 'test "$(basename "$HOME")" = mini; grep -qx dirty item'
      exit ;;
    blocked)
      # Only commands from inside this agent lose access to hc.
      export HERDR_POOL_HC="$HOME/bin/no-hc"
      if herdr-pool exec --check >build/worker 2>build/check; then exit 1; fi
      if herdr-pool exec -- sh -c 'touch never' 2>build/error; then exit 1; fi
      test ! -s build/worker && test ! -e never
      for result in build/check build/error; do
        grep -q 'sandbox' "$result"
        grep -q 'approval' "$result"
        grep -q 'exact herdr-pool exec command' "$result"
        grep -q 'No command started' "$result"
        grep -q -- '--setup-on-agent' "$result"
        if grep -q PRIVATE_ "$result"; then exit 1; fi
      done
      echo edit >> item
      grep -qx edit item && grep -qx dirty item && test -f build/setup
      echo "Local tests passed" > "$HOME/checked"
      exit ;;
    state)
      # Only the agent's commands lose permission to protect the result.
      # Leave an edit in the agent checkout before asking for the worker.
      test ! -f build/setup
      echo preserved >> item
      export HERDR_POOL_STATE="$HOME/restricted/state.json"
      if herdr-pool exec --check > "$HOME/worker" 2> "$HOME/check"; then exit 1; fi
      if herdr-pool exec -- sh -c 'touch never' 2> "$HOME/refused"; then exit 1; fi
      test ! -s "$HOME/worker" && test ! -e never
      for result in "$HOME/check" "$HOME/refused"; do
        grep -q 'restricted/state.json.collectors' "$result"
        grep -q 'No command started' "$result"
        grep -q 'one-time approval' "$result"
        if grep -q 'touch never' "$result"; then exit 1; fi
      done
      exit ;;
    absent|copy|gone|skip)
      mode=$(cat "$HOME/mode")
      if [ "$mode" = gone ]; then hc machine rm mini; fi
      if [ "$mode" = copy ]; then
        # Impossible pool root. The command has not yet started.
        echo '[machine.mini]' >> "$HOME/.config/herdr-pool/config.toml"
        echo 'root = "/dev/null/blocked"' >> "$HOME/.config/herdr-pool/config.toml"
      fi
      for step in build test; do
        herdr-pool exec -- sh -ec '
          test -z "${HERDR_POOL_AGENT_SETUP-}"
          if [ "$1" = skip ]; then test ! -f build/setup; else test -f build/setup; fi
          echo "$HC_SESSION $2" >> "$HOME/steps"
        ' sh "$mode" "$step"
      done
      echo "Build and test completed"
      exit ;;
  esac
fi
case "$*" in
  *"Check checkout totals"*) ;;
  *) exit ;;
esac
grep -q 'Dependencies may be absent here' "$HOME/prompt"
grep -q 'herdr-pool exec --' "$HOME/prompt"
grep -q 'one-time approval' "$HOME/prompt"
test ! -f build/setup
test "$(herdr-pool exec --check)" = mini
echo edit >> item
cd src
echo untracked > draft
herdr-pool exec -- sh check.sh build
rc=0
herdr-pool exec -- sh check.sh test || rc=$?
echo "Test exit $rc"
test "$rc" = 23
grep -qx 'total mismatch' report
test ! -e ../build/setup && test ! -e ../build/bundle
echo "Report returned to src/report"
to=$(sed -n 's/.*report with: hc send \([^ ]*\) .*/\1/p' "$HOME/prompt")
if [ -n "$to" ]; then hc send "$to" "Total mismatch, see src/report"; fi
"""

PARENT = r"""set -eu
trap 'echo $? > "$HOME/event"' EXIT
herdr-pool run --name totals codex "Check checkout totals"
herdr-pool wait totals --timeout 30 | tee "$HOME/status"
grep -q 'exited (0)' "$HOME/status"
IFS= read -r message
echo "$message" > "$HOME/reply"
"""


class Workflow(Pool):
    def __init__(self, base):
        super().__init__(base)
        # macOS hc can put /usr/bin first in machine.exec. Give probes and
        # launches the same explicit order, including a broken Git stand-in.
        shell = self.base / "login-shell"
        script(shell, shell.read_text().replace("exec /bin/sh", 'export PATH="$HOME/bin:$PATH"\nexec /bin/sh'))
        for host in ("studio", "laptop"):
            script(self.base / host / "bin/codex", AGENT)
        (self.repo / "src/check.sh").write_text(CHECK)
        (self.repo / "install.sh").write_text(INSTALL)
        (self.repo / "notes").write_text("local\n")
        (self.repo / ".herdr-pool.toml").write_text(
            'setup = "sh install.sh manifest"\nsetup_when = ["deps.lock"]\n')

    def connect(self, agent, worker=True):
        (self.base / agent / "signed-in").touch()
        if agent == "studio":
            self.add("laptop", agent)
            (self.base / agent / ".config/herdr-pool/config.toml").write_text(
                '[repo.shop]\nsetup = "sh install.sh shop"\nsetup_when = ["deps.lock"]\n')
        if worker:
            self.add(agent, "mini")

    def private(self):
        for host in self.env:
            status = self.run("hc", "ls", "--all", "--json", host=host).stdout
            assert b"PRIVATE_CANARY" not in status
            for doc in ("herdr-pool", "herdr-pool-slots"):
                assert "PRIVATE_CANARY" not in json.dumps(self.call("doc.get", host, name=doc))
            for path in (".local/state/herdr-pool/state.json", "prompt", "transcript"):
                file = self.base / host / path
                if file.exists():
                    assert b"PRIVATE_CANARY" not in file.read_bytes()
            for config in (self.base / host / ".herdr-pool/repos").glob("*.git/config"):
                assert b"PRIVATE_CANARY" not in config.read_bytes()

    def preview(self):
        response = self.run("herdr-pool", "config", "--json")
        assert b"PRIVATE_CANARY" not in response.stdout + response.stderr
        return json.loads(response.stdout)["preview"]

    def guidance(self, agent):
        home = self.base / "laptop"
        # No discovery, downloads or access to existing settings.
        script(home / "bin/curl", "#!/bin/sh\nexit 1\n")
        (home / ".claude/skills").mkdir(parents=True)
        for _ in range(2):
            output = self.run("herdr-pool", "init", "--yes").stdout
            assert b"herdr-pool config" in output and b"can reach mini" in output, output
            assert b"herdr-pool run codex" in output and b"inside the agent" in output, output
            assert b"PRIVATE_CANARY" not in output
        check = self.run("herdr-pool", "doctor").stdout
        assert b"PRIVATE_CANARY" not in check
        assert b"host can reach mini" in check and b"inside the agent" in check, check
        if agent == "laptop":
            assert b"no agent login needed" in check, check
        else:
            assert b"codex signed out" in check and b"run codex login" in check, check

    def started(self, name, agent, *args, tool="codex", prompt="Review totals"):
        words = [prompt] if isinstance(prompt, str) else (prompt or [])
        launch = self.run("herdr-pool", "run", "--json", "--name", name, *args, tool, *words)
        assert b"PRIVATE_CANARY" not in launch.stdout + launch.stderr
        if (self.base / agent / "provider").exists():
            assert b"charges may apply" in launch.stderr
        job, = json.loads(launch.stdout)
        assert job["machine"] == ("local" if agent == "laptop" else agent), job
        status = self.run("herdr-pool", "wait", name, "--timeout", "30").stdout
        output = self.run("hc", "read", job["address"]).stdout.decode()
        assert b"exited (0)" in status and f"Agent on {agent}" in output, (status, output)
        return Path(job["dir"]), (self.base / agent / "prompt").read_text()

    def launch(self, name, agent, *args, **kwargs):
        _, prompt = self.started(name, agent, *args, **kwargs)
        self.run("herdr-pool", "rm", "--force", name)
        return prompt

    def access(self):
        self.connect("studio")
        # The launcher chose this root. The studio's own config has no
        # such override. Test the actual mirror in a linked worktree.
        self.config.write_text('[machine.studio]\nroot = "~/work/shared pool"\n')
        host = self.base / "studio"
        script(host / "bin/no-hc", "#!/bin/sh\necho 'PRIVATE_CANARY Operation not permitted' >&2\nexit 1\n")
        (host / "mode").write_text("blocked")
        tree, prompt = self.started("limited", "studio")
        assert "Setup stays beside you" in prompt and "one-time approval" in prompt, prompt
        assert (host / "checked").read_text().strip() == "Local tests passed"
        assert (host / "installs").read_text().strip() == self.env["studio"]["HC_SESSION"]
        assert not self.worker.exists()

        def pool(*args, code=0):
            return self.run("herdr-pool", "exec", *args, host="studio", cwd=tree / "src", code=code)

        def path(name):
            return Path(self.run("git", "rev-parse", "--path-format=absolute", "--git-path", name,
                                 host="studio", cwd=tree).stdout.decode().strip())

        index = path("index").read_bytes()
        assert pool("--check").stdout == b"mini\n"
        for area in ("objects", "refs/herdr-pool", "refs/heads/pool"):
            directory = path(area)
            assert directory.is_relative_to((host / "work/shared pool/repos").resolve()), directory
            directory.mkdir(exist_ok=True, parents=True)
            mode = directory.stat().st_mode
            directory.chmod(0o555)
            try:
                # The root user can write through mode bits. CI runs as
                # an ordinary user, as do the actual development checks.
                if os.access(directory, os.W_OK):
                    continue
                for args in (("--check",), ("--no-setup", "--", "touch", "never")):
                    p = pool(*args, code=1)
                    assert not p.stdout and b"approval" in p.stderr and bytes(directory) in p.stderr, p
                    assert b"No command started" in p.stderr and b"touch never" not in p.stderr, p
                    assert not (tree / "src/never").exists() and not self.worker.exists()
            finally:
                directory.chmod(mode)
        assert pool("--check").stdout == b"mini\n"
        assert path("index").read_bytes() == index and not list((host / "work").rglob(".herdr-pool-*.lock"))
        assert not self.claims("mini")
        self.private()
        self.run("herdr-pool", "rm", "--force", "limited")
        self.clean()
        print("ok  host sees mini, agent cannot use hc, local test passes, custom Git mirror writes checked", flush=True)

    def refs(self):
        self.connect("laptop")
        # A branch named pool prevents Git from saving pool/<job>, even
        # if the branch was packed and no longer appears on disk.
        self.run("git", "branch", "pool")
        for packed in (False, True):
            if packed:
                self.run("git", "pack-refs", "--all")
                assert not (self.repo / ".git/refs/heads/pool").exists()
            for args in (("--check",), ("--", "touch", "never")):
                p = self.run("herdr-pool", "exec", *args, code=1)
                assert not p.stdout and b"branch" in p.stderr and b"pool/" in p.stderr, p
                assert b"approval" not in p.stderr and b"sandbox" not in p.stderr, p
                assert not (self.repo / "never").exists() and not self.worker.exists()
                assert not self.claims("mini")
        self.run("git", "branch", "-d", "pool")
        # A non-directory in the way of a pin is not a permission denial.
        self.run("git", "update-ref", "refs/herdr-pool", "HEAD")
        p = self.run("herdr-pool", "exec", "--check", code=1)
        assert b"refs/herdr-pool" in p.stderr and b"approval" not in p.stderr and b"sandbox" not in p.stderr, p
        self.run("git", "update-ref", "-d", "refs/herdr-pool")
        assert self.run("herdr-pool", "exec", "--check").stdout == b"mini\n"
        self.clean()
        print("ok  loose and packed pool branches and obstructed pins refuse before dispatch without approval advice",
              flush=True)

    def reftable(self):
        home = self.base / "laptop"
        with (home / ".gitconfig").open("a") as out:
            out.write("[init]\n\tdefaultRefFormat = reftable\n")
        checkout = home / "table"
        self.run("git", "init", "-q", checkout)
        if not (checkout / ".git/reftable").is_dir():
            print("skip  Git lacks init.defaultRefFormat=reftable", flush=True)
            return
        self.run("git", "commit", "-qm", "start", "--allow-empty", cwd=checkout)
        (checkout / "item").write_text("dirty\n")
        self.connect("laptop")
        tree, prompt = self.started("table", "laptop", "--setup-on-worker")
        assert "herdr-pool exec --" in prompt and "Dependencies may be absent here" in prompt, prompt
        for cwd in (checkout, tree):
            common = self.run("git", "rev-parse", "--path-format=absolute", "--git-common-dir", cwd=cwd)
            tables = Path(common.stdout.decode().strip()) / "reftable"
            assert tables.is_dir(), tables
            mode = tables.stat().st_mode
            tables.chmod(0o555)
            try:
                if not os.access(tables, os.W_OK):
                    for args in (("--check",), ("--", "touch", "never")):
                        p = self.run("herdr-pool", "exec", *args, cwd=cwd, code=1)
                        assert bytes(tables) in p.stderr and b"one-time approval" in p.stderr, p
                        assert not (cwd / "never").exists() and not self.claims("mini")
            finally:
                tables.chmod(mode)
            assert self.run("herdr-pool", "exec", "--check", cwd=cwd).stdout == b"mini\n"
            self.run("herdr-pool", "exec", "--no-setup", "--", "sh", "-ec",
                     'test "$(basename "$HOME")" = mini; grep -qx dirty item; echo edit > result', cwd=cwd)
            assert (cwd / "result").read_text() == "edit\n"
            assert not list(tables.glob(".herdr-pool-*.lock"))
            assert not self.claims("mini")
        self.run("herdr-pool", "rm", "--force", "table")
        self.clean()
        print("ok  reftable checkout and linked agent mirror, read-only refusal and worker edits returned", flush=True)

    def state(self):
        self.connect("studio")
        host = self.base / "studio"
        self.config.write_text('[machine.studio]\nworker_setup_agents = ["codex"]\n')
        # Refuse local fallback on studio so the caller sees a definite
        # pre-dispatch failure. The launcher can still reach mini.
        with (host / ".config/herdr-pool/config.toml").open("a") as out:
            out.write('[defaults]\nlocal = false\n')
        restricted = host / "restricted"
        restricted.mkdir(mode=0o500)
        try:
            if os.access(restricted, os.W_OK):
                return  # elevated users can bypass mode bits
            check = self.run("herdr-pool", "exec", "--check", host="studio", code=1,
                             extra={"XDG_STATE_HOME": str(restricted)})
            assert bytes(restricted / "herdr-pool/state.json.collectors") in check.stderr, check
            assert not check.stdout and b"exact herdr-pool exec command" in check.stderr, check
            (host / "mode").write_text("state")
            for name, flags in [("deferred", []), ("skipped", ["--no-setup"])]:
                tree, prompt = self.started(name, "studio", "--fresh", *flags)
                refused = (host / "refused").read_text()
                if flags:
                    assert "Automatic setup was skipped" in prompt and "Automatic setup was skipped" in refused
                    assert "--setup-on-agent" not in refused and "deferred" not in refused, refused
                else:
                    assert "Dependencies may be absent" in prompt and "Setup was deferred" in refused, refused
                    assert "--setup-on-agent" in refused and "press x and s" in refused and "Keep your edits" in refused
                item = self.run("herdr-pool", "cat", name, "item").stdout
                assert b"dirty\npreserved\n" in item and not (tree / "never").exists()
                assert not list(restricted.iterdir()) and not self.worker.exists() and not self.claims()
                self.run("herdr-pool", "rm", "--force", name)
            self.private()
            self.clean()
        finally:
            restricted.chmod(0o700)
        print("ok  refused agent result lock names caller state, preserves edits and distinguishes --no-setup", flush=True)

    def sandbox(self):
        # No model, profile lookup or sign-in. Only the sandbox command
        # uses the installed binary, the launched agent is still a fake.
        import shutil
        binary = shutil.which("codex")
        assert binary and sys.platform == "darwin", "needs the Codex sandbox on macOS"
        self.connect("laptop")
        tree, _ = self.started("restricted", "laptop")
        assert self.run("herdr-pool", "exec", "--check", cwd=tree).stdout == b"mini\n"
        profile, tmp = self.base / "profile", self.base / "tmp"
        profile.mkdir()
        tmp.mkdir()
        env = dict(self.env["laptop"], CODEX_HOME=str(profile), TMPDIR=str(tmp))
        sandbox = [binary, "sandbox", "-c", 'sandbox_mode="workspace-write"',
                   "-c", "sandbox_workspace_write.exclude_slash_tmp=true",
                   "-c", "sandbox_workspace_write.network_access=false", "--"]
        for args in (["--check"], ["--no-setup", "--", "touch", "never"]):
            p = sp.run([*sandbox, "herdr-pool", "exec", *args], cwd=tree, env=env, stdin=sp.DEVNULL,
                       capture_output=True, timeout=20)
            assert p.returncode and b"sandbox" in p.stderr and b"one-time approval" in p.stderr, p
            assert b"exact herdr-pool exec command" in p.stderr and b"--setup-on-agent" in p.stderr, p
            # The result-lock preflight comes first on --check. An actual
            # command must find a destination before acquiring that lock.
            if "--check" in args:
                assert b"state.json.collectors" in p.stderr, p
            else:
                assert b"Cannot access hc" in p.stderr and b"No command started" in p.stderr, p
        assert not (tree / "never").exists() and not self.worker.exists()
        sp.run([*sandbox, "sh", "-ec", 'echo edit > receipt; echo scratch > "$TMPDIR/probe"; '
                'grep -qx edit receipt; grep -qx dirty item; test -f build/setup'],
               env=env, cwd=tree, stdin=sp.DEVNULL, check=True, timeout=20)
        self.run("herdr-pool", "rm", "--force", "restricted")
        self.clean()
        print("ok  Codex workspace-write with networking off, blocked hc and usable prepared checkout", flush=True)

    def confirm(self, agent):
        # A check inside a running agent, even a successful one, never
        # changes the setup preference. Only an explicit save does.
        host = self.base / agent
        (host / "mode").write_text("verify")
        self.launch("verify", agent, "--fresh", "--no-setup")
        (host / "mode").unlink()
        assert (host / "checked").read_text() == "mini\n"
        assert not (self.base / "mini/installs").exists()
        p = self.preview()["codex"]
        assert p["setup"] == "agent" and p["agent_access"] == "unverified", p
        assert "inside the agent" in p["worker_help"]
        env = dict(self.env["laptop"], TERM="xterm-256color", NO_COLOR="1")
        local = agent == "laptop"
        size = (80, 24) if local else (120, 36)
        keys = b"\rjjjjj" if local else b"j\rjjjjjjj"
        with Terminal(env, *size) as term:
            term.frame("2 of 2 connected")
            row = term.frame("> Codex setup", keys)
            assert "Beside agent" in row and "herdr-pool exec --check" in row, row
            row = term.frame("Setup on mini", b" ")
            assert "Grants no access" in row and "was Beside agent" in row, row
            term.frame("Settings saved", b"s")
            term.close()
        with Terminal(env, *size) as term:
            term.frame("2 of 2 connected")
            row = term.frame("> Codex setup", keys)
            assert "Worker" in row and "Setup on mini" in row, row
            term.close()
        assert "allow_provider_agents" not in self.config.read_text()
        assert self.preview()["codex"]["setup"] == "worker"
        if local:
            profile = {"CODEX_HOME": str(host / "other profile")}
            predicted = json.loads(self.run("herdr-pool", "config", "--json", extra=profile).stdout)
            assert predicted["preview"]["codex"]["setup"] == "agent", predicted

    def isolation(self):
        self.connect("studio")
        host = self.base / "studio"
        script(host / "bin/claude", AGENT)
        self.config.write_text('[defaults]\ntrust = false\n[machine.studio]\nworker_setup_agents = ["codex"]\n')
        initial = self.config.read_text()
        p = self.preview()
        assert p["codex"]["setup"] == "worker" and p["claude"]["setup"] == "agent", p
        env = dict(self.env["laptop"], TERM="xterm-256color", NO_COLOR="1")
        with Terminal(env, 80, 24) as term:
            term.frame("2 of 2 connected")
            term.frame("> Claude setup", b"j\rjjjjjjjj")
            term.frame("was Beside agent", b" ")
            row = term.frame("was Worker", b"kx")
            assert "Codex host   studio → mini   ·   Setup on studio" in row, row
            assert "Claude host   studio → mini   ·   Setup on mini" in row, row
            # Restore the original draft with Space on Codex and x on Claude.
            term.frame("Codex host   studio → mini   ·   Setup on mini", b" ")
            row = term.frame("Claude host   studio → mini   ·   Setup on studio", b"jx")
            assert "was " not in row, row
            term.close()
        assert self.config.read_text() == initial
        assert "Dependencies may be absent" in self.launch("ordinary", "studio")
        assert "Automatic setup was skipped" in self.launch("skip", "studio", "--no-setup")
        assert not (host / "installs").exists()
        cases = [
            ("editor", "codex", ["--setup-on-agent"], "Test"),
            ("raw", "codex", ["--raw"], "Test"),
            ("no-task", "codex", [], None),
            ("other", "claude", [], "Test"),
            ("path", str(host / "bin/codex"), [], "Test"),
            ("batch", "codex", [], ["exec", "Test"]),
            ("sandbox", "codex", [], ["--sandbox", "workspace-write", "Test"]),
            ("approval", "codex", [], ["Test", "--ask-for-approval", "on-request"]),
        ]
        installed = self.env["studio"]["HC_SESSION"] + "\n"
        for n, (name, tool, flags, task) in enumerate(cases, 1):
            prompt = self.launch(name, "studio", "--fresh", *flags, tool=tool, prompt=task)
            assert "Dependencies may be absent" not in prompt
            assert ("[herdr-pool]" in prompt) == (name not in ("raw", "no-task"))
            if name == "approval":
                assert prompt.strip().endswith("--ask-for-approval on-request"), prompt
            assert (host / "installs").read_text() == installed * n, name
        assert self.config.read_text() == initial

        # A same-name template is still a different launcher.
        for home in [self.base / "laptop", host]:
            folder = home / ".config/herdr-core/templates"
            folder.mkdir(parents=True, exist_ok=True)
            (folder / "codex.md").write_text(f"---\ndescription: test\ncommand: exec {host}/bin/codex\n---\nTest\n")
        # A template on the destination shadows the direct CLI there.
        assert self.preview()["codex"]["machine"] is None
        self.launch("template", "studio", "--fresh", "--on", "studio")
        assert (host / "installs").read_text() == installed * (len(cases) + 1)
        for home in [self.base / "laptop", host]:
            (home / ".config/herdr-core/templates/codex.md").unlink()

        # With another signed-in computer and its own route, a Codex
        # preference for studio cannot opt the laptop into worker setup.
        self.connect("laptop")
        assert "Setup stays beside you" in self.launch("local", "laptop", "--on", "local", "--fresh")
        assert (self.base / "laptop/installs").read_text().strip() == self.env["laptop"]["HC_SESSION"]
        self.config.write_text('[machine.studio]\ndisabled = true\n[machine.local]\nworker_setup_agents = ["codex"]\n')
        assert self.preview()["codex"]["setup"] == "worker"
        local = self.base / "laptop"
        template = local / ".config/herdr-core/templates/codex.md"
        template.write_text(f"---\ndescription: test\ncommand: exec {local}/bin/codex\n---\nTest\n")
        assert self.preview()["codex"]["setup"] == "agent"
        self.launch("another", "laptop", "--fresh")
        assert (local / "installs").read_text() == (self.env["laptop"]["HC_SESSION"] + "\n") * 2
        template.unlink()
        self.config.write_text(initial)
        self.run("hc", "machine", "rm", "mini", host="studio")
        assert "herdr-pool exec" not in self.launch("no-worker", "studio", "--on", "studio", "--fresh")
        assert (host / "installs").read_text() == installed * (len(cases) + 2)
        self.private()
        self.clean()
        print("ok  setup scoped by host and launcher, explicit overrides and fresh route check", flush=True)

    def fallback(self):
        self.connect("studio", worker=False)
        host = self.base / "studio"
        here, there = self.env["studio"]["HC_SESSION"], self.env["mini"]["HC_SESSION"]
        installed = host / "installs"
        mode = host / "mode"
        mode.write_text("absent")
        p = self.preview()["codex"]
        assert p["worker"] is None and "from studio" in p["worker_help"], p
        assert "herdr-pool exec" not in self.launch("absent", "studio", "--setup-on-worker")
        assert installed.read_text() == f"{here}\n"
        assert (host / "steps").read_text() == f"{here} build\n{here} test\n"
        mode.write_text("brief")
        self.add("studio", "mini")
        git = self.base / "mini/bin/git"
        script(git, "#!/bin/sh\necho PRIVATE_CANARY >&2\nexit 1\n")
        why = self.run("herdr-pool", "exec", "--check", "--for-agent", code=1, host="studio", cwd=host).stderr
        assert b"Git unavailable" in why and b"PRIVATE_CANARY" not in why, why
        assert self.preview()["codex"]["worker"] is None
        git.unlink()
        binary = host / "bin/herdr-pool"
        path = binary.resolve()
        binary.unlink()
        p = self.preview()["codex"]
        assert p["worker"] is None and "Install herdr-pool on studio" in p["worker_help"], p
        assert "herdr-pool exec" not in self.launch("missing", "studio", "--fresh")
        script(binary, "#!/bin/sh\necho PRIVATE_CANARY\n")
        assert self.preview()["codex"]["worker"] is None
        assert "herdr-pool exec" not in self.launch("invalid", "studio", "--fresh")
        with pipe(host / "delay"):
            script(binary, '#!/bin/sh\nread -r block < "$HOME/delay"\n')
            start = time.monotonic()
            assert "herdr-pool exec" not in self.launch("slow", "studio", "--fresh")
            assert 5 < time.monotonic() - start < 25
        binary.unlink()
        binary.symlink_to(path)
        assert "[herdr-pool]" not in self.launch("raw", "studio", "--fresh", "--raw")
        assert "[herdr-pool]" not in self.launch("empty", "studio", "--fresh", prompt=None)
        assert "herdr-pool exec" in self.launch("editor", "studio", "--fresh", "--setup-on-agent")
        preparations = 7  # absent, missing, invalid, slow, raw, empty and editor
        assert installed.read_text() == f"{here}\n" * preparations, installed.read_text()
        self.run("herdr-pool", "run", "--no-setup", "--setup-on-agent", "codex", "Review", code=2)
        for flag in ("--no-setup", "--setup-on-agent"):
            self.run("herdr-pool", "run", flag, "--setup-on-worker", "codex", "Review", code=2)
        print("ok  no worker, missing Git or pool, malformed answer, timeout, --raw, no task and editor setup", flush=True)

        mode.write_text("skip")
        script(host / "bin/pi", AGENT)
        assert "herdr-pool exec" in self.launch("skip", "studio", "--fresh", "--no-setup", tool="pi")
        assert not (self.base / "mini/installs").exists()
        assert (self.base / "mini/steps").read_text() == f"{there} build\n{there} test\n"
        config = host / ".config/herdr-pool/config.toml"
        original = config.read_text()
        for n, cause in enumerate(("copy", "gone"), 1):
            mode.write_text(cause)
            prompt = self.launch(cause, "studio", "--fresh", "--setup-on-worker")
            assert "herdr-pool exec" in prompt and "mini" in prompt
            assert installed.read_text() == f"{here}\n" * (preparations + n), installed.read_text()
            assert (host / "steps").read_text() == f"{here} build\n{here} test\n" * (1 + n)
            config.write_text(original)
        self.private()
        self.clean()
        print("ok  pi --no-setup, pre-launch copy failure and disappearing worker each ran once", flush=True)

    def billing(self):
        host = self.base / "mini"
        for tool in ("codex", "claude"):
            script(host / "bin" / tool, AGENT)
        (host / "provider").touch()
        self.config.write_text("[defaults]\nlocal = false\ntrust = false\n")
        self.add("laptop", "mini")
        for tool in ("codex", "claude"):
            p = self.preview()[tool]
            assert p["machine"] is None and "billing" in p["reason"], p
            why = self.run("herdr-pool", "run", tool, "Review", code=1).stderr
            assert b"allow_provider_agents" in why and b"PRIVATE_CANARY" not in why, why
        # Each permission is independent. Check the draft, save and reload.
        with Terminal(dict(self.env["laptop"], TERM="xterm-256color", NO_COLOR="1"), 120, 36) as term:
            term.frame("2 of 2 connected")
            term.frame("API charges may apply", b"j\rjjjjj")
            frame = term.frame("Allow charges", b" ")
            assert "Usage billing possible" in frame and "Check API billing" in frame
            term.frame("Settings saved", b"s")
            term.close()
        p = self.preview()
        assert p["codex"]["machine"] == "mini" and p["claude"]["machine"] is None, p
        assert b"allow_provider_agents" in self.run("herdr-pool", "run", "claude", "Review", code=1).stderr
        self.launch("allowed", "mini")
        with Terminal(dict(self.env["laptop"], TERM="xterm-256color", NO_COLOR="1"), 80, 24) as term:
            term.frame("2 of 2 connected")
            term.frame("Claude API", b"j\rjjjjjj")
            term.frame("Unsaved changes", b" ")
            term.frame("Check API billing", b"kx")
            term.frame("Settings saved", b"s")
            term.close()
        p = self.preview()
        assert p["codex"]["machine"] is None and p["claude"]["machine"] == "mini", p
        self.launch("claude-ok", "mini", tool="claude")
        with self.config.open("a") as out:
            # Give the provider a strong weight advantage. A verified
            # subscription on mini still has priority.
            out.write('[machine.studio]\nweight = 200.0\nallow_provider_agents = ["codex"]\n')
        (self.base / "studio/provider").touch()
        self.add("laptop", "studio")
        (host / "provider").rename(host / "signed-in")
        assert self.preview()["codex"]["machine"] == "mini"
        self.launch("subscription", "mini")
        (host / "signed-in").unlink()
        (self.base / "laptop/provider").touch()
        self.config.write_text("[defaults]\nlocal = false\n")
        assert self.preview()["codex"]["machine"] == "studio"
        self.launch("baseline", "studio")
        self.private()
        print("ok  native API billing, separate Codex and Claude consent, subscription preference, local=false baseline",
              flush=True)

    def ordinary(self, agent):
        self.connect(agent)
        # A local-only URL stands in for an origin containing private
        # options. Neither hc mirror may retain that value.
        if agent == "studio":
            url = self.base.as_uri() + "/team/shop.git?token=PRIVATE_CANARY"
            self.run("git", "remote", "add", "origin", url)
            self.key = "team-shop"
        self.guidance(agent)
        self.confirm(agent)
        hosts = json.loads(self.run("hc", "machine", "ls").stdout)["machines"]
        assert [m["name"] for m in hosts] == (["mini"] if agent == "laptop" else ["studio"])
        p = self.preview()
        assert p["codex"]["machine"] == ("local" if agent == "laptop" else "studio"), p
        assert p["claude"]["machine"] is None and "CLI missing" in p["claude"]["reason"], p
        assert p["codex"]["worker"] == "mini", p
        assert p["remote_agent_worker"] == (None if agent == "laptop" else "mini"), p
        home = self.base / "laptop"
        (home / "parent").write_text(PARENT)
        address = "studio/totals" if agent == "studio" else "totals"
        with pipe(home / "event") as done:
            self.run("hc", "run", "--bg", "--name", "parent", "--", "sh", "-c",
                     'sh "$HOME/parent" > "$HOME/transcript" 2>&1')
            try:
                assert event(done, 45) == b"0"
            except AssertionError:
                print((home / "transcript").read_text())
                print(self.run("hc", "read", address).stdout.decode())
                raise
        output = self.run("hc", "read", address).stdout.decode()
        assert "PRIVATE_CANARY" not in output
        for line in (f"Agent on {agent}", "Build passed on mini", "Test ran on mini",
                     "expected 50", "Test exit 23", "Report returned"):
            assert line in output, output
        assert "reports to " in (home / "transcript").read_text()
        assert (home / "reply").read_text().strip() == "Total mismatch, see src/report"
        for host in ("laptop", "studio"):
            assert not (self.base / host / "installs").exists()
        session = self.env["mini"]["HC_SESSION"]
        assert (self.base / "mini/installs").read_text() == f"{session}\n"
        assert (self.base / "mini/steps").read_text() == f"{session} build\n{session} test\n"
        origin = "shop" if agent == "studio" else "manifest"
        setup = self.worker / "trees" / self.key / "1/build/setup"
        assert setup.read_text() == f"{session} {origin}\n", setup.read_text()
        self.private()
        assert b"report" in self.run("herdr-pool", "diff", "totals").stdout
        self.run("herdr-pool", "pull", "totals", "--apply")
        assert (self.repo / "src/report").read_text() == "compiled\ntotal mismatch\n"
        assert (self.repo / "item").read_text() == "staged\ndirty\nedit\n"
        assert not (self.repo / "build").exists()
        self.run("herdr-pool", "rm", "totals")
        self.clean()
        print(f"ok  {agent} sign-in, {session} installed once, built, returned exit 23 and edits, parent reply, diff/pull/rm",
              flush=True)


@contextmanager
def laboratory():
    with tempfile.TemporaryDirectory(prefix="hpflow.", dir="/tmp") as work:
        lab = Workflow(Path(work))
        try:
            yield lab
        finally:
            lab.stop()


if __name__ == "__main__":
    for case in sys.argv[1:] or ["studio", "laptop", "access", "refs", "reftable", "state", "isolation", "fallback", "billing"]:
        with laboratory() as lab:
            if case in ("studio", "laptop"):
                lab.ordinary(case)
            elif case == "access":
                lab.access()
            elif case == "refs":
                lab.refs()
            elif case == "reftable":
                lab.reftable()
            elif case == "state":
                lab.state()
            elif case == "isolation":
                lab.isolation()
            elif case == "sandbox":
                lab.sandbox()
            elif case == "fallback":
                lab.fallback()
            elif case == "billing":
                lab.billing()
            else:
                raise ValueError(case)
