"""Drive the release CLI, ordinary shell checks and the live panel end to end."""
import argparse
import json
from pathlib import Path
import re
import sys
import time

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

from cluster import ACTOR, cluster, script
from core import CAP, JOB, NODES

AGENTS = ("codex", "claude")
DEFAULTS = "claude codex pi gemini opencode amp cursor-agent aider goose crush droid qwen".split()
BAD = "def parse(value): return value.lower()\n"
GOOD = "def parse(value): return value.strip().lower()\n"


def status(c):
    return json.loads(c.cli("status", "--json"))


# The simulation has the older of hc's names for a program that ended.
ENDED = ("exited", "finished")


def one(rows, **fields):
    matches = [r for r in rows if all(r.get(k) == v for k, v in fields.items())]
    assert len(matches) == 1, (fields, rows)
    return matches[0]


def rows(term):
    # The panel repaints changed rows with CUP and EL. Inspect the visible
    # rows, not the history of previous frames in the PTY.
    screen = {}
    for y, line in re.findall(rb"\x1b\[(\d+);1H\x1b\[2K([^\x1b]*)", term.data):
        screen[int(y)] = line.decode(errors="replace")
    return "\n".join(screen[y] for y in sorted(screen))


def finished(c, name):
    item, = json.loads(c.cli("wait", name, "--timeout", "15", "--json"))
    assert item["job"] == name, item
    done = item["wait"]
    if c.actual and done["reason"] == "status":
        # The agent says that it is done, then exits. Only a real hc passes on
        # the first, and a job is free to clean up after the second.
        assert done["status"] == "done", item
        end = time.monotonic() + 10
        while (done := c.call("terminal.get", terminal=item["address"]))["state"] not in ENDED:
            assert time.monotonic() < end, done
            time.sleep(0.05)
    else:
        assert done["reason"] == "exit", item
    assert done["exit_code"] == 0, item


def empty(c):
    """Check all scratch resources before teardown can hide leaks."""
    c.cli("gc")
    if c.sim:
        with c.sim.changed:
            assert c.sim.changed.wait_for(lambda: all(p.returncode is not None for p in c.sim.children), 8)
            c.control.verify(c.sim.docs)
            for _, _, text in c.sim.finished:
                c.private(text.encode())
    # The preparation worker outlives its agent by a few seconds.
    end = time.monotonic() + (8 if c.actual else 0)
    while live := [t for t in c.call("terminal.list", all=True)["terminals"] if t["state"] not in ENDED]:
        assert time.monotonic() < end, live
        time.sleep(0.1)
    assert all(link.done.is_set() for link in c.control.links), "an actor ran outside the expected sequence"
    for node in NODES:
        assert not c.document(node, CAP).get("reservations"), node
        trees = c.document(node, JOB).get("trees", {})
        assert not any(v for slots in trees.values() for v in slots.values()), trees
        root = c.homes[node] / ".herdr-pool"
        assert not list(root.glob(".herdr-pool-checks-*")), node
        assert not list(root.glob("tmp/check-*")), node
    c.check_private()


class Task:
    def __init__(self, c, program):
        self.c, self.program = c, program
        self.job = "parser-" + program
        self.host = "local" if c.host == "laptop" else c.host
        start = time.monotonic()
        c.run("herdr-core", "run", "--bg", "--name", "parent-" + program,
              "--", "fixture-parent", self.job, program)
        self.parent = c.control.accept("parent")
        reply = self.parent.read()
        assert reply["code"] == 0, reply
        launch, = json.loads(reply["out"])
        self.agent = c.control.accept("agent")
        info = self.agent.read()
        self.elapsed = time.monotonic() - start
        assert self.agent.node == c.host and info["node"] == c.ids[c.host]
        assert info["program"] == program and info["argc"] == int(program == "codex")
        assert "Check the parser" in info["task"] and self.job in info["task"]
        assert launch["machine"] == self.host and launch["job"] == self.job
        assert info["caller"] and info["caller"] == launch["reports_to"]
        assert launch["dir"] == info["tree"] and launch["uncommitted"]
        self.address = launch["address"]
        self.prepared()

    def prepared(self):
        c = self.c
        with c.screen(120, 36) as term:
            term.until("preparation on mini · passed", timeout=15)
            term.quit()
        view = status(c)
        # The agent announces that it is working. Only a real hc passes that on.
        agent = one(view["tasks"], job=self.job, kind="agent", agent=self.program, address=self.address,
                    machine=self.host, host_id=c.ids[c.host], state="working" if c.actual else "running",
                    activity_known=True)
        self.id = agent["parent_id"]
        one(agent["activity"], kind="preparation", parent_id=self.id, outcome="success",
            execution_id=c.ids["mini"], machine="mini", state="finished")
        assert c.counters("mini")["setup"] == 1, "expected one cold helper install across both agents"
        assert c.counters(c.host)["setup"] == 1, "agent tree should be warm"
        if c.host == "laptop":
            one(view["machines"], name="local", mem_free=65, cpus=8, load=12.8, compute_unavailable="high CPU load")

    def activity(self, view=None):
        task = one((view or status(self.c))["tasks"], parent_id=self.id, job=self.job)
        assert task["activity_known"]
        return task["activity"]

    def start(self, key, **options):
        self.agent.send(dict(action="start", key=key, **options))
        assert self.agent.read()["pid"] > 0

    def check(self, key, where="mini", edit=GOOD, program="pytest", **options):
        self.start(key, edit=edit, program=program, **options)
        link = self.c.control.accept("check")
        info = link.read()
        assert info["node"] == self.c.ids[link.node] and link.node == where, info
        assert info["edit"] == edit and info["name"] == program
        assert info["args"] == (["-q"] if program == "pytest" else ["test", "--locked"])
        return link

    def collect(self, key, check=None, cancel=False):
        if check and not cancel:
            check.send("continue")
        self.agent.send(dict(action="collect", key=key, cancel=cancel))
        result = self.agent.read()
        if check:
            check.ended()
        return result

    def result(self, key, check, code=0):
        result = self.collect(key, check)
        assert result["code"] == code, result
        assert "parser on " + self.c.ids[check.node] in result["out"], result
        assert ("FAILED (failures=1)" if code else "OK") in result["err"], result
        return result

    def ordinary(self, code, width):
        c = self.c
        key = "test" + str(code)
        check = self.check(key, edit=BAD if code else GOOD)
        view = status(c)
        row = one(self.activity(view), kind="check", parent_id=self.id, host_id=c.ids[c.host],
                  state="running", execution_id=c.ids[check.node], machine="mini")
        address = row["address"]
        assert address.startswith("mini/")
        assert sum(a["operation_id"] == row["operation_id"]
                   for task in view["tasks"] for a in task["activity"]) == 1
        assert not any(t["address"] == address for t in view["tasks"]), "check also counted as a parent"
        one(view["machines"], name="mini", jobs=1, max_jobs=1)
        assert c.cli("status").count(address) == 1
        with c.screen(width, 24 if width == 80 else 36) as term:
            term.until("Live", timeout=8)
            term.until("check on " + address)
            visible = rows(term)
            assert visible.count(address) == 1 and self.job in visible, visible
            assert "workhorse" not in visible
            result = self.result(key, check, code)
            if code:
                alias = "workhorse" if self.host == "studio" else "mini"
                assert "check on " + alias in result["err"]
            term.until("exit " + str(code), start=len(term.data), timeout=10)
            term.quit()
            c.private(term.data)
        after = status(c)
        one(self.activity(after), operation_id=row["operation_id"], state="finished", outcome={"exit": code})
        one(after["machines"], name="mini", jobs=0, reserved_jobs=0)
        assert not c.document("mini", CAP)["reservations"]

    def finish(self):
        c = self.c
        self.agent.send({"action": "finish"})
        assert self.parent.read() == {"report": "review complete " + c.ids[c.host]}
        finished(c, self.job)
        self.parent.send("close")
        self.parent.close()
        self.agent.close()
        assert "parser.py" in c.cli("diff", self.job, "--stat")
        assert "kept, with unpulled work: " + self.job in c.cli("gc")
        assert "work you haven't pulled" in c.cli("rm", self.job, expected=1)
        assert "pool/" + self.job in c.cli("pull", self.job)
        assert c.run("git", "show", "pool/" + self.job + ":parser.py") == GOOD
        assert c.run("git", "status", "--porcelain") == "?? draft\n"
        assert (c.repo / "draft").read_text() == "untracked on the laptop\n"
        c.cli("rm", self.job)
        empty(c)
        print(f"PASS {self.program} on {c.host} ({self.elapsed:.3f}s to agent),"
              " parent report, protected diff and pull", flush=True)


def setup_workflow(c):
    c.share(AGENTS)
    if c.host == "laptop":
        # Seed the ready tree before applying CPU pressure. The agent runs
        # without --on, and must not require another local compute slot.
        c.cli("run", "--on", "local", "--name", "seed", "--", "true")
        finished(c, "seed")
        c.cli("rm", "seed")
        (c.homes["laptop"] / "load").write_text("12.8\n")


def workflow(c):
    setup_workflow(c)
    for agent in AGENTS:
        task = Task(c, agent)
        task.ordinary(1, 80)
        task.ordinary(0, 120)
        print("PASS mini saw newest edits, exit 1 then 0, status and live 80x24 and 120x36 panel agreed", flush=True)
        task.finish()


def failover(task):
    """Disconnect a route only after the agent has its own live terminal."""
    c = task.c
    c.sim.offline.add("laptop")
    try:
        task.result("no-laptop", task.check("no-laptop"))
    finally:
        c.sim.offline.clear()
    one(task.activity(), state="finished", outcome={"exit": 0}, execution_id=c.ids["mini"])
    c.sim.offline.add("mini")
    try:
        task.result("no-helper", task.check("no-helper", where="studio"))
    finally:
        c.sim.offline.clear()
    one(task.activity(), kind="fallback", outcome={"exit": 0}, execution_id=c.ids["studio"], reason="no_helper")
    print("PASS laptop offline after launch, then helper offline with admitted host fallback", flush=True)


def saturation(task):
    c = task.c
    first = task.check("held")
    local = task.check("overflow", where="studio")
    starts = {n: (h / "checks").read_bytes() for n, h in c.homes.items()}
    task.start("queued", budget=2500)
    declined = task.collect("queued")
    assert declined["code"] and "never ran" in declined["err"] and "deadline" in declined["err"], declined
    assert all((c.homes[n] / "checks").read_bytes() == data for n, data in starts.items())
    one(task.activity(), state="never_started", reason="timed_out")
    task.result("overflow", local)
    cancelled = task.collect("held", first, cancel=True)
    assert cancelled["code"] == 130 and "cancelled" in cancelled["err"], cancelled
    one(task.activity(), state="finished", outcome="cancelled", execution_id=c.ids["mini"])
    assert not c.document("mini", CAP)["reservations"]
    print("PASS both slots busy, third check never started, SIGINT cancelled only the held check", flush=True)


def profiles(task):
    c = task.c
    home = c.homes["studio"]
    profile = home / ".bash_profile"
    # Linux's /etc/profile can discard the inherited PATH. Retain the
    # session PATH there as in wrappers.py, during startup, never after it.
    initial = "" if sys.platform == "darwin" else 'export PATH="$SESSION_PATH"\n'
    profile.write_text(initial)
    clean = task.check("clean", program="cargo", login=True)
    task.result("clean", clean)
    folder = home / ".cargo/bin"
    folder.mkdir(parents=True)
    # A rustup-style multicall binary must be entered as cargo on fallback.
    script(folder / "tool-manager", 'test "$(basename "$0")" = cargo\n'
           'echo "$0" > "$HOME/selected-cargo"\nexec ' + ACTOR + ' check cargo "$@"')
    (folder / "cargo").symlink_to("tool-manager")
    startup = initial + 'export PATH="$HOME/.cargo/bin:$PATH"\n'
    profile.write_text(startup)
    before = len(task.activity())
    task.start("profile", program="cargo", login=True)
    check = c.control.accept("check")
    info = check.read()
    assert info["node"] == c.ids[check.node] and info["name"] == "cargo"
    assert info["args"] == ["test", "--locked"] and info["edit"] == GOOD
    task.result("profile", check)
    assert check.node == "mini" and len(task.activity()) == before + 1
    print("PASS clean and .cargo/bin-prepending Bash login shells reached mini", flush=True)
    # A host-only build flag forces native handling. Respect the name
    # used to invoke the multicall tool.
    selected = home / "selected-cargo"
    assert not selected.exists()
    native = task.check("native", where="studio", program="cargo", login=True, native=True)
    task.result("native", native)
    assert selected.read_text().strip() == str(folder / "cargo")
    assert profile.read_text() == startup


def broken_runtime(task):
    """A positive preparation is no guarantee for a later check."""
    c = task.c
    home = c.homes["mini"]
    tool = home / "bin/python3"
    assert tool.is_symlink() and tool.resolve() == Path(sys.executable).resolve()
    tool.unlink()
    script(tool, 'test "$1" = -I && test "$2" = -S && echo probe >> "$HOME/python-probes"\nexit 1')
    try:
        helper = one(json.loads(c.cli("panel", "--json"))["machines"], name="mini")
        assert helper["state"] == "Needs Python 3" and helper["python3"] is False
        edit = GOOD + "# only on the agent host\n"
        local = task.check("runtime", where="studio", edit=edit)
        one(task.activity(), state="running", kind="fallback", execution_id=c.ids["studio"], reason="missing_python")
        assert not c.document("mini", CAP)["reservations"]
        starts = {n: (h / "checks").read_bytes() for n, h in c.homes.items()}
        task.start("runtime-full")
        refused = task.collect("runtime-full")
        assert refused["code"] and "never ran" in refused["err"], refused
        assert all((c.homes[n] / "checks").read_bytes() == data for n, data in starts.items())
        task.result("runtime", local)
        # A check that only fails at stage would have sent the edit.
        tree, = (c.homes["studio"] / ".herdr-pool/trees").glob("*/*/parser.py")
        mirror, = (home / ".herdr-pool/repos").glob("*.git")
        blob = c.run("git", "hash-object", "parser.py", node="studio", cwd=tree.parent).strip()
        c.run("git", "cat-file", "-e", blob, node="mini", cwd=mirror, expected=1)
        assert (home / "python-probes").read_text().count("probe") >= 3
    finally:
        tool.unlink()
        tool.symlink_to(sys.executable)
    print("PASS broken Python after warm-up, one host check, zero starts when full, edit never shipped", flush=True)


def pause(task):
    c = task.c

    def edit_helper(term):
        term.until("Live", timeout=8)
        # hc may list its two links in either order. The panel opens on
        # the running agent. Move one row toward its only helper.
        visible = rows(term)
        direction = b"j" if visible.index("> studio") < visible.index("  mini ") else b"k"
        term.send(direction + b"e", "Edit participation   mini")

    def command(name, destination):
        item, = json.loads(c.cli("run", "--name", name, "--json", "--", "where-am-i", name, cwd=c.root))
        finished(c, name)
        assert item["machine"] == destination, item
        files = [home / (name + ".location") for home in c.homes.values()]
        marker, = [f for f in files if f.exists()]
        assert marker.parent == c.homes[destination] and marker.read_text().strip() == c.ids[destination]
        c.cli("rm", name)

    # Give mini a lower CPU load. Both are still eligible.
    (c.homes["studio"] / "load").write_text("6.4\n")
    command("before-pause", "mini")
    first = task.check("existing")
    current = one(task.activity(), state="running", execution_id=c.ids["mini"])
    with c.screen(120, 36) as term:
        edit_helper(term)
        term.send(b" ", "No new agents or jobs")
        term.send(b"s", "Enter save")
        term.send(b"\r", "Saved on mini")
        term.quit()
    saved = c.document("mini", CAP)
    assert saved["policy"]["paused"] and current["operation_id"] in saved["reservations"]
    with c.screen() as term:
        edit_helper(term)
        term.until("No new agents or jobs")
        term.quit()
    task.result("existing", first)
    # The old job has released its slot. Only the policy change prevents
    # reuse. The agent still knows this destination as workhorse.
    assert not c.document("mini", CAP)["reservations"]
    command("after-pause", "studio")
    second = task.check("after-pause", where="studio")
    entry = one(task.activity(), state="running", kind="fallback", execution_id=c.ids["studio"])
    assert entry["reason"] == "no_helper", entry
    task.result("after-pause", second)
    one(task.activity(), state="finished", operation_id=entry["operation_id"], outcome={"exit": 0})
    print("PASS panel paused mini, old check completed there, next task and check ran on studio", flush=True)


def edges(c):
    c.share(AGENTS)
    task = Task(c, "codex")
    if c.sim:
        failover(task)
    profiles(task)
    broken_runtime(task)
    saturation(task)
    pause(task)
    task.finish()
    launched = c.counters()["launch"]
    (c.homes["studio"] / "signed-in").unlink()
    for program in AGENTS:
        error = c.cli("run", program, "Check the parser", expected=1)
        assert ("codex login" if program == "codex" else "claude auth login") in error, error
    assert c.counters()["launch"] == launched
    empty(c)
    print("PASS lost logins blocked both new launches, no residual jobs, leases or reservations", flush=True)


def matrix(c):
    if c.sim:
        # On an unconfigured core the panel checks Defaults.agents, even
        # names not installed. Fail here if the compiled set ever changes.
        c.cli("panel", "--json")
        assert c.sim.login_probes == set(DEFAULTS), c.sim.login_probes
    c.share(DEFAULTS)
    for program in [*DEFAULTS, "review", "custom"]:
        if program == "custom":
            config = c.homes["laptop"] / ".config/herdr-pool/config.toml"
            config.write_text(config.read_text() + 'agents = ["custom"]\n')
            c.share(["custom"])
        expected = "claude" if program == "review" else program
        name = "try-" + program
        launch, = json.loads(c.cli("run", "--json", "--name", name, program, "Review the parser", cwd=c.root))
        agent = c.control.accept("agent")
        info = agent.read()
        assert agent.node == "studio" and info["node"] == c.ids["studio"]
        assert info["program"] == expected and info["argc"] == int(expected == "codex")
        assert "Review the parser" in info["task"] and "job " + name in info["task"]
        if program == "review":
            assert "Review guideline" in info["task"]
            assert not (c.homes["mini"] / ".config/herdr-core/templates/review.md").exists()
        labels = c.call("terminal.get", terminal=launch["address"])["labels"]
        assert labels[JOB + ".kind"] == "agent" and labels[JOB + ".agent"] == expected
        assert labels[JOB + ".host"] == c.ids["studio"]
        agent.send({"action": "finish"})
        finished(c, name)
        agent.close()
        c.cli("rm", name)
    empty(c)
    print(f"PASS {len(DEFAULTS)} built-in programs, configured custom agent and review template targeting Claude",
          flush=True)


def timing(c):
    # Three eligible computers and the same unpinned command each time.
    # Exclude setup and all tree transfer work from the placement clock.
    c.cli("init", "--share", "--yes", "--host", "local=codex,claude", "--helper", "mini", "--helper", "studio")
    (c.homes["laptop"] / ".state/herdr-pool/state.json").unlink(missing_ok=True)

    def place(label):
        counts = c.counters()
        start = time.monotonic()
        item, = json.loads(c.cli("run", "--name", label, "--json", "--", "true", cwd=c.root))
        elapsed = time.monotonic() - start
        probes = c.counters() - counts
        assert not probes["version"] and not probes["login"]
        if label == "warm":
            assert probes["shell"] == 0, probes
        print(f"journey placement {label} {elapsed:.3f}s on {item['machine']}, "
              f"load={probes['load']} shell={probes['shell']} version={probes['version']} login={probes['login']}",
              flush=True)
        if label == "stalled":
            assert c.sim.blocked.is_set() and item["machine"] != "mini"
            c.sim.release.set()
            c.sim.stall = False
        finished(c, label)
        c.cli("rm", label)
        return elapsed

    def panel(stalled):
        with c.screen() as term:
            first = term.until("Reading computers and work")
            if stalled:
                assert c.sim.blocked.wait(5)
                term.send(b"?", "Keyboard controls")
            else:
                term.until("Live", timeout=8)
            quit_time = term.quit()
            assert first < 1 and quit_time < 1
            print(f"journey panel {'stalled' if stalled else 'baseline'} "
                  f"first={first:.3f}s quit={quit_time:.3f}s", flush=True)

    place("cold")
    # A local winner doesn't cache other computers' login paths. Use the
    # supported refresh command to populate both before timing warm runs.
    c.cli("refresh")
    warm = place("warm")
    panel(False)
    if c.sim:
        c.sim.stall = True
        stalled = place("stalled")
        added = stalled - warm
        assert added <= 3, added
        print(f"PASS stalled peer added {added:.3f}s", flush=True)
        c.sim.blocked.clear()
        c.sim.release.clear()
        c.sim.stall = True
        panel(True)
        c.sim.release.set()
        c.sim.stall = False
    empty(c)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--hc", type=Path, help="start scratch sessions using this herdr-core executable")
    scenarios = {"laptop": workflow, "studio": workflow, "edges": edges, "matrix": matrix, "timing": timing}
    parser.add_argument("--case", choices=scenarios)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    actual = args.hc.resolve(strict=True) if args.hc else None
    print("journey " + ("real hc" if actual else "simulated hc") + ", isolated agent and check processes", flush=True)
    for name, run in scenarios.items():
        if args.case is None or args.case == name:
            host = "laptop" if name in ("laptop", "timing") else "studio"
            programs = [*DEFAULTS, "custom"] if name == "matrix" else AGENTS
            with cluster(binary, actual, host, programs) as c:
                run(c)
                if c.sim:
                    print(f"PASS {name} peak reservations {dict(c.sim.peak)}, "
                          "0 live terminals, 0 reservations, 0 leases", flush=True)


if __name__ == "__main__":
    main()
