"""Processes started in the test cores. No account or real agent CLI is used."""
import json
import os
import socket
import sys


def send(stream, message):
    stream.write(json.dumps(message).encode() + b"\n")
    stream.flush()


def receive(stream):
    line = stream.readline()
    if not line:
        raise EOFError("fixture connection closed")
    return json.loads(line)


def channel(role):
    with open(os.path.join(os.environ["HOME"], "fixture.json")) as f:
        port, key = json.load(f)
    client = socket.create_connection(("127.0.0.1", port), timeout=120)
    client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    stream = client.makefile("rwb")
    client.close()
    send(stream, [key, role])
    return stream


def simulated_hc(args):
    """Only installed for fixture mode. Forward the same JSON-RPC as hc connect."""
    if args == ["--version"]:
        print("hc 0.1.23")
        return
    with channel("transport") as stream:
        if args == ["connect"]:
            for line in sys.stdin.buffer:
                stream.write(line)
                stream.flush()
                sys.stdout.buffer.write(stream.readline())
                sys.stdout.buffer.flush()
            return
        if args[0] == "get":
            method, params = "terminal.get", dict(terminal=args[1])
        elif args[0] == "send":
            method, params = "terminal.send", dict(terminal=args[1], text=args[2])
        elif args[0] == "run":
            method = "terminal.run"
            params = dict(name=args[args.index("--name") + 1], argv=args[args.index("--") + 1:], cwd=os.getcwd())
        else:
            raise ValueError("unexpected fixture hc command")
        send(stream, dict(id=1, method=method, params=params))
        print(json.dumps(receive(stream)["result"]))


def marker():
    # The helper supervisor removes ambient variables. This file is outside
    # every checkout and identifies the local hc session independently.
    with open(os.path.join(os.environ["HOME"], "core-id")) as f:
        return f.read().strip()


def check(name, args):
    from pathlib import Path
    import subprocess
    here = Path.cwd()
    home = Path.home()
    assert here.is_relative_to(home / ".herdr-pool/trees")
    assert name in ("cargo", "pytest")
    for key in ("PATH", "BASH_ENV", "ZDOTDIR", "HERDR_POOL_SHELL_DIR"):
        assert ".herdr-pool-checks-" not in os.environ.get(key, ""), key
    assert (here / ".cache/ready").read_text().strip() == marker()
    with (home / "checks").open("a") as out:
        print(marker(), name, *args, file=out)
    with channel("check") as stream:
        send(stream, dict(node=marker(), name=name, args=args, pid=os.getpid(),
                          tree=str(here), edit=(here / "parser.py").read_text()))
        assert receive(stream) == "continue"
        # Keep the channel open through the real test, including on the
        # cancellation path. The driver checks for EOF before cleanup.
        code = subprocess.call([sys.executable, "-B", "-I", "-S", "test_parser.py"])
        print("parser on " + marker(), flush=True)
        return code


def parent(job, agent):
    import subprocess
    with channel("parent") as stream:
        run = subprocess.run(["herdr-pool", "run", "--json", "--name", job, agent, "Check the parser"],
                             capture_output=True, timeout=45)
        send(stream, dict(code=run.returncode, out=run.stdout.decode(), err=run.stderr.decode()))
        if run.returncode:
            return run.returncode
        # The message must traverse hc from the agent's own terminal.
        send(stream, dict(report=input()))
        assert receive(stream) == "close"


def agent(name, args):
    import re
    import shlex
    import subprocess
    from pathlib import Path

    def state(value):
        print("\033]7501;state=" + value + "\033\\", end="", flush=True)

    state("idle")
    task = " ".join(args)
    # Some real hc integrations send the first message into the terminal.
    while "[herdr-pool]" not in task:
        task += "\n" + input()
    state("working")
    match = re.search(r"report with: hc send (\S+)", task)
    children = {}
    with channel("agent") as stream:
        send(stream, dict(node=marker(), program=name, argc=args.count("--no-daemon"),
                          tree=os.getcwd(), task=task, caller=match[1] if match else None))
        try:
            while True:
                request = receive(stream)
                action = request["action"]
                if action == "finish":
                    if match:
                        subprocess.run(["herdr-core", "send", match[1], "review complete " + marker()],
                                       check=True, timeout=10)
                    state("done")
                    return
                if action == "start":
                    if "edit" in request:
                        Path("parser.py").write_text(request["edit"])
                    if "lock" in request:
                        Path("deps.lock").write_text(request["lock"])
                    opts = "-lc" if request.get("login") else "-c"
                    program = request.get("program", "pytest")
                    command = {"pytest": "pytest -q", "cargo": "cargo test --locked"}[program]
                    # Do not repair PATH after shell startup. Avoid launching
                    # any installed tool outside this private test home.
                    home = shlex.quote(os.environ["HOME"])
                    body = ('p=$(command -v ' + program + '); printf "%s\\n" "$p"; '
                            'case "$p" in ' + home + '/*) exec ' + command + ';; *) exit 88;; esac')
                    env = os.environ.copy()
                    if request.get("login") and sys.platform != "darwin":
                        env["SESSION_PATH"] = env["PATH"]
                    if request.get("native"):
                        env["RUSTFLAGS"] = "-Dwarnings"
                    if "budget" in request:
                        env["HERDR_POOL_COMMAND_TIMEOUT_MS"] = str(request["budget"])
                    child = subprocess.Popen(["/bin/bash", opts, body], env=env, stdin=subprocess.DEVNULL,
                                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    children[request["key"]] = child
                    send(stream, {"pid": child.pid})
                elif action == "collect":
                    child = children[request["key"]]
                    if request.get("cancel"):
                        import signal
                        child.send_signal(signal.SIGINT)
                    out, err = child.communicate(timeout=35)
                    del children[request["key"]]
                    send(stream, dict(code=child.returncode, out=out.decode(), err=err.decode()))
                else:
                    raise ValueError("unknown agent request")
        finally:
            for child in children.values():
                if child.poll() is None:
                    child.terminate()
                    child.communicate(timeout=5)


if __name__ == "__main__":
    role, *args = sys.argv[1:]
    if role == "hc":
        simulated_hc(args)
    elif role == "parent":
        sys.exit(parent(*args))
    elif role == "agent":
        sys.exit(agent(args[0], args[1:]))
    elif role == "check":
        sys.exit(check(args[0], args[1:]))
    else:
        sys.exit(2)
