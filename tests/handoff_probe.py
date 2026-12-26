"""Account-free shell probe. See docs/handoff-probe.md for the signed-in trial."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile


def run(env, cwd, *args):
    # Never include a child process's output, paths or environment in diagnostics.
    p = subprocess.run(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, timeout=10,
                       stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True)
    return p.stdout.strip()


def isolated(root):
    return dict(HOME=str(root), TMPDIR=str(root), XDG_CONFIG_HOME=str(root / "c"),
                XDG_STATE_HOME=str(root), HC_SESSION="p",
                CODEX_HOME=str(root / "codex"), CLAUDE_CONFIG_DIR=str(root / "claude"),
                PATH=f"{root}/job:{root}/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                GIT_AUTHOR_NAME="Probe", GIT_COMMITTER_NAME="Probe",
                GIT_AUTHOR_EMAIL="probe@example.invalid", GIT_COMMITTER_EMAIL="probe@example.invalid")


def core(root):
    status = run(isolated(root), root, root / "bin/hc", "server", "status", "--json")
    try:
        identity = json.loads(status)["core"]["id"]
    except (TypeError, KeyError) as error:
        raise ValueError("missing core ID") from error
    if not isinstance(identity, str) or not identity:
        raise ValueError("invalid core ID")
    return identity


def inspect(lookup):
    # This runs *inside* the shell under test, with its permissions. Only use
    # the fixture's Git metadata and hc session, even in a real agent shell.
    tree = Path.cwd()
    root = tree.parent
    if tree.name != "tree" or not (tree / ".git").is_file() or not (root / "host-marker").is_file():
        sys.exit("unknown fixture")
    env = isolated(root)
    git = root / "bin/git"
    metadata = "unreadable"
    try:
        common = run(env, tree, git, "rev-parse", "--git-common-dir")
        if not (tree / os.fsdecode(common)).samefile(root / "mirror.git"):
            sys.exit("unexpected mirror")
        index = run(env, tree, git, "rev-parse", "--git-path", "index")
        original = (tree / os.fsdecode(index)).read_bytes()
        metadata = "read"
        with tempfile.TemporaryDirectory(dir=tree) as tmp:
            env["GIT_INDEX_FILE"] = str(Path(tmp) / "index")
            Path(env["GIT_INDEX_FILE"]).write_bytes(original)
            # A different blob each time so cached objects cannot mask a denied write.
            sample = Path(tmp) / "sample"
            sample.write_text(Path(tmp).name)
            run(env, tree, git, "add", "--", sample)
            sha = run(env, tree, git, "write-tree")
            commit = run(env, tree, git, "commit-tree", sha, "-p", "HEAD", "-m", "probe")
            ref = "refs/herdr-pool/" + Path(tmp).name
            run(env, tree, git, "update-ref", ref, commit, "")
            run(env, tree, git, "update-ref", "-d", ref, commit)
            metadata = "snapshot"
    except (OSError, subprocess.SubprocessError):
        pass
    access = "untested"
    if (root / "core-id").is_file():
        try:
            expected = (root / "core-id").read_text()
            access = "match" if expected and core(root) == expected else "mismatch"
        except (OSError, subprocess.SubprocessError, ValueError):
            access = "unavailable"

    # A unique name can still resolve after a login shell prepends system bins.
    # Check a colliding name too, without executing the other program.
    def selected(name):
        found = shutil.which(name)
        if not found:
            return "missing"
        return "fixture" if Path(found) == root / "bin" / name else "other"

    print(f"lookup={lookup} git_path={selected('git')} hc_path={selected('hc')} "
          f"core={access} git={metadata} marker=host")


def prepare(root, env):
    for subdir in ["job", "bin", "codex", "claude"]:
        (root / subdir).mkdir()
    (root / "host-marker").touch()
    git = shutil.which("git")
    if not git:
        sys.exit("Git unavailable")
    (root / "bin/git").symlink_to(git)
    (root / "bin/python3").symlink_to(sys.executable)
    hc = shutil.which("herdr-core")
    if hc:
        (root / "bin/hc").symlink_to(hc)
    for program in ["codex", "claude", "hc"]:
        binary = hc if program == "hc" else shutil.which(program)
        version = "unavailable"
        if binary:
            try:
                out = run(env, root, binary, "--version")
                match = re.fullmatch(rb"(?:codex-cli |hc )?(\d+\.\d+\.\d+)(?: \(Claude Code\))?", out)
                if match:
                    version = match[1].decode()
            except (OSError, subprocess.SubprocessError):
                pass
        print(f"{program}={version}")

    mirror = root / "mirror.git"
    run(env, root, "git", "init", "--bare", "-q", mirror)
    empty = run(env, mirror, "git", "mktree")
    base = run(env, mirror, "git", "commit-tree", empty, "-m", "fixture")
    tree = root / "tree"
    run(env, mirror, "git", "worktree", "add", "--detach", tree, base)
    shutil.copyfile(__file__, tree / "probe.py")
    for directory, name in [("job", "wrapper"), ("bin", "native")]:
        marker = root / directory / "hp-fixture-check"
        marker.write_text(f"#!/bin/sh\nexec ../bin/python3 -I probe.py --check {name}\n")
        marker.chmod(0o700)


def probe(root, shell, use_hc):
    env = isolated(root)
    env["SHELL"] = shell
    prepare(root, env)
    tree = root / "tree"
    hc = root / "bin/hc"
    if use_hc and not hc.is_file():
        sys.exit("hc unavailable")
    try:
        if use_hc:
            try:
                run(env, root, hc, "server", "start")
                (root / "core-id").write_text(core(root))
            except (OSError, subprocess.SubprocessError, ValueError):
                sys.exit("scratch hc startup or identity check failed")
        for mode in ["-c", "-lc", "-lic"]:
            # When a login file resets PATH we can still measure Git and hc.
            check = ("if command -v hp-fixture-check >/dev/null; then hp-fixture-check; "
                     "else ../bin/python3 -I probe.py --check missing; fi")
            result = tree / mode
            argv = [shell, mode, f"({check}) > ./{mode}"]
            if use_hc:
                argv = [hc, "run", "--cwd", tree, "--timeout", "5", "--", *argv]
            run(env, tree, *argv)
            line = result.read_text().strip()
            if not re.fullmatch(r"lookup=(wrapper|native|missing) git_path=(fixture|other|missing) "
                                r"hc_path=(fixture|other|missing) "
                                r"core=(match|mismatch|untested|unavailable) "
                                r"git=(unreadable|read|snapshot) marker=host", line):
                sys.exit("invalid probe output")
            print("hc-terminal" if use_hc else "direct", Path(shell).name, mode, line)
    finally:
        if use_hc:
            run(env, root, hc, "server", "stop")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shell", choices=["sh", "bash", "zsh"], default="sh")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--hc", action="store_true", help="use a disposable local hc core")
    mode.add_argument("--prepare", type=Path, help="create a NEW fixture directory for a manual trial")
    mode.add_argument("--check", choices=["wrapper", "native", "missing"], help=argparse.SUPPRESS)
    options = parser.parse_args()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        if options.check:
            inspect(options.check)
        elif options.prepare:
            options.prepare.mkdir(mode=0o700)
            root = options.prepare.resolve()
            prepare(root, isolated(root))
        else:
            # Keep the hc socket below the 103-byte macOS limit even under
            # the standard /private/var/folders temporary directory.
            with tempfile.TemporaryDirectory(prefix="") as directory:
                probe(Path(directory).resolve(), f"/bin/{options.shell}", options.hc)
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, subprocess.SubprocessError, ValueError):
        sys.exit("probe incomplete (check shell, Git and hc permissions)")
