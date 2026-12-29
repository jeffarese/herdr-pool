"""Run with python3 -I -S where an agent works. Stdin is one JSON request,
stdout one JSON reply. Reads and writes only the project memory folder of
one repository: <config>/projects/<key>/memory, where Claude Code looks."""

import base64
import hashlib
import json
import os
import re
import stat
import sys
import tempfile

MAX_REPLY = 3 << 20


def folder(request):
    if request.get("dir"):
        return request["dir"]
    root = os.path.expanduser(request["root"])
    mirror = os.path.realpath(os.path.join(root, "repos", request["key"] + ".git"))
    if not os.path.isdir(mirror):
        raise LookupError("missing")
    config = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.join(os.environ["HOME"], ".claude")
    projects = os.path.realpath(os.path.join(config, "projects"))
    return os.path.join(projects, re.sub(r"[^A-Za-z0-9]", "-", mirror), "memory")


def safe(name):
    parts = name.split("/")
    return name and all(p and not p.startswith(".") for p in parts) and "\\" not in name and "\0" not in name


def listing(base):
    files = {}
    if not os.path.isdir(base):
        return files
    for top, dirs, names in os.walk(base):
        dirs[:] = sorted(d for d in dirs if not d.startswith("."))
        for name in names:
            if name.startswith("."):
                continue
            path = os.path.join(top, name)
            info = os.lstat(path)
            if not stat.S_ISREG(info.st_mode):
                continue
            rel = os.path.relpath(path, base).replace(os.sep, "/")
            with open(path, "rb") as f:
                files[rel] = hashlib.sha256(f.read()).hexdigest()
    return files


def read(base, names):
    out, size, more = {}, 0, []
    for name in names:
        if not safe(name):
            continue
        try:
            with open(os.path.join(base, name), "rb") as f:
                data = f.read()
        except OSError:
            continue
        if out and size + len(data) > MAX_REPLY:
            more.append(name)
            continue
        size += len(data)
        out[name] = base64.b64encode(data).decode()
    return out, more


def current(path):
    try:
        with open(path, "rb") as f:
            return hashlib.sha256(f.read()).hexdigest()
    except FileNotFoundError:
        return None


def put(base, name, data):
    path = os.path.join(base, name)
    parent = os.path.dirname(path)
    os.makedirs(parent, mode=0o700, exist_ok=True)
    # Never through a link out of the folder.
    real = os.path.realpath(base)
    if os.path.commonpath([real, os.path.realpath(parent)]) != real or os.path.islink(path):
        raise LookupError("outside")
    fd, tmp = tempfile.mkstemp(dir=parent, prefix=".herdr-memory-")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            os.fchmod(fd, 0o600)
        os.replace(tmp, path)
    except BaseException:
        os.unlink(tmp)
        raise


def main():
    request = json.load(sys.stdin)
    try:
        base = folder(request)
    except LookupError:
        print(json.dumps({"error": "missing"}))
        return
    op = request["op"]
    if op == "read":
        files = listing(base)
        known = request.get("base") or {}
        wanted = [n for n, h in sorted(files.items()) if known.get(n) != h]
        data, more = read(base, wanted)
        print(json.dumps({"dir": base, "files": files, "data": data, "more": more}))
    elif op == "fetch":
        data, more = read(base, request.get("names") or [])
        print(json.dumps({"dir": base, "data": data, "more": more}))
    elif op == "write":
        raced = []
        # Only over what was read: an agent writing meanwhile wins this round.
        expect = request.get("expect") or {}
        for name, blob in sorted((request.get("write") or {}).items()):
            if not safe(name):
                continue
            path = os.path.join(base, name)
            if current(path) != expect.get(name):
                raced.append(name)
                continue
            try:
                put(base, name, base64.b64decode(blob))
            except LookupError:
                raced.append(name)
        for name in request.get("delete") or []:
            path = os.path.join(base, name)
            if not safe(name) or current(path) != expect.get(name):
                raced.append(name)
                continue
            os.unlink(path)
        print(json.dumps({"dir": base, "files": listing(base), "raced": raced}))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # A name or a traceback must never leave.
        print(json.dumps({"error": "unavailable"}))
