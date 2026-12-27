"""Real exec, Git and supervisor, with hc's three cores behind a fixture."""
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import threading
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("prepare", Path(__file__).with_name("prepare.py"))
prepare = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prepare)
pool = prepare.pool
SCRIPT = Path(__file__).resolve()


def rpc(method, args):
    if method == "doc.get" and args["name"] == pool.CAP and (pool.root / "stall-local-recheck").exists():
        sys.stdin.read()
        sys.exit(0)
    if method == "terminal.list" and (pool.root / "stall-after-denial").exists():
        (pool.root / "stall-after-denial").unlink()
        sys.stdin.read()
        sys.exit(0)
    if method == "doc.set" and args["name"].startswith(prepare.ACTIVITY) and args["value"]:
        rows = args["value"]["entries"]
        if rows and rows[-1]["kind"] == "fallback" and rows[-1]["state"] == "running":
            with pool.state() as s:
                hold = s.pop("hold_guard", False)
            if hold:
                prepare.exchange("gate", number=1)
        if rows and rows[-1]["state"] == "never_started":
            with pool.state() as s:
                fault = s.get("report_fault")
                if "final_writes" in s:
                    s["final_writes"] += 1
                    if fault == "once":
                        del s["report_fault"]
            if fault == "stall":
                sys.stdin.read()  # No reply within the caller's reporting budget.
            if fault:
                sys.exit(0)
    if (method == "machine.exec" and "hp_find_python" in args["argv"][2]
            and "hp_login=" not in args["argv"][2] and pool.snapshot().get("stub")):
        # Model a Mac whose login PATH resolves to the system Python
        # launcher, including on a later manual recovery request.
        tools = str(pool.root / "stub")
        args["argv"][2] = args["argv"][2].replace("/usr/bin/python3", tools + "/python3")
        args["env"]["PATH"] = tools + ":" + pool.TOOLS
        with pool.state() as s:
            s.setdefault("stub_calls", []).append("trust" if "added|already" in args["argv"][2] else args["argv"][5])
    if method == "terminal.run" and args["labels"].get(pool.KIND) == "check":
        source = os.environ["CORE"]
        assert args["on"] == {"studio": "workhorse", "local": "mini"}[source]
        assert set(args["env"]) <= {"PATH"} and args["caller"].startswith("t")
        assert args["outlive_parent"] and args["no_notify"] and not args.get("rm")
        labels = args["labels"]
        assert labels[pool.HOST] == source + "-id" and labels[pool.JOB] == "check-" + labels[pool.OP]
        with pool.state() as s:
            fault = s.pop("fault", None)
        if fault == "late_deny":
            time.sleep(2.8)  # longer than the ordinary admission and reporting clocks
            raise pool.Refused("permission_denied")
        if fault == "timed_deny":
            with pool.state() as s:
                report_at = s.pop("report_at")
            time.sleep(max(0, report_at - time.time()))
            raise pool.Refused("permission_denied")
        if fault == "deny_stalled_lookup":
            (pool.root / "stall-after-denial").touch()
            raise pool.Refused("permission_denied")
        if fault == "deny":
            raise pool.Refused("permission_denied")
        params = dict(args, on="mini")
        result = prepare.activity.placement_rpc(method, params)
        address = "mini/" + result["address"]
        assert prepare.exchange("check", params=params, address=address)
        if fault in ("lost", "hidden"):
            if fault == "hidden":
                with pool.state() as s:
                    s["terminals"][address]["hidden"] = True
            sys.exit(0)
        return result
    if method == "machine.exec" and args.get("on") == "workhorse":
        argv = args["argv"]
        if '"$hp_python" -I -S -c "$@"' in argv[2] and argv[5] == "stage":
            with pool.state() as s:
                slow = s.pop("slow_stage", False)
                if s.pop("edit_in_transfer", False):
                    agent, = [r for r in s["runs"] if r["labels"][pool.KIND] == "agent"]
                    (Path(agent["cwd"]) / "src.txt").write_text("newer snapshot\n")
            if slow:
                time.sleep(2.8)
        if '"$hp_python" -I -S -c "$@"' in argv[2] and argv[5] == "clean":
            with pool.state() as s:
                slow = s.pop("slow_cleanup", False)
            if slow:
                time.sleep(2)
        if '"$hp_python" -I -S -c "$@"' in argv[2] and argv[5] == "read":
            with pool.state() as s:
                s["reads"] = s.get("reads", 0) + 1
                lose = s.pop("drop_read", False) or s.get("disconnect") == argv[7]
            if lose:
                sys.exit(0)
        if 'root, job, offset, count =' in argv[2] and argv[6] != "clean":
            with pool.state() as s:
                s.setdefault("ranges", []).append([int(argv[6]), int(argv[7])])
                if int(argv[6]) and s.pop("partial", False):
                    return {"code": 0, "stdout": "YQ==", "stderr": ""}
        if 'job=$4 base=$5 mode=$6' in argv[2] and argv[7].startswith("check-") and argv[9] == "patch":
            with pool.state() as s:
                assert argv[7][6:] not in pool.reservations(s, "mini")
                hold = s.pop("collect", False)
            if hold:
                prepare.exchange("gate", number=2)
        if 'tree="$root/trees/$key/$slot"' in argv[2] and 'git checkout -q --detach -f' in argv[2]:
            with pool.state() as s:
                lease = s["docs"]["mini"][pool.JOB]["value"]["trees"][argv[5]][argv[6]]
                assert lease["job"] == argv[10] and lease["operation"] in pool.reservations(s, "mini")
    result = prepare.rpc(method, args)
    if (method == "doc.set" and args["name"] == pool.CAP and "on" not in args
            and (pool.root / "stall-local-release").exists()
            and not any(r["kind"] == "job" for r in args["value"]["reservations"].values())):
        # The local supervisor released the slot but the reply was lost.
        (pool.root / "stall-local-release").unlink()
        (pool.root / "stall-local-recheck").touch()
        sys.stdin.read()
        sys.exit(0)
    if method == "terminal.wait" and args["terminal"].startswith("workhorse/") and result["reason"] == "exit":
        with pool.state() as s:
            hold = s.pop("hold_exit", False)
        if hold:
            prepare.exchange("gate", number=1)
    if method == "doc.set" and args["name"].startswith(prepare.ACTIVITY) and args["value"]:
        for row in args["value"]["entries"]:
            if row["kind"] in ("check", "fallback"):
                with pool.state() as s:
                    s.setdefault("history", {}).setdefault(row["operation_id"], []).append(row["state"])
                if row["state"] == "waiting" and row["reason"] == "no_capacity":
                    prepare.exchange("queued")
    return result


# Move 24 virtual seconds per renewal until the command has run >600s.
LONG_CLOCK = """
elapsed, previous = 0, None
def clock():
    global elapsed, previous
    stamp = os.lstat("heartbeat").st_mtime_ns
    if stamp != previous:
        elapsed += 24
        previous = stamp
        if elapsed == 648:
            subprocess.check_call([os.environ["HOME"] + "/gate", "2"])
    return time.monotonic() + elapsed
"""


class Controller(prepare.Controller):
    def dispatch(self, action, **args):
        host = self.server
        if action == "check":
            # Substitute a test clock in the actual supervisor. The child,
            # heartbeat writes, process group and RPCs are all real.
            clock = pool.snapshot().get("clock")
            argv = args["params"]["argv"]
            if clock == "fast":
                argv[4] = argv[4].replace("time.monotonic()", "(time.monotonic() * 10)")
            if clock == "long":
                argv[4] = LONG_CLOCK + argv[4].replace("time.monotonic()", "clock()")
            super().dispatch("install", **args)
        elif action == "queued":
            host.queued.set()
        elif action == "gate":
            n = args["number"]
            host.arrived[n].set()
            assert host.allow[n].wait(15)
        else:
            super().dispatch(action, **args)


def apple_stub():
    tools = pool.root / "stub"
    tools.mkdir()
    for name, body in [("uname", "echo Darwin"), ("xcode-select", "exit 1"), ("python3", 'touch "$HOME/started-stub"; exit 1')]:
        cmd = tools / name
        cmd.write_text("#!/bin/sh\n" + body + "\n")
        cmd.chmod(0o700)
    with pool.state() as s:
        s["stub"] = True


def setup(host):
    host.queued = threading.Event()
    host.arrived, host.allow = ([threading.Event() for _ in range(3)] for _ in range(2))
    runner = "#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S " + shlex.quote(str(SCRIPT))
    (pool.root / "hc").write_text(runner + ' "$@"\n')
    for core in ("studio", "mini"):
        gate = pool.root / core / "gate"
        gate.write_text(runner + " gate " + shlex.quote(str(pool.root)) + ' "$@"\n')
        gate.chmod(0o700)


def launch(host, *args):
    host.job, host.labels = prepare.launch("parser", *args)
    assert prepare.joined(host, host.labels)["outcome"] == "success"
    host.agent = Path(host.job["dir"])
    host.key = host.agent.parent.name
    host.build = pool.root / "mini/build pool"
    host.trees = host.build / "trees" / host.key


def checks():
    return [p for p in pool.snapshot()["runs"] if p["labels"].get(pool.KIND) == "check"]


def entries(host):
    book = pool.snapshot()["docs"]["studio"][prepare.ACTIVITY + pool.document_id(host.labels[pool.PARENT])]["value"]
    return [e for e in book["entries"] if e["kind"] in ("check", "fallback")]


def slots(host):
    return pool.snapshot()["docs"]["mini"][pool.JOB]["value"]["trees"].get(host.key, {})


def start(host, *argv, cwd=None, timeout=None, stdin=subprocess.DEVNULL, **extra):
    home = pool.root / "studio"
    env = dict(pool.env, CORE="studio", HOME=str(home), HC_TERMINAL_ID=host.job["address"].split("/")[-1],
               HERDR_POOL_CONFIG=str(home / "config.toml"), HERDR_POOL_STATE=str(home / "cache"))
    if timeout is not None:
        env["HERDR_POOL_COMMAND_TIMEOUT_MS"] = str(timeout)
    env.update(extra)
    proc = subprocess.Popen([pool.binary, "exec", "--", *argv], env=env, cwd=cwd or host.agent,
                            stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    pool.processes.append(proc)
    return proc


def finish(proc, expected=0, data=None):
    out, err = proc.communicate(input=data, timeout=18)
    assert not (pool.root / "errors").exists(), (pool.root / "errors").read_text()
    assert proc.returncode == expected, (proc.returncode, out[:300], err[:300])
    assert pool.MARKER.encode() not in out + err
    with pool.state() as s:
        s.setdefault("gone", []).append(proc.pid)
    return out, err


def idle(host, pending=0):
    s = pool.snapshot()
    assert not pool.reservations(s, "mini"), pool.reservations(s, "mini")
    assert not [r for r in pool.reservations(s, "studio").values() if r["kind"] == "job"]
    assert all(t["labels"][pool.KIND] != "check" for t in s["terminals"].values())
    leases = [l for l in slots(host).values() if l]
    assert len(leases) == pending and all(l["check"]["pending"] for l in leases), leases
    assert not list((host.build / "tmp").glob("check-*"))
    assert not list((host.build / "tmp").glob("*.bundle"))
    assert not list((host.build / "tmp").glob("result-*.patch"))
    assert not list(host.agent.glob("check-*")) and pool.MARKER not in json.dumps(s)


def fidelity(host):
    launch(host)
    sub = host.agent / "test suite"
    sub.mkdir()
    (sub / "added file").write_text("new\n")
    (host.agent / "src.txt").write_text("after preparation\n")
    args = ["a b", "", "a'b", "$HOME", ";echo nope", "📚", "two\nlines"]
    program = ("import os,sys,json;print(json.dumps([os.getcwd(),sys.argv[1:],sorted(os.environ),"
               "os.environ['HOME'],open('added file').read(),open('../src.txt').read()]))")
    argv = ["python3", "-c", program, *args]
    out, err = finish(start(host, *argv, cwd=sub))
    assert not err, err
    assert len(checks()) == 1, (out[:300], entries(host))
    assert checks()[0]["argv"][-len(argv):] == argv
    directory, actual, keys, home, added, edited = json.loads(out)
    assert Path(directory) == host.trees / "1/test suite" and actual == args
    assert "PRIVATE_INPUT" not in keys and home == str(pool.root / "mini")
    assert added == "new\n" and edited == "after preparation\n"
    row, = entries(host)
    assert row["execution_id"] == "mini-id" and row["outcome"] == {"exit": 0}
    assert pool.snapshot()["history"][row["operation_id"]] == ["waiting", "dispatching", "running", "finished"]
    # macOS's python3 shim adds its own SDK variables. Inspect the
    # actual child environment directly with a program that doesn't.
    out, err = finish(start(host, "/usr/bin/env"))
    assert not err and set(out.splitlines()) == {b"HOME=" + bytes(pool.root / "mini"), b"PATH=" + pool.TOOLS.encode()}, out[:100]
    idle(host)
    print("ok  fresh dirty snapshot, nested directory, exact argv, isolated env, T8 states")


def streams(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        s["drop_read"] = True
    program = ("import sys;out=bytes(range(256))*37000;sys.stdout.buffer.write(out);"
               "sys.stderr.buffer.write(out[::-1]);sys.exit(23)")
    out, err = finish(start(host, "python3", "-c", program), 23)
    wanted = bytes(range(256)) * 37000
    assert out == wanted and err == wanted[::-1] + b"herdr-pool: check on workhorse exited with code 23\n", (len(out), len(err), err[-100:])
    assert pool.snapshot()["reads"] > 18 and len(checks()) == 1
    assert entries(host)[-1]["outcome"] == {"exit": 23}
    idle(host)
    out, err = finish(start(host, "sh", "-c", "printf hello; kill -TERM $$"), -signal.SIGTERM)
    assert out == b"hello" and err == b"herdr-pool: check on workhorse ended by signal 15\n", err
    assert entries(host)[-1]["outcome"] == {"signal": 15} and len(checks()) == 2
    idle(host)
    print("ok  9,472,000 bytes per stream, lost read, exact status 23 and SIGTERM")


def concurrent(host):
    with pool.state() as s:
        pool.policy(s, "mini")["limits"]["max_jobs"] = 2
    launch(host, "--no-setup")
    # Same path and filename. Neither checkout can trample the other.
    command = 'echo "$1" > artifact; "$HOME/gate" "$1"; cat artifact'
    children = [start(host, "sh", "-ec", command, "_", str(i), timeout=9000) for i in [0, 1]]
    for i in [0, 1]:
        assert host.arrived[i].wait(7), (entries(host), finish(children[i]))
    assert len(checks()) == len(pool.reservations(pool.snapshot(), "mini")) == 2, entries(host)
    held = slots(host)
    assert len(held) == 2 and len({l["operation"] for l in held.values()}) == 2
    files = {int((host.trees / slot / "artifact").read_text()): slot for slot in held}
    assert sorted(files) == [0, 1]
    host.allow[1].set()
    out, err = finish(children[1])
    assert out == b"1\n" and not err, (out, err)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert slots(host)[files[1]] is None and not slots(host)[files[0]]["check"]["pending"]
    assert (host.agent / "artifact").read_text() == "1\n"
    host.allow[0].set()
    out, err = finish(children[0], 1)
    op = held[files[0]]["operation"]
    assert out == b"0\n" and b"check passed" in err and b"kept on workhorse" in err
    assert ("herdr-pool results " + op).encode() in err, err
    assert sum(r["reason"] == "result_pending" for r in entries(host)) == 1
    assert all(r["outcome"] == {"exit": 0} for r in entries(host))
    idle(host, 1)
    msg = pool.cli("gc", "--force", "--purge", tree=True)
    assert "pending check results" in msg and "gc --force" not in msg, msg
    msg = pool.cli("repos", "rm", "--on", "mini", "--force", tree=True, expected=1)
    assert "pending check results" in msg and "--force drops" not in msg, msg
    idle(host, 1)
    assert (host.trees / files[0] / "artifact").read_text() == "0\n"
    assert (host.agent / "artifact").read_text() == "1\n"
    assert op in pool.cli("results", tree=True)
    assert "Saved patch" in pool.cli("results", op, tree=True)
    patch = pool.root / "results" / (op + ".patch")
    assert b"+0\n" in patch.read_bytes() and patch.stat().st_mode & 0o077 == 0
    assert "Already saved" in pool.cli("results", op, tree=True)
    assert (host.agent / "artifact").read_text() == "1\n"
    assert any(r["reason"] == "result_saved" for r in entries(host))
    idle(host)
    print("ok  simultaneous operations with separate leases, first return wins, protected conflict recovered once by ID")


def deadline(host):
    launch(host, "--no-setup")
    command = 'echo start >> "$HOME/starts"; "$HOME/gate" "$1"; cat src.txt'
    first = start(host, "sh", "-ec", command, "_", "0")
    assert host.arrived[0].wait(5), finish(first)
    second = start(host, "sh", "-ec", command, "_", "1")
    assert host.arrived[1].wait(5), finish(second)
    assert len(checks()) == 1 and len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert (pool.root / "studio/starts").read_text() == (pool.root / "mini/starts").read_text() == "start\n"
    assert entries(host)[-1]["kind"] == "fallback" and entries(host)[-1]["execution_id"] == "studio-id"
    started = time.monotonic()
    out, err = finish(start(host, "sh", "-ec", command, "_", "2", timeout=4000), 1)
    elapsed = time.monotonic() - started
    assert elapsed < 4.3 and host.queued.is_set(), (elapsed, err)
    assert not out and b"never ran" in err and b"deadline" in err, (err, entries(host))
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "timed_out"
    host.queued.clear()
    out, err = finish(start(host, "sh", "-ec", command, "_", "2"), 1)
    assert not host.queued.is_set() and b"never ran" in err and b"slot" in err, err
    assert len(checks()) == 1 and not host.arrived[2].is_set()
    assert (pool.root / "studio/starts").read_text() == (pool.root / "mini/starts").read_text() == "start\n"
    # Release the one helper slot after the second helper request queues.
    queued = start(host, "cat", "src.txt", timeout=7500)
    assert host.queued.wait(4), finish(queued)
    (host.agent / "src.txt").write_text("edited in queue\n")
    host.allow[0].set()
    assert finish(first) == (b"current\n", b"")
    assert finish(queued) == (b"edited in queue\n", b"")
    assert len(checks()) == 2, entries(host)
    host.allow[1].set()
    assert finish(second) == (b"edited in queue\n", b"")
    idle(host)
    print(f"ok  helper first, admitted host, unknown budget skips queue, saturated 4000ms stopped at {elapsed:.3f}s, release before expiry")


def reporting(host):
    launch(host, "--no-setup")
    for mode in ("once", "stall", "fail"):
        with pool.state() as s:
            for name in ("studio", "mini"):
                pool.policy(s, name)["limits"]["max_jobs"] = 0
            s.update(report_fault=mode, final_writes=0)
        host.queued.clear()
        began = time.monotonic()
        out, err = finish(start(host, "sh", "-c", 'touch "$HOME/unwanted"', timeout=4000), 1)
        elapsed = time.monotonic() - began
        # Allow for starting and ending the process outside its own clock.
        assert elapsed < 4.3 and host.queued.is_set(), (mode, elapsed, host.queued.is_set(), err)
        assert not out and b"never ran" in err and not checks()
        assert not any((pool.root / name / "unwanted").exists() for name in ("studio", "mini"))
        with pool.state() as s:
            # Never a third attempt. A slow computer may not get to the second.
            assert s["final_writes"] in {"once": (2,), "stall": (1,), "fail": (1, 2)}[mode], (mode, s["final_writes"])
            s.pop("report_fault", None)
            for name in ("studio", "mini"):
                pool.policy(s, name)["limits"]["max_jobs"] = 1
        stored = entries(host)[-1]
        assert stored["state"] == ("never_started" if mode == "once" else "waiting"), stored
        view = json.loads(pool.cli("status", "--json"))
        row, = [e for t in view["tasks"] for e in t["activity"] if e["operation_id"] == stored["operation_id"]]
        if mode == "once":
            assert row["state"] == "never_started" and row["reason"] == "timed_out"
        else:
            assert row["state"] == "unknown" and row["stale"] and row["reason"] == "lost_reply", row
        screen = pool.cli("panel", "--once")
        assert "waiting" not in screen and ("never started" if mode == "once" else "unknown") in screen, screen
        idle(host)
    print("ok  retry transient report failure, expire missing and delayed final writes without a replay")


def local_owner(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        pool.policy(s, "mini")["paused"] = True
        s["hold_guard"] = True
        assert pool.policy(s, "studio")["limits"]["max_jobs"] == 1
    home = pool.root / "studio"
    script = 'echo "$$ $PPID" > "$HOME/owner"; "$HOME/gate" 0; touch "$HOME/unwanted"'
    client = start(host, "sh", "-ec", script)
    assert host.arrived[0].wait(6) and host.arrived[1].wait(6), finish(client)
    leader, guard = map(int, (home / "owner").read_text().split())
    claim, = [r for r in pool.reservations(pool.snapshot(), "studio").values() if r["kind"] == "job"]
    assert claim["pid"] == guard and guard != client.pid and os.getpgid(leader) == leader
    # Keep the orphan window open deterministically. Only the CLI is
    # killed. Its guardian must still occupy the sole slot during cleanup.
    sibling = subprocess.Popen(["cat"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=pool.env)
    pool.processes.append(sibling)
    try:
        client.kill()
        client.wait(timeout=3)
        out, err = finish(start(host, "touch", str(home / "unwanted")), 1)
        assert not out and b"never ran" in err and not (home / "unwanted").exists(), err
        os.kill(leader, 0)
        assert claim in pool.reservations(pool.snapshot(), "studio").values()
    finally:
        host.allow[1].set()
    finish(client, -signal.SIGKILL)
    host.allow[0].set()
    assert sibling.communicate(b"alive", timeout=3)[0] == b"alive" and sibling.returncode == 0
    assert not (home / "unwanted").exists()
    try:
        os.kill(leader, 0)
    except ProcessLookupError:
        pass
    else:
        raise AssertionError("local check survived its client")
    row, = [e for e in entries(host) if e["kind"] == "fallback"]
    assert row["state"] == "finished" and row["outcome"] == "cancelled", row
    assert finish(start(host, "cat", "src.txt")) == (b"current\n", b"")
    assert not checks()
    idle(host)
    print("ok  killed local caller, no overlap, group reaped, sibling alive, slot reused")


def cancel(host):
    launch(host, "--no-setup")
    for number in [0, 1]:
        child = start(host, "sh", "-ec", 'echo ready; "$HOME/gate" "$1"; echo unwanted', "_", str(number))
        assert host.arrived[number].wait(6), finish(child)
        if number == 0:
            child.send_signal(signal.SIGINT)
        else:
            with pool.state() as s:
                s["terminals"][host.job["address"]].update(state="exited", exit_code=0)
        out, err = finish(child, 130)
        host.allow[number].set()
        assert out == b"ready\n" and b"workhorse was cancelled" in err, (out, err)
        row = entries(host)[-1]
        assert row["state"] == "finished" and row["outcome"] == "cancelled", row
        assert row["reason"] == ("cancelled" if number == 0 else "parent_exited"), row
        idle(host)
    print("ok  interrupt and parent exit cancel only the supervised check and record the reason")


def faults(host):
    launch(host, "--no-setup")
    # Permission denied opening the first connection is a separate typed
    # return to wrappers. Explicit exec itself never does a native replay.
    noexec = pool.root / "no-exec"
    noexec.touch(mode=0o600)
    command = 'echo once >> "$HOME/starts"; echo hello'
    out, err = finish(start(host, "sh", "-ec", command, HERDR_POOL_HC=str(noexec)), 1)
    assert not out and b"sandbox blocked hc" in err and not entries(host), err
    out, err = finish(start(host, "sh", "-ec", command, HERDR_POOL_HC=str(pool.root / "absent")), 1)
    assert not out and b"sandbox" not in err and b"never ran" in err and b"start hc" in err and not entries(host)
    with pool.state() as s:
        s["fault"] = "deny"
    out, err = finish(start(host, "sh", "-ec", command), 1)
    assert not out and b"permission denied" in err and b"sandbox" not in err and not checks(), err
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "denied"
    idle(host)
    # A missing launch acknowledgement can be reconciled by matching the
    # actual operation, including after a fast successful exit.
    with pool.state() as s:
        s["fault"] = "lost"
    assert finish(start(host, "sh", "-ec", command)) == (b"hello\n", b"")
    assert len(checks()) == 1
    idle(host)
    with pool.state() as s:
        s["fault"] = "hidden"
    out, err = finish(start(host, "sh", "-ec", command), 1)
    assert not out and b"outcome unknown" in err and b"never ran" not in err and b"sandbox" not in err, err
    assert entries(host)[-1]["state"] == "unknown" and entries(host)[-1]["reason"] == "lost_reply"
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert len(checks()) == 2 and not (pool.root / "studio/starts").exists()
    pool.cli("gc", "--force", tree=True)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    address, proc = list(host.installs.items())[-1]
    assert proc.wait(timeout=4) == 0
    assert (pool.root / "mini/starts").read_text() == "once\nonce\n"
    with pool.state() as s:
        s["terminals"][address].update(state="exited", exit_code=0, hidden=False)
    pool.cli("gc", tree=True)
    assert len(checks()) == 2
    latest = entries(host)[-1]
    assert latest["state"] == "finished" and latest["outcome"] == {"exit": 0} and latest["execution_id"] == "mini-id", latest
    idle(host)
    print("ok  sandbox before request, missing hc, denied launch, lost reply, uncertain launch and reconnect, zero replays")


def installer(host):
    prepare.block()
    host.job, host.labels = prepare.launch("parser")
    host.agent = Path(host.job["dir"])
    assert host.started.wait(6), prepare.joined(host, host.labels)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert finish(start(host, "sh", "-ec", 'test -f .cache/installed; cat src.txt')) == (b"current\n", b"")
    row, = entries(host)
    assert row["execution_id"] == "studio-id" and row["reason"] == "helper_busy" and not checks(), row
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert not host.release.is_set() and len(host.installs) == 1
    pool.cli("rm", "parser", tree=True)
    worker = host.workers[host.labels[pool.OP]]
    assert worker.communicate(timeout=6) == (b"", b"") and worker.returncode == 0
    assert len(host.killed) == 1 and not host.release.is_set()
    prepare.drained(host)
    assert not pool.reservations(pool.snapshot(), "studio")
    print("ok  max_jobs=1 per core, host fallback during helper installation, rm stopped worker and confirmed installer exit")


def aged(host):
    launch(host, "--no-setup")
    # Advance the cluster clock by shifting every existing timestamp
    # backwards. The prepared slot was returned before this idle period.
    old_tree = host.trees / "1"
    assert old_tree.is_dir() and slots(host) == {"1": None}
    elapsed = 3700
    before = time.time() - elapsed
    os.utime(old_tree, (before, before))
    with pool.state() as s:
        for t in s["terminals"].values():
            t["created_ms"] -= elapsed * 1000
        for name in ("studio", "mini"):
            for record in pool.reservations(s, name).values():
                record["since_ms"] -= elapsed * 1000
            for group in s["docs"][name][pool.JOB]["value"]["trees"].values():
                for lease in group.values():
                    if lease:
                        lease["since"] -= elapsed * 1000
    pool.cli("gc", "--purge", tree=True)
    assert not old_tree.exists() and host.agent.is_dir()
    (host.agent / "src.txt").write_text("edited after purge\n")
    assert finish(start(host, "cat", "src.txt")) == (b"edited after purge\n", b"")
    assert len(checks()) == 1 and (old_tree / "src.txt").read_text() == "edited after purge\n"
    idle(host)
    # A different owner takes the original warm slot. A stale pointer to
    # slot one would destroy its untracked file.
    (old_tree / "owner").write_text("do not touch\n")
    base = checks()[0]["labels"][pool.JOB + ".base"]
    with pool.state() as s:
        d = s["docs"]["mini"][pool.JOB]
        d["version"] += 1
        d["value"]["trees"][host.key]["1"] = dict(
            job="release", kind="cmd", base=base,
            since=time.time_ns() // 1_000_000, by="local-id", terminal=None, pulled=None)
    other = slots(host)["1"]
    (host.agent / "src.txt").write_text("second edit\n")
    assert finish(start(host, "cat", "src.txt")) == (b"second edit\n", b"")
    assert (host.trees / "2/src.txt").read_text() == "second edit\n"
    assert (old_tree / "owner").read_text() == "do not touch\n" and (old_tree / "src.txt").read_text() == "edited after purge\n"
    assert slots(host) == {"1": other, "2": None} and not pool.reservations(pool.snapshot(), "mini"), slots(host)
    print("ok  3700s idle, real gc --purge, rebuilt from new edits, separate slot leaves other owner untouched")


def native(host):
    launch(host)
    data = b"stdin\x00\xff\n"
    assert finish(start(host, "cat", stdin=subprocess.PIPE), data=data) == (data, b"")
    master, slave = os.openpty()
    try:
        assert finish(start(host, "sh", "-ec", "test -t 0; pwd", stdin=slave)) == (bytes(host.agent) + b"\n", b"")
    finally:
        os.close(slave)
        os.close(master)
    assert not entries(host) and not checks()
    # The setup stamp belongs to the previous contents, even if the
    # prepared slot and its dependencies are still there.
    (host.agent / "deps.lock").write_text("v2\n")
    assert finish(start(host, "cat", "deps.lock")) == (b"v2\n", b"")
    assert entries(host)[-1]["reason"] == "cold" and not checks(), entries(host)
    assert (host.trees / "1/.cache/installed").read_text() == "v1\n"
    (host.agent / "deps.lock").write_text("v1\n")
    with pool.state() as s:
        s["missing"] = "python3"
    assert finish(start(host, "sh", "-ec", "pwd")) == (bytes(host.agent) + b"\n", b"")
    assert entries(host)[-1]["reason"] == "missing_python" and not checks()
    assert "install Python 3" in pool.cli("status")
    with pool.state() as s:
        pool.policy(s, "studio")["limits"]["max_jobs"] = 0
    out, err = finish(start(host, "sh", "-ec", 'touch "$HOME/unwanted"'), 1)
    assert not out and b"never ran" in err and not checks()
    assert not any((pool.root / name / "unwanted").exists() for name in ("studio", "mini"))
    with pool.state() as s:
        pool.policy(s, "studio")["limits"]["max_jobs"] = 1
        s.pop("missing")
    (host.agent / ".env").write_text(pool.MARKER)
    assert finish(start(host, "sh", "-ec", "pwd")) == (bytes(host.agent) + b"\n", b"")
    assert entries(host)[-1]["reason"] == "missing_input" and not checks()
    assert not (host.trees / "1/.env").exists()
    idle(host)
    print("ok  binary stdin and PTY stay native, stale setup, missing supervisor and ignored input use admitted host")


def long_run(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        s["clock"] = "long"
    child = start(host, "sh", "-ec", 'printf begin; "$HOME/gate" 0; printf end')
    assert host.arrived[0].wait(6), finish(child)
    assert child.stdout.read(5) == b"begin"
    assert host.arrived[2].wait(14), finish(child)
    host.allow[2].set()
    host.allow[0].set()
    assert finish(child) == (b"end", b"")
    assert len(checks()) == 1 and pool.snapshot()["reads"] >= 26
    idle(host)
    print("ok  live stdout before completion, 624 simulated seconds on renewals, no machine.exec lifetime cutoff")


def watchdog(host, disconnect=False):
    with pool.state() as s:
        pool.policy(s, "mini")["limits"]["max_jobs"] = 2
    launch(host, "--no-setup")
    # Keep one other process group alive throughout the abandonment.
    keeper = start(host, "sh", "-ec", '"$HOME/gate" 0; echo other')
    assert host.arrived[0].wait(5), finish(keeper)
    with pool.state() as s:
        s["clock"] = "fast"
    child = start(host, "sh", "-ec", 'echo once >> "$HOME/starts"; "$HOME/gate" 1; echo leak >> "$HOME/starts"')
    assert host.arrived[1].wait(6), finish(child)
    op = checks()[-1]["labels"][pool.OP]
    address, task = list(host.installs.items())[-1]
    abandoned = time.monotonic()
    if disconnect:
        with pool.state() as s:
            s["disconnect"] = op
        out, err = finish(child, 1)
        assert not out and b"outcome unknown" in err and b"sandbox" not in err, err
        assert entries(host)[-1]["state"] == "unknown"
    else:
        child.kill()
        finish(child, -signal.SIGKILL)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 2
    assert task.wait(timeout=6) == 125
    elapsed = time.monotonic() - abandoned
    assert elapsed < 6 and not (host.build / "tmp" / ("check-" + op)).exists(), elapsed
    host.allow[1].set()
    assert prepare.exchange("wait", address=address, timeout=1)
    pool.cli("gc", tree=True)
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert sum(bool(l) for l in slots(host).values()) == 1
    row, = [e for e in entries(host) if e["operation_id"] == op]
    assert row["state"] == "finished" and row["reason"] == "disconnected" and row["outcome"] == {"exit": 125}, row
    host.allow[0].set()
    assert finish(keeper) == (b"other\n", b"")
    assert len(checks()) == 2 and (pool.root / "mini/starts").read_text() == "once\n"
    idle(host)
    print(f"ok  {'disconnect' if disconnect else 'SIGKILL'}, stopped in {elapsed:.3f}s with 10x clock, sibling continued, gc reconciled")


def watchdog_real(host):
    """Optional unscaled check. Run tests/exec.py BINARY watchdog_real."""
    launch(host, "--no-setup")
    # Block on an unopened pipe, ignore TERM, and require the supervisor
    # to stop its own group within the real 60-second cancellation bound.
    os.mkfifo(pool.root / "mini/hold", 0o600)
    child = start(host, "sh", "-ec", 'trap "" TERM; echo running; exec cat "$HOME/hold"')
    assert child.stdout.readline() == b"running\n"
    address, task = list(host.installs.items())[-1]
    assert "clock" not in pool.snapshot()
    abandoned = time.monotonic()
    child.kill()
    finish(child, -signal.SIGKILL)
    assert task.wait(timeout=60) == 125
    elapsed = time.monotonic() - abandoned
    assert elapsed < 60 and not list((host.build / "tmp").glob("check-*"))
    assert prepare.exchange("wait", address=address, timeout=1)
    pool.cli("gc", tree=True)
    idle(host)
    row, = entries(host)
    assert row["state"] == "finished" and row["reason"] == "disconnected", row
    print(f"ok  unscaled watchdog stopped a TERM-ignoring check in {elapsed:.3f}s after SIGKILL")


def disconnect(host):
    watchdog(host, True)


def collection(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        s["collect"] = True
    child = start(host, "sh", "-ec", "echo draft > change; exit 4")
    assert host.arrived[2].wait(6), finish(child)
    assert slots(host)["1"] and not pool.reservations(pool.snapshot(), "mini")
    pool.cli("gc", "--force", "--purge", tree=True)
    assert (host.trees / "1/change").read_text() == "draft\n"
    assert finish(start(host, "cat", "src.txt")) == (b"current\n", b"")
    assert len(checks()) == 2 and slots(host)["2"] is None
    host.allow[2].set()
    out, err = finish(child, 4)
    assert not out and err == b"herdr-pool: check on workhorse exited with code 4\n", err
    assert (host.trees / "1/change").read_text() == "draft\n"
    assert (host.agent / "change").read_text() == "draft\n"
    idle(host)
    # gc may see a finished terminal before the owner can read its exit.
    with pool.state() as s:
        s["hold_exit"] = True
    late = start(host, "cat", "src.txt")
    assert host.arrived[1].wait(6), finish(late)
    address = list(host.installs)[-1]
    pool.cli("gc", "--force", tree=True)
    assert address in pool.snapshot()["terminals"] and not pool.reservations(pool.snapshot(), "mini")
    host.allow[1].set()
    assert finish(late) == (b"current\n", b"")
    idle(host)
    print("ok  compute freed on exit, separate tree during collection, failing work returned, gc preserves exit evidence")


def late(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        s.update(edit_in_transfer=True, slow_stage=True)
    command = 'echo once >> "$HOME/starts"; cat src.txt'
    assert finish(start(host, "sh", "-ec", command)) == (b"newer snapshot\n", b"")
    assert entries(host)[-1]["reason"] == "snapshot_changed" and not checks()
    idle(host)
    with pool.state() as s:
        s["fault"] = "late_deny"
    out, err = finish(start(host, "sh", "-ec", command), 1)
    assert not out and b"permission denied" in err
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "denied"
    assert (pool.root / "studio/starts").read_text() == "once\n" and not checks()
    idle(host)
    with pool.state() as s:
        s["slow_stage"] = True
    before = time.monotonic()
    out, err = finish(start(host, "sh", "-ec", command, timeout=2500), 1)
    assert time.monotonic() - before < 3 and not out and b"never ran" in err, err
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "timed_out", entries(host)
    assert not checks() and not pool.reservations(pool.snapshot(), "mini")
    before = time.monotonic()
    with pool.state() as s:
        # Another process reads this. On macOS each may have its own monotonic clock.
        s.update(fault="timed_deny", report_at=time.time() + 2.71, slow_cleanup=True)
    out, err = finish(start(host, "sh", "-ec", command, timeout=3000), 1)
    assert time.monotonic() - before < 3.3 and not out and b"permission denied" in err, err
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "denied", entries(host)
    assert (pool.root / "studio/starts").read_text() == "once\n" and not checks()
    assert not pool.reservations(pool.snapshot(), "mini")
    with pool.state() as s:
        s["fault"] = "deny_stalled_lookup"
    before = time.monotonic()
    out, err = finish(start(host, "sh", "-ec", command, timeout=3000), 1)
    assert time.monotonic() - before < 3.3 and not out and b"permission denied" in err, err
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "denied"
    assert (pool.root / "studio/starts").read_text() == "once\n" and not checks()
    assert not pool.reservations(pool.snapshot(), "mini") and not (pool.root / "stall-after-denial").exists()


def local_cleanup(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        pool.policy(s, "mini")["paused"] = True
    stalled = pool.root / "stall-local-release"
    stalled.touch()
    before = time.monotonic()
    out, err = finish(start(host, "no-such-pool-program", timeout=5000), 127)
    elapsed = time.monotonic() - before
    # One 1.6 second cleanup window for both processes, never two.
    assert elapsed < 3.2 and not out and b"never ran" in err, (elapsed, err)
    (pool.root / "stall-local-recheck").unlink()
    assert not stalled.exists() and not checks()
    assert entries(host)[-1]["state"] == "never_started" and entries(host)[-1]["reason"] == "missing_tool"
    idle(host)


def revalidation(host):
    launch(host, "--no-setup")
    with pool.state() as s:
        s["edit_in_transfer"] = True
    assert finish(start(host, "cat", "src.txt", timeout=6000)) == (b"newer snapshot\n", b"")
    assert not checks() and entries(host)[-1]["execution_id"] == "studio-id"
    assert entries(host)[-1]["reason"] == "snapshot_changed"
    assert (host.trees / "1/src.txt").read_text() == "current\n"
    idle(host)
    with pool.state() as s:
        lease = s["docs"]["studio"][pool.JOB]["value"]["trees"][host.key]["1"]
        lease["by"] = "other-id"
    out, err = finish(start(host, "sh", "-ec", "touch wrong-owner"), 1)
    assert not out and b"never ran" in err and not checks()
    assert not (host.agent / "wrong-owner").exists() and not (host.trees / "1/wrong-owner").exists()
    assert entries(host)[-1]["reason"] == "denied"
    idle(host)
    print("ok  edit during transfer never launches a stale check, changed agent owner forbids both starts")


def fixture(binary, scenario):
    with prepare.cluster(binary, Controller) as host:
        setup(host)
        try:
            scenarios = (streams, concurrent, deadline, reporting, local_owner, cancel, faults, installer, aged, late, local_cleanup, revalidation,
                         native, long_run, watchdog, watchdog_real, disconnect, collection, fidelity)
            case = scenario if callable(scenario) else next(case for case in scenarios if case.__name__ == scenario)
            case(host)
        finally:
            for gate in host.allow:
                gate.set()
            for proc in host.installs.values():
                if proc.returncode is None:
                    proc.terminate()
                    proc.wait(timeout=3)


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        pool.root = Path(os.environ["FIXTURE"])
        pool.rpc = rpc
        pool.connect()
    elif sys.argv[1] == "gate":
        pool.root = Path(sys.argv[2])
        assert prepare.exchange("gate", number=int(sys.argv[3]))
    else:
        fixture(Path(sys.argv[1]).resolve(), sys.argv[2])
