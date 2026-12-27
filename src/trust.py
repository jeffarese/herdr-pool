"""Run only on the Claude host with python3 -I -S. Stdout is a status word."""

import fcntl
import json
import os
import stat
import sys
import tempfile
import time


def snapshot(path):
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as f:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_nlink != 1:
            raise ValueError()
        return info, f.read()


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError()
    return result


def update(path, mirror):
    for _ in range(3):
        if os.path.islink(path):
            return "link"
        info, data = snapshot(path)
        doc = json.loads(data, object_pairs_hook=unique_object)
        projects = doc.setdefault("projects", {})
        project = projects.setdefault(mirror, {
            "allowedTools": [], "mcpContextUris": [], "mcpServers": {},
            "enabledMcpjsonServers": [], "disabledMcpjsonServers": [],
            "hasClaudeMdExternalIncludesApproved": False,
            "hasClaudeMdExternalIncludesWarningShown": False,
        })
        if project.get("hasTrustDialogAccepted") is True:
            return "already"
        project["hasTrustDialogAccepted"] = True
        fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".herdr-trust-")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                json.dump(doc, f, indent=2, allow_nan=False)
                f.flush()
                os.fchmod(fd, stat.S_IMODE(info.st_mode) & 0o777)
                os.fsync(fd)
            # Other pool calls take the directory lock. Claude itself does
            # not, so check both file identity and contents before rename.
            current, latest = snapshot(path)
            if (not os.path.samestat(info, current) or info.st_ctime_ns != current.st_ctime_ns
                    or info.st_mode != current.st_mode or latest != data):
                continue
            os.replace(tmp, path)
            tmp = None
            return "added"
        finally:
            if tmp is not None:
                os.unlink(tmp)
    return "changed"


def claude_lock(path):
    """Claude Code's own lock on the file, a folder next to it. It counts as
    abandoned after 10 seconds, as Claude Code itself counts it."""
    lock = path + ".lock"
    end = time.monotonic() + 3
    while True:
        try:
            os.mkdir(lock)
            return lock
        except FileExistsError:
            try:
                if time.time() - os.stat(lock).st_mtime > 10:
                    os.rmdir(lock)
                    continue
            except OSError:
                pass
            if time.monotonic() > end:
                return None
            time.sleep(0.02)


def trust(root, key):
    mirror = os.path.realpath(os.path.join(os.path.expanduser(root), "repos", key + ".git"))
    if not os.path.isdir(mirror):
        return "missing"
    directory = os.environ.get("CLAUDE_CONFIG_DIR") or os.environ["HOME"]
    path = os.path.join(directory, ".claude.json")
    if not os.path.lexists(path):
        return "none"
    # Lock a stable inode across replacement, without leaving a lock file.
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        if os.path.islink(path):
            return "link"
        lock = claude_lock(path)
        if lock is None:
            return "changed"
        try:
            return update(path, mirror)
        finally:
            os.rmdir(lock)
    finally:
        os.close(fd)


if __name__ == "__main__":
    try:
        print(trust(*sys.argv[1:]))
    except Exception:
        # A filename, parser traceback or partial document must never leave.
        print("unavailable")
