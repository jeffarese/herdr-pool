"""Run on an agent host with python3 -I -S. Stdin is the coordinator's files,
stdout a JSON count of what happened. Never prints a name or any content."""

import base64
import fcntl
import hashlib
import json
import os
import sys
import tempfile
import time


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except (FileNotFoundError, NotADirectoryError):
        return None


def write(path, data, mode):
    folder = os.path.dirname(path)
    os.makedirs(folder, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=folder, prefix=".herdr-mirror-")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            os.fchmod(fd, mode)
        os.replace(tmp, path)
    except BaseException:
        os.unlink(tmp)
        raise


def links(home, name):
    """The first link on the way to the file, below the home folder."""
    path = home
    for part in name.split("/"):
        path = os.path.join(path, part)
        if os.path.islink(path):
            return path
    return None


def mirror(home, state, request):
    record_file = os.path.join(state, "mirror.json")
    record = json.loads(read(record_file) or b"{}")
    count = dict(wrote=0, saved=0, linked=0, removed=0)
    stamp = time.strftime("%Y%m%d-%H%M%S")

    def save(path):
        # Moved, not copied: a link or a folder in the way goes too.
        target = os.path.join(state, "mirror-saved", stamp, os.path.relpath(path, home))
        while os.path.lexists(target):
            target += "~"
        os.makedirs(os.path.dirname(target), exist_ok=True)
        os.rename(path, target)
        count["saved"] += 1

    who, wanted = request["who"], set()
    for item in request["files"]:
        name, data = item["path"], base64.b64decode(item["data"])
        parts = name.split("/")
        if name.startswith("/") or any(p in ("", ".", "..") for p in parts):
            raise ValueError()
        path = os.path.join(home, name)
        link = links(home, name)
        if link and os.path.exists(link):
            # This computer keeps it somewhere else, such as its dotfiles.
            count["linked"] += 1
            continue
        if link:
            save(link)
        wanted.add(name)
        known = record.get(name, {})
        if os.path.isdir(path):
            save(path)
        folder = os.path.dirname(path)
        while folder != home:
            if os.path.isfile(folder):
                save(folder)
            folder = os.path.dirname(folder)
        current, mode = read(path), 0o700 if item["exec"] else 0o600
        if current != data:
            if current is not None and digest(current) != known.get("sha"):
                save(path)
            write(path, data, mode)
            count["wrote"] += 1
        elif bool(os.stat(path).st_mode & 0o100) != item["exec"]:
            os.chmod(path, mode)
        # A file that was the same already may be the host's own: it stays
        # when the list drops it.
        ours = current != data or known.get("ours", False)
        record[name] = {"sha": digest(data), "ours": ours, "by": sorted({who, *known.get("by", [])})}

    for name in [n for n, k in record.items() if who in k["by"] and n not in wanted]:
        record[name]["by"].remove(who)
        if record[name]["by"]:
            continue
        path, last = os.path.join(home, name), record.pop(name)
        current = None if links(home, name) or os.path.isdir(path) else read(path)
        if current is None or not last.get("ours") or digest(current) != last["sha"]:
            continue
        os.unlink(path)
        count["removed"] += 1
        folder = os.path.dirname(path)
        # Only folders below a top one, such as ~/.claude/skills/x.
        while folder != home and os.path.dirname(folder) != home and not os.listdir(folder):
            os.rmdir(folder)
            folder = os.path.dirname(folder)

    write(record_file, json.dumps(record, indent=1).encode(), 0o600)
    return count


def main():
    home = os.path.realpath(os.environ["HOME"])
    base = os.environ.get("XDG_STATE_HOME") or os.path.join(home, ".local/state")
    state = os.path.join(base, "herdr-pool")
    os.makedirs(state, exist_ok=True)
    request = json.load(sys.stdin)
    with open(os.path.join(state, "mirror.lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        print(json.dumps(mirror(home, state, request)))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # A name or a line of a personal file must never leave in an error.
        print("failed")
        sys.exit(1)
