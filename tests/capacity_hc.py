"""Only the hc transport is synthetic. Run the real pool setup scripts in a private home."""

import base64
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def document(home, params, first):
    assert params["name"] == "herdr-pool-capacity" and params["on"] in ("studio", "office")
    path = home / "capacity.json"
    with (home / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        snapshot = home / "simultaneous.json"
        if first and snapshot.exists():
            return json.loads(snapshot.read_text())
        doc = json.loads(path.read_text()) if path.exists() else {"value": None, "version": 0}
        if "version" in params:
            if params["version"] != doc["version"]:
                with (home / "conflicts").open("a") as log:
                    log.write("conflict\n")
                return None
            doc = {"value": params["value"], "version": params["version"] + 1}
            path.write_text(json.dumps(doc))
        return doc


def connect(home):
    terminals = {}
    starts = []
    hidden = 0
    for line in sys.stdin:
        assert "fixture-canary" not in line
        request = json.loads(line)
        method, p = request["method"], request["params"]
        reply = {"jsonrpc": "2.0", "id": request["id"]}
        if method == "server.status":
            result = {"core": {"id": "caller", "name": "laptop"}}
        elif method == "terminal.list":
            machines = [{"id": "destination", "name": alias, "state": "connected"}
                        for alias in ("studio", "office")]
            result = {"terminals": [] if hidden else list(terminals.values()), "machines": machines}
            hidden = max(0, hidden - 1)
        elif method in ("doc.get", "doc.set"):
            result = document(home, p, request["id"] == 1)
            if result is None:
                reply["error"] = {"message": "stale version", "data": {"kind": "conflict"}}
        elif method in ("machine.exec", "terminal.run"):
            assert p["on"] == "studio"
            assert set(p["env"]) == {"PATH"}
            terminal = method == "terminal.run"
            assert p["argv"][8] == ("install" if terminal else "inspect")
            if terminal:
                labels = p["labels"]
                active = json.loads((home / "capacity.json").read_text())["value"]["reservations"]
                slot = active[labels["herdr-pool.operation"]]
                assert slot["kind"] == "job" and slot["phase"] == "starting"
                assert labels["herdr-pool.parent"] == slot["parent"]
                assert sum(r["kind"] == "job" for r in active.values()) == 1
                starts.append(len(active))
                (home / "starts.json").write_text(json.dumps(starts))
            proc = subprocess.run(p["argv"], cwd=home, env={"HOME": str(home), **p["env"]},
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=10)
            if terminal:
                address = "studio/t" + str(len(starts))
                terminals[address] = {"address": address, "labels": labels, "state": "exited",
                                      "exit_code": proc.returncode}
                result = {"address": address}
                if len(starts) in (1, 4):
                    # The first lost reply is immediately recoverable. The
                    # other terminal becomes visible only after a later sync.
                    hidden = 2 if len(starts) == 4 else 0
                    reply["error"] = {"message": "reply lost", "data": {"kind": "disconnected"}}
            else:
                result = {"code": proc.returncode, "stdout": base64.b64encode(proc.stdout).decode()}
        elif method == "terminal.wait":
            assert p["terminal"] in terminals
            result = {"ended": True, "reason": "exit"}
        elif method == "terminal.get":
            result = terminals[p["terminal"]]
        elif method == "terminal.rm":
            del terminals[p["terminal"]]
            result = {}
        else:
            raise AssertionError(method)
        if "error" not in reply:
            reply["result"] = result
        print(json.dumps(reply), flush=True)


def exercise(root, binary):
    tree = root / ".herdr-pool/trees/shop/1"
    tree.mkdir(parents=True)
    (tree / "lock").write_text("one\n")
    hc = root / "hc"
    hc.write_text('#!/bin/sh\nexec python3 -I -S "$FIXTURE" "$@"\n')
    hc.chmod(0o700)
    env = {"HOME": str(root), "PATH": os.environ["PATH"], "HERDR_POOL_HC": str(hc),
           "FIXTURE": str(Path(__file__).resolve())}
    for mode in ("interrupted", "setup"):
        env["HERDR_POOL_FIXTURE_INSTALL"] = mode
        subprocess.run([binary, "--exact", "capacity::tests::shared_install_rpc", "--nocapture"],
                       cwd=root, env=env, check=True, stdout=subprocess.DEVNULL, timeout=30)
    assert json.loads((root / "starts.json").read_text()) == [2, 1, 2, 2]
    assert (root / "conflicts").read_text().splitlines() == ["conflict", "conflict"]
    assert json.loads((root / "capacity.json").read_text())["value"]["reservations"] == {}


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        connect(Path.home())
    else:
        with tempfile.TemporaryDirectory(prefix="pool-capacity-") as directory:
            exercise(Path(directory).resolve(), sys.argv[1])
