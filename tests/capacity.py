#!/usr/bin/env python3
"""cargo build --locked && python3 tests/capacity.py [case ...]

Two independent hc callers both reach a single worker. Reuse exec.py's
disposable cores, fixture repository and clean environments. No ssh, live
logins or host load assumptions. Pipes synchronize competing operations.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import select
import shlex
import signal
import subprocess as sp
import sys
import tempfile
import threading
import time

fixtures = runpy.run_path(str(Path(__file__).with_name("exec.py")))
script = fixtures["script"]
SLOTS = "herdr-pool-slots"
HOLD = 'echo ready > "$HOME/ready"; read -r line < "$HOME/gate"'
CONFIG = """[defaults]
max_agents = 1
max_jobs = 1
[machine.mini]
tags = ["fast"]
"""


# Keep real target persistence, transport and launches. Control load or
# corrupt exactly one class of response. Never inspect a login result.
RELAY = r"""
import base64, json, os, select, subprocess, sys, time
from pathlib import Path
mode = os.environ["MODE"]
home = Path(os.environ["HOME"])
exited = False
releasing = False
actions = {"delete": 'rm -rf "$trees" "$mirror"', "purge": 'slot=$3 job=$4 purge=$5', "sweep": 'rm -rf "$root/tmp"'}

def event(text):
    with (home / "observe").open("w") as f:
        print(text, file=f)

def pause():
    if not (home / "paused").exists():
        (home / "paused").touch()
        event(mode)
        (home / "resume").open().readline()

def reply(result):
    print(json.dumps({"id": r["id"], "result": result}), flush=True)

with subprocess.Popen(["hc", "connect"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as hc:
    for line in sys.stdin.buffer:
        r = json.loads(line)
        method, p = r["method"], r["params"]
        on = p.get("on", "local")
        slots = method == "doc.set" and p["name"] == "herdr-pool-slots"
        launch = method == "terminal.run" and "herdr-pool" in p["labels"]
        tree = p.get("name") == "herdr-pool" and on == "mini"
        # Exec releases on a fresh line with an exact terminal lookup.
        # Pace just those replies like a link with a 400 ms round trip.
        if mode == "slow-release" and method == "terminal.get":
            releasing = True
        if mode == "outage" and (home / "down").exists():
            sys.exit(0)
        if mode == "drop-output" and exited and method == "machine.exec" and b"count out" in line:
            sys.exit(0)
        if mode == "drop-files" and method == "machine.exec" and any(a.endswith(".result.bundle") for a in p["argv"]):
            sys.exit(0)
        if mode == "missing-tree" and tree and method == "doc.get":
            print(json.dumps({"id": r["id"], "error": {"message": "no reply", "data": {"kind": "unreachable"}}}), flush=True)
            continue
        if mode == "get-tree" and tree and method == "doc.get":
            if os.environ.get("SKIP_NAME_LOOKUP") and not (home / "seen").exists():
                (home / "seen").touch()
            else:
                pause()
        if mode == "defer-tree" and tree and method == "doc.set" and not (home / "paused").exists():
            (home / "pending").write_text(json.dumps(p))
            pause()
        if mode == "ship" and method == "machine.exec" and b"new_mirror from_origin" in line:
            pause()
        if mode == "returning" and method == "machine.exec" and any(a.endswith(".result.bundle") for a in p["argv"]):
            pause()
        if on == "mini" and method == "machine.exec":
            script = " ".join(p["argv"])
            if mode in actions and actions[mode] in script:
                pause()
            if mode.startswith("active-"):
                action = actions[mode[len("active-"):]]
                if action in script:
                    # The worker has claimed its marker. Hold the shell
                    # immediately before it touches the protected files.
                    gate = 'echo ready > "$HOME/ready"; read -r line < "$HOME/gate"\n'
                    p["argv"] = [s.replace(action, gate + action) for s in p["argv"]]
                    line = json.dumps(r).encode() + b"\n"
        if mode == "stalled-cancel":
            if method == "terminal.wait":
                (home / "waiting").touch()
                event("waiting")
                sys.stdin.read()
                sys.exit(0)
            if (home / "waiting").exists() and tree and method == "doc.get":
                if not (home / "checking").exists():
                    (home / "checking").touch()
                    event("checking")
                sys.stdin.read()
                sys.exit(0)
        if mode in ("old", "older") and tree and method == "doc.set":
            # Round-trip an unrelated update as clients predating these
            # fields did. Only touch the held foreground entry.
            for entries in p["value"]["trees"].values():
                for owner in entries.values():
                    if owner and owner["kind"] == "exec":
                        owner.pop("collector", None)
                        if mode == "older":
                            owner.pop("claim", None)
            line = json.dumps(r).encode() + b"\n"
        if mode == "dispatch" and launch:
            pause()
        if mode == "rediscover" and method == "terminal.list" and p.get("all"):
            if (home / "seen").exists():
                pause()
            (home / "seen").touch()
        if mode == "reserve" and method == "terminal.list" and p.get("all"):
            if (home / "seen").exists():
                (home / "seen").unlink()
                event("retry")
            elif not (home / "retry").exists():
                (home / "seen").touch()
                (home / "retry").touch()
        if method == "machine.exec" and b"kern.memorystatus_level" in line:
            if mode == "slow" and on == "mini":
                sys.stdin.read()
                sys.exit(1)
            load = b"2 5.2 7\n" if on == "local" else b"12 0.6 80\n"
            reply({"code": 0, "stdout": base64.b64encode(load).decode()})
            continue
        if mode == "advanced" and method == "machine.exec" and p["argv"] == ["/bin/date", "+%s"]:
            reply({"code": 0, "stdout": base64.b64encode(str(int(time.time()) + 120).encode()).decode()})
            continue
        if mode == "conflict" and slots and not (home / "conflict").exists():
            (home / "conflict").touch()
            print(json.dumps({"id": r["id"], "error": {"data": {"kind": "conflict"}}}), flush=True)
            continue
        if mode == "refused" and launch:
            print(json.dumps({"id": r["id"], "error": {"message": "refused", "data": {"kind": "spawn_failed"}}}), flush=True)
            continue
        hc.stdin.write(line)
        hc.stdin.flush()
        for data in hc.stdout:
            response = json.loads(data)
            if response.get("id") != r["id"]:
                continue
            if releasing and select.select([sys.stdin], [], [], 0.4)[0]:
                sys.exit(0)  # caller closed its end before the reply
            if mode == "set-tree" and tree and method == "doc.set" and "result" in response:
                pause()
            if mode == "ack" and launch and "result" in response:
                pause()
            if mode.startswith("lost-cleanup-") and method == "machine.exec" and on == "mini":
                action = actions[mode[len("lost-cleanup-"):]]
                if action in script:
                    assert response["result"]["code"] == 0
                    sys.exit(0)
            if method == "terminal.wait" and response.get("result", {}).get("reason") == "exit":
                exited = True
                if mode == "shard-exit":
                    pause()
                if mode in ("drop-status", "drop-wait"):
                    sys.exit(0)
                if mode == "outage":
                    (home / "down").touch()
            if mode == "survey" and tree and method == "doc.get" and "result" in response:
                pause()
            if mode == "drop-status" and method == "terminal.get" and "result" in response:
                # Neither the interrupted wait nor a fresh read can tell.
                for field in ("exit_code", "signal"):
                    response["result"].pop(field, None)
                data = json.dumps(response).encode() + b"\n"
            if mode == "stale" and method == "terminal.list":
                # Simulate a previous occupant of the same short address.
                for t in response["result"]["terminals"]:
                    if t.get("name") == "alpha":
                        t["labels"]["herdr-pool.slot"] = "previous"
                data = json.dumps(response).encode() + b"\n"
            if mode == "reserve" and slots and "result" in response:
                pause()
            if mode == "late" and launch and "result" in response:
                sys.stdin.read()
                sys.exit(0)
            if (mode == "lost" and launch and on == "mini") or (mode == "lost-slot" and slots):
                sys.exit(0)
            if mode == "renew" and slots and p["value"]["claims"]:
                claim = next(iter(p["value"]["claims"].values()))
                if claim.get("name"):
                    event(claim["until"])
            if mode == "wait" and method == "terminal.list" and p.get("all"):
                event("discovered")
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
            break
"""


@contextmanager
def pipe(path):
    os.mkfifo(path)
    fd = os.open(path, os.O_RDWR | os.O_NONBLOCK)
    try:
        yield fd
    finally:
        os.close(fd)
        path.unlink()


def event(fd, timeout=12):
    assert select.select([fd], [], [], timeout)[0], "no event before deadline"
    return os.read(fd, 4096).strip()


class Pool(fixtures["Lab"]):
    def config_for_both(self, text=CONFIG):
        for caller in ("laptop", "studio"):
            (self.base / caller / ".config/herdr-pool/config.toml").write_text(text)

    def call(self, method, host="mini", expect_error=None, **params):
        with sp.Popen(["hc", "connect"], stdin=sp.PIPE, stdout=sp.PIPE, cwd=self.base, env=self.env[host]) as hc:
            hc.stdin.write(json.dumps(dict(id=1, jsonrpc="2.0", method=method, params=params)).encode() + b"\n")
            hc.stdin.flush()
            assert select.select([hc.stdout], [], [], 5)[0]
            response = json.loads(hc.stdout.readline())
            if expect_error:
                assert response["error"]["data"]["kind"] == expect_error, response
                return
            assert "result" in response, response
            return response["result"]

    def claims(self, host="mini"):
        return (self.call("doc.get", host, name=SLOTS)["value"] or {}).get("claims", {})

    @contextmanager
    def gates(self, host="mini"):
        home = self.base / host
        with pipe(home / "ready") as ready, pipe(home / "gate") as gate:
            yield ready, gate

    @contextmanager
    def process(self, *args, host="laptop", extra=None, cwd=None):
        with sp.Popen(["herdr-pool", *args], env={**self.env[host], **(extra or {})},
                      cwd=cwd or self.repo, stdout=sp.PIPE, stderr=sp.PIPE) as p:
            try:
                yield p
            finally:
                if p.poll() is None:
                    p.terminate()
                    try:
                        p.communicate(timeout=6)
                    except sp.TimeoutExpired:
                        p.kill()
                        p.communicate()

    def names(self):
        self.config_for_both("[defaults]\nmax_agents = 2\nmax_jobs = 2\n")
        other = self.base / "studio/shop"
        self.run("git", "clone", "-q", "--no-local", self.repo, other, host="studio")
        self.run("git", "remote", "remove", "origin", host="studio", cwd=other)
        (other / "item").write_text("studio\n")
        script(self.base / "mini/bin/codex", """#!/bin/sh
set -e
if [ "$1" = login ]; then echo "Logged in using ChatGPT"; exit; fi
echo answer >> item
git commit -qam answer
""" + HOLD + "\n")
        for stem, folder, cmd in [("same", other, ("codex",)), ("shared", self.repo, ("sh", "-c", HOLD))]:
            args = ("run", "--on", "mini", "--json", "--name", stem, "--raw", "--no-setup", *cmd)
            with self.gates() as (ready, _), self.pause() as (observed, resume):
                with self.process(*args, extra=self.relay("ship")) as first:
                    assert event(observed) == b"ship"
                    if folder == self.repo:
                        (folder / "item").write_text("newer snapshot\n")
                    first_pin = self.run("git", "rev-parse", "refs/herdr-pool/" + stem).stdout
                    b = json.loads(self.run("herdr-pool", *args, host="studio", cwd=folder).stdout)[0]
                    assert event(ready) == b"ready"
                    before = self.run("git", "rev-parse", "HEAD", cwd=b["dir"]).stdout
                    os.write(resume, b"resume\n")
                    out, err = first.communicate(timeout=15)
                    assert self.run("git", "rev-parse", "HEAD", cwd=b["dir"]).stdout == before, "live branch moved"
                    assert not self.run("git", "status", "--porcelain", cwd=b["dir"]).stdout
                    assert self.run("git", "rev-parse", "refs/herdr-pool/" + b["job"], cwd=folder).stdout.strip().decode() == b["base"]
                    assert self.run("git", "rev-parse", "refs/herdr-pool/" + stem).stdout == first_pin
                    assert first.returncode == 0 and json.loads(out)[0]["job"] == stem and b["job"] == stem + "-2", (out, err, b)
                    assert event(ready) == b"ready"
                    self.run("herdr-pool", "rm", "--force", b["job"], host="studio", cwd=folder)
                    self.run("herdr-pool", "rm", "--force", stem)
        print("ok  two clones and a shared checkout retain separate live branches, indexes and pins", flush=True)

        # A pair without trees can both choose the same name before
        # either terminal exists. Only the name claim can catch that.
        with self.pause() as (observed, resume):
            args = ("run", "--on", "mini", "--name", "outside", "true")
            env = dict(self.relay("get-tree"), SKIP_NAME_LOOKUP="1")
            with self.process(*args, cwd=self.base, extra=env) as first:
                assert event(observed) == b"get-tree"
                b = self.run("herdr-pool", *args, host="studio", cwd=self.base, code=1)
                assert b"outside is already in use" in b.stderr, b
                os.write(resume, b"resume\n")
                out, err = first.communicate(timeout=8)
                assert first.returncode == 0 and out.startswith(b"outside "), (out, err)
        print("ok  two pending jobs outside Git cannot use the same name", flush=True)

        self.run("herdr-pool", "run", "--on", "mini", "--name", "draft", "sh", "-c", "echo old > output")
        self.run("herdr-pool", "wait", "draft", "--timeout", "8")
        self.run("hc", "rm", "mini/draft")
        base = self.run("git", "rev-parse", "refs/herdr-pool/draft").stdout
        (self.repo / "item").write_text("next draft\n")
        second = self.run("herdr-pool", "run", "--json", "--name", "draft", "sh", "-c", "echo new > output", extra=self.relay("slow"))
        assert json.loads(second.stdout)[0]["job"] == "draft-2"
        assert self.run("git", "rev-parse", "refs/herdr-pool/draft").stdout == base
        assert self.run("herdr-pool", "cat", "draft", "output").stdout.strip() == b"old"
        print("ok  a slow target without a listed terminal retains its name and unpulled result", flush=True)

    @contextmanager
    def pause(self, host="laptop"):
        home = self.base / host
        (home / "paused").unlink(missing_ok=True)
        (home / "seen").unlink(missing_ok=True)
        with pipe(home / "observe") as observed, pipe(home / "resume") as resume:
            yield observed, resume

    def trees(self):
        return self.call("doc.get", name="herdr-pool")["value"]["trees"][self.key]

    @contextmanager
    def collecting(self, mode, command):
        # Stop after the caller has applied the result, immediately before
        # releasing the worker, without extending any production deadlines.
        if mode == "release":
            script(self.base / "laptop/bin/git", """#!/bin/sh
/usr/bin/git "$@" || exit $?
case "$*" in
  *"update-ref -d refs/heads/pool/exec-"*)
    echo release > "$HOME/observe"
    read -r line < "$HOME/resume"
    ;;
esac
""")
        with self.pause() as (observed, resume):
            with self.process("exec", "--no-setup", "--", "sh", "-c", command,
                              extra=self.relay(mode)) as proc:
                try:
                    assert event(observed, 25) == mode.encode()
                    slot, lease = next((s, v) for s, v in self.trees().items() if v and v.get("collector"))
                    assert self.call("terminal.get", terminal=lease["terminal"])["state"] == "finished"
                    assert not self.claims(), "finished foreground work still occupies capacity"
                    yield proc, slot, lease
                finally:
                    os.write(resume, b"continue\n")
                    proc.output = proc.communicate(timeout=15)

    def collection(self):
        command = 'echo marker-out; echo marker-err >&2; echo once >> "$HOME/count"; '
        for mode in ("shard-exit", "returning", "release"):
            change = "" if mode == "shard-exit" else f"echo {mode} > generated; "
            with self.collecting(mode, command + change + "exit 23") as (proc, slot, lease):
                job = lease["job"]
                tree = self.worker / "trees" / self.key / slot
                logs = self.worker / "tmp" / (job + ".exec")
                if mode == "returning":
                    assert (self.worker / "tmp" / (job + ".result.bundle")).is_file()
                    assert not (self.repo / "generated").exists()
                    pull = self.run("herdr-pool", "pull", job, "--force", host="studio", code=1)
                    assert b"Ctrl-C" in pull.stderr
                    # A second foreground command on the same origin uses a
                    # separate lock and must not release this command's lock.
                    self.run("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--", "true")
                if mode == "release":
                    assert (self.repo / "generated").read_text() == "release\n"
                if mode == "shard-exit":
                    result = self.run("herdr-pool", "gc", host="studio")
                    assert job.encode() in result.stdout and b"Ctrl-C" in result.stdout, result
                    # The checkout timestamp is stale even on the origin.
                    doc = self.call("doc.get", name="herdr-pool")
                    lease["since"] = 1
                    doc["value"]["trees"][self.key][slot] = lease
                    self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                    # The target clock is now well past slot expiry. The next
                    # command can run on mini but must get a different tree.
                    other = self.run("herdr-pool", "run", "--on", "mini", "--no-setup", "--name", "other",
                                     "--json", "true", host="studio", extra=self.relay("advanced"))
                    assert Path(json.loads(other.stdout)[0]["dir"]).resolve() != tree.resolve()
                    self.run("herdr-pool", "wait", "other", "--timeout", "8", host="studio")
                    gc = self.run("herdr-pool", "gc", host="studio")
                    assert b"gave back 1 tree" in gc.stdout and b"removed 1 finished terminal" in gc.stdout, gc
                for name, host, flags in [(job, "studio", []), ("mini/" + lease["terminal"], "laptop", ["--force", "--purge"])]:
                    rm = self.run("herdr-pool", "rm", name, *flags, host=host, code=1)
                    assert job.encode() in rm.stderr and b"Ctrl-C" in rm.stderr, rm
                for host in ("studio", "laptop"):
                    gc = self.run("herdr-pool", "gc", "--force", "--purge", host=host)
                    assert job.encode() in gc.stdout and b"Ctrl-C" in gc.stdout, gc
                for flags in ([], ["--all", "--agent-logs"]):
                    rm = self.run("herdr-pool", "repos", "rm", "--on", "mini", "--force", *flags, host="studio", code=1)
                    assert job.encode() in rm.stdout and b"Ctrl-C" in rm.stdout, rm
                assert self.trees()[slot] == lease and tree.is_dir()
                assert (logs / "out").read_bytes() == b"marker-out\n" and (logs / "err").read_bytes() == b"marker-err\n"
                assert self.call("terminal.get", terminal=lease["terminal"])["state"] == "finished"
            assert (proc.returncode, *proc.output) == (23, b"marker-out\n", b"marker-err\n"), (proc.returncode, proc.output)
            count = self.base / "mini/count"
            assert count.read_text() == "once\n" and not (self.base / "laptop/count").exists()
            count.unlink()
            if change:
                assert (self.repo / "generated").read_text() == mode + "\n"
            self.clean()
            print(f"ok  {mode} survives competing cleanup, both streams and status 23 returned once", flush=True)

    def orphan(self):
        with self.collecting("returning", "echo saved > result") as (proc, slot, lease):
            job = lease["job"]
            proc.kill()  # only this disposable foreground caller
            assert proc.wait(timeout=5) == -signal.SIGKILL
        # Keep the hc core fixed when changing just the pool state.
        original_core = self.base / "original-core"
        script(original_core, '#!/bin/sh\nunset XDG_STATE_HOME\nexec hc "$@"\n')
        for host, env in [("studio", {}), ("laptop", {"HERDR_POOL_STATE": str(self.base / "missing.json")}),
                          ("laptop", {"XDG_STATE_HOME": str(self.base / "different"), "HERDR_POOL_HC": str(original_core)})]:
            rm = self.run("herdr-pool", "rm", job, "--force", host=host, extra=env, code=1)
            assert (b"Ctrl-C" if host == "studio" else b"ownership") in rm.stderr, rm
            if env:
                assert b"original state folder" in rm.stderr and os.fsencode(next(iter(env.values()))) in rm.stderr, rm
                assert b"Ctrl-C" not in rm.stderr
            self.run("herdr-pool", "gc", "--force", "--purge", host=host, extra=env)
            assert self.trees()[slot] == lease
        self.run("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--", "true", host="studio", extra=self.relay("advanced"))
        gc = self.run("herdr-pool", "gc", "--purge")
        assert b"unpulled work" in gc.stdout and job.encode() in gc.stdout, gc
        self.run("herdr-pool", "pull", job)
        assert self.run("git", "show", f"pool/{job}:result").stdout == b"saved\n"
        self.run("herdr-pool", "gc", "--purge")
        self.clean()
        print("ok  only the original core reclaims a killed collector, preserving unpulled changes", flush=True)
        with self.collecting("returning", "echo discarded > ignored") as (proc, slot, lease):
            proof = self.base / "laptop/.local/state/herdr-pool/state.json.collectors"
            original = proof.rename(proof.with_suffix(".original"))
            proof.touch()
            try:
                # The replacement is unlocked. It proves nothing about the
                # caller still holding the original descriptor.
                self.run("herdr-pool", "gc", "--force", "--purge")
                assert self.trees()[slot] == lease
            finally:
                original.replace(proof)
            proc.kill()
            assert proc.wait(timeout=5) == -signal.SIGKILL
        self.run("herdr-pool", "rm", "mini/" + lease["terminal"], "--force", "--purge")
        self.clean()
        print("ok  a replaced lock file proves nothing, explicit force can discard a proven orphan", flush=True)

    def interrupt_return(self):
        with self.collecting("shard-exit", "echo partial > result; exit 23") as (proc, _, lease):
            proc.send_signal(signal.SIGINT)
            assert proc.wait(timeout=6) == 130
        _, err = proc.output
        assert b"interrupted" in err and b"changes saved" in err and not (self.repo / "result").exists(), err
        assert self.run("git", "show", "pool/" + lease["job"] + ":result").stdout == b"partial\n"
        self.clean()

        # A Ctrl-C at the original caller must work even when the file
        # transfer isn't answering. Keep the known status in the message.
        with self.collecting("returning", "echo intact > result; exit 23") as (proc, _, lease):
            proc.send_signal(signal.SIGINT)
            assert proc.wait(timeout=6) == 130
        job = lease["job"]
        _, err = proc.output
        assert b"interrupted" in err and b"Command exited 23" in err and b"not retried" in err, err
        assert b"herdr-pool pull " + job.encode() in err and not (self.repo / "result").exists()
        self.run("herdr-pool", "pull", job)
        assert self.run("git", "show", f"pool/{job}:result").stdout == b"intact\n"
        self.run("herdr-pool", "rm", job)
        self.clean()
        print("ok  Ctrl-C stops a stalled file return and keeps the worker edits recoverable", flush=True)

    def sweep(self):
        # A repos rm that saw an empty pool must recheck before sweeping
        # everyone's logs. A new job can have appeared since its survey.
        args = ("repos", "rm", "--on", "mini", "--all", "--agent-logs", "--force")
        with self.gates() as (ready, gate), self.pause() as (observed, resume):
            with self.process(*args, extra=self.relay("survey")) as cleanup:
                try:
                    assert event(observed) == b"survey"
                    with self.process("exec", "--no-setup", "--", "sh", "-c", "echo intact; " + HOLD, host="studio") as proc:
                        assert event(ready) == b"ready"
                        os.write(resume, b"continue\n")
                        out, err = cleanup.communicate(timeout=10)
                        assert cleanup.returncode == 1 and b"Kept temporary files" in out, (out, err)
                        os.write(gate, b"continue\n")
                        out, err = proc.communicate(timeout=15)
                        assert proc.returncode == 0 and out == b"intact\n" and not err, (out, err)
                finally:
                    os.write(resume, b"continue\n")
        with self.pause() as (observed, resume):
            with self.process(*args, extra=self.relay("sweep")) as cleanup:
                try:
                    assert event(observed) == b"sweep"
                    start = self.run("herdr-pool", "run", "--on", "mini", "--no-setup", "true", host="studio", code=1)
                    assert b"clearing temporary files" in start.stderr, start
                finally:
                    os.write(resume, b"continue\n")
                out, err = cleanup.communicate(timeout=10)
                assert cleanup.returncode == 0, (out, err)
        self.run("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--", "true")
        self.clean()
        print("ok  a stale repository survey cannot erase new logs and checkout waits for the sweep", flush=True)

    def stale_cleanup(self, mode):
        # Stop the actual destructive call after all local checks. Expire
        # only its document entry, then reuse the same paths from a second
        # machine before the old request reaches the worker.
        if mode != "sweep":
            self.run("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--", "true")
        args = ("gc", "--purge") if mode == "purge" else ("repos", "rm", "--on", "mini", "--all", "--agent-logs", "--force")
        with self.pause("studio") as (observed, resume):
            with self.process(*args, host="studio", extra=self.relay(mode)) as cleanup:
                try:
                    assert event(observed, 20) == mode.encode()
                    doc = self.call("doc.get", name="herdr-pool")
                    slots = doc["value"]["trees"][".sweep" if mode == "sweep" else self.key]
                    mark = slots["1" if mode == "purge" else "closed"]
                    assert mark["kind"] == "cleanup"
                    mark["since"] -= (61 if mode == "purge" else 11) * 60_000
                    self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                    if mode == "purge":
                        self.run("herdr-pool", "gc")
                        assert self.trees()["1"] is None
                    command = 'echo out; echo err >&2; echo once >> "$HOME/count"; echo kept > modify; exit 23'
                    with self.collecting("shard-exit", command) as (proc, slot, lease):
                        assert slot == "1"
                        tree = self.worker / "trees" / self.key / slot
                        logs = self.worker / "tmp" / (lease["job"] + ".exec")
                        files = [tree / "modify", logs / "out", logs / "err"]
                        expected = [b"kept\n", b"out\n", b"err\n"]
                        assert [f.read_bytes() for f in files] == expected
                        os.write(resume, b"continue\n")
                        out, err = cleanup.communicate(timeout=10)
                        assert [f.is_file() for f in files] == [True] * 3, (mode, out, err)
                        assert [f.read_bytes() for f in files] == expected
                        assert self.trees()[slot] == lease
                        if mode != "purge":
                            assert cleanup.returncode == 1, (out, err)
                finally:
                    os.write(resume, b"continue\n")
        assert (proc.returncode, *proc.output) == (23, b"out\n", b"err\n"), proc.output
        assert (self.repo / "modify").read_bytes() == b"kept\n"
        assert (self.base / "mini/count").read_bytes() == b"once\n"
        self.clean()
        print(f"ok  delayed {mode} leaves a newer checkout, both logs and its result intact", flush=True)

    def stale_delete(self):
        self.stale_cleanup("delete")

    def stale_sweep(self):
        self.stale_cleanup("sweep")

    def stale_purge(self):
        self.stale_cleanup("purge")

    def active_cleanup(self):
        run = ("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--")
        for mode in ("delete", "sweep", "purge"):
            self.run("herdr-pool", "repos", "rm", "--on", "mini", "--all", "--force")
            args = ("repos", "rm", "--on", "mini", "--force")
            if mode == "sweep":
                args += ("--all",)
                sentinel = self.worker / "tmp/sentinel"
                sentinel.parent.mkdir(parents=True, exist_ok=True)
            else:
                self.run(*run, "true")
                sentinel = self.worker / "trees" / self.key / "1/sentinel"
                if mode == "purge":
                    args = ("gc", "--purge")
            sentinel.write_bytes(b"untouched")
            with self.gates() as (ready, gate):
                with self.process(*args, host="studio", extra=self.relay("active-" + mode)) as cleanup:
                    try:
                        assert event(ready, 20) == b"ready"
                        doc = self.call("doc.get", name="herdr-pool")
                        slots = doc["value"]["trees"][".sweep" if mode == "sweep" else self.key]
                        slots["1" if mode == "purge" else "closed"]["since"] = 1
                        self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                        if mode == "purge":
                            self.run("herdr-pool", "gc")
                        denied = self.run(*run, "sh", "-c", 'touch "$HOME/wrong"', code=1)
                        assert b"cleanup" in denied.stderr.lower() and b"after" in denied.stderr, denied
                        assert not (self.base / "mini/wrong").exists() and not self.claims()
                        assert sentinel.read_bytes() == b"untouched"
                    finally:
                        os.write(gate, b"continue\n")
                    out, err = cleanup.communicate(timeout=10)
                    assert cleanup.returncode == 0 and not sentinel.exists(), (out, err)
            self.run(*run, "true")
            self.clean()
            print(f"ok  active {mode} prevents checkout through clock advance, completion permits reuse", flush=True)

    def lost_cleanup(self):
        run = ("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--")
        remove = ("repos", "rm", "--on", "mini", "--force")
        for mode, args in [("delete", remove), ("sweep", (*remove, "--all")), ("purge", ("gc", "--purge"))]:
            self.run(*run, "true")
            missing = self.run("herdr-pool", *args, host="studio", extra=self.relay("lost-cleanup-" + mode),
                               code=0 if mode == "purge" else 1)
            msg = missing.stdout + missing.stderr
            assert b"confirm" in msg and b"herdr-pool repos" in msg, missing
            assert not (self.worker / "trees" / self.key / "1").exists()
            self.run(*run, "true")
            assert (self.worker / "trees" / self.key / "1").is_dir()
            self.clean()
            print(f"ok  dropped {mode} reply reports uncertainty and a completed cleanup permits a new job", flush=True)

    def blocked_state(self):
        home = self.base / "laptop"
        locked = home / "locked state"
        locked.mkdir()
        env = {"HERDR_POOL_STATE": str(locked / "state.json")}
        args = ("herdr-pool", "exec")
        run = ("--no-setup", "--", "sh", "-c", 'echo once >> "$HOME/count"; exit 23')
        try:
            assert self.run(*args, "--check", extra=env).stdout == b"mini\n"
            assert not list(locked.iterdir()), "worker check left a file or directory behind"
            proof = locked / "state.json.collectors"
            proof.write_text("unchanged")
            proof.chmod(0o400)
            for existing in (True, False):
                if not existing:
                    proof.unlink()
                    locked.chmod(0o500)
                failed = self.run(*args, "--check", extra=env, code=1)
                assert not failed.stdout and b"protect the worker result" in failed.stderr, failed
                assert b"one-time approval" in failed.stderr and b"No command started" in failed.stderr, failed
                assert os.fsencode(proof) in failed.stderr, failed
                if existing:
                    assert proof.read_text() == "unchanged"
            assert not list(locked.iterdir())
            # Change only the pool state path. hc still uses its own scratch core.
            core = self.base / "original-core"
            script(core, '#!/bin/sh\nunset XDG_STATE_HOME\nexec hc "$@"\n')
            xdg = {"XDG_STATE_HOME": str(locked), "HERDR_POOL_HC": str(core)}
            for settings, path in [(env, proof), (xdg, locked / "herdr-pool/state.json.collectors")]:
                for flags, config in [(("--needs", "fast"), CONFIG), ((), CONFIG + "[machine.local]\nmax_jobs = 0\n")]:
                    self.config.write_text(config)
                    failed = self.run(*args, *flags, *run, extra=settings, code=1)
                    assert b"protect the worker result" in failed.stderr, failed
                    assert b"exact herdr-pool exec command" in failed.stderr and b"echo once" not in failed.stderr, failed
                    assert os.fsencode(path) in failed.stderr, failed
                    assert not (home / "count").exists() and not self.claims()
                self.config.write_text(CONFIG)
                local = self.run(*args, *run, extra=settings, code=23)
                assert b"Running locally" in local.stderr and (home / "count").read_bytes() == b"once\n", local
                assert b"approval" not in local.stderr and b"No command started" not in local.stderr, local
                assert not (self.base / "mini/count").exists() and not self.claims() and not self.claims("laptop")
                (home / "count").unlink()
            assert not list(locked.iterdir())
            # The fake agent calls exec from a subdirectory, with setup
            # disabled and enabled, and verifies a single local install.
            (home / "signed-in").touch()
            (home / "fallback").touch()
            agent = home / "bin/codex"
            script(agent, agent.read_text().replace("set -eu", 'set -eu\nexport HERDR_POOL_STATE="$HOME/locked state/state.json"'))
            self.run("herdr-pool", "run", "--on", "local", "--name", "agent", "--no-setup", "codex", "Build the shop")
            status = self.run("herdr-pool", "wait", "agent", "--timeout", "30").stdout
            output = self.run("hc", "read", "agent").stdout
            assert b"exited (0)" in status and b"installed once on" in output and b"Running locally" in output, (status, output)
            self.run("herdr-pool", "rm", "--purge", "--force", "agent")
            self.clean()
        finally:
            locked.chmod(0o700)
        print("ok  unavailable result lock falls back only before launch, respecting tags, capacity and setup", flush=True)

    def stalled_cancel(self):
        home = self.base / "laptop"
        for twice in (False, True):
            for name in ("waiting", "checking"):
                (home / name).unlink(missing_ok=True)
            with self.gates() as (ready, gate), self.pause() as (observed, _):
                command = 'echo once >> "$HOME/count"; echo saved > result; ' + HOLD
                with self.process("exec", "--no-setup", "--", "sh", "-c", command, extra=self.relay("stalled-cancel")) as proc:
                    try:
                        assert event(ready) == b"ready" and event(observed) == b"waiting"
                        slot, lease = next((s, v) for s, v in self.trees().items() if v)
                        proc.send_signal(signal.SIGINT)
                        assert event(observed) == b"checking"
                        if twice:
                            proc.send_signal(signal.SIGINT)
                        out, err = proc.communicate(timeout=2 if twice else 5)
                        assert proc.returncode == 130 and b"not retried" in err and b"ls --all" in err, (out, err)
                        assert self.trees()[slot] == lease
                        assert self.call("terminal.get", terminal=lease["terminal"])["state"] != "finished"
                    finally:
                        os.write(gate, b"continue\n")
            job = lease["job"]
            self.run("herdr-pool", "wait", job, "--timeout", "8")
            self.run("herdr-pool", "pull", job)
            assert self.run("git", "show", f"pool/{job}:result").stdout == b"saved\n"
            count = self.base / "mini/count"
            assert count.read_bytes() == b"once\n"
            count.unlink()
            self.run("herdr-pool", "rm", job)
            self.clean()
        print("ok  Ctrl-C bounds stalled cancellation, a second interrupt exits early and neither replays the job", flush=True)

    def mixed(self):
        for mode, version in (("old", "53324c7"), ("older", "b599086")):
            # Use an older local binary when supplied, otherwise strip
            # the same fields in the relay as it rewrites this document.
            binary = os.environ.get("POOL_TEST_" + version.upper())
            extra = {} if binary else self.relay(mode)
            with self.collecting("shard-exit", f"echo {mode} > modify; exit 23") as (proc, slot, lease):
                job = lease["job"]
                self.run(binary or "herdr-pool", "run", "--on", "mini", "--no-setup", "--name", "other", "true",
                         host="studio", extra=extra)
                self.run(binary or "herdr-pool", "rm", "other", host="studio", extra=extra)
                current = self.trees()[slot]
                assert "collector" not in current and ("claim" in current) == (mode == "old"), current
            out, err = proc.output
            assert proc.returncode == 23 and b"Command exited 23" in err, (out, err)
            assert b"herdr-pool pull " not in err and b"herdr-pool rm " not in err and b"Ctrl-C" not in err, err
            assert f"herdr-pool diff {job} --stat".encode() in err and f"herdr-pool cat {job}".encode() in err, err
            before = self.call("doc.get", name="herdr-pool")
            assert b"modify" in self.run("herdr-pool", "diff", job, "--stat").stdout
            assert self.run("herdr-pool", "cat", job, "modify").stdout == (mode + "\n").encode()
            assert self.call("doc.get", name="herdr-pool") == before
            for args in [("pull", job), ("rm", "--force", job), ("gc", "--force", "--purge"),
                         ("repos", "rm", "--on", "mini", "--all", "--agent-logs", "--force")]:
                refused = self.run("herdr-pool", *args, code=0 if args[0] == "gc" else 1)
                msg = refused.stdout + refused.stderr
                assert b"Ctrl-C" not in msg and b"ownership" in msg and job.encode() in msg, msg
                # gc can still purge the unrelated job's free tree.
                assert self.trees()[slot] == current
            assert self.trees()[slot] == current and (self.worker / "trees" / self.key / slot / "modify").is_file()
            assert self.call("terminal.get", terminal=lease["terminal"])["state"] == "finished"
            print(f"ok  {version} losing proof allows read-only file recovery without restoring or releasing the lease", flush=True)

    def missing_checkout(self):
        with self.collecting("shard-exit", "echo intact; echo changed > modify; exit 23") as (proc, slot, lease):
            # Keep the terminal, logs and lease, but make the actual
            # checkout unavailable, as in the original delete race.
            tree = self.worker / "trees" / self.key / slot
            tree.rename(self.base / "removed")
        out, err = proc.output
        assert proc.returncode == 23 and out == b"intact\n" and b"Command exited 23" in err, (out, err)
        assert b"original worker checkout is missing or changed" in err, err
        assert b"herdr-pool ls --all" in err and b"not retried" in err, err
        assert not any(b"herdr-pool " + step + b" " in err for step in (b"pull", b"cat", b"diff", b"rm")), err
        assert self.trees()[slot] == lease and not (self.repo / "modify").exists()
        self.run("herdr-pool", "rm", "--force", lease["job"])
        self.clean()
        print("ok  a missing checkout cannot be advertised as recoverable from a terminal and a lease alone", flush=True)

        # A different linked worktree of the same mirror can still see
        # our pinned ref. Its files must never be returned as our result.
        with self.collecting("shard-exit", "echo intended > modify; exit 23") as (proc, slot, lease):
            tree = self.worker / "trees" / self.key / slot
            other = self.base / "other"
            self.run("git", "-C", tree, "worktree", "add", "--detach", other, lease["base"], host="mini")
            (other / "modify").write_text("unrelated\n")
            tree.rename(self.base / "original")
            other.rename(tree)
        out, err = proc.output
        assert proc.returncode == 23 and b"herdr-pool ls --all" in err, (out, err)
        assert b"original worker checkout is missing or changed" in err, err
        assert b"herdr-pool pull " not in err and not (self.repo / "modify").exists()
        assert self.trees()[slot] == lease and (tree / "modify").read_text() == "unrelated\n"
        tree.rename(other)
        (self.base / "original").rename(tree)
        self.run("herdr-pool", "pull", lease["job"])
        assert self.run("git", "show", f'pool/{lease["job"]}:modify').stdout == b"intended\n"
        self.run("herdr-pool", "rm", lease["job"])
        self.clean()
        print("ok  a different linked tree in the same mirror is never collected as the original job", flush=True)

    def delivery(self):
        # Lose one reply at a time, keeping actual remote files, logs and
        # command status. Run the exact recovery commands the caller saw.
        cases = [("drop-wait", 23), ("drop-status", 23), ("drop-output", 23), ("drop-files", 0), ("drop-files", 23),
                 ("closed-pipe", 0), ("missing-log", 23), ("outage", 0), ("replaced", 23)]
        for mode, code in cases:
            command = f'echo once >> "$HOME/count"; echo report; echo warning >&2; echo {mode} > result; exit {code}'
            if mode in ("closed-pipe", "missing-log", "replaced"):
                with self.collecting("shard-exit", command) as (proc, slot, lease):
                    if mode == "closed-pipe":
                        proc.stdout.close()
                    if mode == "missing-log":
                        (self.worker / "tmp" / (lease["job"] + ".exec") / "err").unlink()
                    if mode == "replaced":
                        doc = self.call("doc.get", name="herdr-pool")
                        doc["value"]["trees"][self.key][slot]["claim"] = "new-owner"
                        self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                assert proc.returncode == code, (proc.returncode, proc.output)
                out, err = proc.output
            else:
                proc = self.run("herdr-pool", "exec", "--no-setup", "--", "sh", "-c", command,
                                code=1 if mode == "drop-status" else code, extra=self.relay(mode))
                out, err = proc.stdout, proc.stderr
            job = next(v for v in self.trees().values() if v)["job"]
            status = b"Exit status unknown" if mode == "drop-status" else f"Command exited {code}".encode()
            assert status in err and b"not retried" in err, (mode, out, err)
            assert not (self.repo / "result").exists()
            commands = [shlex.split(s) for s in err.decode().splitlines() if s.startswith("  herdr-pool ")]
            if mode in ("outage", "replaced"):
                assert commands == [["herdr-pool", "ls", "--all"]], (mode, err)
                assert job.encode() in self.run(*commands[0]).stdout
                if mode == "replaced":
                    assert self.call("doc.get", name="herdr-pool")["value"] == doc["value"]
                    assert self.call("terminal.get", terminal=lease["terminal"])["state"] == "finished"
                    # Restore the original synthetic identity only after
                    # proving exec left the replacement untouched.
                    doc = self.call("doc.get", name="herdr-pool")
                    doc["value"]["trees"][self.key][slot] = lease
                    self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                commands = [["herdr-pool", action, job] for action in ("pull", "rm")]
            if mode == "drop-files":
                assert out == b"report\n" and err.startswith(b"warning\n") and b"return the changes" in err, err
            if mode == "missing-log":
                assert b"stderr log is missing" in err
            assert [c[1] for c in commands[-2:]] == ["pull", "rm"], err
            assert any(c[1] == "wait" for c in commands) == (mode == "drop-status"), err
            logs = []
            for args in commands:
                assert args[2] == job, args
                recovered = self.run(*args)
                if args[1] == "cat":
                    logs.append(recovered.stdout)
            if mode in ("drop-output", "drop-status", "drop-wait", "closed-pipe", "missing-log"):
                assert logs == ([b"report\n"] if mode == "missing-log" else [b"report\n", b"warning\n"]), err
            assert self.run("git", "show", f"pool/{job}:result").stdout == (mode + "\n").encode()
            count = self.base / "mini/count"
            assert count.read_text() == "once\n" and not (self.base / "laptop/count").exists()
            count.unlink()
            self.clean()
            print(f"ok  {mode} after exit {code}, honest status, usable recovery and no replay", flush=True)

    def slow_release(self):
        run = ("herdr-pool", "exec", "--needs", "fast", "--no-setup", "--", "sh", "-c")
        for code in (0, 23):
            command = f'echo once >> "$HOME/count"; echo returned; echo {code} > modify; exit {code}'
            result = self.run(*run, command, code=code, extra=self.relay("slow-release"))
            assert (result.stdout, result.stderr) == (b"returned\n", b""), result
            assert (self.repo / "modify").read_text() == f"{code}\n"
            assert self.trees() == {"1": None}
            self.clean()
        assert (self.base / "mini/count").read_text() == "once\nonce\n"
        print("ok  400 ms cleanup round trips preserve status 0 and 23, edits and a warm free tree", flush=True)
        # Lose the final DROP response. The cleaner can give back its own
        # mark on a new line. It must not repeat the drop or the command.
        result = self.run(*run, 'echo once >> "$HOME/count"; echo final > modify; exit 23', code=23,
                          extra=self.relay("lost-cleanup-purge"))
        assert b"could not finish cleaning up" in result.stderr and b"ls --all" in result.stderr, result
        assert (self.base / "mini/count").read_text() == "once\n" * 3
        assert (self.repo / "modify").read_text() == "final\n" and self.trees() == {"1": None}
        self.clean()
        print("ok  lost DROP reply after delivery preserves status, returns the lease and leaves no pin", flush=True)

    def removal(self):
        self.config_for_both("[defaults]\nmax_jobs = 2\n")
        (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps(HOLD) + "\n")

        def held():
            return self.call("doc.get", name="herdr-pool")["value"]["trees"][self.key]

        def protected(name):
            entry = next(v for v in held().values() if v and v["job"] == name)
            assert entry["claim"] in self.claims()
            for flags in ([], ["--force", "--purge"]):
                refused = self.run("herdr-pool", "rm", name, *flags, host="studio", code=1)
                assert name.encode() in refused.stderr and b"Ctrl-C" in refused.stderr, refused
            self.run("herdr-pool", "gc", "--force", "--purge", host="studio")
            self.run("herdr-pool", "repos", "rm", "--on", "mini", "--force", host="studio", code=1)
            assert entry in held().values() and entry["claim"] in self.claims()
            assert self.run("git", "rev-parse", "refs/herdr-pool/" + name).stdout.decode().strip() == entry["base"]

        args = ("run", "--on", "mini", "--name")
        with self.gates() as (ready, gate):
            with self.process(*args, "early", "sh", "-c", "echo early > output") as first:
                assert event(ready) == b"ready"
                rows = json.loads(self.run("herdr-pool", "ls", "--all", "--json", host="studio").stdout)
                assert [(r["job"], r["state"]) for r in rows] == [("early", "starting")], rows
                protected("early")
                self.run("herdr-pool", *args, "other", "--no-setup", "sh", "-c", "echo protected > output", host="studio")
                self.run("herdr-pool", "wait", "other", "--timeout", "8")
                assert self.run("herdr-pool", "cat", "other", "output").stdout == b"protected\n"
                os.write(gate, b"finish\n")
                out, err = first.communicate(timeout=10)
                assert first.returncode == 0, (out, err)
        self.run("herdr-pool", "wait", "early", "--timeout", "8")
        for job, answer in (("early", b"early\n"), ("other", b"protected\n")):
            assert self.run("herdr-pool", "cat", job, "output").stdout == answer
        # Another writer updates the lease after rm has inspected it.
        # A retry cannot use the old decision, even with the same claim.
        with self.pause() as (observed, resume):
            with self.process("rm", "--force", "early", extra=self.relay("defer-tree")) as proc:
                assert event(observed) == b"defer-tree"
                doc = self.call("doc.get", name="herdr-pool")
                entry = next(v for v in doc["value"]["trees"][self.key].values() if v and v["job"] == "early")
                entry["since"] += 1
                self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                os.write(resume, b"resume\n")
                out, err = proc.communicate(timeout=10)
                assert proc.returncode == 1 and b"changed hands" in err, (out, err)
                assert entry in held().values()
                assert self.run("herdr-pool", "cat", "early", "output").stdout == b"early\n"
        self.run("herdr-pool", "rm", "--force", "early", "other")
        print("ok  rm, force, gc and repos rm leave blocked setup alone and both outputs stay separate", flush=True)

        # A check at the end of preparation alone cannot protect the
        # window after confirmation and before terminal.run replies.
        for mode in ("dispatch", "ack"):
            with self.pause() as (observed, resume), self.gates() as (ready, gate):
                with self.process(*args, mode, "--no-setup", "sh", "-c", HOLD, extra=self.relay(mode)) as proc:
                    assert event(observed) == mode.encode()
                    protected(mode)
                    os.write(resume, b"resume\n")
                    out, err = proc.communicate(timeout=10)
                    assert proc.returncode == 0, (out, err)
                    assert event(ready) == b"ready"
                    os.write(gate, b"done\n")
            self.run("herdr-pool", "wait", mode, "--timeout", "8")
            self.run("herdr-pool", "rm", mode)
        print("ok  cleanup cannot cross either side of a pending terminal.run", flush=True)

        # A foreign or older writer could still change the tree document.
        # The launcher must refuse dispatch and leave that lease untouched.
        (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps("true; " + HOLD) + "\n")
        with self.gates() as (ready, gate):
            with self.process(*args, "lost", "sh", "-c", 'touch "$HOME/unexpected"') as proc:
                assert event(ready) == b"ready"
                doc = self.call("doc.get", name="herdr-pool")
                entry = next(v for v in doc["value"]["trees"][self.key].values() if v)
                entry["claim"] = "replaced"
                self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                os.write(gate, b"finish\n")
                out, err = proc.communicate(timeout=10)
                assert proc.returncode == 1 and b"tree lease changed" in err, (out, err)
                assert self.call("doc.get", name="herdr-pool")["value"] == doc["value"]
                assert not self.claims() and not (self.base / "mini/unexpected").exists()
                assert not self.call("terminal.list", all=True)["terminals"]
        print("ok  a replaced checkout is neither launched nor released", flush=True)

        self.run("herdr-pool", *args, "done", "--no-setup", "true")
        self.run("herdr-pool", "wait", "done", "--timeout", "8")
        doc = self.call("doc.get", name="herdr-pool")
        entry = next(v for v in doc["value"]["trees"][self.key].values() if v and v["job"] == "done")
        entry["claim"] = "different-owner"
        self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
        self.run("herdr-pool", "rm", "--force", "done", host="studio", code=1)
        self.run("herdr-pool", "gc", "--force", "--purge", host="studio")
        assert entry in held().values()
        assert self.call("terminal.get", terminal=entry["terminal"])["state"] == "finished"
        print("ok  cleanup requires the inspected lease and a matching terminal identity", flush=True)

    def identity(self):
        # Pause after naming mini's job but before it has a terminal.
        # Both sessions can end up with t1 and the very same job name.
        for name, flags in (("alpha", []), ("beta", ["--force"])):
            with self.pause() as (observed, resume), self.gates("mini") as (remote, _), self.gates("laptop") as (local, gate):
                env = dict(self.relay("get-tree"), SKIP_NAME_LOOKUP="1")
                with self.process("run", "--on", "mini", "--name", name, "sh", "-c", HOLD, cwd=self.base, extra=env) as first:
                    assert event(observed) == b"get-tree"
                    self.run("herdr-pool", "run", "--here", "--name", name, "sh", "-c",
                             HOLD + '; echo kept >> "$HOME/kept"', cwd=self.base)
                    assert event(local) == b"ready"
                    os.write(resume, b"resume\n")
                    out, err = first.communicate(timeout=10)
                    assert first.returncode == 0 and event(remote) == b"ready", (out, err)

                def live():
                    rows = json.loads(self.run("herdr-pool", "ls", "--json", cwd=self.base).stdout)
                    return {row["machine"]: row["address"] for row in rows if row["job"] == name}

                jobs = live()
                assert set(jobs) == {"local", "mini"}, jobs
                if flags:
                    refused = self.run("herdr-pool", "rm", name, *flags, cwd=self.base, code=1)
                    assert all(addr.encode() in refused.stderr for addr in jobs.values()) and live() == jobs, refused
                else:
                    refused = self.run("herdr-pool", "rm", jobs["local"], cwd=self.base, code=1, extra=self.relay("stale"))
                    assert b"another job" in refused.stderr and live() == jobs, refused
                self.run("herdr-pool", "rm", jobs["mini"], *flags, cwd=self.base)
                assert live() == {"local": jobs["local"]}, "removing a remote address killed the unrelated local job"
                os.write(gate, b"done\n")
                self.run("herdr-pool", "wait", jobs["local"], "--timeout", "8", cwd=self.base)
                self.run("herdr-pool", "rm", jobs["local"], cwd=self.base)
        assert (self.base / "laptop/kept").read_text().splitlines() == ["kept", "kept"]
        print("ok  duplicate names require an address and exact removal leaves the other job usable", flush=True)

        self.run("herdr-pool", "test", "--each", "--no-setup", "--", "exit 1", code=1)
        rows = json.loads(self.run("herdr-pool", "ls", "--all", "--json").stdout)
        assert len(rows) == 2 and rows[0]["job"] == rows[1]["job"], rows
        self.run("herdr-pool", "rm", rows[0]["job"])
        self.clean()
        print("ok  removing a failed test run still removes all its shards", flush=True)

        # A lane still needs the just-finished terminal to collect its
        # status, then it launches another shard on that same checkout.
        with self.pause() as (observed, resume):
            with self.process("test", "--on", "mini", "--shards", "2", "--no-setup", "--", "echo {shard}",
                              extra=self.relay("shard-exit")) as proc:
                assert event(observed) == b"shard-exit"
                done = self.call("terminal.list", all=True)["terminals"]
                assert len(done) == 1 and done[0]["state"] == "finished"
                for extra in (self.relay("missing-tree"), None):
                    self.run("herdr-pool", "gc", "--force", "--purge", host="studio", extra=extra)
                    assert self.call("terminal.list", all=True)["terminals"], "gc removed a terminal before the lane read its result"
                os.write(resume, b"resume\n")
                out, err = proc.communicate(timeout=10)
                assert proc.returncode == 0 and b"passed: 2" in out, (out, err)
        self.clean()
        print("ok  another caller's gc cannot remove a lane's pending result", flush=True)

    def deadline(self):
        with self.gates() as (ready, gate), self.pause() as (observed, resume):
            self.run("herdr-pool", "run", "--on", "mini", "--name", "first", "sh", "-c", HOLD, cwd=self.base)
            assert event(ready) == b"ready"
            with self.process("run", "--on", "mini", "--name", "late", "--wait-slot=0.75", "true",
                              cwd=self.base, extra=self.relay("rediscover")) as late:
                assert event(observed) == b"rediscover"
                # Hold the reply while a whole second wait expires, then
                # present a genuinely free target to the overdue caller.
                self.run("herdr-pool", "run", "--on", "mini", "--wait-slot=1", "true",
                         host="studio", cwd=self.base, code=1)
                os.write(gate, b"done\n")
                self.run("herdr-pool", "wait", "first", "--timeout", "8")
                os.write(resume, b"resume\n")
                out, err = late.communicate(timeout=5)
                assert late.returncode == 1 and b"0.75s" in err, (out, err)
                assert not self.claims()
                assert all(t.get("name") != "late" for t in self.call("terminal.list", all=True)["terminals"])
            self.run("herdr-pool", "run", "--on", "mini", "--wait-slot=0", "true", cwd=self.base)
        print("ok  late discovery cannot start work after --wait-slot, zero still tries immediately", flush=True)

        # A retry may *start* in time, but the CAS reply can arrive
        # after the deadline. The caller must release the acquired slot.
        with self.gates() as (ready, gate), self.pause() as (observed, resume):
            self.run("herdr-pool", "run", "--on", "mini", "--name", "busy", "sh", "-c", HOLD, cwd=self.base)
            assert event(ready) == b"ready"
            with self.process("run", "--on", "mini", "--name", "late-cas", "--wait-slot=2", "true",
                              cwd=self.base, extra=self.relay("reserve")) as late:
                assert event(observed) == b"retry"
                os.write(gate, b"done\n")
                assert event(observed) == b"reserve"
                assert len(self.claims()) == 1
                self.run("herdr-pool", "run", "--on", "mini", "--wait-slot=1.75", "true",
                         host="studio", cwd=self.base, code=1)
                os.write(resume, b"resume\n")
                out, err = late.communicate(timeout=6)
                assert late.returncode == 1 and b"within 2s" in err, (out, err)
                assert not self.claims()
                assert all(t.get("name") != "late-cas" for t in self.call("terminal.list", all=True)["terminals"])
        print("ok  a late reservation is released without dispatch", flush=True)

    def leases(self):
        self.config_for_both("[defaults]\nlocal = false\nmax_jobs = 1\n")
        cases = [
            ("exec", "--", "true"),
            ("run", "--on", "mini", "--name", "cancel", "true"),
            ("test", "--on", "mini", "--", "true"),
        ]
        for args in cases:
            for mode in ("get-tree", "defer-tree", "set-tree"):
                with self.pause() as (observed, resume):
                    env = self.relay(mode)
                    if args[0] in ("run", "test"):
                        env["SKIP_NAME_LOOKUP"] = "1"
                    with self.process(*args, extra=env) as p:
                        assert event(observed) == mode.encode()
                        assert len(self.claims()) == 1
                        p.terminate()
                        try:
                            out, err = p.communicate(timeout=5)
                        except sp.TimeoutExpired:
                            os.write(resume, b"release\n")
                            raise
                        assert p.returncode == 130, (args, mode, out, err)
                    assert not self.claims(), args
                    if mode == "defer-tree":
                        # Deliver the original request after cancellation.
                        # It must no longer be able to take a tree.
                        pending = json.loads((self.base / "laptop/pending").read_text())
                        assert pending.pop("on") == "mini"
                        self.call("doc.set", expect_error="conflict", **pending)
                    doc = self.call("doc.get", name="herdr-pool")["value"] or {}
                    assert not any(l for slots in doc.get("trees", {}).values() for l in slots.values()), doc
                    assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
                    assert not self.call("terminal.list", all=True)["terminals"]
            print(f"ok  {args[0]} interruptible reads, rejected late write and lost tree acknowledgement", flush=True)

        # A newer writer may have taken over, or an older writer may
        # have dropped the new identity field. Neither tree is ours to free.
        for change in ("replace", "legacy"):
            with self.pause() as (observed, _):
                with self.process("run", "--on", "mini", "--name", change, "true", extra=self.relay("set-tree")) as p:
                    assert event(observed) == b"set-tree"
                    doc = self.call("doc.get", name="herdr-pool")
                    leases = doc["value"]["trees"][self.key]
                    entry = next(v for v in leases.values() if v and v["job"] == change)
                    assert entry.pop("claim")
                    if change == "replace":
                        entry["claim"] = "another-launch"
                    self.call("doc.set", name="herdr-pool", value=doc["value"], version=doc["version"])
                    p.terminate()
                    p.communicate(timeout=5)
                    assert p.returncode == 130
                assert not self.claims() and self.call("doc.get", name="herdr-pool")["value"] == doc["value"]
        rows = json.loads(self.run("herdr-pool", "ls", "--all", "--json").stdout)
        assert sorted(row["job"] for row in rows) == ["legacy", "replace"], rows
        print("ok  rollback leaves replaced and legacy leases intact and readable", flush=True)

    def cancel(self):
        for host, target in [("mini", "mini"), ("laptop", "local")]:
            home = self.base / host
            setup = HOLD + '; echo late > "$HOME/late"'
            (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps(setup) + "\n")
            with self.gates(host) as (ready, gate):
                with self.process("run", "--on", target, "--name", "cancel", "sh", "-c", "touch $HOME/launched") as p:
                    assert event(ready) == b"ready"
                    assert len(self.claims(host)) == 1
                    full = self.run("herdr-pool", "run", "--on", target, "--cwd", self.base, "true", code=1)
                    assert b"jobs 1/1" in full.stderr
                    p.send_signal(signal.SIGTERM)
                    out, err = p.communicate(timeout=6)
                    assert p.returncode == 130, (out, err)
                    os.write(gate, b"release\n")
            # An interrupted setup must not continue writing to a reused tree.
            assert not self.claims(host)
            assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
            self.run("herdr-pool", "run", "--on", target, "--no-setup", "--name", "retry", "true")
            self.run("herdr-pool", "rm", "--force", "retry")
            assert not (home / "late").exists() and not (home / "launched").exists(), host
            print(f"ok  {target} interrupted setup, no late write or launch, tree and slot reused", flush=True)

        # Simulate a replaced claim during a blocked install. The next
        # heartbeat must cancel setup without erasing someone else's slot.
        with self.gates() as (ready, gate):
            with self.process("run", "--on", "mini", "--name", "lost", "sh", "-c", "touch $HOME/launched") as p:
                assert event(ready) == b"ready"
                doc = self.call("doc.get", name=SLOTS)
                replacement = {"other": next(iter(doc["value"]["claims"].values()))}
                self.call("doc.set", name=SLOTS, value={"claims": replacement}, version=doc["version"])
                out, err = p.communicate(timeout=12)
                assert p.returncode == 1 and b"lost the reserved slot" in err, (out, err)
                os.write(gate, b"release\n")
        assert self.claims() == replacement
        assert not (self.base / "mini/late").exists() and not (self.base / "mini/launched").exists()
        print("ok  lost lease stopped setup, replacement unaffected", flush=True)

        # A foreground local command has no terminal to count. Its parent
        # must retain the slot until the child exits, including on Ctrl-C.
        with self.gates("laptop") as (ready, _):
            with self.process("exec", "--", "sh", "-c", HOLD, cwd=self.base) as p:
                assert event(ready) == b"ready"
                self.run("herdr-pool", "run", "--here", "true", code=1)
                p.send_signal(signal.SIGINT)
                p.communicate(timeout=5)
                assert p.returncode == 130
        assert not self.claims("laptop")
        self.run("herdr-pool", "exec", "--", "true", cwd=self.base)
        print("ok  local foreground slot held through interruption, then released", flush=True)

    def race(self):
        def start(caller):
            sync.wait(timeout=5)
            return sp.run(["herdr-pool", "run", "--on", "mini", "--name", caller, "sh", "-c", HOLD],
                          env=self.env[caller], cwd=self.base, capture_output=True, timeout=15)

        with self.gates() as (ready, gate):
            sync = threading.Barrier(2)
            with ThreadPoolExecutor(max_workers=2) as threads:
                race = list(threads.map(start, ("laptop", "studio")))
            won, lost = sorted(race, key=lambda p: p.returncode)
            assert won.returncode == 0 and lost.returncode == 1 and b"mini jobs 1/1" in lost.stderr, race
            assert event(ready) == b"ready"
            assert not self.claims(), "a live detached job has taken over the slot"
            assert len(self.call("terminal.list")["terminals"]) == 1
            self.run("herdr-pool", "run", "--on", "mini", "--wait-slot=0.25", "true", cwd=self.base, code=1)
            os.write(gate, b"done\n")
            self.run("herdr-pool", "wait", won.args[5], "--timeout", "8")
            self.run("herdr-pool", "rm", won.args[5])
            failed = self.run("herdr-pool", "run", "--name", "batch", "--count", "2", "--on", "mini",
                              "sh", "-c", HOLD, cwd=self.base, code=1)
            assert b"Already started: batch-1" in failed.stderr and b"mini jobs 1/1" in failed.stderr, failed
            assert event(ready) == b"ready"
            os.write(gate, b"done\n")
            self.run("herdr-pool", "wait", "batch-1", "--timeout", "8")
            self.run("herdr-pool", "rm", "batch-1")
        print("ok  two callers, one pinned no-tree job, bounded wait and partial count", flush=True)

    def relay(self, mode):
        path = self.base / "relay"
        if not path.exists():
            script(path, f"#!{sys.executable}\n" + RELAY)
        return {"HERDR_POOL_HC": str(path), "MODE": mode}

    def lanes(self):
        # One lane owns the last slot across setup and all three shards.
        # Observe a real refresh, then compete for that same slot from a
        # different hc core. Nothing should run locally without permission.
        self.config_for_both("[defaults]\nlocal = false\nmax_jobs = 1\n")
        setup = HOLD + '; echo installed >> "$HOME/setups"'
        (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps(setup) + "\n")
        command = 'echo {shard}/{total} >> "$HOME/shards"; if test {shard} = 1; then ' + HOLD + '; fi'
        with self.gates() as (ready, gate), pipe(self.base / "laptop/observe") as renew:
            with self.process("test", "--shards", "3", "--", command, extra=self.relay("renew")) as lanes:
                initial = int(event(renew))
                assert event(ready) == b"ready"
                assert int(event(renew)) > initial, "setup must renew its slot"
                assert len(self.claims()) == 1
                for args in [("run", "--on", "mini", "true"), ("test", "--each", "--", "true"),
                             ("exec", "--", "true"), ("exec", "--check")]:
                    blocked = self.run("herdr-pool", *args, host="studio", code=1)
                    assert b"mini jobs 1/1" in blocked.stderr, blocked
                assert not (self.base / "mini/shards").exists()
                os.write(gate, b"start\n")
                assert event(ready) == b"ready"
                # A lane and its live terminal count only once.
                self.config_for_both("[defaults]\nlocal = false\nmax_jobs = 2\n")
                self.run("herdr-pool", "exec", "--check", host="studio")
                self.config_for_both("[defaults]\nlocal = false\nmax_jobs = 1\n")
                with pipe(self.base / "studio/observe") as checked:
                    with self.process("run", "--wait-slot=15", "--name", "next", "--on", "mini", "true",
                                      host="studio", cwd=self.base, extra=self.relay("wait")) as waiter:
                        assert event(checked) == b"discovered"
                        assert event(checked) == b"discovered", "a full target caused a fresh discovery"
                        os.write(gate, b"resume\n")
                        out, err = lanes.communicate(timeout=20)
                        assert lanes.returncode == 0, (out, err)
                        out, err = waiter.communicate(timeout=15)
                        assert waiter.returncode == 0 and out.startswith(b"next ") and b"on mini" in out, (out, err)
        assert not self.claims()
        assert (self.base / "mini/setups").read_text().splitlines() == ["installed"]
        assert (self.base / "mini/shards").read_text().splitlines() == ["1/3", "2/3", "3/3"]
        print("ok  one lane, renewed through setup, deduplicated against live shard, waiter took freed slot", flush=True)

    def faults(self):
        # Failed starts release capacity, including a refused terminal
        # after setup and an orphaned CAS whose acknowledgement was lost.
        args = ["herdr-pool", "run", "--on", "mini", "--name", "build"]
        (self.repo / ".herdr-pool.toml").write_text('setup = "exit 7"\n')
        p = self.run(*args, "true", code=1)
        assert b"setup" in p.stderr and not self.claims(), p
        for mode in ("refused", "lost-slot"):
            self.run(*args, "--no-setup", "true", code=1, extra=self.relay(mode))
            assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
            if mode == "refused":
                assert not self.claims()
        doc = self.call("doc.get", name=SLOTS)
        claims = doc["value"]["claims"]
        assert len(claims) == 1
        self.run(*args, "--no-setup", "true", code=1)
        next(iter(claims.values()))["until"] = 1
        self.call("doc.set", name=SLOTS, value=doc["value"], version=doc["version"])
        self.run(*args, "--no-setup", "true", extra=self.relay("conflict"))
        assert (self.base / "laptop/conflict").exists() and not self.claims()
        self.run("herdr-pool", "rm", "--force", "build")
        print("ok  failed setup, refused start, missed claim reply, expired orphan, CAS conflict", flush=True)

        # A lost terminal.run response is not a refusal. Retain the tree
        # and pin. Even with a second lane available, never rerun the shard.
        with self.gates() as (ready, gate), self.gates("laptop") as (local, resume):
            with self.process("test", "--on", "mini,local", "--no-setup", "--shards", "2", "--",
                              'echo {shard} >> "$HOME/once"; ' + HOLD, extra=self.relay("lost")) as p:
                assert event(ready) == event(local) == b"ready"
                os.write(resume, b"done\n")
                out, err = p.communicate(timeout=10)
                assert p.returncode == 1 and b"may have started" in out, (out, err)
                assert len(self.claims()) == 1 and not self.claims("laptop")
                assert self.run("git", "for-each-ref", "refs/herdr-pool").stdout
                assert sorted((self.base / h / "once").read_text().strip() for h in ("mini", "laptop")) == ["1", "2"]
                os.write(gate, b"done\n")
        print("ok  lost shard reply kept the claim, tree and pin without replay", flush=True)

    def manual(self):
        # A manual agent can report working between reservation and
        # terminal.run. Refresh at dispatch as well as when taking a slot.
        home = self.base / "mini"
        script(home / "bin/codex", """#!/bin/sh
if [ "$1" = login ]; then echo "Logged in using ChatGPT"; else touch "$HOME/launched"; fi
""")
        (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps(HOLD) + "\n")
        with self.gates() as (ready, gate), pipe(home / "working") as working:
            with self.process("run", "--on", "mini", "--name", "review", "codex", "Review") as p:
                assert event(ready) == b"ready"
                command = r'''printf '\033]7501;state=working\033\\'; echo working > "$HOME/working"; read -r line'''
                t = self.call("terminal.run", argv=["sh", "-c", command], name="manual")
                assert event(working) == b"working"
                assert self.call("terminal.get", terminal=t["address"])["status"]["state"] == "working"
                os.write(gate, b"done\n")
                out, err = p.communicate(timeout=10)
                assert p.returncode == 1 and b"reached its limit" in err, (out, err)
                assert not (home / "launched").exists() and not self.claims()
                blocked = self.run("herdr-pool", "run", "--on", "mini", "codex", "Task", host="studio", code=1)
                assert b"agents 1/1" in blocked.stderr
                self.call("terminal.kill", terminal=t["address"])
        print("ok  a manual agent became busy during setup, no overbooking at dispatch", flush=True)

    def late(self):
        # The target has launched a real job. The transport withholds
        # only its acknowledgement for the full production deadline.
        with self.gates() as (ready, gate):
            start = time.monotonic()
            job = 'echo once >> "$HOME/once"; echo result > proof; ' + HOLD
            with self.process("run", "--on", "mini", "--name", "durable", "sh", "-c", job,
                              extra=self.relay("late")) as p:
                assert event(ready) == b"ready"
                first = next(iter(self.claims().values()))["until"]
                compete = ("herdr-pool", "run", "--on", "mini", "--name", "other", "true")
                self.run(*compete, host="studio", cwd=self.base, code=1)
                out, err = p.communicate(timeout=55)
                assert p.returncode == 1 and b"durable on mini may have started" in err, (out, err)
                assert 45 <= time.monotonic() - start < 60
                last = next(iter(self.claims().values()))["until"]
                assert last > first + 24 and last > time.time(), (first, last)
                # The second caller sees the target clock after expiration.
                # It must still count the live terminal. Finishing the job
                # releases capacity, independently of its unpulled result.
                advanced = self.relay("advanced")
                denied = self.run(*compete, host="studio", cwd=self.base, code=1, extra=advanced)
                assert b"mini jobs 1/1" in denied.stderr
                assert len(self.call("terminal.list")["terminals"]) == 1
                os.write(gate, b"done\n")
                self.run("herdr-pool", "wait", "durable", "--timeout", "8")
                self.run(*compete, host="studio", cwd=self.base, extra=advanced)
                assert not self.claims()
                assert self.run("git", "for-each-ref", "refs/herdr-pool/durable").stdout
                assert self.run("herdr-pool", "cat", "durable", "proof").stdout.strip() == b"result"
                assert (self.base / "mini/once").read_text().splitlines() == ["once"]
                self.run("herdr-pool", "pull", "--apply", "durable")
                assert (self.repo / "proof").read_text() == "result\n"
                self.run("herdr-pool", "rm", "durable")
        print("ok  45s lost acknowledgement, lease renewed, live after expiry, one launch, result recovered", flush=True)

    def routing(self):
        def place(name, *args, mode="normal", code=0):
            p = self.run("herdr-pool", "run", "--json", "--name", name, *args, extra=self.relay(mode),
                         cwd=self.base, code=code)
            assert b"PRIVATE_" not in p.stdout + p.stderr
            if code:
                return None, p.stderr
            machine = json.loads(p.stdout)[0]["machine"]
            self.run("herdr-pool", "wait", name, "--timeout", "8")
            self.run("herdr-pool", "rm", "--force", name)
            return machine, p.stderr

        # No copying or running real tools. The relay supplies each host's
        # CPU and free memory in the normal machine.exec response.
        for mode, expected in [("normal", "mini"), ("slow", "local")]:
            start = time.monotonic()
            assert place("probe", "true", mode=mode)[0] == expected
            seconds = time.monotonic() - start
            assert seconds < 6, seconds
            print(f"ok  {mode} worker, chose {expected} in {seconds:.2f}s including wait and removal", flush=True)
        _, err = place("none", "--needs", "fast", "--wait-slot=20", "true", mode="slow", code=1)
        assert b"load check unavailable" in err, err
        self.run("herdr-pool", "test", "--shards", "3", "--", 'echo {shard} >> "$HOME/where"', extra=self.relay("normal"))
        assert (self.base / "mini/where").read_text().splitlines() == ["1", "2", "3"]
        assert not (self.base / "laptop/where").exists()
        self.run("herdr-pool", "test", "--each", "--", 'echo each >> "$HOME/where"', extra=self.relay("normal"))
        assert (self.base / "laptop/where").read_text().strip() == "each"
        self.config_for_both(CONFIG + "disabled = true\n")
        assert place("pin", "--on", "mini", "--needs", "fast", "true")[0] == "mini"
        _, err = place("tag", "--on", "mini", "--needs", "gpu", "--wait-slot=20", "true", code=1)
        assert b"needs gpu" in err
        self.config_for_both(CONFIG + "max_jobs = 0\n")
        _, err = place("zero", "--on", "mini", "--wait-slot=20", "true", code=1)
        assert b"jobs 0/0" in err
        print("ok  no responsive target, laptop spared, each, disabled pin, tags and zero cap", flush=True)

        for host in ("mini", "laptop"):
            script(self.base / host / "bin/codex", """#!/bin/sh
if test "$1" = login; then
  case $(cat "$HOME/login") in
    subscription) echo "Logged in using ChatGPT" ;;
    provider) echo "API key configured - PRIVATE_CANARY" ;;
    out) echo "Not logged in"; exit 1 ;;
    *) echo "Signed in PRIVATE_CANARY" ;;
  esac
fi
""")
        local = self.base / "laptop/login"
        remote = self.base / "mini/login"
        local.write_text("subscription")
        remote.write_text("provider")
        self.config_for_both(CONFIG + 'allow_provider_agents = ["codex"]\n')
        assert place("prefer", "codex", "Review")[0] == "local"
        local.write_text("unknown")
        assert place("unknown", "codex", "Review")[0] == "local"
        local.write_text("out")
        self.config_for_both(CONFIG + 'allow_provider_agents = ["claude"]\n')
        _, err = place("blocked", "--wait-slot=20", "codex", "Review", code=1)
        assert b'allow_provider_agents = ["codex"]' in err, err
        machine, err = place("pinned", "--on", "mini", "codex", "Review")
        assert machine == "mini" and b"charges may apply" in err
        self.config_for_both(CONFIG + 'allow_provider_agents = ["codex"]\n')
        machine, err = place("allowed", "--needs", "fast", "codex", "Review")
        assert machine == "mini" and b"charges may apply" in err
        local.write_text("provider")
        self.config_for_both(CONFIG.replace("[defaults]", "[defaults]\nlocal = false"))
        assert place("same", "--needs", "fast", "codex", "Review")[0] == "mini"
        print("ok  subscription, unknown method, refused provider, pin, named permission and same class", flush=True)


def main():
    for name in sys.argv[1:] or ["race", "cancel", "lanes", "faults", "routing", "manual", "late", "names", "deadline", "leases",
                                 "removal", "identity", "collection", "orphan", "sweep", "delivery", "interrupt_return",
                                 "stale_delete", "stale_sweep", "stale_purge", "active_cleanup", "lost_cleanup",
                                 "blocked_state", "stalled_cancel", "mixed", "missing_checkout", "slow_release"]:
        with tempfile.TemporaryDirectory(prefix="hpc.", dir="/tmp") as work:
            lab = Pool(Path(work))
            try:
                lab.config_for_both()
                lab.add("laptop", "mini")
                lab.add("studio", "mini")
                getattr(lab, name)()
            finally:
                lab.stop()


if __name__ == "__main__":
    main()
