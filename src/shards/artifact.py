"""Create an isolated shard output directory or return one verified regular file."""
import hashlib
import os
import stat
import sys



def read_file(fd, maximum):
    with os.fdopen(fd, "rb") as stream:
        before = os.fstat(fd)
        if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1 or before.st_size > int(maximum):
            sys.exit(1)
        data = stream.read(int(maximum) + 1)
        after = os.fstat(fd)
        if before.st_size != len(data) or before.st_ctime_ns != after.st_ctime_ns or after.st_nlink != 1:
            sys.exit(1)
    return data


def windows_artifact(path):
    # Hold the entire path without delete sharing. A replaced directory,
    # junction or file must never redirect an artifact read.
    import ctypes
    from ctypes import wintypes as w
    from contextlib import ExitStack
    import msvcrt
    from pathlib import Path
    import re

    api = ctypes.WinDLL("kernel32", use_last_error=True)
    create = api.CreateFileW
    create.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE]
    create.restype = w.HANDLE
    api.CloseHandle.argtypes = [w.HANDLE]
    get_info = api.GetFileInformationByHandle
    get_info.argtypes = [w.HANDLE, w.LPVOID]

    def acquire(target, directory):
        # OPEN_EXISTING, OPEN_REPARSE_POINT, BACKUP_SEMANTICS for directories
        handle = create(str(target), 0x80 if directory else 0x80000000,
                        3 if directory else 1, None, 3,
                        0x00200000 | (0x02000000 if directory else 0), None)
        if handle == w.HANDLE(-1).value:
            raise ctypes.WinError(ctypes.get_last_error())
        # BY_HANDLE_FILE_INFORMATION consists of 13 DWORDs including
        # attributes, the volume serial number, link count and file index.
        info = (w.DWORD * 13)()
        if (not get_info(handle, info) or info[0] & 0x400 or bool(info[0] & 0x10) != directory
                or (not directory and info[10] != 1)):
            api.CloseHandle(handle)
            sys.exit(1)
        return handle, f"{info[7]}:{(info[11] << 32) | info[12]}"

    target = Path(path)
    if not re.fullmatch(r"[a-zA-Z]:", target.drive) or not target.is_absolute() or ".." in target.parts:
        sys.exit(1)
    if not re.fullmatch(r"\.hp-artifacts-[0-9a-f]{32}", target.name):
        sys.exit(1)
    with ExitStack() as stack:
        for folder in reversed(target.parents):
            stack.callback(api.CloseHandle, acquire(folder, True)[0])
        if len(sys.argv) == 2:
            target.mkdir(mode=0o700)
        key, identity = acquire(target, True)
        stack.callback(api.CloseHandle, key)
        if len(sys.argv) == 2:
            sys.stdout.write(identity)
            sys.exit(0)
        expected, name, maximum = sys.argv[2:]
        if (identity != expected or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,119}", name)
                or name.endswith(".") or os.path.isreserved(name)):
            sys.exit(1)
        handle, _ = acquire(target / name, False)
        return read_file(msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY), maximum)


def posix_artifact():
    path = sys.argv[1]
    parts = path.split("/")
    if parts[0] or any(part in ("", ".", "..") for part in parts[1:]):
        sys.exit(1)
    flags = os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY
    folder = os.open("/", flags)
    for component in parts[1:-1]:
        new = os.open(component, flags, dir_fd=folder)
        os.close(folder)
        folder = new
    if len(sys.argv) == 2:
        os.mkdir(parts[-1], mode=0o700, dir_fd=folder)
    root = os.open(parts[-1], flags, dir_fd=folder)
    info = os.fstat(root)
    identity = f"{info.st_dev}:{info.st_ino}"
    if len(sys.argv) == 2:
        sys.stdout.write(identity)
        sys.exit(0)

    expected, name, maximum = sys.argv[2:]
    if identity != expected or "/" in name or name.startswith("."):
        sys.exit(1)
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=root)
    return read_file(fd, maximum)


data = windows_artifact(sys.argv[1]) if os.name == "nt" else posix_artifact()
# Wire format uses the same Git blob identity as the pool snapshot.
digest = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
sys.stdout.buffer.write(digest.encode("ascii") + b"\n" + data)
