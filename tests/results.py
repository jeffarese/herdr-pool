"""Return real Git and artifact changes through the three-core exec fixture."""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("check", Path(__file__).with_name("exec.py"))
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)
pool, launch, start, finish, idle = check.pool, check.launch, check.start, check.finish, check.idle
RULES = ".herdr-pool.shared.toml"
OUTPUT = "dist/parser [1].bin"
BUILD = """import os
os.makedirs('dist', exist_ok=True)
open('src.txt','a').write('formatter fix\\n')
open('dist/parser [1].bin','wb').write(os.urandom(8_500_000))
os.chmod('dist/parser [1].bin', 0o755)
open('dist/ignored','w').write('cache')
"""


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root, env=pool.env)


def index(root):
    path = git(root, "rev-parse", "--path-format=absolute", "--git-path", "index")
    return Path(os.fsdecode(path.strip())).read_bytes()


def declare(*names):
    with (pool.repo / ".gitignore").open("a") as out:
        out.write("dist/\n")
    (pool.repo / RULES).write_text("outputs = " + repr(list(names)) + "\n")


def refs(host):
    mirror = host.build / "repos" / (host.key + ".git")
    return git(mirror, "for-each-ref", "--format=%(refname)", "refs/herdr-pool/")


def recovered(host, op):
    msg = pool.cli("results", op, tree=True)
    assert "Saved patch" in msg, msg
    patch = pool.root / "results" / (op + ".patch")
    before = patch.stat()
    assert before.st_mode & 0o777 == 0o600
    assert "Already saved" in pool.cli("results", op, tree=True)
    assert patch.stat().st_ino == before.st_ino and not refs(host)
    idle(host)
    return patch


def roundtrip(host):
    declare(OUTPUT)
    old = pool.repo / ".herdr-pool.toml"
    old.write_text('setup = "true"\nsetup_when = ["deps.lock"]\ntest = "suite {shard} {total}"\n')
    laptop = (index(pool.repo), old.read_bytes())
    launch(host, "--no-setup")
    root = host.agent
    (root / "src.txt").write_text("staged\n")
    git(root, "add", "src.txt")
    (root / "src.txt").write_text("dirty\n")
    (root / "notes").write_text("untracked\n")
    (root / "dist").mkdir()
    (root / OUTPUT).write_bytes(b"old artifact")
    original_index = index(root)
    program = BUILD + """
os.remove('deps.lock')
open('new file','wb').write(b'new\\0source')
open('notes','a').write('fixed\\n')
raise SystemExit(13)
"""
    out, err = finish(start(host, "python3", "-c", program), 13)
    assert not out and err == b"herdr-pool: check on workhorse exited with code 13\n", err
    assert len(check.checks()) == 1, check.entries(host)
    assert index(root) == original_index and git(root, "show", ":src.txt") == b"staged\n"
    assert (root / "src.txt").read_text() == "dirty\nformatter fix\n"
    assert (root / "notes").read_text() == "untracked\nfixed\n"
    assert (root / "new file").read_bytes() == b"new\0source" and not (root / "deps.lock").exists()
    assert not (root / "dist/ignored").exists() and os.access(root / OUTPUT, os.X_OK)
    product = (host.trees / "1" / OUTPUT).read_bytes()
    assert len(product) == 8_500_000 and (root / OUTPUT).read_bytes() == product
    assert pool.snapshot()["ranges"][1][0] == 6 << 20
    # Another step in the same agent tree can read the ignored binary.
    assert subprocess.check_output(["cat", OUTPUT], cwd=root, env=pool.env) == product
    op = check.entries(host)[0]["operation_id"]
    assert "Already returned" in pool.cli("results", op)
    assert (root / "src.txt").read_text().count("formatter fix") == 1 and not refs(host)
    idle(host)
    (root / "src.txt").write_text("final review\n")
    assert "pool/parser" in pool.cli("pull", "parser", tree=True)
    assert git(pool.repo, "show", "pool/parser:src.txt") == b"final review\n"
    assert git(pool.repo, "show", "pool/parser:new file") == b"new\0source"
    names = git(pool.repo, "ls-tree", "-r", "--name-only", "pool/parser").splitlines()
    assert b"deps.lock" not in names and not any(n.startswith(b"dist/") for n in names)
    assert (pool.repo / "src.txt").read_text() == "current\n"
    assert not (pool.repo / "new file").exists() and laptop == (index(pool.repo), old.read_bytes())
    print("ok  failing check returns dirty source, deletion, new binary and 8.5 MB executable once, staged index and laptop untouched")


def optional(host):
    declare(OUTPUT, ".cache/installed")
    launch(host)
    root = host.agent
    (root / "dist").mkdir()
    (root / OUTPUT).write_text("agent only\n")
    (root / ".cache/installed").write_text("host installation\n")
    # Leave ordinary ignored data plus a force-staged ignored path. Neither
    # can become a declared product simply because the helper staged it.
    child = start(host, "sh", "-ec", 'mkdir -p dist; echo cache > dist/temp; git add -f dist/temp; "$HOME/gate" 0')
    assert host.arrived[0].wait(8), finish(child)
    (root / "src.txt").write_text("newer unrelated edit\n")
    host.allow[0].set()
    assert finish(child) == (b"", b"")
    assert (root / "src.txt").read_text() == "newer unrelated edit\n"
    assert (root / OUTPUT).read_text() == "agent only\n"
    assert (root / ".cache/installed").read_text() == "host installation\n"
    assert not (root / "dist/temp").exists() and not refs(host)
    # A deterministic rebuild can produce precisely the bytes already in
    # the warm tree. The agent still needs its own copy of this new build.
    (root / ".cache/installed").unlink()
    assert finish(start(host, "sh", "-ec", "cp deps.lock .cache/installed")) == (b"", b"")
    assert (root / ".cache/installed").read_text() == "v1\n"
    # Changing the ignore rules must not also turn a previously ignored
    # cache into a source file in this result.
    program = "mkdir -p dist; echo newly-visible-cache > dist/temp; printf '.env\\n.cache/\\n' > .gitignore"
    assert finish(start(host, "sh", "-ec", program)) == (b"", b"")
    assert (root / ".gitignore").read_text() == ".env\n.cache/\n"
    assert not (root / "dist/temp").exists()
    helper = host.trees / "1"
    cache_hash = git(helper, "hash-object", "dist/temp").strip()
    assert subprocess.run(["git", "cat-file", "-e", cache_hash], cwd=helper, env=pool.env,
                          stderr=subprocess.DEVNULL).returncode != 0
    idle(host)
    print("ok  no-op check stays green during editing, absent and unchanged outputs, ignored cache and forced add stay out")


def partial(host):
    declare(OUTPUT)
    launch(host, "--no-setup")
    with pool.state() as s:
        s["partial"] = True
    original = index(host.agent)
    # A change in the helper's rules must not grant an extra artifact,
    # even when the collection happens much later on another computer.
    program = BUILD + """open('.herdr-pool.shared.toml','w').write('outputs = ["dist/ignored"]\\n')
"""
    out, err = finish(start(host, "python3", "-c", program), 1)
    assert not out and b"check passed" in err and b"interrupted" in err, err
    assert (host.agent / "src.txt").read_text() == "current\n"
    assert not (host.agent / "dist").exists() and original == index(host.agent)
    op = check.entries(host)[0]["operation_id"]
    assert op in pool.cli("results", tree=True) and b"result/check-" in refs(host)
    idle(host, 1)
    state = pool.env["HERDR_POOL_STATE"]
    try:
        pool.env["HERDR_POOL_STATE"] = str(pool.repo / "cache")
        assert "outside this checkout" in pool.cli("results", op, expected=1, tree=True)
        assert not (pool.repo / "results").exists()
    finally:
        pool.env["HERDR_POOL_STATE"] = state
    tools = pool.root / "stub"
    tools.mkdir()
    for name, body in [("uname", "echo Darwin"), ("xcode-select", "exit 1"), ("python3", 'touch "$HOME/started-stub"; exit 1')]:
        cmd = tools / name
        cmd.write_text("#!/bin/sh\n" + body + "\n")
        cmd.chmod(0o700)
    with pool.state() as s:
        s["stub"] = True
    assert "interrupted" in pool.cli("results", op, expected=1)
    assert not (pool.root / "mini/started-stub").exists() and op in pool.cli("results")
    with pool.state() as s:
        del s["stub"]
    idle(host, 1)
    # A refused save must release the recovery claim without losing the tree.
    dest = pool.root / "results"
    assert dest.is_dir() and not list(dest.iterdir())
    path = dest / (op + ".patch")
    path.write_text("newer patch")
    path.chmod(0o600)
    assert "different patch" in pool.cli("results", op, expected=1)
    assert path.read_text() == "newer patch"
    path.unlink()
    idle(host, 1)
    # Even loss of the agent's mirror doesn't invalidate the leased result.
    pool.cli("rm", "parser", "--force", "--purge", tree=True)
    assert not host.agent.exists()
    pool.cli("repos", "rm", "--on", "studio", "--force", tree=True)
    assert not (pool.root / "studio/host pool/repos" / (host.key + ".git")).exists()
    data = (host.trees / "1" / OUTPUT).read_bytes()
    (host.trees / "1/src.txt").write_text("after the first transfer\n")
    patch = recovered(host, op)
    assert patch.stat().st_size > 6 << 20
    # Inspect the saved patch in a separate fresh scratch checkout.
    scratch = pool.root / "rescue"
    scratch.mkdir()
    git(scratch, "init", "-q")
    (scratch / "src.txt").write_text("current\n")
    (scratch / RULES).write_bytes((pool.repo / RULES).read_bytes())
    git(scratch, "apply", "--check", str(patch))
    git(scratch, "apply", str(patch))
    assert (scratch / OUTPUT).read_bytes() == data and (scratch / "src.txt").read_text() == "current\nformatter fix\n"
    assert (scratch / RULES).read_text() == 'outputs = ["dist/ignored"]\n'
    assert not (scratch / "dist/ignored").exists() and len(check.checks()) == 1
    print("ok  short second chunk installs nothing, failed save preserves patch, complete recovery after the agent tree is gone")


def conflict(host):
    declare(OUTPUT)
    launch(host, "--no-setup")
    root = host.agent
    (root / "dist").mkdir()
    (root / OUTPUT).write_text("before\n")
    initial = index(root)
    child = start(host, "sh", "-ec",
                  'echo helper > src.txt; mkdir -p dist; echo build > "dist/parser [1].bin"; "$HOME/gate" 0')
    assert host.arrived[0].wait(8), finish(child)
    (root / OUTPUT).write_text("agent rebuilt\n")
    host.allow[0].set()
    out, err = finish(child, 1)
    assert not out and b"build output changed" in err, err
    assert (root / OUTPUT).read_text() == "agent rebuilt\n" and (root / "src.txt").read_text() == "current\n"
    assert initial == index(root)
    recovered(host, check.entries(host)[-1]["operation_id"])

    child = start(host, "sh", "-ec", 'echo helper >> src.txt; echo new > sibling; "$HOME/gate" 1; exit 17')
    assert host.arrived[1].wait(8), finish(child)
    (root / "src.txt").write_text("agent newer\n")
    host.allow[1].set()
    out, err = finish(child, 17)
    assert not out and b"agent tree changed" in err and b"exited with code 17" in err and b"passed" not in err, err
    assert (root / "src.txt").read_text() == "agent newer\n" and not (root / "sibling").exists()
    assert initial == index(root)
    recovered(host, check.entries(host)[-1]["operation_id"])
    print("ok  concurrent ignored artifact or agent edit preserves all files and index, command failure stays 17")


def unsafe(host):
    declare()
    (pool.repo / "Makefile").write_text('all:\n\t@echo "$$HOME"\n')
    launch(host, "--no-setup")
    assert finish(start(host, "make")) == (bytes(pool.root / "studio") + b"\n", b"")
    assert not check.checks() and check.entries(host)[-1]["reason"] == "local_only"
    root = host.agent
    (root / RULES).write_text('outputs = ["dist/release"]\n')
    program = """mkdir -p dist
echo ok > dist/release
echo extra > dist/undeclared
echo 'outputs = ["dist/undeclared"]' > .herdr-pool.shared.toml
"""
    assert finish(start(host, "sh", "-ec", program)) == (b"", b"")
    assert (root / "dist/release").read_text() == "ok\n" and not (root / "dist/undeclared").exists()
    assert (root / RULES).read_text() == 'outputs = ["dist/undeclared"]\n'
    original = index(root)
    for script in ('ln -s "$HOME" linked; echo change > src.txt',
                   'mkdir -p dist; ln -s "$HOME/gate" dist/undeclared',
                   'mkdir -p dist; ln "$HOME/gate" dist/undeclared'):
        out, err = finish(start(host, "sh", "-ec", script), 1)
        assert not out and b"unsafe path or link" in err, (err, check.entries(host)[-1])
        assert original == index(root) and not (root / "linked").exists() and not (root / "dist/undeclared").exists()
        assert (root / "src.txt").read_text() == "current\n"
        op = check.entries(host)[-1]["operation_id"]
        blocked = pool.cli("results", op, expected=1)
        assert "unsafe path" in blocked and "Inspect trees/" in blocked and op in pool.cli("results"), blocked
        assert "Released" in pool.cli("results", op, "--discard")
        pool.cli("gc", "--purge", tree=True)
        idle(host)
    # Refuse a link on the agent before either a remote or local launch.
    dest = root / "dist/undeclared"
    dest.symlink_to(pool.root / "studio/gate")
    runs = len(check.checks())
    out, err = finish(start(host, "sh", "-ec", "echo started"), 1)
    assert not out and b"never ran" in err and b"unsafe output" in err, err
    assert runs == len(check.checks()) and dest.is_symlink()
    dest.unlink()
    # A linked parent substituted *during* the command is also unsafe.
    child = start(host, "sh", "-ec", 'mkdir -p dist; echo build > dist/undeclared; "$HOME/gate" 1')
    assert host.arrived[1].wait(8), finish(child)
    (root / "dist").rename(root / "preserved")
    (root / "dist").symlink_to(pool.root / "studio")
    host.allow[1].set()
    out, err = finish(child, 1)
    assert not out and b"unsafe path" in err and not (pool.root / "studio/undeclared").exists(), err
    assert original == index(root)
    recovered(host, check.entries(host)[-1]["operation_id"])
    print("ok  undeclared builds stay local, a check cannot grant itself new outputs, links refused and held for recovery")


if __name__ == "__main__":
    scenarios = {f.__name__: f for f in (roundtrip, optional, partial, conflict, unsafe)}
    check.fixture(Path(sys.argv[1]).resolve(), scenarios[sys.argv[2]])
