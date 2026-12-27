"""CLI privacy fixture. All profiles, machines, login shells and markers are synthetic."""

import base64
import json
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import sys
import tempfile

# An opaque canary. Neither the word "secret" nor a known key prefix
# should be necessary to keep account data on its original machine.
MARKER = "q7NVvf2mT4p3yZWk"
MACHINES = ["studio", "mini"]
TOOLS = "/usr/bin:/bin:/usr/sbin:/sbin"


def clean(data, where):
    if MARKER.encode() in data:
        raise AssertionError("private data reached " + where)


def policy(name):
    return {
        "schema": 1, "core_id": name + "-id", "reservations": {},
        "policy": {
            "agents": ["claude", "gemini"] if name == "studio" else [], "paused": False,
            "lend_compute": name == "mini", "helpers": [],
            "limits": {"max_agents": 8, "max_jobs": 2, "min_free_pct": 10, "max_load_per_core": 1.0},
        },
    }


def rpc(root, method, params):
    name = params.get("on", "local")
    home = root / name
    if method == "server.status":
        return {"core": {"id": "local-id", "name": "laptop"}, "version": "0.1.23"}
    if method == "terminal.list":
        return {"terminals": [], "machines": [
            {"name": n, "id": n + "-id", "host": n, "state": "connected", "version": "0.1.23"}
            for n in MACHINES
        ]}
    if method == "templates.list":
        return {"templates": [{"name": "reviewer", "command": "claude"}]}
    if method in ("doc.get", "doc.set"):
        if params["name"] == "herdr-pool-capacity":
            assert method == "doc.get"
            if (home / "legacy").exists():
                return {"value": None, "version": 0}
            return {"value": policy(name), "version": 1}
        assert params["name"] == "herdr-pool"
        file = home / "leases.json"
        doc = json.loads(file.read_text()) if file.exists() else {"value": None, "version": 0}
        if method == "doc.set":
            assert doc["version"] == params["version"]
            doc = {"value": params["value"], "version": doc["version"] + 1}
            file.write_text(json.dumps(doc))
        return doc
    if method == "file.write":
        path = Path(params["path"])
        assert name == "studio" and path.parent == home / "config/herdr-core/templates"
        assert path.name == "reviewer.md" or (path.name == "other.md" and (home / "legacy").exists())
        body = base64.b64decode(params["data"])
        clean(body, "template body")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(body)
        return {}
    if method == "terminal.run":
        assert set(params["env"]) <= {"PATH"}
        clean(json.dumps(params["labels"]).encode(), "labels")
        return {"address": "t7", "first_message": {"sent": params["name"] != "retry"}}
    assert method == "machine.exec"
    assert set(params["env"]) <= {"PATH"}
    env = {
        "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
        "SHELL": str(home / "shell"), "PATH": str(home / "bin") + ":" + TOOLS,
        "CLAUDE_CONFIG_DIR": str(home / "profile"), "PRIVATE_INPUT": MARKER,
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": str(home / "gitconfig"),
        "TMPDIR": str(home),
    }
    env.update(params["env"])
    data = base64.b64decode(params.get("input", ""))
    clean(data, "machine input")
    args = params["argv"]
    if "auth status --json" in args[2]:
        assert name == "studio"
        assert args[4:] == ["agent", "claude", "agent", "gemini"]
    elif 'result=$("$hp_python" -I -S' in args[2]:
        assert name == "studio"
        with (root / "edits").open("a") as out:
            out.write("edit\n")
    proc = subprocess.run(args, cwd=home, env=env, input=data, capture_output=True, timeout=15)
    clean(proc.stdout, "host stdout")
    clean(proc.stderr, "host stderr")
    return {"code": proc.returncode, "stdout": base64.b64encode(proc.stdout).decode(),
            "stderr": base64.b64encode(proc.stderr).decode()}


def connect(root):
    for line in sys.stdin.buffer:
        try:
            message = json.loads(line)
            clean(line, "hc request")
            result = rpc(root, message["method"], message["params"])
            response = json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result})
            clean(response.encode(), "hc reply")
            print(response, flush=True)
        except Exception as error:
            # Even an assertion from a request that the CLI can tolerate
            # (e.g. optional trust) must fail this test.
            with (root / "failures").open("a") as file:
                file.write(type(error).__name__ + " in " + message["method"] + "\n")
            raise


def script(path, text):
    path.write_text("#!/bin/sh\n" + text + "\n")
    path.chmod(0o700)


def concurrent_writer(root):
    """A non-cooperating writer changes the file just before replacement."""
    host = runpy.run_path(str(Path(__file__).resolve().parents[1] / "src/trust.py"))
    profile = root / "writer.json"
    original = host["snapshot"]
    for always in [False, True]:
        calls = 0

        def race(path):
            nonlocal calls
            calls += 1
            if calls == 2 or (always and calls % 2 == 0):
                profile.write_text(json.dumps({"change": calls, "account": MARKER}))
            return original(path)

        profile.write_text("{}")
        host["update"].__globals__["snapshot"] = race
        outcome = host["update"](str(profile), "/repo.git")
        result = json.loads(profile.read_text())
        assert result["account"] == MARKER
        if always:
            assert outcome == "changed" and result["change"] == 6 and "projects" not in result
        else:
            assert outcome == "added" and result["change"] == 2
            assert result["projects"]["/repo.git"]["hasTrustDialogAccepted"]
        assert not list(root.glob(".herdr-trust-*"))


def exercise(root, binary):
    concurrent_writer(root)
    local = root / "local"
    studio = root / "studio"
    mini = root / "mini"
    repo = root / "orchard"
    repo.mkdir()
    for home in [local, studio, mini]:
        (home / "bin").mkdir(parents=True)
        (home / "bin/python3").symlink_to(sys.executable)
        # The login shell's startup chatter and an unsafe PATH entry
        # must be filtered before sending the response.
        script(home / "shell", 'echo "$PRIVATE_INPUT"\nPATH="$PATH:/key=$PRIVATE_INPUT" exec /bin/sh -c "$2"')
        script(home / "install", 'test -z "$PRIVATE_INPUT" || exit 44\n'
               'echo "' + MARKER + '"\necho "' + MARKER + '" >&2\ntest ! -f "$HOME/fail"')
    (studio / "profile").mkdir()
    profile = studio / "profile/.claude.json"
    initial = json.dumps({"account": MARKER, "projects": {}})
    profile.write_text(initial)
    (studio / "gitconfig").write_text("[user]\nname = " + MARKER + "\nemail = " + MARKER + "@example.invalid\n")
    script(studio / "bin/claude", 'echo "claude 1.2.3 $PRIVATE_INPUT"\necho "$PRIVATE_INPUT" >&2')
    templates = local / "config/herdr-core/templates"
    templates.mkdir(parents=True)
    normal = "---\ndescription: Code review\ncommand: claude\n---\nReview the current changes.\n"
    (templates / "reviewer.md").write_text(normal)
    (templates / "other.md").write_text(normal.replace("claude", "codex"))
    (templates / "key.md").write_text(normal.replace("claude", "env API_KEY=" + MARKER + " claude"))
    (templates / "body.md").write_text(normal + "Authorization: Bearer " + MARKER)
    (templates / "linked.md").symlink_to(profile)

    hc = root / "hc"
    script(hc, "exec " + shlex.quote(sys.executable) + " -I -S "
           + shlex.quote(str(Path(__file__).resolve())) + ' "$@"')
    cfg = local / "config.toml"
    cfg.write_text("")
    env = {
        "HOME": str(local), "XDG_CONFIG_HOME": str(local / "config"),
        "HERDR_POOL_CONFIG": str(cfg), "HERDR_POOL_STATE": str(local / "cache.json"),
        "HERDR_POOL_HC": str(hc), "HERDR_POOL_PLAIN": "1", "FIXTURE": str(root),
        "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
        "OPENAI_API_KEY": MARKER, "ANTHROPIC_API_KEY": MARKER,
        "PATH": TOOLS, "TMPDIR": str(root),
    }

    def git(*args):
        subprocess.run(["git", *args], env=env, cwd=repo, check=True, capture_output=True)

    def cli(*args, expected=0):
        proc = subprocess.run([binary, *args], cwd=repo, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, timeout=40)
        clean(proc.stdout, "CLI output")
        if (root / "failures").exists():
            raise AssertionError((root / "failures").read_text())
        output = proc.stdout.decode()
        if proc.returncode != expected:
            raise AssertionError(" ".join(args) + " failed: " + output)
        return output

    git("init", "-q", "-b", "main")
    (repo / ".herdr-pool.toml").write_text("setup = 'sh \"$HOME/install\"'\n")
    (repo / "src.txt").write_text("current edits\n")
    git("add", "-A")
    git("-c", "user.name=Sample", "-c", "user.email=sample@example.invalid", "commit", "-qm", "start")
    unsafe = '[remote "origin"]\nurl = https://user:' + MARKER + '@example.invalid/acme/orchard.git\n'
    with (repo / ".git/config").open("a") as f:
        f.write(unsafe)
    refresh = cli("refresh")
    assert "1 hc template copied" in refresh and "compute only, no templates copied" in refresh
    assert (studio / "config/herdr-core/templates/reviewer.md").read_text() == normal
    assert not (mini / "config").exists()
    (mini / "legacy").touch()
    assert "no hc templates to copy" in cli("refresh", "--on", "mini")
    (mini / "legacy").unlink()
    assert not (mini / "config").exists()
    for home in [local, studio]:
        (home / "legacy").touch()
    assert "2 hc templates copied" in cli("refresh", "--on", "studio")
    for home in [local, studio]:
        (home / "legacy").unlink()
    script(studio / "bin/gemini", 'test "$*" = --version || exit 1\necho "gemini 4.5.6"')
    doctor = cli("doctor", "--on", "studio,mini", expected=1)
    assert "claude 1.2.3 (unverified)" in doctor and "gemini 4.5.6 (unverified)" in doctor
    script(studio / "bin/claude", r"""
case "$*" in
  --version) echo "claude 1.2.3 $PRIVATE_INPUT" ;;
  'auth status --json')
    echo "$PRIVATE_INPUT" >&2
    if test -f "$HOME/out"; then
      printf '{"loggedIn":false,"email":"%s"}\n' "$PRIVATE_INPUT"; exit 1
    fi
    printf '{"loggedIn":true,"email":"%s"}\n' "$PRIVATE_INPUT" ;;
  *) exit 2 ;;
esac""")
    assert "claude 1.2.3 (signed in)" in cli("doctor", "--on", "studio", expected=1)
    (studio / "out").touch()
    doctor = cli("doctor", "--refresh", "--on", "studio", expected=1)
    assert "claude 1.2.3 (signed out)" in doctor and "sign in on that computer" in doctor
    (studio / "out").unlink()
    # These compatibility checks exercise manual, legacy launches, including
    # a host without a working Python login check. Shared runs are covered
    # separately by the placement fixture with versioned capacity documents.
    for home in [local, studio, mini]:
        (home / "legacy").touch()
    cfg.write_text("[defaults]\ntrust = false\n")
    cli("run", "--on", "studio", "--name", "manual", "reviewer", "Review changes")
    assert profile.read_text() == initial and not (root / "edits").exists()
    cfg.write_text("")
    cli("run", "--on", "studio", "--name", "retry", "reviewer", "Review changes")
    mirror, = (studio / ".herdr-pool/repos").glob("*.git")
    assert mirror.name == "acme-orchard.git"
    doc = json.loads(profile.read_text())
    assert doc["account"] == MARKER and doc["projects"][str(mirror)]["hasTrustDialogAccepted"]
    profile.write_text(initial)
    cli("run", "--on", "studio", "--name", "review", "reviewer", "Review changes")
    assert (root / "edits").read_text().count("edit") == 2
    assert json.loads(profile.read_text())["projects"][str(mirror)]["hasTrustDialogAccepted"]
    clean((mirror / "config").read_bytes(), "mirror origin")
    assert "remote " not in (mirror / "config").read_text()
    assert (studio / ".herdr-pool/trees" / mirror.stem / "1/src.txt").read_text() == "current edits\n"

    # Existing mirrors created by older clients must not expose their URLs.
    with (mirror / "config").open("a") as f:
        f.write(unsafe)
    assert json.loads(cli("repos", "--on", "studio", "--json"))["copies"][0]["origin"] == ""
    listing = cli("repos", "--on", "studio")
    assert "no origin" in listing
    env["HERDR_POOL_STATE"] = str(local / "retry-cache.json")
    profile.rename(studio / "profile/existing")
    profile.symlink_to("existing")
    attach = cli("run", "--on", "studio", "--name", "check", "claude", "Check the build")
    assert "hc attach studio/t7" in attach and profile.is_symlink()
    # Even a noisy interpreter or shim must produce a bounded status reply.
    (studio / "bin/python3").unlink()
    script(studio / "bin/python3", 'echo "$PRIVATE_INPUT"\necho "$PRIVATE_INPUT" >&2')
    assert "hc attach studio/t7" in cli("run", "--on", "studio", "--name", "noisy", "claude")
    script(studio / "bin/python3", "exit 127")
    missing = cli("run", "--on", "studio", "--name", "missing", "claude")
    assert "Python 3" in missing and "hc attach studio/t7" in missing
    (studio / "fail").touch()
    failure = cli("run", "--on", "studio", "--name", "install", "--", "true", expected=1)
    assert "dependency setup failed" in failure
    cfg.write_text('[repo.orchard]\nsetup = "API_KEY=' + MARKER + ' npm ci"\n')
    assert "private settings" in cli("run", "--on", "studio", "--name", "bad", "--", "true", expected=1)
    cfg.write_text("")
    cli("run", "--on", "mini", "--name", "build", "--", "true")
    assert not (mini / "profile").exists()
    for base in [mini / ".herdr-pool", studio / ".herdr-pool/trees"]:
        assert not list(base.rglob("*.setup.log"))
        for path in base.rglob("*"):
            if path.is_file():
                clean(path.read_bytes(), "helper or setup files")
    for path in list(local.glob("*.json")) + list(root.glob("*/leases.json")):
        clean(path.read_bytes(), "state or leases")
    assert not (root / "failures").exists()
    print("ok  role-based refresh, host trust, bundle, listings, success and failure")
    print("$ herdr-pool refresh\n" + refresh, end="")
    print("$ herdr-pool repos --on studio\n" + listing, end="")
    print('$ herdr-pool run --on studio --name check claude "Check the build"\n' + attach, end="")


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        connect(Path(os.environ["FIXTURE"]))
    else:
        with tempfile.TemporaryDirectory(prefix="pool-privacy-") as work:
            exercise(Path(work).resolve(), str(Path(sys.argv[1]).resolve()))
