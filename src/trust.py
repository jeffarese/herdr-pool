"""Embedded fallback for a target with hc and Python 3 but no current pool.

Run in isolated mode inside the mirror. No imports from the checkout, no
settings on stdin or stdout. Match the native helper's exit codes and lock.
"""
import fcntl
from decimal import Decimal
import json
import os
import stat
import sys
import tempfile


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def read(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), "rb") as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise OSError
        return (info.st_dev, info.st_ino, info.st_mode), f.read()


def update():
    directory = os.path.realpath(os.environ.get("CLAUDE_CONFIG_DIR") or os.environ["HOME"])
    path = os.path.join(directory, ".claude.json")
    mirror = os.getcwd()
    identity, original = read(path)
    settings = json.loads(original.decode("utf-8"), object_pairs_hook=unique)
    # Refuse a rewrite if the standard float conversion would round a
    # number in unrelated settings. Integers already keep full precision.
    exact = json.loads(original, parse_float=Decimal)
    if exact != json.loads(json.dumps(settings, allow_nan=False), parse_float=Decimal):
        return 34
    projects = settings.setdefault("projects", {})
    project = projects.setdefault(mirror, {
        "allowedTools": [], "mcpContextUris": [], "mcpServers": {},
        "enabledMcpjsonServers": [], "disabledMcpjsonServers": [],
        "hasClaudeMdExternalIncludesApproved": False,
        "hasClaudeMdExternalIncludesWarningShown": False,
    })
    if project.get("hasTrustDialogAccepted") is True:
        return 21
    if project.get("hasTrustDialogAccepted", False) is not False:
        return 34
    project["hasTrustDialogAccepted"] = True
    changed = json.dumps(settings, indent=2, allow_nan=False).encode("ascii")
    if not identity[2] & 0o222:
        return 35
    lock = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fd, temp = tempfile.mkstemp(dir=directory, prefix=".herdr-pool-")
        try:
            with os.fdopen(fd, "wb") as out:
                out.write(changed)
                out.flush()
                os.fchmod(fd, stat.S_IMODE(identity[2]))
                os.fsync(fd)
            os.close(os.open(path, os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK))
            if read(path) != (identity, original):
                return 35
            os.replace(temp, path)
            temp = None
        finally:
            if temp is not None:
                os.unlink(temp)
    finally:
        os.close(lock)
    return 20


if __name__ == "__main__" and sys.argv == ["-c"]:
    try:
        raise SystemExit(update())
    except OSError:
        raise SystemExit(35)
    except (ValueError, AttributeError, RecursionError):
        raise SystemExit(34)
