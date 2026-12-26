"""Embedded fallback for a target with hc and Python 3 but no current pool.

Run in isolated mode inside the mirror. No imports from the checkout, no
settings on stdin or stdout. Match the native helper's exit codes and lock.
"""
import fcntl
from decimal import Decimal
import errno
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


def plain_access(fd):
    # Match the native helper. An ACL can override even 0600 mode bits.
    if sys.platform == "linux":
        try:
            return not os.listxattr(fd)
        except (AttributeError, OSError, TypeError, NotImplementedError):
            return False
    if sys.platform != "darwin":
        return False
    try:
        import ctypes
        libc = ctypes.CDLL(None, use_errno=True)
        libc.acl_get_fd.argtypes = [ctypes.c_int]
        libc.acl_get_fd.restype = ctypes.c_void_p
        libc.acl_free.argtypes = [ctypes.c_void_p]
        ctypes.set_errno(0)
        acl = libc.acl_get_fd(fd)
        if not acl:
            return ctypes.get_errno() == errno.ENOENT
        libc.acl_free(acl)
    except (ImportError, AttributeError, OSError):
        pass
    return False


def access(fd):
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode):
        raise OSError
    owners = (info.st_uid, info.st_gid) if plain_access(fd) else None
    return info, owners


def read(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), "rb") as f:
        info, owners = access(f.fileno())
        return (info.st_dev, info.st_ino, info.st_mode, owners), f.read()


def update():
    selected = os.environ.get("CLAUDE_CONFIG_DIR") or os.environ["HOME"]
    directory = os.path.realpath(selected)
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
    _, _, mode, owners = identity
    if owners is None or not mode & 0o222:
        return 35
    lock = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fd, temp = tempfile.mkstemp(dir=directory, prefix=".herdr-pool-")
        try:
            with os.fdopen(fd, "wb") as out:
                # Check for inherited grants and a different default group
                # before the empty file receives any settings.
                new, new_owners = access(fd)
                if new.st_mode & 0o077 or new_owners != owners:
                    return 35
                out.write(changed)
                out.flush()
                os.fsync(fd)
                os.close(os.open(path, os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK))
                if read(path) != (identity, original):
                    return 35
                os.fchmod(fd, stat.S_IMODE(mode))
                new, new_owners = access(fd)
                if new.st_mode != mode or new_owners != owners or not os.path.samestat(new, os.lstat(temp)):
                    return 35
                if os.path.realpath(selected) != directory or not os.path.samestat(os.fstat(lock), os.stat(selected)):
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
