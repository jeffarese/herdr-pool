"""Independent pool processes share versioned hc documents and terminals.

Only hc and readiness responses are simulated. Snapshot, transfer, checkout,
setup, and shard commands use the actual programs inside temporary homes.
"""

import base64
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time

TOOLS = "/usr/bin:/bin:/usr/sbin:/sbin"
CAP = "herdr-pool-capacity"
JOB = "herdr-pool"
OP = JOB + ".operation"
PARENT = JOB + ".parent"
HOST = JOB + ".host"
STEP = JOB + ".step"
KIND = JOB + ".kind"
NAMES = ["local", "studio", "mini"]
MARKER = "test-only-private-value"


def document_id(value):
    return base64.b32encode(bytes.fromhex(value)).decode("ascii").lower().rstrip("=")


def defaults(name):
    return {"schema": 1, "core_id": name + "-id", "reservations": {},
            "policy": {"agents": ["codex", "claude"] if name == "studio" else [],
                       "helpers": ["mini-id"] if name == "studio" else [],
                       "paused": False, "lend_compute": name != "local",
                       "limits": {"max_agents": 1, "max_jobs": 1, "min_free_pct": 10, "max_load_per_core": 1.0}}}


@contextmanager
def state():
    # Keep the lock across a single RPC, never a command or test barrier.
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = root / "state"
        data = json.loads(path.read_text()) if path.exists() else {}
        yield data
        (root / "next").write_text(json.dumps(data))
        (root / "next").replace(path)


def reset():
    with state() as s:
        s.clear()
        s.update(docs={n: {CAP: {"value": defaults(n), "version": 1}} for n in NAMES},
                 terminals={}, runs=[], probes=[], loads={}, logins={}, checkpoints=[], ships=[], next=1)


def snapshot():
    with state() as s:
        return s


def capacity(s, name):
    return s["docs"][name][CAP]["value"]


def reservations(s, name):
    return capacity(s, name)["reservations"]


def marks_phone(record):
    # A phone in use through another computer. It takes no slot here.
    return record["phase"] == "held" and record["step"] == 0 and record["after"] == "hold"


def policy(s, name):
    return capacity(s, name)["policy"]


def barrier(name):
    if name not in os.environ.get("CHECKPOINT", "").split(","):
        return
    with state() as s:
        if name in s["checkpoints"]:
            return
        s["checkpoints"].append(name)
    with socket.create_connection(("127.0.0.1", int(os.environ["PORT"])), timeout=10) as conn:
        conn.sendall(name.encode())
        assert conn.recv(1) == b"+"


class Refused(Exception):
    pass


def rpc(method, p):
    case = os.environ.get("CASE", "")
    name = p.get("on", "local")
    home = root / name
    env = {"HOME": str(home), "PATH": TOOLS, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}
    allowed = {"PATH"}
    if method == "terminal.run" and p["labels"].get(KIND) == "agent":
        allowed.update(("BASH_ENV", "ZDOTDIR"))
        for key in ("BASH_ENV", "ZDOTDIR"):
            if key in p["env"]:
                assert ".herdr-pool-checks-" + p["labels"][OP] in p["env"][key]
    if method == "terminal.run" and p.get("env", {}).get("HERDR_POOL_ANDROID_AVD") == "Pixel_35":
        allowed.update(("ANDROID_HOME", "ANDROID_SDK_ROOT", "JAVA_HOME", "HERDR_POOL_TOOLCHAIN", "HERDR_POOL_ANDROID_AVD"))
    if method == "terminal.run" and "HERDR_POOL_ANDROID_TARGET" in p.get("env", {}):
        phone = p["env"]["HERDR_POOL_ANDROID_TARGET"] == "android-device"
        allowed.update(("HERDR_POOL_ANDROID_TARGET", "HERDR_POOL_ANDROID_API"))
        allowed.update(("ANDROID_SERIAL", "HERDR_POOL_ANDROID_SERIAL") if phone else ("HERDR_POOL_ANDROID_AVD",))
    elif method == "terminal.run" and "androids" in snapshot():
        kinds = [("ANDROID_SERIAL", "HERDR_POOL_ANDROID_SERIAL"), ("HERDR_POOL_ANDROID_AVD",)]
        allowed.update(*[keys for keys in kinds if keys[-1] in p.get("env", {})])
    if method == "terminal.run" and p["labels"].get(KIND) == "shard":
        allowed.add("HERDR_POOL_ARTIFACTS")
    assert set(p.get("env", {})) <= allowed
    env.update(p.get("env", {}))
    if method == "server.status":
        return {"core": {"id": "local-id", "name": "laptop"}, "version": "0.1.23"}
    if method == "terminal.list":
        s = snapshot()
        return {"terminals": [t for t in s["terminals"].values() if not t.get("hidden")], "machines": [
            {"name": n, "id": n + "-id", "host": n, "state": "connected", "version": "0.1.23"}
            for n in NAMES[1:]]}
    if method == "templates.list":
        return {"templates": [{"name": "reviewer", "command": "claude --model large"}]}
    if method in ("doc.get", "doc.set"):
        key = p["name"]
        if case == "slow-coordinator" and method == "doc.get" and key == CAP:
            with state() as s:
                first = name not in s.setdefault("metadata", [])
                s["metadata"].append(name)
            if first:
                time.sleep(0.65 if name == "local" else 0.55)
        assert 1 <= len(key) <= 32 and key[0].isalnum() and all(c in "abcdefghijklmnopqrstuvwxyz0123456789-_." for c in key)
        if key == CAP and method == "doc.set" and name == "mini" and p["version"] == 1:
            barrier("claim")
            barrier("compete")
        if key == CAP and name == "mini" and method == "doc.get":
            if case == "unreadable":
                raise Refused("unreachable")
            if case == "invalid-document":
                return {}
            barrier("selecting")
        with state() as s:
            doc = s["docs"][name].setdefault(key, {"version": 0, "value": None})
            if method == "doc.set":
                if doc["version"] != p["version"]:
                    (root / "conflict").touch()
                    raise Refused("conflict")
                if key == CAP and p["value"]["policy"]:
                    limits = p["value"]["policy"]["limits"]
                    records = list(p["value"]["reservations"].values())
                    records = [r for r in records if not marks_phone(r)]
                    for kind in ("agent", "job"):
                        assert sum(r["kind"] == kind for r in records) <= limits["max_" + kind + "s"]
                doc.update(value=p["value"], version=p["version"] + 1)
        return doc
    if method == "machine.exec":
        args = p["argv"]
        script = args[2]
        if "hp_login=" in script:
            if case == "stalled" and name == "mini":
                sys.stdin.read()  # This peer never supplies a probe reply.
                sys.exit(0)
            with state() as s:
                lines = ["Linux x86_64", s["loads"].get(name, "4 0.1 80 17179869184 Fixture")]
                for mode, tool in zip(args[4::2], args[5::2]):
                    s["probes"].append([name, mode, tool])
                    if mode == "agent":
                        assert tool in policy(s, name)["agents"]
                        lines.append(s["logins"].get(name, "signed_in" if tool in ("codex", "claude") else "unverified"))
                        if case == "login-lost":
                            s["logins"][name] = "signed_out"
                    else:
                        lines.append("missing" if tool in ("uninstalled", "java") else "installed")
            if "agent" in args[4::2]:
                barrier("checked")
            text = "\n".join(lines) + "\n"
        elif len(args) > 5 and "Read-only inventory" in args[4]:
            if case == "slow-inventory" and name == "studio":
                time.sleep(5.5)
            with state() as s:
                checks = s.setdefault("inventory", [])
                checks.append(name)
                delayed = case == "slow-inventory" and name == "mini" and checks.count(name) == 2
                missing = case == "lost-device" and checks.count(name) > 1
                busy = bool(s["runs"]) or case == "already-busy"
            if delayed:
                time.sleep(5.5)
            devices = [] if name != "mini" or missing else [
                dict(kind="android-emulator", id="Pixel_35", version="35", key="a"*64,
                     idle=not (busy and case in ("already-busy", "booted")))]
            facts = dict(features={"android-emulator":["35"], "jdk":["17"], "tool":["java"]} if devices else {},
                         metrics={}, devices=devices, unknown=[],
                         env=dict(ANDROID_HOME="/sdk", JAVA_HOME="/opt/java") if devices else {})
            androids = snapshot().get("androids")
            if androids is not None:
                skip = json.loads(args[6])
                facts = dict(features={}, metrics={}, unknown=[], env={},
                             devices=[d for d in androids.get(name, []) if d["id"] not in skip])
                for d in facts["devices"]:
                    facts["features"].setdefault(d["kind"], []).append(d["version"])
            text = json.dumps(facts)
        elif "__HERDR_POOL_PATH__" in script:
            text = "__HERDR_POOL_PATH__" + TOOLS + "__\n"
        elif '"$p" get "$1" --json' in script:
            text = json.dumps({"parent": "laptop/t9"})
        else:
            data = base64.b64decode(p.get("input", ""))
            if data or "echo have" in script:
                with state() as s:
                    assert reservations(s, name), "shipping before admission"
                    s["ships"].append(name)
                if case == "ship-failed":
                    return {"code": 2, "stdout": "", "stderr": ""}
            result = subprocess.run(args, input=data, capture_output=True, env=env, cwd=home, timeout=10)
            return {"code": result.returncode, "stdout": base64.b64encode(result.stdout).decode(),
                    "stderr": base64.b64encode(result.stderr).decode()}
        return {"code": 0, "stdout": base64.b64encode(text.encode()).decode(), "stderr": ""}
    if method == "terminal.run":
        labels = p["labels"]
        if JOB + ".worker" in labels:
            # The host runs the supervisor independently. tests/prepare.py
            # exercises its full lifecycle with actual subprocesses.
            assert p["outlive_parent"] and p["rm"] and p["no_notify"]
            assert JOB not in labels and KIND not in labels
            return {"address": name + "/worker"}
        if JOB + ".probe" in labels:
            return {"address": name + "/probe"}
        if case == "rejected" or (case == "reject-install" and labels[KIND] == "install"):
            raise Refused("invalid_params")
        with state() as s:
            i = s["next"]
            s["next"] += 1
            address = (name + "/" if name != "local" else "") + "t" + str(i)
            row = {"address": address, "labels": labels, "name": p.get("name", ""),
                   "state": "live", "created_ms": 1000, "first_message": {"sent": case != "dialog"}}
            if PARENT in labels:
                record = reservations(s, name)[labels[OP]]
                assert record["phase"] == "starting" and record["step"] == int(labels[STEP])
                assert record["parent"] == labels[PARENT]
            if case == "invisible":
                row["hidden"] = True
            s["runs"].append(p)
            s["terminals"][address] = row
        barrier("starting")
        if labels[KIND] == "install" or ("line" in p and case != "interrupt"):
            args = p["argv"] if "argv" in p else ["/bin/sh", "-c", p["line"]]
            result = subprocess.run(args, input=b"", capture_output=True, cwd=p.get("cwd", home), env=env, timeout=10)
            with state() as s:
                row = s["terminals"][address]
                row.update(state="exited", exit_code=result.returncode, finished_ms=1007,
                           output=(result.stdout + result.stderr).decode())
        if case in ("disconnected", "invisible") or (case == "install-disconnect" and labels[KIND] == "install"):
            sys.exit(0)  # Lost response after hc recorded the start.
        return {"address": address.split("/")[-1], "first_message": row["first_message"]}
    addr = p["terminal"]
    if method == "terminal.wait":
        barrier("watching")
    with state() as s:
        row = s["terminals"].get(addr)
        if not row:
            raise Refused("not_found")
        if method == "terminal.kill":
            row.update(state="exited", exit_code=130, finished_ms=1010)
        elif method == "terminal.get":
            if case == "lost-result":
                raise Refused("unreachable")
            return row
        elif method == "terminal.wait":
            return {"reason": "exit" if row["state"] == "exited" else "timeout", "exit_code": row.get("exit_code")}
        elif method == "terminal.read":
            return {"text": row.get("output", "")}
        elif method == "terminal.rm":
            del s["terminals"][addr]
        else:
            raise AssertionError(method)
    if method == "terminal.kill":
        barrier("killed")
    return {}


def connect():
    for line in sys.stdin:
        msg = json.loads(line)
        response = {"jsonrpc": "2.0", "id": msg["id"]}
        try:
            assert MARKER not in line
            response["result"] = rpc(msg["method"], msg["params"])
        except Refused as e:
            response["error"] = {"message": str(e), "data": {"kind": str(e)}}
        except Exception as e:
            with (root / "errors").open("a") as log:
                log.write(msg["method"] + " " + repr(e) + "\n")
            raise
        print(json.dumps(response), flush=True)


def start(*args, tree=False, case="", checkpoint="", parent=False):
    settings = dict(env, CASE=case, CHECKPOINT=checkpoint)
    if parent:
        settings["HC_TERMINAL_ID"] = "t9"
    p = subprocess.Popen([binary, *args], env=settings, cwd=repo if tree else root,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    processes.append(p)
    return p


def finish(p, expected=0):
    out, err = p.communicate(timeout=18)
    assert not (root / "errors").exists(), (root / "errors").read_text()
    assert MARKER not in out + err
    assert p.returncode == expected, (p.args[1:], p.returncode, out, err)
    return out, err


def cli(*args, expected=0, **kwargs):
    out, err = finish(start(*args, **kwargs), expected)
    return out if not expected else out + err


def checkpoint(name):
    conn, _ = gate.accept()
    assert conn.recv(50).decode() == name
    return conn


def release(conn):
    with conn:
        conn.sendall(b"+")


def setup():
    for name in NAMES:
        (root / name).mkdir()
    hc = root / "hc"
    hc.write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S "
                  + shlex.quote(str(Path(__file__).resolve())) + ' "$@"\n')
    hc.chmod(0o700)
    env.update(HOME=str(root / "local"), PATH=TOOLS, HERDR_POOL_HC=str(hc), HERDR_POOL_CONFIG=str(cfg),
               HERDR_POOL_STATE=str(root / "cache"), GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1",
               FIXTURE=str(root), PORT=str(gate.getsockname()[1]), HERDR_POOL_PLAIN="1", PRIVATE_INPUT=MARKER)
    cfg.write_text('[defaults]\ntrust = false\n[machine.mini]\ntags = ["linux","fast"]\n')
    repo.mkdir()
    (repo / "src.txt").write_text("initial\n")
    for args in [["init", "-q", "-b", "main"], ["add", "."],
                 ["-c", "user.name=Sample", "-c", "user.email=sample@example.invalid", "commit", "-qm", "start"]]:
        subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True)
    (repo / "src.txt").write_text("current\n")


def routing():
    reset()
    job, = json.loads(cli("run", "--name", "review", "--json", "codex", "Review the parser", parent=True, case="dialog"))
    assert job["machine"] == "studio" and job["address"] == "studio/t1" and job["reports_to"] == "laptop/t9"
    assert job["first_message"]["sent"] is False and job["dir"] is None
    s = snapshot()
    run, = s["runs"]
    assert run["caller"] == "t9" and run["argv"][1] == "--no-daemon"
    assert "hc send laptop/t9" in run["argv"][-1]
    labels = run["labels"]
    assert labels[HOST] == "studio-id" and labels[JOB] == "review" and labels[KIND] == "agent"
    doc = s["docs"]["studio"]["hpjob-" + document_id(labels[OP])]["value"]
    assert doc["parent_id"] == labels[PARENT] and set(doc["targets"]) == {"studio-id", "mini-id"}
    assert "Review the parser" not in json.dumps(doc)
    assert s["probes"] == [["studio", "agent", "codex"]] * 2
    assert "agent limit" in cli("run", "--on", "studio", "codex", expected=1)
    cli("rm", "--force", "review")
    assert not reservations(snapshot(), "studio")
    cli("run", "--cwd", "/project", "reviewer", "Check the parser")
    assert snapshot()["runs"][-1]["cwd"] == "/project"
    assert snapshot()["probes"][-1] == ["studio", "agent", "claude"]
    reset()
    with state() as s:
        policy(s, "local")["agents"] = ["claude"]
        s["logins"]["studio"] = "signed_out"
    assert "on local" in cli("run", "claude")
    assert "codex login" in cli("run", "--on", "studio", "codex", tree=True, expected=1)
    assert "claude auth login" in cli("run", "--on", "studio", "claude", tree=True, expected=1)
    assert not snapshot()["ships"] and len(snapshot()["runs"]) == 1
    assert "does not host" in cli("run", "--on", "mini", "codex", expected=1)
    assert "does not lend" in cli("run", "--here", "true", expected=1)
    assert "--here" in cli("run", "--here", "--on", "studio", "true", expected=2)
    with state() as s:
        policy(s, "local")["lend_compute"] = True
    here, = json.loads(cli("run", "--here", "--json", "true", tree=True))
    assert here["machine"] == "local" and Path(here["dir"]) == repo
    reset()
    copies = json.loads(cli("run", "--count", "2", "--name", "lint", "--json", "true"))
    assert [r["job"] for r in copies] == ["lint-1", "lint-2"]
    assert {r["machine"] for r in copies} == {"studio", "mini"}
    assert len({r["labels"][PARENT] for r in snapshot()["runs"]}) == 2
    reset()
    out, err = finish(start("run", "--count", "2", "--on", "mini", "--json", "true"), 1)
    assert "started 1 of 2" in err and json.loads(out)[0]["address"] == "mini/t1"
    assert len(snapshot()["runs"]) == 1
    reset()
    assert "on mini" in cli("run", "--needs", "linux", "--needs", "fast", "true")
    assert "missing a required tag" in cli("run", "--needs", "fast", "--needs", "other", "true", expected=1)
    assert "required tag" in cli("run", "--needs", "other", "--on", "studio", "true", expected=1)
    assert "missing" in cli("run", "--on", "studio", "uninstalled", expected=1)
    assert "retry" in cli("run", "--on", "mini", "true", case="unreadable", expected=1)
    assert "retry" in cli("run", "--on", "mini", "true", case="invalid-document", expected=1)
    reset()
    with state() as s:
        s["loads"]["mini"] = "4 5 80"
        policy(s, "studio")["paused"] = True
    assert "paused" in cli("run", "--on", "studio", "codex", expected=1)
    assert "high CPU" in cli("run", "--on", "mini", "true", expected=1)
    with state() as s:
        s["loads"]["mini"] = "4 0 3"
    assert "low free memory" in cli("run", "--on", "mini", "true", expected=1)
    with state() as s:
        s["loads"].clear()
        policy(s, "mini")["limits"]["max_jobs"] = 0
    assert "job limit" in cli("run", "--on", "mini", "true", expected=1)
    assert "maintenance" in cli("each", "--on", "studio", "--", "echo maintenance")
    assert not snapshot()["runs"]
    with state() as s:
        capacity(s, "mini")["schema"] = 99
    assert "update herdr-pool" in cli("run", "--on", "mini", "true", expected=1)
    initial = cfg.read_text()
    cfg.write_text(initial + "disabled = true\nmax_jobs = 0\n")
    with state() as s:
        for n in NAMES:
            s["docs"][n].clear()
    assert "on mini" in cli("run", "--on", "mini", "true")
    # Out of the pool: not listed, and --on can't pick it either.
    cfg.write_text(initial + "ignore = true\n")
    assert "no machine \"mini\"" in cli("run", "--on", "mini", "true", expected=1)
    assert "mini" not in cli("status")
    cfg.write_text(initial + "[machine.local]\nignore = true\n")
    assert "no machine \"local\"" in cli("run", "--on", "local", "true", expected=1)
    names = [m["name"] for m in json.loads(cli("status", "--json"))["machines"]]
    assert names == ["studio", "mini"], names
    refused = cli("run", "--needs", "missing", "true", expected=1)
    assert "mini" in refused and "local" not in refused, refused
    cfg.write_text(initial)


def compatibility():
    original = cfg.read_text()
    for agent in ("pi", "gemini", "opencode", "amp", "cursor-agent", "aider", "goose", "crush", "droid", "custom"):
        reset()
        if agent == "custom":
            cfg.write_text('[defaults]\nagents = ["custom"]\n')
        with state() as s:
            policy(s, "studio")["agents"] = [agent]
        assert "on studio" in cli("run", agent, "Check paths")
        launch, = snapshot()["runs"]
        assert launch["labels"][KIND] == "agent" and launch["argv"][0] == agent
    cfg.write_text(original)
    reset()
    with state() as s:
        policy(s, "studio")["limits"]["max_agents"] = 2
    cli("run", "--count", "2", "codex")
    assert [mode for _, mode, _ in snapshot()["probes"]] == ["agent", "agent", "tool", "agent"]
    reset()
    began = time.monotonic()
    assert "on studio" in cli("run", "true", case="stalled")
    elapsed = time.monotonic() - began
    assert elapsed < 3, elapsed
    print(f"stalled peer placement took {elapsed:.2f}s", flush=True)


def sharing():
    reset()
    assert "no longer" in cli("run", "--on", "studio", "codex", expected=1, case="login-lost")
    assert not snapshot()["runs"] and not reservations(snapshot(), "studio")
    reset()
    cli("run", "--name", "bad", "--on", "studio", "codex", tree=True, expected=1, case="ship-failed")
    assert not reservations(snapshot(), "studio") and not snapshot()["runs"]
    reset()
    (repo / ".gitignore").write_text("deps\n")
    (repo / ".herdr-pool.toml").write_text("setup = 'test \"$(cat src.txt)\" = current && echo ready > deps'\n")
    job, = json.loads(cli("run", "--name", "parser", "--json", "codex", "Review parser",
                          tree=True, case="install-disconnect"))
    s = snapshot()
    install, agent = s["runs"]
    assert install["labels"][KIND] == "install" and install["labels"][PARENT] == agent["labels"][PARENT]
    assert len(reservations(s, "studio")) == 1 and s["ships"]
    tree = Path(job["dir"])
    assert job["uncommitted"] and (tree / "deps").read_text() == "ready\n"
    labels = agent["labels"]
    assert labels[JOB + ".tree"].endswith("/1") and labels[JOB + ".base"] == job["base"]
    context = s["docs"]["studio"]["hpjob-" + document_id(labels[OP])]["value"]
    assert context["repo"]["key"] == labels[JOB + ".tree"].split("/")[0]
    assert context["repo"]["setup"].startswith("test ")
    (tree / "src.txt").write_text("agent edits\n")
    assert "haven't pulled" in cli("rm", "parser", tree=True, expected=1)
    cli("rm", "--force", "parser", tree=True)
    assert not reservations(snapshot(), "studio")
    with state() as s:
        policy(s, "studio")["lend_compute"] = False
    cli("run", "--name", "warm", "codex", tree=True)
    assert len(snapshot()["runs"]) == 3
    assert (tree / "deps").exists()
    cli("rm", "--force", "warm", tree=True)
    assert "cold install" in cli("run", "--fresh", "codex", tree=True, expected=1)
    assert not reservations(snapshot(), "studio")
    (repo / ".herdr-pool.toml").write_text("setup = 'exit 3'\n")
    cli("run", "--on", "mini", "true", tree=True, expected=1, case="reject-install")
    assert not reservations(snapshot(), "mini")
    assert "setup failed" in cli("run", "--on", "mini", "true", tree=True, expected=1)
    assert not reservations(snapshot(), "mini")
    (repo / ".herdr-pool.toml").unlink()
    (repo / ".gitignore").unlink()
    reset()
    cli("run", "--on", "mini", "true", expected=1, case="rejected", tree=True)
    assert not reservations(snapshot(), "mini")
    assert "on mini" in cli("run", "--on", "mini", "--name", "build", "true", case="disconnected")
    assert len(snapshot()["runs"]) == 1
    with state() as s:
        s["terminals"]["mini/t1"].update(state="exited", exit_code=0)
    cli("wait", "build")
    assert not reservations(snapshot(), "mini")
    message = cli("run", "--on", "mini", "--name", "hidden", "true", case="invisible", tree=True, expected=1)
    assert "unconfirmed" in message and len(snapshot()["runs"]) == 2
    assert "may still" in cli("rm", "--force", "hidden", tree=True, expected=1)
    with state() as s:
        for slots in s["docs"]["mini"][JOB]["value"]["trees"].values():
            for lease in slots.values():
                if lease:
                    lease["since"] = 0
    cli("gc", "--force", tree=True)
    assert reservations(snapshot(), "mini")
    with state() as s:
        s["terminals"]["mini/t2"].update(hidden=False, state="exited", exit_code=0)
    cli("rm", "--force", "hidden", tree=True)
    assert not reservations(snapshot(), "mini")


def affinity():
    reset()
    job, = json.loads(cli("run", "--json", "true", case="slow-coordinator"))
    assert job["machine"] != "local" and len(snapshot()["runs"]) == 1
    reset()
    def check(*opts):
        run = json.loads(cli("test", "--json", "--shards", "1", *opts, "true", tree=True))
        assert run["passed"]
        return run["shards"][0]["machine"]
    assert check("--on", "studio") == "studio"
    assert check() == "studio"  # the tie would otherwise select mini
    with state() as s:
        s["loads"]["studio"] = "4 0.3 80 17179869184 Fixture"
    assert check() == "mini"  # even a small real load difference wins
    with state() as s:
        s["loads"].clear()
        policy(s, "mini")["paused"] = True
    assert check() == "studio"


def artifacts():
    reset()
    flags = ["test", "--on", "mini", "--json"]
    for bad in ("../src.txt", ".env", "private.key", "dir/run", "config*", "", "token.txt"):
        assert "artifact" in cli(*flags, "--artifact", bad, "true", tree=True, expected=2)
    assert not snapshot()["runs"]
    dest = root / "logs"
    args = [*flags, "--artifact", "frame.png", "--artifacts-dir", str(dest)]
    line = r'''printf '\000{shard}\377' > "$HERDR_POOL_ARTIFACTS/frame.png"; test {shard} = 1'''
    out, _ = finish(start(*args, "--shards", "2", line, tree=True), 1)
    summary = json.loads(out)
    assert not summary["passed"] and summary["artifacts_dir"] == str(dest)
    assert [s["passed"] for s in summary["shards"]] == [True,False], summary
    assert (dest/"1/frame.png").read_bytes() == b"\x001\xff"
    assert (dest/"2/frame.png").read_bytes() == b"\x002\xff"
    assert "writable directory" in cli(*args, "true", tree=True, expected=1)
    assert len(snapshot()["runs"]) == 2
    for i, line in enumerate(('ln -s "$PWD/src.txt"', 'ln "$PWD/src.txt"', 'mkfifo',
                              'dd if=/dev/zero bs=1048576 count=5 of=', 'true')):
        reset()
        directory = root / ("blocked" + str(i))
        args = [*flags, "--artifact", "shot", "--artifacts-dir", str(directory)]
        cmd = line + ("" if line.endswith("=") else " ") + '"$HERDR_POOL_ARTIFACTS/shot"'
        out, _ = finish(start(*args, cmd, tree=True), 1)
        result = json.loads(out)
        assert not result["passed"] and "artifact collection failed" in result["shards"][0]["result"]
        assert not (directory/"1/shot").exists() and len(snapshot()["runs"]) == 1
        assert not reservations(snapshot(), "mini")


def providers():
    reset()
    with state() as s:
        for name in NAMES:
            s["docs"][name].clear()
            s["logins"][name] = "signed_in"
    assert "explicit provider role" in cli("run", "agp", expected=1)
    assert "explicit provider role" in cli("run", "--on", "mini", "agp", "codex", expected=1)
    assert not snapshot()["probes"] and not snapshot()["runs"]
    reset()
    with state() as s:
        policy(s, "studio")["agents"] = ["agp", "agp-codex"]
        s["logins"]["studio"] = "signed_in"
    cli("run", "--on", "studio", "agp", "codex")
    s = snapshot()
    assert s["runs"][0]["argv"] == ["agp", "codex"]
    assert s["probes"] == [["studio", "agent", "agp-codex"]] * 2
    assert "limit reached" in cli("run", "--on", "studio", "agp", "-p", "check", expected=1)
    assert snapshot()["probes"] == s["probes"]
    reset()
    with state() as s:
        policy(s, "studio")["agents"] = ["agp"]
        s["logins"]["studio"] = "signed_in"
    assert "does not host" in cli("run", "agp", "codex", expected=1)
    assert "no longer" in cli("run", "agp", "-p", "check", case="login-lost", expected=1)
    assert not snapshot()["runs"] and not reservations(snapshot(), "studio")


def capabilities():
    reset()
    assert "missing capability" in cli("run", "--on", "studio", "--require", "os=macos", "true", expected=1)
    assert "requires cores=5" in cli("test", "--on", "mini", "--require", "cores=5", "true", tree=True, expected=1)
    assert not snapshot()["ships"] and not snapshot()["runs"]
    req = ["--require", "android-emulator=35,cores=4", "--require", "jdk=17"]
    rows = json.loads(cli("capabilities", "--on", "mini,studio", *req, "--json", case="slow-inventory"))["machines"]
    phone, = [r for r in rows if r["name"] == "mini"]
    assert phone["matches"] and phone["compute"]["ready"] and phone["age_ms"] < 5000, phone
    reset()
    with state() as s:
        policy(s, "mini")["limits"]["max_jobs"] = 2
    job, = json.loads(cli("run", "--json", *req, "java", case="slow-inventory"))
    assert job["machine"] == "mini"
    launch, = snapshot()["runs"]
    assert launch["env"]["HERDR_POOL_ANDROID_AVD"] == "Pixel_35"
    assert launch["env"]["ANDROID_SDK_ROOT"] == "/sdk" and launch["env"]["JAVA_HOME"] == "/opt/java"
    assert launch["env"]["PATH"].startswith("/opt/java/bin:") and launch["argv"] == ["java"]
    assert "Pixel_35" not in json.dumps(snapshot()["docs"])
    assert "reserved" in cli("run", "--on", "mini", *req, "true", expected=1)
    row, = json.loads(cli("capabilities", "--on", "mini", *req, "--json"))["machines"]
    assert row["matches"] and row["assessment"] == "reserved" and not row["compute"]["ready"]
    assert row["available_devices"]["android-emulator"] == 1 and row["unreserved_devices"]["android-emulator"] == 0
    assert "Pixel_35" not in json.dumps(row)
    for mode in ["--tui", "--details"]:
        report = cli("capabilities", "--on", "mini", *req, mode)
        assert "Reserved" in report and "0 unreserved" in report and "\x1b" not in report
        assert "Pixel_35" not in report and "/opt/java" not in report
    line = cli("capabilities", "--on", "mini", *req)
    assert line.startswith("mini  matching devices reserved  ") and "tool=java" in line
    assert "No match" in cli("capabilities", "--details", "--on", "studio", *req, expected=1)
    out, _ = finish(start("run", "--on", "mini", *req, "--json", "true"), 1)
    assert json.loads(out)["excluded"][0]["capabilities"] == "reserved"
    out, _ = finish(start("test", "--on", "studio", *req, "--json", "true", tree=True), 1)
    assert json.loads(out)["excluded"][0]["capabilities"] == "missing"
    assert len(snapshot()["runs"]) == 1
    reset()
    fail = cli("run", "--on", "mini", *req, "true", expected=1, case="lost-device")
    assert "missing capability" in fail and not snapshot()["runs"] and not reservations(snapshot(), "mini")
    assert "no available device" in cli("run", "--on", "mini", *req, "true", expected=1, case="already-busy")
    assert not snapshot()["runs"]
    reset()
    check = json.loads(cli("test", "--on", "mini", *req, "--json", "--shards", "2",
                           "echo {shard}/{total}", tree=True, case="booted"))
    s = snapshot()
    assert check["passed"] and len(s["runs"]) == 2 and s["inventory"] == ["mini"] * 3
    assert all(r["env"]["HERDR_POOL_ANDROID_AVD"] == "Pixel_35" for r in s["runs"])
    assert not reservations(s, "mini")
    reset()
    with state() as s:
        for host in NAMES:
            s["docs"][host].clear()
    assert "shared capacity" in cli("run", "--on", "mini", *req, "true", expected=1)
    assert not snapshot()["runs"]


def android():
    def device(kind, ident, key, version="36"):
        return dict(kind="android-" + kind, id=ident, version=version, key=key * 64, idle=True)

    phone = device("device", "R5CT1", "a")
    wifi = device("device", "192.0.2.7:5555", "a")  # The same one, as another host sees it.

    def pool(jobs=2, **hosts):
        reset()
        with state() as s:
            s["androids"] = hosts
            for name in NAMES[1:]:
                policy(s, name)["limits"]["max_jobs"] = jobs
            # On load alone the phone's host always ranks last.
            s["loads"]["mini"] = "4 2.0 80 17179869184 Fixture"

    def targets():
        return sorted((r["on"], r["env"].get("HERDR_POOL_ANDROID_SERIAL") or r["env"]["HERDR_POOL_ANDROID_AVD"])
                      for r in snapshot()["runs"])

    def held():
        s = snapshot()
        records = [r for n in NAMES for r in reservations(s, n).values()]
        # Local shares too. Each phone in use is marked on the other two.
        phones = [r for r in records if marks_phone(r)]
        assert len(phones) == 2 * sum(r.get("devices") in (["a" * 64], ["d" * 64]) for r in records if r not in phones)
        return sorted(k[0] for r in records if not marks_phone(r) for k in r.get("devices", []))

    avds = [device("emulator", "Pixel_1", "b"), device("emulator", "Pixel_2", "c")]
    # One job takes the phone, wherever it is. The next one gets an emulator.
    pool(studio=avds, mini=[phone])
    cli("run", "--require", "android", "true")
    env, = [r["env"] for r in snapshot()["runs"]]
    assert env["ANDROID_SERIAL"] == "R5CT1" and env["HERDR_POOL_ANDROID_TARGET"] == "android-device", env
    assert env["HERDR_POOL_ANDROID_API"] == "36"
    row = json.loads(cli("capabilities", "--on", "mini", "--require", "android", "--json", expected=0))["machines"][0]
    assert row["matches"] and row["assessment"] == "reserved" and "R5CT1" not in json.dumps(row), row
    cli("run", "--require", "android=36", "true")
    assert targets() == [("mini", "R5CT1"), ("studio", "Pixel_1")]
    assert snapshot()["runs"][1]["env"]["HERDR_POOL_ANDROID_TARGET"] == "android-emulator"
    # Explicit kinds stay strict, and a version is exact.
    assert "reserved" in cli("run", "--require", "android-device", "true", expected=1)
    assert "missing capability android=35" in cli("run", "--require", "android=35", "true", expected=1)
    cli("run", "--require", "android-emulator", "true")
    assert targets()[1:] == [("studio", "Pixel_1"), ("studio", "Pixel_2")] and held() == ["a", "b", "c"]
    assert "HERDR_POOL_ANDROID_TARGET" not in snapshot()["runs"][2]["env"]
    # A phone that the config ignores is never used, not even when pinned.
    pool(studio=avds, mini=[phone])
    original = cfg.read_text()
    cfg.write_text(original.replace("[defaults]\n", '[defaults]\nignore_phones = ["R5CT1"]\n'))
    cli("run", "--require", "android", "true")
    assert targets() == [("studio", "Pixel_1")]
    for pin in ([], ["--on", "mini"]):
        assert "missing capability android-device" in cli("run", *pin, "--require", "android-device", "true", expected=1)
    cfg.write_text(original)
    # Copies are placed one by one, and three shards run at the same time.
    pool(studio=avds, mini=[phone])
    cli("run", "--count", "3", "--require", "android", "true")
    everything = [("mini", "R5CT1"), ("studio", "Pixel_1"), ("studio", "Pixel_2")]
    assert targets() == everything
    pool(studio=avds, mini=[phone])
    meet = root / "meet"
    meet.mkdir()
    together = f'touch {meet}/{{shard}}; i=0; while [ "$(ls {meet} | wc -l)" -lt {{total}} ]; do i=$((i+1)); [ $i -lt 80 ] || exit 9; sleep 0.1; done'
    check = json.loads(cli("test", "--json", "--shards", "3", "--require", "android", together, tree=True))
    assert check["passed"] and targets() == everything and not held(), check
    # Existing limits still decide how much runs where.
    pool(jobs=1, studio=avds, mini=[phone])
    check = json.loads(cli("test", "--json", "--shards", "3", "--require", "android", "echo {shard}/{total}", tree=True))
    assert check["passed"] and len(set(targets())) <= 2 and not held()
    # Without a count, no emulator is used while a phone is free.
    pool(studio=avds, mini=[phone, device("device", "R5CT2", "d")])
    cli("test", "--require", "android", "echo {shard}/{total}", tree=True)
    assert {t[0] for t in targets()} == {"mini"}
    # One phone on two computers is one device, also for an explicit request.
    pool(studio=[wifi], mini=[phone])
    check = json.loads(cli("test", "--json", "--shards", "2", "--require", "android-device", "echo {shard}/{total}", tree=True))
    assert check["passed"] and len(set(targets())) == 1
    pool(studio=[wifi], mini=[phone])
    assert "different Android device" in cli("test", "--each", "--require", "android-device", "true", tree=True, expected=1)
    assert not snapshot()["runs"] and not held()
    pool(studio=[wifi, avds[0]], mini=[phone])
    cli("test", "--each", "--require", "android", "true", tree=True)
    assert targets() == [("mini", "R5CT1"), ("studio", "Pixel_1")]
    pool(studio=[wifi], mini=[phone])
    cli("run", "--on", "studio", "--require", "android-device", "true")
    for pin in ([], ["--on", "mini"]):
        assert "reserved" in cli("run", *pin, "--require", "android-device", "true", expected=1)
    assert len(snapshot()["runs"]) == 1 and held() == ["a"]
    # When its job ends, waiting for it or removing it frees it everywhere.
    with state() as s:
        s["terminals"]["studio/t1"].update(state="exited", exit_code=0, finished_ms=1010)
    cli("wait", "job")
    assert not held()
    cli("run", "--on", "mini", "--name", "next", "--require", "android-device", "true")
    assert held() == ["a"]
    cli("rm", "next")
    assert not held()
    # Someone takes it through studio just before our claim on mini is saved.
    for kind, expected in (("android-device", 1), ("android", 0)):
        pool(studio=[wifi], mini=[phone, avds[0]])
        late = start("run", "--on", "mini", "--require", kind, "true", checkpoint="claim")
        claim = checkpoint("claim")
        cli("run", "--on", "studio", "--require", "android-device", "true")
        release(claim)
        out, err = finish(late, expected)
        if expected:
            assert "reserved" in err and targets() == [("studio", "192.0.2.7:5555")] and held() == ["a"], err
        else:
            assert targets() == [("mini", "Pixel_1"), ("studio", "192.0.2.7:5555")] and held() == ["a", "b"]
    # Real processes racing for the phone through different computers.
    for _ in range(4):
        pool(studio=[wifi], mini=[phone])
        racers = [start("run", "--on", on, "--require", "android-device", "true") for on in ("studio", "mini")]
        outcomes = [(p.communicate(timeout=18), p.returncode) for p in racers]
        assert sorted(code for _, code in outcomes) == [0, 1], outcomes
        assert len(snapshot()["runs"]) == 1 and held() == ["a"]


def phone():
    here = dict(kind="android-device", id="192.0.2.7:5555", version="36", key="a" * 64, idle=True)
    show = 'echo "$HERDR_POOL_ANDROID_TARGET $ANDROID_SERIAL $HERDR_POOL_ANDROID_API $ANDROID_ADB_SERVER_PORT"'

    def pool():
        reset()
        with state() as s:
            s["androids"] = dict(local=[here], mini=[dict(here, id="R5CT1")])
            # Too busy for any new work, and it doesn't lend compute anyway.
            s["loads"]["local"] = "4 90 2 17179869184 Fixture"

    def held():
        return [n for n in NAMES if reservations(snapshot(), n)]

    def holding(line):
        up = root / "up"
        up.unlink(missing_ok=True)
        p = start("phone", "sh", "-c", f'trap "exit 9" TERM; touch {up}; {line}')
        for _ in range(100):
            if up.exists():
                return p
            time.sleep(0.05)
        raise AssertionError(finish(p))

    pool()
    env.update(ANDROID_SERIAL="stale", ANDROID_ADB_SERVER_PORT="15560")
    out, err = finish(start("phone", "--", "sh", "-c", show))
    assert out == "android-device 192.0.2.7:5555 36 \n" and "using a phone" in err, (out, err)
    assert not held() and not snapshot()["runs"]
    assert "exit" not in cli("phone", "sh", "-c", "exit 7", expected=7)
    assert "missing-program" in cli("phone", "missing-program", expected=127) and not held()
    assert "Usage" not in cli("phone", "--api", "36", "true")
    # While it runs, the phone is taken here and through every other computer.
    p = holding(f'while [ ! -e {root}/go ]; do sleep 0.05; done')
    assert held() == NAMES
    assert "reserved" in cli("run", "--on", "mini", "--require", "android-device", "true", expected=1)
    out, err = finish(start("phone", "sh", "-c", show))
    assert out == "android-emulator   15560\n" and "in use" in err, (out, err)
    assert "no free phone" in cli("phone", "--only", "true", expected=75)
    # Inside it, asking again is the same phone.
    (root / "go").touch()
    finish(p)
    assert not held()
    assert cli("phone", binary, "phone", "sh", "-c", show) == "android-device 192.0.2.7:5555 36 \n"
    # A signal reaches the command, and its phone is free afterwards.
    p = holding("while :; do sleep 0.05; done")
    p.terminate()
    finish(p, 9)
    assert not held()
    # Killed for good, it leaves a record that the next caller removes.
    p = holding(f'while [ ! -e {root}/go2 ]; do sleep 0.05; done')
    p.kill()
    p.wait()
    assert held() == NAMES
    assert cli("phone", "sh", "-c", show).startswith("android-device ") and not held()
    (root / "go2").touch()
    # A phone that another computer's job has, one that is ignored, and a pause.
    cli("run", "--on", "mini", "--require", "android-device", "true")
    assert cli("phone", "sh", "-c", show).startswith("android-emulator ")
    pool()
    original = cfg.read_text()
    cfg.write_text(original.replace("[defaults]\n", '[defaults]\nignore_phones = ["192.0.2.7:5555"]\n'))
    assert cli("phone", "sh", "-c", show).startswith("android-emulator ")
    cfg.write_text(original)
    with state() as s:
        policy(s, "local")["paused"] = True
    out, err = finish(start("phone", "sh", "-c", show))
    assert out.startswith("android-emulator ") and "paused" in err and not held()
    del env["ANDROID_SERIAL"], env["ANDROID_ADB_SERVER_PORT"]


def lanes():
    reset()
    command = 'test "$(cat src.txt)" = current && echo {shard}/{total}'
    flags = ["test", "--on", "mini", "--json"]
    check = json.loads(cli(*flags, "--shards", "3", "--needs", "fast", command, tree=True, case="disconnected"))
    assert check["passed"] and len(check["shards"]) == 3
    s = snapshot()
    labels = [r["labels"] for r in s["runs"]]
    assert [l[STEP] for l in labels] == ["1", "2", "3"]
    assert len({l[OP] for l in labels}) == 1 and not reservations(s, "mini")
    assert all(l[JOB + ".run"] == check["run"] and l[KIND] == "shard" for l in labels)
    assert not s["probes"] and not s["terminals"]
    reset()
    each = ["test", "--on", "studio,mini", "--each", "--json"]
    check = json.loads(cli(*each, "true", tree=True))
    assert check["passed"] and sorted(r["machine"] for r in check["shards"]) == ["mini", "studio"]
    labels = [r["labels"] for r in snapshot()["runs"]]
    assert len({l[PARENT] for l in labels}) == 1 and len({l[OP] for l in labels}) == 2
    with state() as s:
        policy(s, "mini")["paused"] = True
    assert "paused" in cli(*each, "true", tree=True, expected=1)
    assert len(snapshot()["runs"]) == 2 and not reservations(snapshot(), "studio")
    reset()
    check = json.loads(cli(*flags, "echo 'failing assertion'; exit 7", tree=True, expected=1))
    failed, = check["shards"]
    assert not check["passed"] and "exit 7" == failed["result"] and "failing assertion" in failed["tail"]
    assert not reservations(snapshot(), "mini")
    reset()
    check = json.loads(cli(*flags, "--shards", "2", command, tree=True, case="invisible", expected=1))
    assert not check["passed"] and check["not_run"] == [2] and len(snapshot()["runs"]) == 1
    assert check["shards"][0]["result"] == "outcome unconfirmed"
    assert reservations(snapshot(), "mini")
    reset()
    check = json.loads(cli(*flags, "true", tree=True, case="lost-result", expected=1))
    assert not check["passed"] and len(check["shards"]) == 1 and len(snapshot()["runs"]) == 1
    reset()
    check = json.loads(cli(*flags, "true", tree=True, case="rejected", expected=1))
    assert not check["passed"] and check["not_run"] == [1] and not reservations(snapshot(), "mini")


def races():
    reset()
    run = ["run", "--on", "mini"]
    lane = ["test", "--on", "mini", "--shards", "2", "echo {shard}"]
    # Both processes have read the empty slot and are about to write
    # version one. The second writer must re-evaluate the *new* occupancy.
    winner = start(*run, "true", checkpoint="claim")
    claim = checkpoint("claim")
    other = start(*lane, tree=True, checkpoint="compete")
    compete = checkpoint("compete")
    release(claim)
    finish(winner)
    release(compete)
    assert "limit" in finish(other, 1)[1]
    assert (root / "conflict").exists() and len(snapshot()["runs"]) == 1 and not snapshot()["ships"]
    reset()
    owner = start(*run, "--name", "build", "true", checkpoint="starting")
    busy = checkpoint("starting")
    assert "limit" in cli(*run, "true", expected=1)
    assert "limit" in cli(*lane, tree=True, expected=1)
    assert len(snapshot()["runs"]) == 1 and not snapshot()["ships"]
    release(busy)
    finish(owner)
    began = time.monotonic()
    assert "timed out" in cli(*run, "--wait-slot=0.8", "true", expected=1)
    assert 0.70 < time.monotonic() - began < 1.4
    cli(*run, "--wait-slot=NaN", "true", expected=2)
    assert "timed out" in cli(*run, "--wait-slot=0.000001", "true", expected=1)
    began = time.monotonic()
    assert "timed out" in cli(*run, "--wait-slot=0.5", "true", expected=1, case="stalled")
    assert time.monotonic() - began < 1
    cli("run", "--on", "studio", "--name", "busy", "true")
    began = time.monotonic()
    full = cli("run", "--wait-slot=1", "--name", "lint", "cargo", "clippy", expected=1)
    assert 0.9 < time.monotonic() - began < 1.5
    assert "timed out" in full and all(name + "  job limit" in full for name in ("studio", "mini")), full
    assert "connection" not in full and "hp ls" in full and len(snapshot()["runs"]) == 2, full
    cli("rm", "busy")
    cli("rm", "build")
    before_lane = len(snapshot()["runs"])
    owner = start(*lane, tree=True, checkpoint="watching")
    between = checkpoint("watching")
    # The first terminal already exited. The same lane still owns the slot.
    assert "limit" in cli(*run, "true", expected=1)
    assert "limit" in cli(*lane, tree=True, expected=1)
    assert len(snapshot()["runs"]) == before_lane + 1
    waiter = start(*run, "--wait-slot=5", "--name", "next", "true", checkpoint="selecting")
    release(checkpoint("selecting"))
    release(between)
    finish(owner)
    assert "on mini" in finish(waiter)[0]
    assert len(snapshot()["runs"]) == before_lane + 3 and len(reservations(snapshot(), "mini")) == 1
    reset()
    with state() as s:
        s["logins"]["studio"] = "signed_out"
    waiter = start("run", "--wait-slot=4", "codex", checkpoint="checked")
    observed = checkpoint("checked")
    with state() as s:
        s["logins"]["studio"] = "signed_in"
    release(observed)
    assert "on studio" in finish(waiter)[0]
    assert len(snapshot()["probes"]) >= 3
    reset()
    owner = start(*lane, tree=True, case="interrupt", checkpoint="watching,killed")
    watching = checkpoint("watching")
    owner.send_signal(signal.SIGINT)
    release(checkpoint("killed"))
    release(watching)
    finish(owner, 130)
    s = snapshot()
    assert not reservations(s, "mini") and not s["terminals"] and len(s["runs"]) == 1


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        root = Path(os.environ["FIXTURE"])
        connect()
    else:
        binary = str(Path(sys.argv[1]).resolve())
        with tempfile.TemporaryDirectory() as folder, socket.socket() as gate:
            gate.bind(("127.0.0.1", 0))
            gate.listen()
            gate.settimeout(10)
            root = Path(folder).resolve()
            repo, cfg, env, processes = root / "orchard", root / "config.toml", {}, []
            setup()
            try:
                for test in (routing, sharing, lanes, races, compatibility, capabilities, android, phone, providers, artifacts, affinity):
                    if len(sys.argv) == 2 or test.__name__ in sys.argv[2:]:
                        test()
                        print("ok", test.__name__, flush=True)
            finally:
                for proc in processes:
                    if proc.returncode is None:
                        proc.kill()
                        proc.communicate()
