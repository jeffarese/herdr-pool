#!/usr/bin/env python3
"""cargo build --locked && python3 tests/sleeping.py [routes|latency|busy|fallback|race|manual|identity|documents]

Only scratch hc cores, linked via env -i. Pause a verified worker, not its
network connection. The timings cover one complete command at a time,
including Git, output delivery and teardown, never a user's job duration.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shlex
import subprocess as sp
import sys
import tempfile
import threading
import time

from capacity import Pool, HOLD, SLOTS, event, pipe, script
from panel import Terminal, paused

CONFIG = """[defaults]
local = false
max_jobs = 1
max_agents = 1
[machine.mini]
weight = 50
[machine.studio]
weight = 1
"""


def machines(reply):
    return {m["name"]: m for m in reply["machines"]}


class Fleet(Pool):
    def timed(self, *args, **kw):
        start = time.monotonic()
        result = self.run("herdr-pool", *args, **kw)
        elapsed = time.monotonic() - start
        print(f"  {elapsed:.2f}s  herdr-pool {shlex.join(args)}", flush=True)
        assert elapsed < 5, (args, elapsed)
        return result

    def snapshot(self, cmd, **kw):
        return json.loads(self.timed(cmd, "--json", **kw).stdout)

    def verify_unknown(self, reply, worker="mini"):
        row = machines(reply)[worker]
        assert row["state"] == "unresponsive" and row["jobs"] is row["agents"] is None, row
        assert row["max_jobs"] == 1 and row["load"] is None, row
        if "preview" in reply:
            assert row["codex"] is row["claude"] is None
            assert all(p is None or p["machine"] != worker for p in reply["preview"].values())
        else:
            assert not reply["live_jobs_complete"]

    def commands(self, expected, name):
        assert self.timed("exec", "--check").stdout.strip().decode() == expected
        home = self.base / expected
        # A nonzero exit still delivers the changes and both output streams.
        body = ('basename "$HOME"; echo diagnostic >&2; echo once >> "$HOME/' + name + '"; '
                'echo updated > ' + name + '; exit 23')
        result = self.timed("exec", "--no-setup", "--", "sh", "-c", body, code=23)
        assert result.stdout == expected.encode() + b"\n" and result.stderr == b"diagnostic\n", result
        assert (home / name).read_text() == "once\n" and (self.repo / name).read_text() == "updated\n"
        assert not self.claims(expected) and not self.call("terminal.list", expected, all=True)["terminals"]
        assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
        assert not list((home / ".herdr-pool/tmp").glob("*"))
        assert not any(entry for slots in self.call("doc.get", expected, name="herdr-pool")["value"]["trees"].values()
                       for entry in slots.values())
        job = self.timed("run", "--name", name, "--no-setup", "--json", "sh", "-c", 'basename "$HOME"')
        started = json.loads(job.stdout)[0]
        assert started["machine"] == expected and started["job"] == name, started
        assert b"exited (0)" in self.timed("wait", name, "--timeout", "8").stdout
        if expected == "studio":
            # A silent computer could also own the bare name.
            blocked = self.timed("rm", "--force", name, code=1)
            assert b"mini" in blocked.stderr and b"address" in blocked.stderr, blocked
        self.timed("rm", started["address"])
        status = self.snapshot("status")
        assert machines(status)[expected]["jobs"] == 0
        panel = self.snapshot("config")
        assert panel["preview"]["build_from_here"]["machine"] == expected, panel
        return status, panel

    def routes(self):
        print("all healthy", flush=True)
        self.commands("mini", "baseline")
        with paused(self):
            assert machines(self.call("machine.list", "laptop"))["mini"]["state"] == "connected"
            print("mini paused", flush=True)
            status, panel = self.commands("studio", "compile")
            for reply in status, panel:
                self.verify_unknown(reply)
            plain = self.timed("status").stdout.decode()
            assert any(line.startswith("mini ") and line.count("?/1") == 2 for line in plain.splitlines()), plain
            pin = self.timed("run", "--on", "mini", "--wait-slot=20", "touch", "never", code=1)
            assert b"mini" in pin.stderr and b"unresponsive" in pin.stderr
            assert not (self.repo / "never").exists()
            self.add("laptop", "workshop")
            with paused(self, "workshop"):
                print("two paused", flush=True)
                status, panel = self.commands("studio", "check")
                for reply in status, panel:
                    for m in ("mini", "workshop"):
                        self.verify_unknown(reply, m)
        # No refresh, re-add or restart after the verified SIGCONT.
        again = self.timed("exec", "--no-setup", "--", "sh", "-c", 'basename "$HOME"')
        assert again.stdout.strip() == b"mini"
        print("ok  healthy baseline, one and two paused, pinned refusal, normal recovery", flush=True)

    def latency(self):
        # A busy caller can be slow to start every hc process. Leave local
        # enabled so an incorrect fallback actually runs on the laptop.
        self.config.write_text(CONFIG.replace("local = false", "local = true"))
        start = self.base / "slow-hc"
        script(start, f"#!{sys.executable}\n" + SLOW_START)
        link = self.base / "slow-link"
        script(link, f"#!{sys.executable}\n" + GUARD)
        slow = {"HERDR_POOL_HC": str(start), "START_MS": "600"}
        remote = {"HERDR_POOL_HC": str(link), "FAULT": "latency"}
        for label, env in (("400 ms hc start", dict(slow, START_MS="400")), ("600 ms hc start", slow),
                           ("400 ms round trip", remote)):
            print(label, flush=True)
            assert self.timed("exec", "--check", extra=env).stdout == b"mini\n"
            rows = machines(self.snapshot("status", extra=env))
            for host in ("mini", "studio"):
                assert rows[host]["state"] == "connected" and rows[host]["jobs"] == 0, rows
        # A single slow-to-start local process does not imply a slow link.
        print("one hc process starts 600 ms behind its peers", flush=True)
        skew = self.snapshot("status", extra=dict(remote, FAULT="stagger"))
        assert (self.base / "laptop/staggered").exists()
        assert all(m["state"] == "connected" for m in skew["machines"]), skew
        with paused(self):
            print("600 ms hc start with mini paused", flush=True)
            assert self.timed("exec", "--check", extra=slow).stdout == b"studio\n"
            state = self.snapshot("status", extra=slow)
            self.verify_unknown(state)
            assert machines(state)["studio"]["state"] == "connected"
        # Every connection, including transfer and cleanup, pays this
        # synthetic delay. Only the discovery checks above have a 5s limit.
        body = 'echo once >> "$HOME/slow"; basename "$HOME"'
        ran = self.run("herdr-pool", "exec", "--no-setup", "--", "sh", "-c", body, extra=slow)
        assert ran.stdout == b"mini\n" and not ran.stderr, ran
        assert (self.base / "mini/slow").read_text() == "once\n"
        assert not (self.base / "laptop/slow").exists()
        self.clean()
        print("ok  slow caller and links still reach healthy workers, even beside a paused peer", flush=True)

    def busy(self):
        # A dropped launch reply leaves both a running job and a held claim.
        # Neither an expired claim nor a lost link releases its checkout.
        with self.gates() as (ready, gate):
            launch = self.run("herdr-pool", "run", "--on", "mini", "--no-setup", "--name", "awake",
                              "sh", "-c", 'echo once >> "$HOME/once"; echo proof > proof; ' + HOLD,
                              extra=self.relay("lost"), code=1)
            assert event(ready) == b"ready" and b"may have started" in launch.stderr and b"awake" in launch.stderr
            slots = self.call("doc.get", name=SLOTS)
            trees = self.call("doc.get", name="herdr-pool")
            pin = self.run("git", "rev-parse", "refs/herdr-pool/awake").stdout
            assert len(slots["value"]["claims"]) == 1
            with paused(self):
                for cmd in ("status", "config"):
                    self.verify_unknown(self.snapshot(cmd))
                with Terminal(dict(self.env["laptop"], TERM="xterm-256color", NO_COLOR="1"), 120, 36) as term:
                    first = term.frame("mini", timeout=1)
                    assert any("mini" in s and "Checking" in s for s in first.splitlines()), first
                    done = term.frame("2 of 3 connected", timeout=5)
                    assert "No reply" in done and "studio" in done, done
                    term.close()
                    for line in term.output.decode().splitlines():
                        if "mini" in line:
                            assert not re.search(r"\d+/\d+|free slot|Compatible worker", line), line
                gone = self.timed("wait", "awake", code=1)
                assert b"mini" in gone.stderr and b"no job" not in gone.stderr
                # Outside Git there's no repository pin to protect the
                # name. A cached event can keep it out of circulation.
                new = self.timed("run", "--name", "awake", "--json", "true", cwd=self.base)
                assert json.loads(new.stdout)[0]["job"] == "awake-2", new
                self.timed("rm", "--force", "awake", code=1)
                self.timed("gc", "--force", "--purge")
            assert self.call("doc.get", name="herdr-pool") == trees and self.call("doc.get", name=SLOTS) == slots
            assert self.run("git", "rev-parse", "refs/herdr-pool/awake").stdout == pin
            advanced = self.relay("advanced")  # simulate worker clock past claim expiry
            for extra in ({}, advanced):
                for cmd in ("status", "config"):
                    snap = self.snapshot(cmd, extra=extra)
                    assert machines(snap)["mini"]["jobs"] == 1, snap
            os.write(gate, b"done\n")
            self.timed("wait", "awake", "--timeout", "8")
            assert machines(self.snapshot("status", extra=advanced))["mini"]["jobs"] == 0
            self.timed("run", "--on", "mini", "--name", "later", "true", cwd=self.base, extra=advanced)
            assert not self.claims() and self.timed("cat", "awake", "proof").stdout.strip() == b"proof"
            assert (self.base / "mini/once").read_text() == "once\n"
            self.timed("rm", "--force", "awake")
            self.timed("rm", "later")
        print("ok  live job and claim survived silence, deduplicated and recovered after expiry", flush=True)

    def fallback(self):
        self.config.write_text(CONFIG.replace("local = false", "local = true"))
        with paused(self), paused(self, "studio"):
            blocked = self.timed("exec", "--check", code=1)
            assert all(f"{m} unresponsive".encode() in blocked.stderr for m in ("studio", "mini")), blocked
            body = 'echo once >> "$HOME/ran"; basename "$HOME"'
            ran = self.timed("exec", "--no-setup", "--", "sh", "-c", body)
            assert ran.stdout == b"laptop\n" and b"did not answer. Running locally." in ran.stderr, ran
            with self.gates("laptop") as (ready, gate):
                with self.process("exec", "--no-setup", "--", "sh", "-c", HOLD) as active:
                    assert event(ready) == b"ready"
                    denied = self.timed("exec", "--no-setup", "--", "sh", "-c", body, code=1)
                    assert b"local jobs 1/1" in denied.stderr and b"Running locally" not in denied.stderr, denied
                    os.write(gate, b"done\n")
                    assert active.wait(timeout=5) == 0
            assert (self.base / "laptop/ran").read_text() == "once\n" and not self.claims("laptop")
            # A local-only request has no failed worker choice to explain.
            with self.config.open("a") as config:
                config.write('\n[machine.local]\ntags = ["docs"]\n')
            local = self.timed("exec", "--needs", "docs", "--no-setup", "--", "sh", "-c", 'basename "$HOME"')
            assert local.stdout == b"laptop\n" and not local.stderr, local
        print("ok  all workers paused, one local fallback and no bypass of the local cap", flush=True)

    def race(self):
        (self.base / "desk/.config/herdr-pool/config.toml").write_text(CONFIG)
        for host in ("mini", "studio"):
            self.add("desk", host)
        with paused(self), self.gates("studio") as (ready, gate):
            sync = threading.Barrier(2)

            def start(caller):
                sync.wait(timeout=5)
                return sp.run(["herdr-pool", "run", "--name", caller, "sh", "-c", HOLD],
                              env=self.env[caller], cwd=self.base, capture_output=True, timeout=10)

            with ThreadPoolExecutor(max_workers=2) as threads:
                won, lost = sorted(threads.map(start, ("laptop", "desk")), key=lambda p: p.returncode)
            assert won.returncode == 0 and lost.returncode == 1 and b"studio jobs 1/1" in lost.stderr, (won, lost)
            assert event(ready) == b"ready" and not self.claims("studio")
            assert b"studio jobs 1/1" in self.timed("exec", "--check", code=1).stderr
            rows = self.call("terminal.list", "studio")["terminals"]
            assert len(rows) == 1
            # Observe two discoveries rather than assuming when a waiter
            # will start. The first job still holds the only place.
            relay = self.base / "waiter"
            script(relay, f"#!{sys.executable}\n" + GUARD)
            env = {"HERDR_POOL_HC": str(relay), "FAULT": "waiting"}
            with pipe(self.base / "laptop/cycles") as cycles:
                with self.process("run", "--name", "queued", "--wait-slot=12", "--json", "sh", "-c",
                                  'echo once >> "$HOME/start"', cwd=self.base, extra=env) as queued:
                    assert event(cycles) == event(cycles) == b"cycle"
                    assert not (self.base / "studio/start").exists() and not self.claims("studio")
                    os.write(gate, b"done\n")
                    out, err = queued.communicate(timeout=14)
                    assert queued.returncode == 0 and json.loads(out)[0]["machine"] == "studio", (out, err)
            self.timed("wait", won.args[3], "--timeout", "8")
            self.timed("wait", "queued", "--timeout", "8")
            assert (self.base / "studio/start").read_text() == "once\n"
            self.timed("rm", "studio/" + rows[0]["address"])
            self.timed("rm", json.loads(out)[0]["address"])
            print("ok  two callers, full studio refused a second job, --wait-slot ran once after release", flush=True)

            (self.repo / ".herdr-pool.toml").write_text("setup = " + json.dumps(HOLD) + "\n")
            with self.process("run", "--name", "deps", "true") as setup:
                assert event(ready) == b"ready"
                assert not self.call("terminal.list", "studio")["terminals"]
                held = self.claims("studio")
                assert len(held) == 1
                panel = self.snapshot("config")
                self.verify_unknown(panel)
                assert machines(panel)["studio"]["jobs"] == 1, panel
                assert panel["preview"]["build_from_here"]["machine"] is None, panel
                status = self.snapshot("status")
                assert machines(status)["studio"]["jobs"] == 1 and status["live_jobs"] == 0
                assert b"studio jobs 1/1" in self.timed("exec", "--check", host="desk", code=1).stderr
                assert self.claims("studio").keys() == held.keys()
                os.write(gate, b"done\n")
                out, err = setup.communicate(timeout=10)
                assert setup.returncode == 0, (out, err)
            self.timed("wait", "deps", "--timeout", "8")
            assert not self.claims("studio")
            assert self.snapshot("config")["preview"]["build_from_here"]["machine"] == "studio"
            assert self.timed("exec", "--check").stdout == b"studio\n"
            print("ok  panel counts a lone setup reservation alongside a paused peer, then restores room", flush=True)

    def manual(self):
        # Reuse the dispatch race against an independently started agent.
        # The sleeping third peer forces all last-slot checks through the
        # target's own core, including after the install unblocks.
        self.config_for_both(CONFIG)
        self.add("studio", "mini")
        self.add("laptop", "workshop")
        with paused(self, "workshop"):
            super().manual()

    def identity(self):
        # A stale profile cannot direct hc connect to another session.
        # A good first snapshot is no substitute for an answer at admission.
        relay = self.base / "guard"
        script(relay, f"#!{sys.executable}\n" + GUARD)
        err = self.base / "laptop/write"
        with paused(self):
            probe = {"HERDR_POOL_HC": str(relay)}
            preview = self.snapshot("config", extra=probe)
            assert preview["preview"]["build_from_here"]["machine"] == "studio"
            offline = self.snapshot("status", extra=dict(probe, WRONG_SESSION="1"))
            self.verify_unknown(offline, "studio")
            assert not (self.base / "studio/.local/state/herdr-core/unrelated").exists()
            # The same silence can become "connecting" once hc notices.
            reconnect = dict(probe, FAULT="reconnecting")
            incomplete = self.timed("ls", "--all", "--json", extra=reconnect)
            assert json.loads(incomplete.stdout) == [] and b"mini" in incomplete.stderr
            missing = self.timed("wait", "work", code=1, extra=reconnect)
            assert b"mini" in missing.stderr and b"no job" not in missing.stderr
            late = self.timed("run", "--on", "studio", "true", code=1, cwd=self.base,
                              extra=dict(probe, WRONG_ID="1"))
            assert b"could not reserve" in late.stderr and not self.claims("studio"), late
            assert not err.exists(), err.read_text()
        print("ok  read-only preview, session mismatch and core replacement at admission", flush=True)

    def documents(self):
        relay = self.base / "guard"
        script(relay, f"#!{sys.executable}\n" + GUARD)
        guarded = {"HERDR_POOL_HC": str(relay)}
        for fault in ("no-value", "bad-version"):
            env = dict(guarded, FAULT=fault)
            for cmd in ("status", "config"):
                row = machines(self.snapshot(cmd, extra=env))["mini"]
                assert row["jobs"] is row["agents"] is None and row["state"] == "usage_unknown", row
            self.run("herdr-pool", "run", "--on", "mini", "true", extra=env, code=1)
        # A committed tree claim with no acknowledgement must be reconciled
        # from a new read. No command should have been dispatched.
        bad = self.run("herdr-pool", "run", "--on", "mini", "--name", "lost", "true", code=1,
                       extra=dict(guarded, FAULT="no-ack"))
        assert b"incomplete document reply" in bad.stderr and not self.claims(), bad
        assert (self.base / "laptop/committed").is_file()
        assert not self.call("terminal.list", all=True)["terminals"]
        assert not self.run("git", "for-each-ref", "refs/herdr-pool").stdout
        trees = self.call("doc.get", name="herdr-pool")["value"]["trees"]
        assert not any(v for slots in trees.values() for v in slots.values())
        self.run("herdr-pool", "run", "--on", "mini", "--name", "keep", "sh", "-c", "echo intact > proof")
        self.run("herdr-pool", "wait", "keep", "--timeout", "8")
        before = self.call("doc.get", name="herdr-pool")
        for fault in ("no-value", "bad-version", "no-advance"):
            env = dict(guarded, FAULT=fault)
            self.run("herdr-pool", "rm", "--force", "--purge", "keep", extra=env, code=1)
            self.run("herdr-pool", "gc", "--force", "--purge", extra=env)
            assert self.call("doc.get", name="herdr-pool") == before
            assert self.call("terminal.list", all=True)["terminals"]
            assert self.run("herdr-pool", "cat", "keep", "proof").stdout.strip() == b"intact"
        # Neither a partial reply nor a reply for a different address
        # proves a terminal has gone. Block any attempted cleanup.
        for fault in ("no-terminal", "wrong-address"):
            self.run("herdr-pool", "gc", "--force", "--purge", extra=dict(guarded, FAULT=fault))
            assert self.call("doc.get", name="herdr-pool") == before
        assert not (self.base / "laptop/write").exists()
        self.run("herdr-pool", "rm", "--force", "keep")
        print("ok  unconfirmed reads give no slots, incomplete writes stop launch and destructive cleanup", flush=True)


SLOW_START = r"""
import os, sys, time
time.sleep(int(os.environ["START_MS"]) / 1000)
os.execvp("hc", ["hc", *sys.argv[1:]])
"""


# Relay only synthetic core requests. Record mutations without retaining payloads.
GUARD = r"""
import base64, json, os, subprocess as sp, sys, time
from pathlib import Path
home = Path.home()
fault = os.getenv("FAULT")
with sp.Popen(["hc", "connect"], stdin=sp.PIPE, stdout=sp.PIPE) as hc:
    for line in sys.stdin.buffer:
        req = json.loads(line)
        method, p = req["method"], req["params"]
        if fault == "latency" and (method == "terminal.list" or p.get("on")):
            time.sleep(0.4)
        if fault == "stagger":
            if method == "terminal.list":
                time.sleep(0.4)
            if req["id"] == 1 and method in ("doc.get", "machine.list"):
                try:
                    (home / "staggered").touch(exist_ok=False)
                except FileExistsError:
                    pass
                else:
                    time.sleep(0.6)
        if method == "doc.set" and fault == "no-advance":
            print(json.dumps({"id": req["id"], "result": {"version": p["version"]}}), flush=True)
            continue
        if fault == "waiting" and method == "terminal.list" and p.get("all"):
            (home / "cycles").write_text("cycle\n")
        mutation = method == "doc.set" and fault != "no-ack" or method in (
            "terminal.run", "terminal.rm", "terminal.kill", "file.write")
        if mutation and fault != "waiting":
            (home / "write").write_text(method)
            sys.exit(1)
        hc.stdin.write(line)
        hc.stdin.flush()
        for data in hc.stdout:
            res = json.loads(data)
            if res.get("id") != req["id"]:
                continue
            if method == "doc.get" and p.get("on") == "mini":
                if fault == "no-value":
                    del res["result"]["value"]
                if fault == "bad-version":
                    res["result"]["version"] = "0"
            if method == "terminal.get" and fault == "no-terminal":
                res["result"] = {}
            if method == "terminal.get" and fault == "wrong-address":
                res["result"] = {"address": "mini/t999", "labels": {}, "state": "finished"}
            if (method == "doc.set" and p["name"] == "herdr-pool" and fault == "no-ack"
                    and not (home / "committed").exists() and "result" in res):
                (home / "committed").touch()
                res["result"] = {}
            if method in ("terminal.list", "machine.list"):
                for m in res["result"]["machines"]:
                    if m["name"] == "studio" and os.getenv("WRONG_SESSION"):
                        m["session"] = "unrelated"
                    if m["name"] == "mini" and fault == "reconnecting":
                        m["state"] = "connecting"
            if (method == "machine.exec" and p.get("on") == "studio" and os.getenv("WRONG_ID")
                    and b"events.subscribe" in base64.b64decode(p.get("input", ""))):
                if (home / "seen").exists():
                    pid, status, snapshot = base64.b64decode(res["result"]["stdout"]).splitlines()[:3]
                    status = json.loads(status)
                    status["result"]["core"]["id"] = "changed"
                    payload = b"\n".join([pid, json.dumps(status).encode(), snapshot])
                    res["result"]["stdout"] = base64.b64encode(payload).decode()
                (home / "seen").touch()
            print(json.dumps(res), flush=True)
            break
"""


def main():
    for name in sys.argv[1:] or ["routes", "latency", "busy", "fallback", "race", "manual", "identity", "documents"]:
        with tempfile.TemporaryDirectory(prefix="hp9.", dir="/tmp") as work:
            extra = {"routes": ("workshop",), "manual": ("workshop",), "race": ("desk",)}.get(name, ())
            lab = Fleet(Path(work), extra)
            try:
                lab.config.write_text(CONFIG)
                lab.add("laptop", "mini")
                lab.add("laptop", "studio")
                getattr(lab, name)()
            finally:
                lab.stop()


if __name__ == "__main__":
    main()
