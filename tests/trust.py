#!/usr/bin/env python3
"""cargo build --locked && python3 tests/trust.py

Real scratch hc connections, fake Claude, no SSH. Inspect requests AND
replies, including the bytes inside machine.exec's base64 fields.
"""
import base64
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile

from exec import Lab, ROOT, script


PRIVATE = b"PRIVATE_TRUST_"
SETTINGS = {
    "oauthAccount": {"emailAddress": "PRIVATE_TRUST_ACCOUNT@example.test"},
    "mcpServers": {"demo": {"env": {"TOKEN": "PRIVATE_TRUST_MCP"}}},
    "counter": 123456789012345678901234,
    "projects": {"/different": {"allowedTools": ["PRIVATE_TRUST_TOOL"]}},
    "theme": "dark",
}


def trace():
    """Keep only pass/fail and status metadata, never a copy of the traffic."""
    audit = Path(os.environ["AUDIT"])

    def record(line):
        with audit.open("a") as out:
            print(line, file=out)

    def inspect(direction, raw):
        msg = json.loads(raw)
        obj = msg.get("result") or msg.get("params") or {}
        blocks = [raw]
        if isinstance(obj, dict):
            for key in ("input", "stdout", "stderr", "data"):
                if isinstance(obj.get(key), str):
                    blocks.append(base64.b64decode(obj[key]))
        if any(PRIVATE in block for block in blocks):
            record("leak " + direction)
        return msg

    with sp.Popen(["hc", "connect"], stdin=sp.PIPE, stdout=sp.PIPE) as hc:
        for line in sys.stdin.buffer:
            request = inspect("request", line)
            p = request["params"]
            trust = request["method"] == "machine.exec" and ".claude.json" in " ".join(p["argv"])
            if trust:
                if p.get("input") or set(p["env"]) - {"PATH", "CLAUDE_CONFIG_DIR"}:
                    record("unexpected input")
                if "TRUST_PATH" in os.environ:
                    # Limit runtime availability just for the trust command.
                    p["env"]["PATH"] = os.environ["TRUST_PATH"]
                    line = json.dumps(request).encode() + b"\n"
                if "TARGET_PROFILE" in os.environ:
                    # The target can have a profile the caller doesn't know.
                    p["env"]["CLAUDE_CONFIG_DIR"] = os.environ["TARGET_PROFILE"]
                    line = json.dumps(request).encode() + b"\n"
            hc.stdin.write(line)
            hc.stdin.flush()
            for reply in hc.stdout:
                msg = inspect("reply", reply)
                done = msg.get("id") == request["id"]
                if done and trust:
                    result = msg.get("result", {})
                    record("trust " + str(result.get("code")))
                    if result.get("stdout") or result.get("stderr"):
                        record("unexpected output")
                    if "SIMULATE_RPC_ERROR" in os.environ:
                        # Inject a noisy transport failure after inspecting
                        # the real wire reply. Its details must stay private.
                        error = {"code": -32000, "message": "PRIVATE_TRUST_RPC",
                                 "data": {"hint": "PRIVATE_TRUST_HINT"}}
                        reply = json.dumps({"id": request["id"], "jsonrpc": "2.0", "error": error}).encode() + b"\n"
                sys.stdout.buffer.write(reply)
                sys.stdout.buffer.flush()
                if done:
                    break


def setup(lab):
    root = lab.base
    home = root / "studio"
    audit = root / "audit"
    relay = root / "relay"
    script(relay, f'#!/bin/sh\nexec "{sys.executable}" -B "{Path(__file__).resolve()}" "$@"\n')
    script(home / "bin/claude", """#!/bin/sh
if [ "$*" = "auth status" ]; then echo '{"loggedIn":true,"authMethod":"claude.ai"}'; fi
""")
    target = home / ".claude.json"
    target.write_text(json.dumps(SETTINGS))
    target.chmod(0o600)
    profile = home / "work profile"
    profile.mkdir()
    (profile / ".claude.json").write_text(json.dumps(SETTINGS))
    for who in ("laptop", "studio"):
        templates = root / who / ".config/herdr-core/templates"
        templates.mkdir(parents=True)
        (templates / "work.md").write_text(
            f"---\ndescription: review\ncommand: env CLAUDE_CONFIG_DIR='{profile}' claude\n---\n")
    lab.add("laptop", "studio")
    lab.config.write_text("")
    return {"HERDR_POOL_HC": str(relay), "AUDIT": str(audit), "HERDR_POOL_STATE": str(root / "state.json")}


def fallback_race(root):
    """Interleave a second writer at the fallback's compare-before-rename."""
    spec = importlib.util.spec_from_file_location("fallback", ROOT / "src/trust.py")
    fallback = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fallback)
    home = root / "writer"
    home.mkdir()
    path = home / ".claude.json"
    path.write_text(json.dumps(SETTINGS))
    changed = json.dumps({**SETTINGS, "theme": "light"})
    read = fallback.read
    reads = []

    def edit(file):
        assert Path(file) == path.resolve()
        if reads:
            path.write_text(changed)
        reads.append(True)
        return read(file)

    fallback.read = edit
    from unittest.mock import patch
    with patch.dict(os.environ, HOME=str(home), CLAUDE_CONFIG_DIR=str(home)):
        assert fallback.update() == 35
        assert len(reads) == 2 and path.read_text() == changed and list(home.iterdir()) == [path]
        fallback.read = read
        exact = '{"n":1.123456789123456789}'
        path.write_text(exact)
        assert fallback.update() == 34 and path.read_text() == exact
    print("ok  concurrent edit and high-precision settings survive the Python writer", flush=True)


def exercise(lab):
    env = setup(lab)
    home = lab.base / "studio"
    target = home / ".claude.json"
    alternate = home / "work profile/.claude.json"
    audit = Path(env["AUDIT"])
    cache = Path(env["HERDR_POOL_STATE"])
    mirror = (home / ".herdr-pool/repos" / (lab.key + ".git")).resolve()

    def run(status, agent="claude", warning=None, **extra):
        audit.write_text("")
        result = lab.run("herdr-pool", "run", "--on", "studio", "--no-setup", "--json",
                         "--name", "review", agent, extra={**env, **extra})
        report = audit.read_text()
        assert "leak" not in report and "unexpected" not in report, report
        assert report.splitlines() == ([] if status is None else [f"trust {status}"]), report
        assert PRIVATE not in result.stdout + result.stderr + cache.read_bytes()
        assert "work profile" not in cache.read_text()
        job, = json.loads(result.stdout)
        assert job["machine"] == "studio"
        if warning:
            assert warning in result.stderr.decode() and f"hc attach {job['address']}" in result.stderr.decode()
        else:
            assert b"hc attach" not in result.stderr
        lab.run("herdr-pool", "rm", "--force", job["address"])

    def check(file):
        config = json.loads(file.read_text())
        assert config["projects"].pop(str(mirror))["hasTrustDialogAccepted"] is True
        assert config == SETTINGS

    before = target.stat().st_ino
    run(20)
    check(target)
    assert target.stat().st_mode & 0o777 == 0o600 and target.stat().st_ino != before
    default = target.read_bytes()
    inode = target.stat().st_ino
    run(21)
    assert target.stat().st_ino == inode
    assert lab.key in cache.read_text()
    run(30, "work")
    check(alternate)
    assert target.read_bytes() == default and target.stat().st_ino == inode
    alternate.write_text(json.dumps(SETTINGS))
    run(30, TARGET_PROFILE=str(alternate.parent))
    check(alternate)
    print("ok  silent native update, default cache and isolated template profile", flush=True)

    def refusal_checks():
        alternate.write_text(json.dumps(SETTINGS))
        contents, inode = alternate.read_bytes(), alternate.stat().st_ino
        fd = os.open(alternate.parent, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            run(35, "work", "could not be updated safely")
        finally:
            os.close(fd)
        alternate.chmod(0o400)
        run(35, "work", "could not be updated safely")
        assert alternate.read_bytes() == contents and alternate.stat().st_ino == inode
        assert alternate.stat().st_mode & 0o777 == 0o400
        alternate.chmod(0o600)
        alternate.write_text('{"projects":["PRIVATE_TRUST_DATA"]}')
        run(34, "work", "invalid or unexpected JSON")
        assert alternate.read_text() == '{"projects":["PRIVATE_TRUST_DATA"]}'
        assert list(alternate.parent.iterdir()) == [alternate]

    refusal_checks()
    # A worker with hc alone, and one with an older herdr-pool.
    pool = home / "bin/herdr-pool"
    pool.unlink()
    refusal_checks()
    print("ok  both writers respect locks, read-only files and unexpected project data", flush=True)
    alternate.write_text(json.dumps(SETTINGS))
    alternate.chmod(0o640)
    run(30, "work")
    check(alternate)
    assert alternate.stat().st_mode & 0o777 == 0o640
    inode = alternate.stat().st_ino
    script(pool, "#!/bin/sh\necho PRIVATE_TRUST_OLD >&2\nexit 2\n")
    run(31, "work")
    assert alternate.stat().st_ino == inode
    script(pool, "#!/bin/sh\necho PRIVATE_TRUST_ERROR\necho PRIVATE_TRUST_DIAGNOSTIC >&2\nexit 1\n")
    run(38, "work", "could not be confirmed")
    run(38, "work", "could not be confirmed", SIMULATE_RPC_ERROR="yes")
    run(36, "work", "No supported JSON", TRUST_PATH="/nonexistent")
    assert alternate.stat().st_ino == inode
    print("ok  isolated Python fallback, older pool, private tool failures and manual remedy", flush=True)

    pool.unlink()
    alternate.write_text('{"projects":{"other":"PRIVATE_TRUST_BROKEN"')
    before = alternate.read_bytes()
    run(34, "work", "invalid or unexpected JSON")
    assert alternate.read_bytes() == before
    alternate.unlink()
    alternate.symlink_to(target)
    run(33, "work", "symlink")
    assert alternate.is_symlink() and target.read_bytes() == default
    alternate.unlink()
    run(32, "work")
    assert not alternate.exists()
    alternate.write_text(json.dumps(SETTINGS))
    lab.config.write_text("[defaults]\ntrust = false\n")
    run(None, "work")
    assert json.loads(alternate.read_text()) == SETTINGS
    print("ok  invalid JSON, symlink, missing settings and trust=false", flush=True)


if __name__ == "__main__":
    if sys.argv[1:] == ["connect"]:
        trace()
    else:
        with tempfile.TemporaryDirectory(prefix="hp-trust.", dir="/tmp") as work:
            fallback_race(Path(work))
            lab = Lab(Path(work))
            try:
                exercise(lab)
            finally:
                lab.stop()
