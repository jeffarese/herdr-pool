"""A three-core CLI fixture, including the host reader and real Git transfers."""
import base64
import importlib.util
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile
import time

# Reuse T7's versioned storage, real worktrees and shell setup.
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("placement", Path(__file__).with_name("placement.py"))
pool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pool)
placement_rpc = pool.rpc
PRIVATE = "Nq65Bk4XzB9yT3"
PROMPT = "Private accounting question"
CHECK, PREP, FALLBACK, LANE, SUITE, PENDING = (str(n) * 32 for n in range(1, 7))


def rpc(method, args):
    source = os.environ.get("CORE", "local")
    if method == "server.status":
        return {"core": {"id": source + "-id", "name": "laptop" if source == "local" else source},
                "version": "0.1.23"}
    if method == "terminal.list":
        data = placement_rpc(method, args)
        if source == "studio":
            data["machines"] = [{"name": "workhorse", "id": "mini-id", "state": "connected", "version": "0.1.23"}]
            for t in data["terminals"]:
                t["address"] = t["address"].replace("studio/", "").replace("mini/", "workhorse/")
        if os.environ.get("CASE") == "away":
            data["machines"][1].update(state="unreachable", why=PRIVATE, target="private@example.invalid",
                                        host="private@example.invalid")
        if os.environ.get("CASE") == "omitted":
            data["terminals"] = [t for t in data["terminals"] if t["address"] != "studio/t1"]
        if os.environ.get("CASE") == "pending":
            data["terminals"] = [t for t in data["terminals"] if t["address"] != "mini/t7"]
        return data
    if method in ("doc.get", "doc.set"):
        if (method == "doc.get" and os.environ.get("CASE") == "stuck-leases" and args.get("on") == "mini"
                and args["name"] == pool.JOB):
            sys.stdin.read()  # The connection has a deadline.
        return placement_rpc(method, dict(args, on=args.get("on", source)))
    if method == "machine.exec" and "herdr-pool __activity" in args["argv"][2]:
        assert args["on"] == "studio" and not args.get("input")
        home = pool.root / "studio"
        env = dict(HOME=str(home), PATH=str(pool.root / "bin") + ":" + pool.TOOLS, CORE="studio",
                   HERDR_POOL_HC=str(pool.root / "hc"), FIXTURE=str(pool.root),
                   TMPDIR=str(home / "tmp"), PRIVATE_INPUT=PRIVATE)
        result = subprocess.run(args["argv"], input=b"", env=env, cwd=home, capture_output=True, timeout=5)
        assert PRIVATE.encode() not in result.stdout + result.stderr
        return {"code": result.returncode, "stdout": base64.b64encode(result.stdout).decode(),
                "stderr": base64.b64encode(result.stderr).decode()}
    if method == "machine.exec" and "hp_login=" in args["argv"][2] and os.environ.get("CASE") == "stale":
        if args.get("on") == "mini":
            return {"code": 1, "stdout": "", "stderr": base64.b64encode(PRIVATE.encode()).decode()}
    if method == "terminal.wait":
        assert args["terminal"] == "studio/t1", "wait must target the parent agent"
    return placement_rpc(method, args)


def setup(root, binary):
    pool.root, pool.binary = root, str(binary)
    pool.repo, pool.cfg, pool.env, pool.processes = root / "orchard", root / "config.toml", {}, []
    with socket.socket() as pool.gate:
        pool.setup()
    (root / "hc").write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S "
                             + shlex.quote(str(Path(__file__).resolve())) + ' "$@"\n')
    (root / "bin").mkdir()
    (root / "bin/herdr-pool").symlink_to(binary)
    (root / "studio/tmp").mkdir()
    pool.cfg.write_text('[defaults]\ntrust = false\nmax_jobs = 4\nmax_agents = 3\n')
    pool.reset()


def reservation(parent, phase, step, when):
    return dict(parent=parent, kind="job", owner="studio-id", pid=42, phase=phase, step=step,
                after="release", since_ms=when)


def populate():
    job, = json.loads(pool.cli("run", "--name", "parser", "--json", "codex", PROMPT, tree=True))
    tree = Path(job["dir"])
    now = time.time_ns() // 1_000_000
    with pool.state() as s:
        agent = s["terminals"]["studio/t1"]
        agent.update(created_ms=now-257000, status={"state": "working", "detail": PRIVATE}, output=PRIVATE,
                     argv=[PROMPT], env={"PROFILE": PRIVATE}, reason=PRIVATE)
        parent = agent["labels"][pool.PARENT]
        document = "hpact-" + pool.document_id(parent)
        book = s["docs"]["studio"][document]["value"]
        assert book["report"]["slot"] == 1
        assert PRIVATE not in json.dumps(book) and PROMPT not in json.dumps(book)
        s["loads"].update(local="8 5.2 35 17179869184 Apple M2", studio="12 3.2 62 34359738368 Apple M2 Pro",
                          mini="10 4.1 51 17179869184 Apple M4")
        pool.policy(s, "studio")["limits"].update(max_agents=3, max_jobs=2)
        pool.policy(s, "mini")["limits"]["max_jobs"] = 4
        for op, kind, state, offset in [(CHECK, "check", "dispatching", 37000),
                                       (PREP, "preparation", "finished", 187000)]:
            finished = state == "finished"
            book["entries"].append(dict(
                parent_id=parent, host_id="studio-id", operation_id=op, kind=kind, state=state,
                execution_id="mini-id" if finished else None, created_ms=now-offset,
                started_ms=now-offset if finished else None, updated_ms=now-offset+500,
                finished_ms=now-offset+500 if finished else None,
                reason=None, outcome="success" if finished else None))
        for address, kind, op, par, name, step in [
            ("mini/t7", "check", CHECK, parent, "parser", "2"),
            ("mini/t6", "install", CHECK, parent, "setup", "1"),
            ("mini/t9", "shard", LANE, SUITE, "payments", "2"),
            ("mini/t8", "shard", LANE, SUITE, "payments", "1"),
        ]:
            live = step == "2"
            labels = {pool.JOB: name, pool.KIND: kind, pool.OP: op, pool.PARENT: par, pool.STEP: step}
            if kind != "install":
                labels[pool.HOST] = "mini-id" if kind == "shard" else "studio-id"
            s["terminals"][address] = dict(address=address, state="live" if live else "exited",
                exit_code=None if live else 9, created_ms=now - (26000 if live else 59000),
                status={"state": PRIVATE}, labels=labels, argv=[PRIVATE], output=PRIVATE)
        pool.reservations(s, "mini").update({
            CHECK: reservation(parent, "starting", 2, now-30000),
            PENDING: reservation(SUITE, "held", 0, now-170),
        })
    # Both the fallback and the check are observed from the laptop. A
    # forged fallback for CHECK must lose to its confirmed helper terminal.
    report = tree / (".herdr-pool-activity-" + parent) / "report.json"
    assert report.read_text() == "[]"
    report.write_text(json.dumps([dict(operation_id=op, created_ms=now-62000, started_ms=now-62000,
                                       updated_ms=now-60000, outcome={"exit": 0}) for op in [CHECK, FALLBACK]]))
    return tree, parent, document, report


def show(*args, expected=0, **kwargs):
    out, err = pool.finish(pool.start(*args, **kwargs), expected)
    for marker in (PRIVATE, PROMPT, "private@example.invalid"):
        assert marker not in out + err, args[:1]
    return out if not expected else out + err


def exercise():
    tree, parent, document, report = populate()
    listing = json.loads(show("ls", "--all", "--json"))
    assert isinstance(listing, list) and len(listing) == 2, listing
    parser, lane = listing
    assert parser["parent_id"] == parent and parser["agent"] == "codex" and parser["activity_known"]
    assert parser["job"] == "parser" and parser["kind"] == "agent" and parser["machine"] == "studio"
    assert lane["kind"] == "shard" and lane["address"] == "mini/t9" and lane["state"] == "running"
    assert all(isinstance(parser[k], str) for k in ["job", "address", "machine", "kind", "state", "tree"])
    work = {e["operation_id"]: e for e in parser["activity"]}
    assert len(parser["activity"]) == len(work) == 3
    assert work[CHECK]["address"] == "mini/t7" and work[CHECK]["state"] == "running"
    assert work[CHECK]["kind"] == "check" and work[CHECK]["execution_id"] == "mini-id"
    assert work[PREP]["kind"] == "preparation" and work[PREP]["outcome"] == "success"
    assert work[FALLBACK]["execution_id"] == "studio-id" and work[FALLBACK]["reason"] == "sandbox_blocked"
    assert work[FALLBACK]["outcome"] == {"exit": 0} and work[FALLBACK]["kind"] == "fallback"
    pending = json.loads(show("status", "--json", case="pending"))
    waiting = pending["machines"][2]
    assert (waiting["jobs"], waiting["reserved_jobs"]) == (1, 2)
    attempt, = [a for a in pending["tasks"][0]["activity"] if a["operation_id"] == CHECK]
    assert attempt["state"] == "dispatching" and attempt["execution_id"] is None
    status = json.loads(show("status", "--json"))
    assert isinstance(status["machines"], list) and status["live_jobs"] == 3
    laptop, studio, mini = status["machines"]
    assert [m["role"] for m in status["machines"]] == ["coordinator", "agent host + compute", "compute only"]
    assert laptop["compute_unavailable"] and studio["agents"] == 1 and studio["reserved_agents"] == 0
    assert (mini["jobs"], mini["reserved_jobs"]) == (2, 1)
    assert mini["load"] == 4.1 and mini["mem_free"] == 51 and not mini["stale_load"]
    assert status["tasks"] == [{k: v for k, v in task.items() if k != "tree"} for task in listing]
    recovered = json.loads(show("ls", "--all", "--json", case="omitted"))
    assert sorted(recovered, key=lambda x: x["job"]) == listing
    for cmd, case in [("status", "stalled"), ("ls", "stuck-leases")]:
        start = time.monotonic()
        result = json.loads(show(cmd, "--json", case=case))
        elapsed = time.monotonic() - start
        assert elapsed < 3.5, (cmd, elapsed)
        if cmd == "status":
            assert result["machines"][2]["stale_load"] and result["machines"][0]["load"] is not None
            result = result["tasks"]
        assert result[0]["activity"] == parser["activity"]
    before = pool.snapshot()["docs"]
    for stem in ["status", "ls"]:
        plain = show(stem)
        assert "codex" in plain and "mini/t7" in plain and "sandbox blocked hc" in plain and "\x1b" not in plain
        if stem == "status":
            assert "1 job reserved" in plain and "0/1" not in plain
    assert pool.snapshot()["docs"] == before, "display changed participation or reservations"
    stale = json.loads(show("status", "--json", case="stale"))["machines"][2]
    assert stale["load"] is None and stale["stale_load"] and stale["compute_unavailable"]
    unreadable = json.loads(show("status", "--json", case="unreadable"))["machines"][2]
    assert not unreadable["capacity_known"] and unreadable["reserved_jobs"] is None
    assert unreadable["compute_unavailable"] == "capacity unknown" and unreadable["role"] == "unknown"
    away = json.loads(show("status", "--json", case="away"))
    assert away["machines"][2]["reserved_jobs"] is None and away["tasks"][0]["activity"][0]["stale"]
    assert away["live_jobs"] == 1 and away["tasks"][1]["stale"]
    assert "running (stale)" in show("ls", case="away")
    assert json.loads(show("wait", "--json", "parser"))[0]["address"] == "studio/t1"
    assert len(json.loads(show("wait", "--json"))) == 1
    print("ok  parent grouping, aliases, step reconciliation, active and reserved slots, stale readings, privacy and wait")

    expected = report.read_bytes()
    report.rename(report.with_suffix(".missing"))
    assert not json.loads(show("ls", "--json"))[0]["activity_known"]
    report.with_suffix(".missing").rename(report)
    report.write_text(json.dumps([{"argv": PRIVATE}]))
    unknown = json.loads(show("ls", "--json"))[0]
    assert not unknown["activity_known"] and len(unknown["activity"]) == 2
    report.write_bytes(expected)
    with pool.state() as s:
        s["docs"]["studio"][document]["value"].update(schema=99, raw_error=PRIVATE)
    unknown = json.loads(show("status", "--json"))["tasks"][0]
    assert not unknown["activity_known"]
    assert [(a["kind"], a["operation_id"]) for a in unknown["activity"]] == [("check", CHECK)]
    with pool.state() as s:
        book = s["docs"]["studio"][document]["value"]
        del book["raw_error"]
        book["schema"] = 1
        s["terminals"]["mini/t7"].update(state="exited", exit_code=7, exited_ms=time.time_ns()//1_000_000)
    done = json.loads(show("status", "--json"))
    check, = [e for e in done["tasks"][0]["activity"] if e["operation_id"] == CHECK]
    assert check["state"] == "finished" and check["outcome"] == {"exit": 7}
    assert done["machines"][2]["jobs"] == 1 and done["machines"][2]["reserved_jobs"] == 1
    assert "no changes" in show("diff", "parser", tree=True)
    similar = tree / (report.parent.name + "-notes")
    similar.write_text("user change\n")
    (tree / "src.txt").write_text("actual parser edit\n")
    changes = show("diff", "parser", tree=True)
    assert "actual parser edit" in changes and "user change" in changes
    assert "report.json" not in changes and FALLBACK not in changes
    assert "haven't pulled" in show("rm", "parser", tree=True, expected=1)
    assert report.exists()
    assert "pool/parser" in show("pull", "parser", tree=True)
    files = subprocess.check_output(["git", "ls-tree", "-r", "--name-only", "pool/parser"],
                                    cwd=pool.repo, env=pool.env, text=True).splitlines()
    assert similar.name in files and not any(n.startswith(report.parent.name + "/") for n in files)
    assert "removed parser" in show("rm", "parser", tree=True)
    assert not report.parent.exists() and similar.exists()
    s = pool.snapshot()
    assert "studio/t1" not in s["terminals"] and "mini/t7" in s["terminals"]
    assert s["docs"]["studio"][document]["value"] is None

    new_job, = json.loads(show("run", "--json", "codex", PROMPT, tree=True))
    assert new_job["job"] == "codex" and Path(new_job["dir"]) == tree
    assert not report.parent.exists()
    fresh, = [t for t in json.loads(show("ls", "--json")) if t["kind"] == "agent"]
    assert fresh["activity"] == [] and fresh["activity_known"]
    new_report = tree / (".herdr-pool-activity-" + fresh["parent_id"])
    assert new_report.exists()
    with pool.state() as s:
        s["terminals"][fresh["address"]].update(state="exited", exit_code=0)
    show("gc", tree=True)
    assert not new_report.exists()
    print("ok  untrusted reports, outcomes, diff, pull, unpulled checks, exact cleanup and warm slot reuse")

    failed = show("run", "--on", "studio", "--name", "lost", "codex", case="invisible", tree=True, expected=1)
    assert "unconfirmed" in failed
    hidden, = [t for t in pool.snapshot()["terminals"].values() if t.get("hidden")]
    uncertain = hidden["labels"][pool.PARENT]
    directory = tree / (".herdr-pool-activity-" + uncertain)
    book = "hpact-" + pool.document_id(uncertain)
    assert "may still" in show("rm", "--force", "lost", tree=True, expected=1)
    assert directory.exists() and pool.snapshot()["docs"]["studio"][book]["value"]
    with pool.state() as s:
        s["terminals"][hidden["address"]].update(hidden=False, state="exited", exit_code=0)
    show("rm", "--force", "lost", tree=True)
    assert not directory.exists() and pool.snapshot()["docs"]["studio"][book]["value"] is None
    print("ok  an uncertain launch keeps its activity until exit is confirmed")


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        pool.root = Path(os.environ["FIXTURE"])
        pool.rpc = rpc
        pool.connect()
    else:
        with tempfile.TemporaryDirectory(prefix="pool-activity-") as work:
            setup(Path(work).resolve(), Path(sys.argv[1]).resolve())
            exercise()
