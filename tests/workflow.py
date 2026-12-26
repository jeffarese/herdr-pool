#!/usr/bin/env python3
"""cargo build --locked && python3 -B tests/workflow.py [studio|laptop|fallback|billing]

One ordinary run from a parent terminal, with an unsigned build worker and a
stand-in for the agent. Each core has its own disposable home and PATH.
"""
from contextlib import contextmanager
import json
from pathlib import Path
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
      echo "Logged in using ChatGPT"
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
test ! -f build/setup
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
            assert b"herdr-pool config" in output and b"can use mini for setup" in output, output
            assert b"herdr-pool run codex" in output and b"on the agent computer" in output, output
            assert b"PRIVATE_CANARY" not in output
        check = self.run("herdr-pool", "doctor").stdout
        assert b"PRIVATE_CANARY" not in check
        assert b"setup and builds on mini" in check, check
        if agent == "laptop":
            assert b"no agent login needed" in check, check
        else:
            assert b"codex signed out" in check and b"run codex login" in check, check

    def launch(self, name, agent, *args, tool="codex", prompt="Review totals"):
        launch = self.run("herdr-pool", "run", "--json", "--name", name, *args, tool, *([prompt] if prompt else []))
        assert b"PRIVATE_CANARY" not in launch.stdout + launch.stderr
        if (self.base / agent / "provider").exists():
            assert b"charges may apply" in launch.stderr
        job, = json.loads(launch.stdout)
        assert job["machine"] == ("local" if agent == "laptop" else agent), job
        status = self.run("herdr-pool", "wait", name, "--timeout", "30").stdout
        output = self.run("hc", "read", job["address"]).stdout.decode()
        assert b"exited (0)" in status and f"Agent on {agent}" in output, (status, output)
        prompt = (self.base / agent / "prompt").read_text()
        self.run("herdr-pool", "rm", "--force", name)
        return prompt

    def fallback(self):
        self.connect("studio", worker=False)
        host = self.base / "studio"
        here, there = self.env["studio"]["HC_SESSION"], self.env["mini"]["HC_SESSION"]
        installed = host / "installs"
        mode = host / "mode"
        mode.write_text("absent")
        p = self.preview()["codex"]
        assert p["worker"] is None and "from studio" in p["worker_help"], p
        assert "herdr-pool exec" not in self.launch("absent", "studio")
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
            prompt = self.launch(cause, "studio", "--fresh")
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
    for case in sys.argv[1:] or ["studio", "laptop", "fallback", "billing"]:
        with laboratory() as lab:
            if case in ("studio", "laptop"):
                lab.ordinary(case)
            elif case == "fallback":
                lab.fallback()
            elif case == "billing":
                lab.billing()
            else:
                raise ValueError(case)
