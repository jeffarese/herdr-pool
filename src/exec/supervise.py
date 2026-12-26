"""Short-lived helper process. Run under python3 -I -S with a clean environment.

Only the terminal owns a child. Other calls can renew this operation, read
two byte ranges or request cancellation. They never accept process IDs.
"""
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import time

CHUNK = 512 * 1024
EXPIRE = 35
FILES = ("heartbeat", "started", "out", "err", "stop", "result.new", "result")
stopping = False


def stop(signum, frame):
    global stopping
    stopping = True


def directory(path):
    info = os.lstat(path)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        raise ValueError()


def open_file(name, write=False):
    flags = (os.O_WRONLY | os.O_CREAT | os.O_EXCL) if write else os.O_RDONLY
    fd = os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
        os.close(fd)
        raise ValueError()
    return os.fdopen(fd, "wb" if write else "rb")


def cleanup(path):
    for name in FILES:
        try:
            os.unlink(name)
        except FileNotFoundError:
            pass
    os.rmdir(path)


def workdir(root, key, slot, relative, program):
    if not slot.isdigit() or "/" in key or key in ("", ".", ".."):
        raise ValueError()
    tree = os.path.join(root, "trees", key, slot)
    directory(tree)
    tree = os.path.realpath(tree)
    cwd = os.path.realpath(os.path.join(tree, relative))
    if os.path.commonpath([tree, cwd]) != tree or not os.path.isdir(cwd):
        raise ValueError()
    if "/" in program and not os.path.isabs(program):
        tool = os.path.realpath(os.path.join(cwd, program))
        if os.path.commonpath([tree, tool]) != tree:
            raise ValueError()
    else:
        tool = shutil.which(program)
    if not tool or not os.path.isfile(tool) or not os.access(tool, os.X_OK):
        raise FileNotFoundError()
    return cwd


def read_streams(out, err, cancel):
    if cancel and not os.path.lexists("stop"):
        with open_file("stop", True):
            pass
    if not cancel:
        os.utime("heartbeat", follow_symlinks=False)
    status = None
    if os.path.lexists("result"):
        with open_file("result") as f:
            status = json.loads(f.read(256))
    blocks = []
    sizes = []
    for name, offset in (("out", out), ("err", err)):
        with open_file(name) as f:
            size = os.fstat(f.fileno()).st_size
            if not 0 <= offset <= size:
                raise ValueError()
            f.seek(offset)
            blocks.append(f.read(min(CHUNK, size - offset)))
            sizes.append(size)
    # One length-prefixed pair, including zero-length and binary blocks.
    header = dict(sizes=sizes, count=[len(b) for b in blocks], status=status)
    sys.stdout.buffer.write(json.dumps(header).encode("ascii") + b"\n")
    for block in blocks:
        sys.stdout.buffer.write(block)


def run(path, root, args):
    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, stop)
    with open_file("started", True):
        pass
    stamp = os.lstat("heartbeat")
    # A late terminal start must not buy another full renewal period.
    # Both timestamps are on this machine. Use the monotonic clock once
    # the child starts, so wall clock changes cannot extend its lifetime.
    remaining = EXPIRE - max(0, time.time() - stamp.st_mtime)
    deadline = time.monotonic() + remaining
    if remaining <= 0 or stopping or os.path.lexists("stop"):
        return "cancelled", 125
    with open_file("out") as out, open_file("err") as err:
        # Match the write descriptors to these files. The child
        # only inherits its own write descriptors and an empty stdin.
        cwd = workdir(root, *args[:4])
        writers = []
        try:
            for name, source in [("out", out), ("err", err)]:
                fd = os.open(name, os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                writers.append(fd)
                if not os.path.samestat(os.fstat(fd), os.fstat(source.fileno())):
                    raise ValueError()
            env = {k: os.environ[k] for k in ("PATH", "HOME")}
            try:
                child = subprocess.Popen(args[3:], cwd=cwd, stdin=subprocess.DEVNULL, env=env,
                                         stdout=writers[0], stderr=writers[1], start_new_session=True)
            except PermissionError:
                return "denied", 126
            except FileNotFoundError:
                return "missing", 127
        finally:
            for fd in writers:
                os.close(fd)
        try:
            while True:
                expired = time.monotonic() >= deadline
                if expired or stopping or os.path.lexists("stop"):
                    break
                newer = os.lstat("heartbeat")
                if newer.st_mtime_ns != stamp.st_mtime_ns:
                    stamp = newer
                    deadline = time.monotonic() + EXPIRE
                try:
                    code = child.wait(timeout=0.2)
                except subprocess.TimeoutExpired:
                    continue
                return ("exit", code) if code >= 0 else ("signal", -code)
        finally:
            if child.returncode is None:
                # The unreaped leader pins this process group even if it
                # exits on TERM while a descendant ignores the signal.
                for sig in (signal.SIGTERM, signal.SIGKILL):
                    try:
                        os.killpg(child.pid, sig)
                    except (ProcessLookupError, PermissionError):
                        # Darwin can return EPERM when the only remaining
                        # member is a zombie. The signal is never proof of
                        # exit. Reap the actual child before returning.
                        break
                    if sig == signal.SIGTERM:
                        time.sleep(0.5)
                child.wait()
    if expired:
        cleanup(path)
    return "cancelled", 125


def main():
    mode, root, op, *args = sys.argv[1:]
    if len(op) != 32 or not all(c in "0123456789abcdef" for c in op):
        raise ValueError()
    os.umask(0o077)
    if root == "~" or root.startswith("~/"):
        root = os.environ["HOME"] + root[1:]
    if not os.path.isabs(root):
        raise ValueError()
    tmp = os.path.join(root, "tmp")
    path = os.path.join(tmp, "check-" + op)
    if mode == "stage":
        workdir(root, *args)
        os.makedirs(tmp, mode=0o700, exist_ok=True)
        directory(tmp)
        os.mkdir(path, 0o700)
    elif mode == "clean" and not os.path.lexists(path):
        return 0
    directory(tmp)
    directory(path)
    os.chdir(path)
    if mode == "stage":
        for name in ("out", "err", "heartbeat"):
            with open_file(name, True):
                pass
        print("ready")
    elif mode == "read":
        read_streams(int(args[0]), int(args[1]), args[2] == "cancel")
    elif mode == "clean":
        cleanup(path)
    elif mode == "run":
        kind, code = run(path, root, args)
        if os.path.exists("started"):
            with open_file("result.new", True) as f:
                f.write(json.dumps({kind: code}).encode("ascii"))
            os.replace("result.new", "result")
        if kind == "signal":
            if code not in (signal.SIGKILL, signal.SIGSTOP):
                signal.signal(code, signal.SIG_DFL)
            os.kill(os.getpid(), code)
        return code
    else:
        raise ValueError()
    return 0


try:
    sys.exit(main())
except Exception:
    # No paths, argv, diagnostics or installation details in terminal logs.
    sys.exit(125)
