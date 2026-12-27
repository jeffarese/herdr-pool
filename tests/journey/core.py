"""An hc transport double for the same journey run with real hc in integration.sh.

Each terminal, machine.exec, shell, login probe, installer and Git invocation
is an actual process. Only hc's routing, terminal registry and documents live
in memory. The test owns every process it starts and never enumerates the host.
"""
import base64
import collections
import json
from pathlib import Path
import queue
import secrets
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import traceback

from actor import receive, send

NODES = ("laptop", "studio", "mini")
LINKS = (("laptop", "studio", "studio"), ("laptop", "mini", "mini"), ("studio", "mini", "workhorse"))
# terminal.list sees both directions. machine.list contains only outgoing
# links. The inbound name allows the remote agent to message its parent.
ROUTES = {name: {} for name in NODES}
for source, target, alias in LINKS:
    ROUTES[source][alias] = target
    ROUTES[target][source] = source
CAP = "herdr-pool-capacity"
JOB = "herdr-pool"


class Refused(Exception):
    pass


class Channel:
    def __init__(self, handler, node):
        self.handler = handler
        self.node = node
        self.done = threading.Event()

    def send(self, value):
        send(self.handler.wfile, value)

    def read(self):
        message = receive(self.handler.rfile)
        self.handler.server.verify(message)
        return message

    def close(self):
        self.done.set()

    def ended(self):
        self.handler.request.settimeout(4)
        assert self.handler.rfile.read(1) == b"", "check still running after collection"
        self.close()


class Handler(socketserver.StreamRequestHandler):
    # Keep short, consecutive document RPCs free of TCP coalescing delays.
    disable_nagle_algorithm = True

    def handle(self):
        self.request.settimeout(120)
        server = self.server
        try:
            key, role = receive(self.rfile)
            if key not in server.keys:
                return
            node = server.keys[key]
            if role in server.channels:
                link = Channel(self, node)
                server.links.append(link)
                server.channels[role].put(link)
                link.done.wait(120)
                return
            if role != "transport" or server.sim is None:
                return
            for line in self.rfile:
                req = json.loads(line)
                server.verify(req)
                reply = dict(jsonrpc="2.0", id=req["id"])
                try:
                    reply["result"] = server.sim.rpc(node, req["method"], req["params"])
                except Refused as e:
                    reply["error"] = dict(message=str(e), data=dict(kind=str(e)))
                server.verify(reply)
                send(self.wfile, reply)
        except (BrokenPipeError, ConnectionResetError, EOFError):
            pass  # The pool deliberately closes timed-out or cancelled calls.
        except Exception:
            server.errors.append(traceback.format_exc())


class Controller(socketserver.ThreadingTCPServer):
    """Private test barriers for actors in either mode and, optionally, simulated hc."""
    daemon_threads = True
    request_queue_size = 64

    def __init__(self, homes, markers):
        super().__init__(("127.0.0.1", 0), Handler)
        self.markers = markers
        self.channels = {key: queue.Queue() for key in ("parent", "agent", "check")}
        self.links, self.errors, self.keys, self.sim = [], [], {}, None
        for node, home in homes.items():
            key = secrets.token_hex(24)
            self.keys[key] = node
            (home / "fixture.json").write_text(json.dumps([self.server_address[1], key]))
        self.thread = threading.Thread(target=self.serve_forever)
        self.thread.start()

    def verify(self, message):
        data = json.dumps(message)
        assert not any(m in data for m in self.markers), "private marker escaped its home"

    def accept(self, name, timeout=20):
        try:
            link = self.channels[name].get(timeout=timeout)
        except queue.Empty:
            self.clean()
            if self.sim:
                self.sim.diagnose()
            raise AssertionError("no event from " + name) from None
        self.clean()
        return link

    def clean(self):
        if self.errors:
            raise AssertionError(self.errors[0])

    def stop(self):
        for link in self.links:
            link.close()
        try:
            if self.sim:
                self.sim.stop()
        finally:
            self.shutdown()
            self.thread.join()
            self.server_close()


class Simulation:
    def __init__(self, cluster):
        self.cluster = cluster
        self.changed = threading.Condition()
        self.docs = {n: {} for n in NODES}
        self.terminals, self.children, self.threads, self.finished = {}, [], [], []
        self.peak = collections.Counter()
        self.login_probes = set()
        self.next = 0
        self.offline = set()
        self.stall = False
        self.blocked = threading.Event()
        self.release = threading.Event()
        self.closing = False

    def address(self, source, target, local):
        if source == target:
            return local
        alias = next(k for k, v in ROUTES[source].items() if v == target)
        return alias + "/" + local

    def info(self, source, key, row):
        info = dict(row["info"], address=self.address(source, *key))
        if row.get("parent"):
            info["parent"] = self.address(source, *row["parent"])
        return info

    def rpc(self, source, method, params):
        target = ROUTES[source][params["on"]] if "on" in params else source
        if source in self.offline or target in self.offline:
            raise Refused("disconnected")
        if method == "server.status":
            return dict(core=dict(id=source + "-id", name=source), version="0.1.23")
        if method == "machine.list":
            return dict(machines=[dict(name=alias) for src, _, alias in LINKS if src == source])
        if method == "terminal.list":
            peers = [dict(name=alias, host=node, id=node + "-id", version="0.1.23",
                          state="unreachable" if node in self.offline else "connected")
                     for alias, node in ROUTES[source].items()]
            with self.changed:
                rows = [self.info(source, key, row) for key, row in self.terminals.items()
                        if key[0] not in self.offline]
            return dict(machines=peers, terminals=rows)
        if method == "templates.list":
            return {"templates": [dict(name="review", command="claude")]}
        if method == "file.write":
            file = Path(params["path"])
            assert file == self.cluster.homes["studio"] / ".config/herdr-core/templates/review.md"
            body = base64.b64decode(params["data"])
            self.cluster.private(body)
            file.write_bytes(body)
            return {}
        if method in ("doc.get", "doc.set"):
            return self.document(target, method, params)
        if method == "machine.exec":
            return self.execute(source, target, params)
        if method == "terminal.run":
            return self.launch(source, target, params)
        peer, _, local = params["terminal"].rpartition("/")
        key = (ROUTES[source][peer] if peer else source, local)
        with self.changed:
            row = self.terminals.get(key)
            if not row:
                raise Refused("not_found")
            proc = row["proc"]
            if method == "terminal.get":
                return self.info(source, key, row)
            if method == "terminal.wait":
                ended = self.changed.wait_for(lambda: row["info"]["state"] == "exited" or self.closing,
                                              timeout=params.get("timeout", 30))
                return dict(ended=ended, reason="exit" if ended else "timeout", exit_code=row["info"].get("exit_code"))
            if method == "terminal.kill":
                if proc.returncode is None:
                    proc.terminate()
                self.changed.wait_for(lambda: row["info"]["state"] == "exited", timeout=5)
            elif method == "terminal.rm":
                assert proc.returncode is not None
                del self.terminals[key]
            elif method == "terminal.send":
                proc.stdin.write((params["text"] + "\n").encode())
                proc.stdin.flush()
            elif method == "terminal.read":
                return {"text": row.get("text", "")}
            else:
                raise AssertionError(method)
            return {}

    def document(self, node, method, p):
        with self.changed:
            doc = self.docs[node].setdefault(p["name"], dict(version=0, value=None))
            if method == "doc.set":
                if doc["version"] != p["version"]:
                    raise Refused("conflict")
                doc = dict(version=doc["version"] + 1, value=p["value"])
                self.docs[node][p["name"]] = doc
                if p["name"] == CAP and p["value"]:
                    usage = collections.Counter(r["kind"] for r in p["value"]["reservations"].values())
                    for kind, count in usage.items():
                        assert count <= 1, (node, kind, count)
                        self.peak[node, kind] = max(self.peak[node, kind], count)
                self.changed.notify_all()
            return doc

    def execute(self, source, node, p):
        argv = p["argv"]
        script = argv[2] if len(argv) > 2 else ""
        if "hp_login=" in script:
            with self.changed:
                self.login_probes.update(name for mode, name in zip(argv[4::2], argv[5::2]) if mode == "agent")
        if self.stall and node == "mini" and source == "laptop" and "hp_login=" in script:
            self.blocked.set()
            assert self.release.wait(15)
            raise Refused("disconnected")
        # No process-table access in the sandbox. Never provide false
        # evidence that a remote reservation owner has disappeared.
        if 'ps -p "$$,$1"' in script:
            return {"code": 1}
        assert set(p.get("env", {})) <= {"PATH"}
        data = base64.b64decode(p.get("input", ""))
        self.cluster.private(data)
        env = dict(self.cluster.env[node], **p.get("env", {}))
        proc = subprocess.run(argv, env=env, cwd=p.get("cwd", self.cluster.homes[node]),
                              input=data, capture_output=True, timeout=30)
        self.cluster.private(proc.stdout + proc.stderr)
        return dict(code=proc.returncode, stdout=base64.b64encode(proc.stdout).decode(),
                    stderr=base64.b64encode(proc.stderr).decode())

    def launch(self, source, node, p):
        with self.changed:
            if self.closing:
                raise Refused("disconnected")
            self.next += 1
            local = "t" + str(self.next)
            labels = p.get("labels", {})
            if JOB + ".parent" in labels:
                record = self.docs[node][CAP]["value"]["reservations"][labels[JOB + ".operation"]]
                assert record["phase"] == "starting" and record["parent"] == labels[JOB + ".parent"]
            home = self.cluster.homes[node]
            argv = p["argv"]
            if argv[0] == "review":
                template = (home / ".config/herdr-core/templates/review.md").read_text()
                assert "command: claude" in template
                argv = ["claude", "Review guideline\n" + argv[1]]
            env = dict(self.cluster.env[node], HC_TERMINAL_ID=local, **p.get("env", {}))
            if labels.get(JOB + ".kind") != "agent":
                assert ".herdr-pool-checks-" not in env["PATH"]
            log = tempfile.TemporaryFile(dir=home)
            proc = subprocess.Popen(argv, cwd=p.get("cwd", home), env=env, stdin=subprocess.PIPE, stdout=log,
                                    stderr=subprocess.STDOUT, start_new_session=True)
            self.children.append(proc)
            info = dict(state="live", labels=labels, created_ms=time.time_ns() // 1_000_000,
                        name=p.get("name", ""), first_message={"sent": True})
            row = dict(proc=proc, info=info, parent=(source, p["caller"]) if p.get("caller") else None)
            self.terminals[node, local] = row
            thread = threading.Thread(target=self.reap, args=((node, local), row, log, p.get("rm")))
            self.threads.append(thread)
            thread.start()
            return dict(address=self.address(source, node, local), first_message=info["first_message"])

    def reap(self, key, row, log, remove):
        code = row["proc"].wait()
        with self.changed:
            row["proc"].stdin.close()
            with log:
                log.seek(0)
                data = log.read()
            row["text"] = data.decode(errors="replace")
            row["info"].update(state="exited", exit_code=code, finished_ms=time.time_ns() // 1_000_000)
            self.finished.append((key, code, row["text"]))
            if remove:
                self.terminals.pop(key, None)
            self.changed.notify_all()

    def diagnose(self):
        for key, code, text in self.finished:
            if code and text:
                self.cluster.private(text.encode())
                print(key, code, text[-450:], file=sys.stderr)

    def stop(self):
        with self.changed:
            self.closing = True
            self.release.set()
            self.changed.notify_all()
        # Closing the controller channels and terminal input tells our
        # actors to exit. Reap only the direct children this run spawned.
        for proc in self.children:
            proc.stdin.close()
        for thread in self.threads:
            thread.join(35)
        assert not any(t.is_alive() for t in self.threads)
