"""Real run, preparation worker, Git, installer processes and activity reader.

Only hc and the agent/login responses are simulated. The host can see the
helper by a different alias, and cannot see the caller at all. The fixture
owns and reaps every child, including a blocked installer on cancellation.
"""
import base64
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("activity", Path(__file__).with_name("activity.py"))
activity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(activity)
pool = activity.pool
WORKER = pool.JOB + ".worker"
ACTIVITY = "hpact-"


def exchange(action, **args):
    port, nonce = (pool.root / "endpoint").read_text().split()
    with socket.create_connection(("127.0.0.1", int(port)), timeout=20) as conn:
        conn.sendall((json.dumps([nonce, action, args]) + "\n").encode())
        return json.loads(conn.makefile().readline())


def rpc(method, args):
    source = os.environ.get("CORE", "local")
    if method in ("server.status", "terminal.list"):
        return activity.rpc(method, args)
    if method == "machine.list":
        assert os.environ.get("CORE") in ("studio", "local")
        name = "workhorse" if source == "studio" else "mini"
        return {"machines": [{"name": name, "id": pool.snapshot().get("direct", "mini-id")}]}
    p = dict(args)
    if source == "studio":
        if "on" in p:
            assert p["on"] == "workhorse"
            p["on"] = "mini"
        else:
            p["on"] = "studio"
        if "terminal" in p:
            addr = p["terminal"]
            p["terminal"] = addr.replace("workhorse/", "mini/") if "/" in addr else "studio/" + addr
    name = p.get("on", "local")
    if method == "machine.exec":
        script = p["argv"][2]
        if 'rows=$(ps -p ' in script:
            # Model the remote process lookup by the known worker PID.
            gone = int(p["argv"][4]) in pool.snapshot().get("gone", [])
            return {"code": 0, "stdout": base64.b64encode(b"gone\n" if gone else b"").decode(), "stderr": ""}
        if name == "mini" and 'rm -f "$root/tmp/$job.bundle"' in script:
            with pool.state() as s:
                stall = s.pop("stall_cleanup", False)
            if stall:
                sys.stdin.read()  # No reply. Another connection must still release the slot.
                sys.exit(0)
        if "herdr-pool __activity" in script:
            return activity.rpc(method, p)
        if "__HERDR_POOL_PATH__" in script and "hp_login=" not in script and name == "studio":
            path = str(pool.root / "bin") + ":" + pool.TOOLS
            return {"code": 0, "stdout": base64.b64encode(("__HERDR_POOL_PATH__" + path + "__\n").encode()).decode()}
        if name == "mini" and "hp_login=" in script:
            result = activity.placement_rpc(method, p)
            lines = base64.b64decode(result["stdout"]).decode().splitlines()
            s = pool.snapshot()
            lines[0] = s.get("platform", lines[0])
            for i, tool in enumerate(p["argv"][5::2]):
                if tool == s.get("missing"):
                    lines[i + 2] = "missing"
            result["stdout"] = base64.b64encode(("\n".join(lines) + "\n").encode()).decode()
            return result
        if name == "mini" and "echo have" in script:
            assert p["argv"][6] == "", "forwarded the host's local mirror origin"
            if pool.snapshot().get("ship_failed"):
                return {"code": 1, "stdout": "", "stderr": ""}
            if pool.snapshot().get("exit_in_transfer"):
                with pool.state() as s:
                    agent, = [r for r in s["runs"] if r["labels"][pool.KIND] == "agent"]
                    row, = [t for t in s["terminals"].values() if t["labels"][pool.KIND] == "agent"]
                    row.update(state="exited", exit_code=0)
                    Path(agent["cwd"]).rename(pool.root / "previous-agent-tree")
    if method == "terminal.run":
        labels = p["labels"]
        if WORKER in labels:
            assert source == "local" and name in ("local", "studio") and set(labels) == {WORKER}
            result = activity.placement_rpc(method, p)
            assert exchange("worker", params=p)
            return result
        if labels.get(pool.KIND) == "preparation":
            assert name == "mini" and labels[pool.HOST] == source + "-id"
            assert p["caller"].startswith("w") and set(p["env"]) <= {"PATH"}
            assert labels[pool.JOB] == "prep-" + labels[pool.OP]
            if pool.snapshot().get("refused"):
                raise pool.Refused("invalid_params")
            result = activity.placement_rpc(method, p)
            assert exchange("install", params=p, address="mini/" + result["address"])
            if pool.snapshot().get("hidden_install"):
                with pool.state() as s:
                    s["terminals"]["mini/" + result["address"]]["hidden"] = True
                sys.exit(0)
            if pool.snapshot().get("lost_reply"):
                sys.exit(0)
            return result
        result = activity.placement_rpc(method, p)
        if labels.get(pool.KIND) == "agent":
            with pool.state() as s:
                row = s["terminals"][("" if name == "local" else name + "/") + result["address"]]
                row.update(created_ms=time.time_ns() // 1_000_000, status={"state": "idle"})
        return result
    if os.environ.get("CORE") and method == "terminal.wait":
        if (p["timeout"] == 600 and "/" not in args["terminal"]
                and os.environ.get("HC_TERMINAL_ID", "").startswith("w")):
            # This fixture ends the worker connection after preparation.
            # wrappers.py separately exercises the full terminal lifetime.
            raise pool.Refused("disconnected")
        exchange("wait", address=p["terminal"], timeout=p["timeout"])
    if os.environ.get("CORE") and method == "terminal.kill":
        exchange("kill", address=p["terminal"])
    result = activity.placement_rpc(method, p)
    if method == "doc.set" and name == "mini" and p["name"] == pool.CAP:
        with pool.state() as s:
            records = list(pool.reservations(s, "mini").values())
            phase = records[0]["phase"] if records else None
            lose = ((phase == "held" and records[0]["step"] == 0 and s.pop("lose_slot", False))
                    or (phase == "held" and records[0]["step"] == 1 and s.pop("lose_finish", False))
                    or (phase == "starting" and s.pop("lose_intent", False)))
        if lose:
            sys.exit(0)
    if method == "doc.set" and name == "mini" and p["name"] == pool.JOB:
        with pool.state() as s:
            lose = s.pop("lose_tree", False)
        if lose:
            sys.exit(0)
    if method == "doc.set" and name == "studio" and p["name"].startswith(ACTIVITY) and p["value"]:
        for entry in p["value"]["entries"]:
            if entry["reason"] == "helper_busy":
                exchange("busy")
    return result


# The stdio hc fixtures are short-lived. A local test controller owns the
# terminals so their lifetime is independent of a particular connection.
class Controller(socketserver.StreamRequestHandler):
    def handle(self):
        token, action, args = json.loads(self.rfile.readline())
        if token != self.server.nonce:
            return
        try:
            self.dispatch(action, **args)
        except Exception as e:
            with (pool.root / "errors").open("a") as log:
                log.write(action + " " + repr(e) + "\n")
            raise
        self.wfile.write(b"true\n")

    def dispatch(self, action, params=None, address=None, timeout=None):
        host = self.server
        if action == "cold":
            host.started.set()
            assert host.release.wait(15)
        elif action == "busy":
            host.busy.set()
        elif action == "worker":
            op = params["labels"][WORKER]
            assert op not in host.workers
            source = params.get("on", "local")
            home = pool.root / source
            env = dict(HOME=str(home), CORE=source, FIXTURE=str(pool.root), HC_TERMINAL_ID="w" + op,
                       HERDR_POOL_HC=str(pool.root / "hc"), HERDR_POOL_CONFIG=str(home / "config.toml"),
                       HERDR_POOL_STATE=str(home / "cache"), GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1",
                       **params["env"])
            host.workers[op] = subprocess.Popen(params["argv"], cwd=params["cwd"], env=env, stdin=subprocess.DEVNULL,
                                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        elif action == "install":
            assert address not in host.installs
            home = pool.root / "mini"
            env = dict(HOME=str(home), PATH=pool.TOOLS, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")
            env.update(params["env"])
            host.installs[address] = subprocess.Popen(params["argv"], cwd=home, env=env, stdin=subprocess.DEVNULL,
                                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                                      start_new_session=True)
            host.peak = max(host.peak, sum(p.returncode is None for p in host.installs.values()))
            with pool.state() as s:
                s["terminals"][address]["created_ms"] = time.time_ns() // 1_000_000
        elif action == "kill":
            proc = host.installs[address]
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=3)
            host.killed.append(address)
        elif action == "wait":
            if address.startswith("studio/"):
                host.exited.wait(timeout)
                return
            try:
                code = host.installs[address].wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                return
            with pool.state() as s:
                s["terminals"][address].update(state="exited", exit_code=code, finished_ms=time.time_ns() // 1_000_000)
        else:
            raise AssertionError(action)


def setup(host, root, binary):
    activity.setup(root, binary)
    host.started, host.release, host.busy, host.exited = (threading.Event() for _ in range(4))
    host.workers, host.installs, host.peak, host.killed = {}, {}, 0, []
    host.nonce = os.urandom(16).hex()
    (root / "endpoint").write_text(f"{host.server_address[1]} {host.nonce}")
    runner = "#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S " + shlex.quote(str(Path(__file__).resolve()))
    (root / "hc").write_text(runner + ' "$@"\n')
    pool.cfg.write_text('[defaults]\ntrust=false\nmax_agents=8\n[machine.studio]\nroot="~/host pool"\n'
                        '[machine.mini]\nroot="~/build pool"\n[repo.orchard]\nsetup="sh bootstrap.sh"\n')
    (root / "studio/config.toml").write_text('[machine.workhorse]\nroot="~/wrong"\n[repo.orchard]\nsetup="false"\n')
    (pool.repo / ".gitignore").write_text(".env\n.cache/\n")
    (pool.repo / ".herdr-pool.toml").write_text('setup="exit 9"\nsetup_when=["deps.lock"]\n')
    (pool.repo / "deps.lock").write_text("v1\n")
    (pool.repo / "bootstrap.sh").write_text(
        'set -e\ncat deps.lock >> "$HOME/installs"\n'
        'if test -x "$HOME/cold"; then "$HOME/cold"; fi\n'
        'test ! -f "$HOME/reject"\nmkdir -p .cache\ncp deps.lock .cache/installed\n')
    with pool.state() as s:
        pool.policy(s, "studio")["limits"]["max_agents"] = 8


def block():
    path = pool.root / "mini/cold"
    path.write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S "
                    + shlex.quote(str(Path(__file__).resolve())) + " cold " + shlex.quote(str(pool.root)) + "\n")
    path.chmod(0o700)


def launch(name, *args, agent="codex", machine="studio"):
    job, = json.loads(pool.cli("run", "--name", name, "--json", *args, agent, "Review the parser", tree=True))
    assert job["machine"] == machine
    labels = pool.snapshot()["terminals"][job["address"]]["labels"]
    return job, labels


def entry(labels):
    entries = pool.snapshot()["docs"][labels[pool.HOST].removesuffix("-id")][ACTIVITY + pool.document_id(labels[pool.PARENT])]["value"]["entries"]
    row, = entries
    assert row["kind"] == "preparation" and row["parent_id"] == labels[pool.PARENT]
    assert row["operation_id"] != labels[pool.OP] and row["host_id"] == labels[pool.HOST]
    return row


def joined(host, labels):
    worker = host.workers[labels[pool.OP]]
    out, err = worker.communicate(timeout=14)
    assert not (pool.root / "errors").exists(), (pool.root / "errors").read_text()
    assert worker.returncode == 0 and not out + err, (worker.returncode, out, err)
    return entry(labels)


def drained(host):
    s = pool.snapshot()
    assert not pool.reservations(s, "mini")
    assert all(t["labels"][pool.KIND] != "preparation" for t in s["terminals"].values())
    assert all(p.returncode is not None for p in [*host.installs.values(), *host.workers.values()])
    assert pool.MARKER not in json.dumps(s)
    trees = (s["docs"]["mini"].get(pool.JOB, {}).get("value") or {}).get("trees", {})
    assert all(not l for slots in trees.values() for l in slots.values())
    for directory in ["studio/host pool", "mini/build pool", "local/.herdr-pool"]:
        for mirror in (pool.root / directory / "repos").glob("*.git"):
            refs = subprocess.check_output(["git", "for-each-ref", "refs/herdr-pool/prep-*"], cwd=mirror, env=pool.env)
            assert not refs


def lifecycle(host, capture=None):
    block()
    first, a = launch("parser")
    assert host.started.wait(6), joined(host, a)
    assert not host.release.is_set() and entry(a)["state"] == "running"
    assert entry(a)["execution_id"] == "mini-id"
    # The agent can issue a real first command while cold setup is blocked.
    agent = Path(first["dir"])
    subprocess.run(["/bin/sh", "-ec", "test \"$(cat src.txt)\" = current; echo editing > src.txt"],
                   env=dict(HOME=str(pool.root / "studio"), PATH=pool.TOOLS, HC_TERMINAL_ID=first["address"].split("/")[-1]),
                   cwd=agent, check=True, timeout=2)
    assert (agent / "src.txt").read_text() == "editing\n"
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    second, b = launch("formatter", agent="claude")
    assert host.busy.wait(5), joined(host, b)
    assert entry(b)["state"] == "waiting" and entry(b)["reason"] == "helper_busy"
    assert len(host.installs) == 1 and len(host.workers) == 2
    status = json.loads(pool.cli("status", "--json"))
    mini = status["machines"][2]
    assert (mini["jobs"], mini["reserved_jobs"]) == (1, 0), mini
    assert len(status["tasks"]) == 2 and all(len(t["activity"]) == 1 for t in status["tasks"])
    if capture:
        capture("preparing")
    host.release.set()
    assert joined(host, a)["outcome"] == "success"
    warm = joined(host, b)
    assert warm["reason"] == "warm" and warm["outcome"] == "success", warm
    assert host.peak == 1 and len(host.installs) == 1
    assert (pool.root / "mini/installs").read_text() == "v1\n"
    drained(host)
    status = json.loads(pool.cli("status", "--json"))
    assert status["machines"][1]["agents"] == 2
    assert (status["machines"][2]["jobs"], status["machines"][2]["reserved_jobs"]) == (0, 0)
    assert all(t["activity"][0]["outcome"] == "success" for t in status["tasks"])
    if capture:
        capture("ready")
    key = agent.parent.name
    assert key.startswith("orchard-") and Path(second["dir"]).parent.name == key
    helper = pool.root / "mini/build pool"
    assert [f.name for f in (helper / "repos").iterdir()] == [key + ".git"]
    assert (helper / "trees" / key / "1/.cache/installed").read_text() == "v1\n"
    assert (helper / "trees" / key / "1/src.txt").read_text() == "current\n"
    assert not (pool.root / "mini/wrong").exists()
    assert "on mini" in pool.cli("run", "--on", "mini", "true")
    assert len(pool.reservations(pool.snapshot(), "mini")) == 1
    assert len(host.workers) == 2
    print("ok  cold setup off the caller, live first edit, helper peak 1, two idle agents, 0 busy slots, immediate unrelated run")


def local_host(host):
    with pool.state() as s:
        pool.policy(s, "local").update(agents=["codex"], lend_compute=True, helpers=["mini-id"])
        pool.policy(s, "studio").update(agents=[])
        s["stall_cleanup"] = True
    first, a = launch("desktop", machine="local")
    row = joined(host, a)
    assert row["execution_id"] == "mini-id" and row["outcome"] == "success", row
    assert "stall_cleanup" not in pool.snapshot()
    assert len(host.workers) == 1 and len(host.installs) == 1
    mirror = pool.root / "local/.herdr-pool/repos" / (Path(first["dir"]).parent.name + ".git")
    origin = subprocess.check_output(["git", "remote", "get-url", "origin"], cwd=mirror, env=pool.env)
    assert Path(origin.decode().strip()) == pool.repo
    drained(host)
    print("ok  signed-in laptop, real local clone origin, independent cleanup after a stalled transfer cleanup")


def cache(host):
    first, a = launch("initial")
    assert joined(host, a)["outcome"] == "success"
    tree = Path(first["dir"])
    mirror = pool.root / "studio/host pool/repos" / (tree.parent.name + ".git")
    # A local mirror URL or numeric worktree name must not become the
    # identity of the next hop, or dictate that hop's setup command.
    subprocess.run(["git", "remote", "add", "origin", str(pool.repo)], cwd=mirror, env=pool.env, check=True)
    (pool.repo / "deps.lock").write_text("v2\n")
    _, b = launch("upgrade")
    assert joined(host, b)["outcome"] == "success"
    helper = pool.root / "mini/build pool"
    prepared = helper / "trees" / tree.parent.name / "1"
    assert (prepared / ".cache/installed").read_text() == "v2\n"
    (prepared / ".cache/old").touch()
    _, c = launch("fresh", "--fresh")
    assert joined(host, c)["outcome"] == "success"
    assert not (prepared / ".cache/old").exists()
    (pool.repo / "deps.lock").write_text("v3\n")
    _, d = launch("skipped", "--no-setup")
    assert joined(host, d)["outcome"] == "success"
    assert (prepared / "deps.lock").read_text() == "v3\n"
    assert (prepared / ".cache/installed").read_text() == "v2\n"
    assert (pool.root / "mini/installs").read_text() == "v1\nv2\nv2\n"
    assert len(host.workers) == 4 and len(host.installs) == 3
    assert [f.name for f in (helper / "repos").iterdir()] == [mirror.name]
    drained(host)
    print("ok  original setup overrides, local mirror origin, changed dependencies, fresh, no-setup, single mirror")


def uncertain(host):
    block()
    with pool.state() as s:
        s["hidden_install"] = True
    _, a = launch("interrupted")
    assert host.started.wait(6), joined(host, a)
    row = joined(host, a)
    assert row["state"] == "unknown" and row["reason"] == "lost_reply", row
    with pool.state() as s:
        s["gone"] = [host.workers[a[pool.OP]].pid]
    pool.cli("gc", "--force", tree=True)
    s = pool.snapshot()
    assert len(host.installs) == 1 and len(pool.reservations(s, "mini")) == 1
    trees = s["docs"]["mini"][pool.JOB]["value"]["trees"]
    assert sum(bool(l) for slots in trees.values() for l in slots.values()) == 1
    host.release.set()
    (address, proc), = host.installs.items()
    assert proc.wait(timeout=5) == 0
    with pool.state() as s:
        s["terminals"][address].update(hidden=False, state="exited", exit_code=0)
    pool.cli("gc", tree=True)
    drained(host)
    assert (pool.root / "mini/installs").read_text() == "v1\n"
    print("ok  ambiguous installer keeps the slot and checkout until confirmed exit, gc recovers both")


def transfer_stop(host):
    with pool.state() as s:
        s["exit_in_transfer"] = True
    _, a = launch("interrupted")
    record = joined(host, a)
    assert record["reason"] == "parent_exited" and record["outcome"] == "cancelled", record
    assert (pool.root / "previous-agent-tree").exists()
    assert pool.snapshot()["ships"].count("mini") == 1, "should stop before any bundle bytes"
    assert not host.installs
    drained(host)
    print("ok  parent and original checkout disappeared during transfer with no remaining pin or lease")


def waiting(host):
    pool.cli("run", "--on", "mini", "--name", "unrelated", "true")
    before = pool.reservations(pool.snapshot(), "mini")
    first, a = launch("queued")
    assert host.busy.wait(6), joined(host, a)
    assert pool.reservations(pool.snapshot(), "mini") == before
    with pool.state() as s:
        s["terminals"][first["address"]].update(state="exited", exit_code=0)
    host.exited.set()
    record = joined(host, a)
    assert record["state"] == "never_started" and record["reason"] == "parent_exited", record
    assert pool.reservations(pool.snapshot(), "mini") == before
    assert not host.killed and not host.installs and "mini" not in pool.snapshot()["ships"]
    pool.cli("rm", "--force", "unrelated")
    drained(host)
    print("ok  parent exit while waiting never touches unrelated work")


def cancel(host, mode):
    block()
    first, a = launch("parser")
    assert host.started.wait(6), joined(host, a)
    if mode == "cancel":
        host.workers[a[pool.OP]].terminate()
    else:
        with pool.state() as s:
            s["terminals"][first["address"]].update(state="exited", exit_code=0)
        host.exited.set()
    record = joined(host, a)
    assert record["state"] == "finished" and record["outcome"] == "cancelled", record
    assert record["reason"] == ("cancelled" if mode == "cancel" else "parent_exited")
    assert len(host.killed) == 1 and len(host.installs) == 1
    assert not list((pool.root / "mini/build pool/trees").glob("*/.1.setup"))
    drained(host)
    pool.cli("rm", "--force", "parser", tree=True)
    assert not pool.reservations(pool.snapshot(), "studio")
    print("ok ", mode, "stopped the confirmed installer, no false setup mark, permit, lease or worker")


def faults(host, cases):
    for case, reason in cases:
        with pool.state() as s:
            s[case] = True
        bad = pool.root / "mini/reject"
        if case == "broken":
            bad.touch()
        _, labels = launch(case)
        row = joined(host, labels)
        assert row["reason"] == reason, row
        if case == "lose_slot":
            assert row["outcome"] is None and row["state"] == "never_started"
        else:
            assert row["outcome"] == ("failed" if reason else "success"), row
        with pool.state() as s:
            if case.startswith("lose_"):
                assert case not in s
            s.pop(case, None)
        if bad.exists():
            bad.unlink()
        drained(host)


def write_faults(host):
    faults(host, [("lose_slot", "lost_reply"), ("lose_tree", "transfer_failed"), ("lose_intent", "setup_failed")])
    assert not host.installs
    print("ok  lost slot, tree and dispatch intent replies cannot leak or start anything")


def lost_finish(host):
    faults(host, [("lose_finish", None)])
    assert len(host.installs) == 1
    print("ok  a lost completion write is acknowledged without repeating setup")


def failures(host):
    faults(host, [("ship_failed", "transfer_failed"), ("refused", "setup_failed"),
                  ("broken", "setup_failed"), ("lost_reply", None)])
    assert len(host.installs) == 2, "lost installer reply must not cause another start"
    assert (pool.root / "mini/installs").read_text() == "v1\nv1\n"
    print("ok  transfer failure, rejected and failed setup, lost start reply, single recovery")


def incompatible(host):
    cases = [("platform", "Darwin x86_64", "incompatible"), ("platform", "Linux arm64", "incompatible"),
             ("missing", "sh", "missing_tool"), ("missing", "python3", "missing_python"),
             ("direct", "other-id", "no_helper")]
    for i, (key, value, reason) in enumerate(cases):
        with pool.state() as s:
            s[key] = value
        _, labels = launch("case-" + str(i))
        row = joined(host, labels)
        assert row["state"] == "never_started" and row["reason"] == reason, row
        assert row["execution_id"] is None
        with pool.state() as s:
            del s[key]
        drained(host)
    assert "mini" not in pool.snapshot()["ships"]
    with pool.state() as s:
        s["platform"] = "Darwin arm64"
        s["missing"] = "python3"
    assert "on mini" in pool.cli("run", "--on", "mini", "--name", "plain", "true")
    pool.cli("rm", "--force", "plain")
    matrix = json.loads(pool.cli("test", "--on", "studio,mini", "--each", "--json", "--no-setup", "true", tree=True))
    assert matrix["passed"] and sorted(r["machine"] for r in matrix["shards"]) == ["mini", "studio"]
    assert len(host.workers) == len(cases) and not host.installs
    print("ok  OS, architecture, tool and direct core identity vetoes, explicit cross-platform matrix unchanged")


def prerequisites(host):
    rules = pool.repo / ".herdr-pool.shared.toml"
    for i, (config, why) in enumerate([("local_only=true", "local_only"), ('local_commands=["sh"]', "local_only"),
                                       ('requires=["local/input"]', "missing_input"), ("", "missing_input")]):
        rules.write_text(config + "\n")
        if not config:
            (pool.repo / ".env").write_text(pool.MARKER)
        _, labels = launch("case-" + str(i))
        row = joined(host, labels)
        assert row["state"] == "never_started" and row["reason"] == why, row
        assert row["execution_id"] is None
        drained(host)
    assert "mini" not in pool.snapshot()["ships"]
    assert not (pool.root / "mini/build pool").exists()
    assert not list((pool.root / "studio/host pool/trees").glob("*/*/.env"))
    assert not host.installs
    print("ok  local projects and programs, declared prerequisites and ignored .env keep work on host")


@contextmanager
def cluster(binary, controller=Controller):
    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), controller)
    with tempfile.TemporaryDirectory(prefix="pool-prepare-") as work, server as host:
        setup(host, Path(work).resolve(), binary)
        thread = threading.Thread(target=host.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        try:
            yield host
        finally:
            host.release.set()
            host.exited.set()
            for proc in [*host.installs.values(), *host.workers.values()]:
                if proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.communicate()
            for proc in pool.processes:
                if proc.returncode is None:
                    proc.kill()
                    proc.communicate()
            host.shutdown()
            thread.join()


def fixture(binary, scenario, capture=None):
    with cluster(binary) as host:
        if scenario == "lifecycle":
            lifecycle(host, capture)
        elif scenario in ("cancel", "parent"):
            cancel(host, scenario)
        else:
            scenarios = {
                "cache": cache,
                "local": local_host,
                "writes": write_faults,
                "waiting": waiting,
                "transfer": transfer_stop,
                "uncertain": uncertain,
                "finish": lost_finish,
                "failures": failures,
                "incompatible": incompatible,
                "prerequisites": prerequisites,
            }
            scenarios[scenario](host)


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        pool.root = Path(os.environ["FIXTURE"])
        pool.rpc = rpc
        pool.connect()
    elif sys.argv[1] == "cold":
        pool.root = Path(sys.argv[2])
        assert exchange("cold")
    else:
        fixture(Path(sys.argv[1]).resolve(), sys.argv[2])
