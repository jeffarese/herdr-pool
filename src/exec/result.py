"""Inspect a leased helper tree under python3 -I -S, before and after a check.

Only the command's final file contents travel. The real index, commit
metadata, ignored caches and the helper's working environment stay here.
"""
import json
import os
import stat
import subprocess
import sys
import tempfile


def git(*args, **kwargs):
    return subprocess.check_output(["git", *args], stderr=subprocess.DEVNULL, **kwargs).rstrip(b"\n")


def safe(path):
    if (not path or "\\" in path or any(ord(c) < 32 or ord(c) == 127 for c in path)
            or any(c.lower() in ("", ".", "..", ".git", ".herdr-pool") for c in path.split("/"))):
        raise ValueError()


def regular(path):
    """Open one regular, unlinked-to file without following any component."""
    safe(path)
    parts = path.split("/")
    parent = os.open(".", os.O_DIRECTORY | os.O_RDONLY)
    try:
        for name in parts[:-1]:
            child = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
        fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    except FileNotFoundError:
        return None
    except OSError:
        raise ValueError()
    finally:
        os.close(parent)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.getuid():
        os.close(fd)
        raise ValueError()
    return os.fdopen(fd, "rb")


def fingerprint(path, write=False):
    f = regular(path)
    if f is None:
        return ""
    with f:
        info = os.fstat(f.fileno())
        mode = "100755" if info.st_mode & 0o100 else "100644"
        options = ["-w"] if write else []
        oid = git("hash-object", *options, "--stdin", stdin=f).decode("ascii")
        # A deterministic build can rewrite the same bytes in a warm
        # tree. It still produced an output the agent may be missing.
        return mode + ":" + oid + ":" + str(info.st_ctime_ns)


def validate_index(base):
    raw = git("diff", "--cached", "--no-ext-diff", "--no-abbrev", "--no-renames", "--raw", "-z", base)
    parts = raw.split(b"\0")
    for row, name in zip(parts[::2], parts[1::2]):
        old, new, _, _, _ = row[1:].split()
        if old not in MODES or new not in MODES:
            raise ValueError()
        path = name.decode("utf-8")
        safe(path)
        # Check the final path as well as the Git mode. Git can otherwise
        # represent a hard link, a pipe or a changed ancestor as plain data.
        f = regular(path)
        if f is not None:
            f.close()
        if (f is None) != (new == b"000000"):
            raise ValueError()


def paths(*args):
    return {p.decode("utf-8") for p in git("ls-files", "-z", *args).split(b"\0") if p}


def names(paths):
    return b"".join(p.encode() + b"\0" for p in paths)


def snapshot(base, before, tmp):
    with tempfile.TemporaryDirectory(dir=tmp) as path:
        # Start from dispatch, not from whatever the check staged or
        # committed. In particular, git add -f cannot grant output access.
        os.environ["GIT_INDEX_FILE"] = os.path.join(path, "index")
        git("read-tree", base)
        changed = paths("--modified")
        # Never stage an ignored product through Git's source path. Check
        # declared files independently against the warm tree below.
        added = paths("--others", "--exclude-standard").difference(before)
        # A check may edit .gitignore. Re-evaluate newly visible files
        # under the original ignore rules before reading their contents.
        if added and any(os.path.basename(p) == ".gitignore" for p in changed | added):
            old = os.path.join(path, "old")
            os.mkdir(old)
            listing = git("ls-tree", "-r", "-z", base)
            for record in listing.split(b"\0"):
                if not record:
                    continue
                meta, name = record.split(b"\t", 1)
                if name.split(b"/")[-1] != b".gitignore" or not meta.startswith(b"100"):
                    continue
                name = name.decode("utf-8")
                safe(name)
                dest = os.path.join(old, name)
                os.makedirs(os.path.dirname(dest), exist_ok=True)
                with open(dest, "xb") as f:
                    subprocess.check_call(["git", "cat-file", "blob", meta.split()[-1]], stdout=f)
            gitdir = git("rev-parse", "--absolute-git-dir").decode()
            result = subprocess.run(["git", "-C", old, "--git-dir", gitdir, "--work-tree", old,
                                     "check-ignore", "--no-index", "--stdin", "-z"],
                                    input=names(added), stdout=subprocess.PIPE)
            if result.returncode not in (0, 1):
                raise ValueError()
            added.difference_update(p.decode("utf-8") for p in result.stdout.split(b"\0"))
        sources = changed | added
        for name in sources:
            f = regular(name)
            if f is not None:
                f.close()
            elif name in added:
                raise ValueError()
        if sources:
            git("update-index", "--add", "--remove", "-z", "--stdin", input=names(sources))
        for name, previous in before.items():
            current = fingerprint(name, True)
            if current and current != previous:
                mode, oid, _ = current.split(":")
                git("update-index", "--add", "--cacheinfo", mode, oid, name)
        validate_index(base)
        return git("write-tree").decode("ascii")


MODES = (b"000000", b"100644", b"100755")


def main():
    mode, root, key, slot, job, base, raw = sys.argv[1:]
    os.umask(0o077)
    before = json.loads(raw)
    if not os.path.isabs(root) or not slot.isdigit() or not job.startswith("check-"):
        raise ValueError()
    tmp = os.path.join(root, "tmp")
    tree = os.path.join(root, "trees", key, slot)
    mirror = os.path.join(root, "repos", key + ".git")
    for d in (tmp, tree, mirror):
        if not stat.S_ISDIR(os.lstat(d).st_mode) or os.path.realpath(d) != os.path.join(os.path.realpath(root), os.path.relpath(d, root)):
            raise ValueError()
    os.chdir(tree)
    if not os.path.samefile(git("rev-parse", "--git-common-dir"), mirror):
        raise ValueError()
    if git("rev-parse", "--verify", "refs/herdr-pool/" + job).decode() != base:
        raise ValueError()
    if mode == "before":
        return {name: fingerprint(name) for name in before}

    # Keep an immutable, helper-local tree for later recovery. The result
    # ref and dispatch ref are removed only after successful collection.
    ref = "refs/herdr-pool/result/" + job
    try:
        result = git("rev-parse", "--verify", "--quiet", ref).decode()
    except subprocess.CalledProcessError:
        result = snapshot(base, before, tmp)
        if result == git("rev-parse", base + "^{tree}").decode():
            return {}
        git("update-ref", ref, result, "")
    # Use a binary patch, independent of the host's object store. Even a
    # check from an uncommitted base can be rescued after its agent exits.
    with tempfile.NamedTemporaryFile(dir=tmp) as f:
        subprocess.check_call(["git", "diff", "--binary", "--full-index", "--no-renames",
                               "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/",
                               "--dst-prefix=b/", base, result], stdout=f, stderr=subprocess.DEVNULL)
        size = os.fstat(f.fileno()).st_size
        f.seek(0)
        digest = git("hash-object", "--stdin", stdin=f).decode()
        # A previous download can have lost the connection before cleanup.
        # Replace just this operation's disposable transfer file.
        dest = os.path.join(tmp, "result-" + job + ".patch")
        try:
            os.unlink(dest)
        except FileNotFoundError:
            pass
        os.link(f.name, dest)
    return dict(tree=result, size=size, digest=digest)


try:
    print(json.dumps(main()))
except ValueError:
    print('{"unsafe":true}')
except Exception:
    # Do not echo paths or arbitrary Git diagnostics across the connection.
    sys.exit(1)
