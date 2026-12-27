"""Create an isolated shard output directory or return one verified regular file."""
import hashlib
import os
import stat
import sys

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
with os.fdopen(fd, "rb") as stream:
    before = os.fstat(fd)
    if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1 or before.st_size > int(maximum):
        sys.exit(1)
    data = stream.read(int(maximum) + 1)
    after = os.fstat(fd)
    if before.st_size != len(data) or before.st_ctime_ns != after.st_ctime_ns or after.st_nlink != 1:
        sys.exit(1)
# Wire format uses the same Git blob identity as the pool snapshot.
digest = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
sys.stdout.buffer.write(digest.encode("ascii") + b"\n" + data)
