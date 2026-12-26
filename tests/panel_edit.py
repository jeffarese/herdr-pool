"""Edit real panel drafts against isolated cores with competing versioned writes."""
import base64
import importlib.util
import json
import os
from pathlib import Path
import shlex
import sys
import tempfile
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("panel", Path(__file__).with_name("panel.py"))
panel = importlib.util.module_from_spec(spec)
spec.loader.exec_module(panel)
activity, pool = panel.activity, panel.pool


def setup(root, binary):
    panel.setup(root, binary)
    # Both callers see the same versioned capacity document. Give the
    # faster mini a preference so the placement change is measurable.
    with pool.cfg.open("a") as out:
        out.write('\n# Preserve notes and unrelated settings.\n[machine.mini]\nweight = 4.0\n'
                  'max_agents = 2\n[repo.orchard]\nsetup = ""\n')
    (root / "hc").write_text("#!/bin/sh\nexec " + shlex.quote(sys.executable) + " -I -S "
                             + shlex.quote(str(Path(__file__).resolve())) + ' "$@"\n')


def policy_write(name, args):
    assert args["name"] == pool.CAP
    with pool.state() as s:
        fault = s.get("fault")
        doc = s["docs"][name][pool.CAP]
        s.setdefault("writes", []).append(name)
        if fault == "race":
            # A different editor wins immediately before our comparison.
            doc["value"]["policy"]["limits"]["max_jobs"] = 6
            doc["version"] += 1
        if fault not in ("stall", "reject") and doc["version"] == args["version"]:
            assert doc["value"]["reservations"] == args["value"]["reservations"]
            assert args["value"]["core_id"] == name + "-id"
            doc.update(value=args["value"], version=doc["version"] + 1)
            if fault == "disconnect":
                s["fault"] = "away"
            committed = True
        else:
            committed = False
    if fault == "stall":
        os.write(int(os.environ["PANEL_GATE"]), b"+")
        sys.stdin.read()
        sys.exit(0)
    if fault == "reject":
        raise pool.Refused(activity.PRIVATE)
    if not committed:
        raise pool.Refused("conflict")
    if fault in ("lost", "disconnect"):
        sys.exit(0)
    return doc


def response(text):
    return {"code": 0, "stdout": base64.b64encode(text.encode()).decode(), "stderr": ""}


def rpc(method, args):
    source = os.environ.get("CORE", "local")
    name = args.get("on", source)
    if name == "workhorse":
        name = "mini"  # studio uses a different alias
    if source == "studio" and method in ("doc.get", "doc.set", "machine.exec"):
        args = dict(args, on=name)
    if method == "terminal.list":
        data = activity.rpc(method, args)
        if pool.snapshot().get("fault") == "away":
            data["machines"][-1]["state"] = "unreachable"
        return data
    if method == "doc.set" and os.environ.get("PANEL_GATE"):
        return policy_write(name, args)
    if method == "machine.exec":
        argv = args["argv"]
        script = argv[2]
        if 'ps -p "$$,$1"' in script:
            return response("")  # pending reservation owner is still present
        if "__sharing-check" in script:
            assert not args.get("input") and argv[5] == name + "-id"
            ids = argv[6:]
            with pool.state() as s:
                s.setdefault("links", []).append([name, ids])
                route = "missing" if s.get("fault") == "link" else "direct"
            return response("ready " + " ".join([route] * len(ids)) + "\n")
        if "hp_login=" in script and os.environ.get("PANEL_GATE"):
            with pool.state() as s:
                lines = ["Linux x86_64", s["loads"][name]]
                roles = pool.policy(s, name)
                for mode, program in zip(argv[4::2], argv[5::2]):
                    if mode == "agent":
                        if (roles and program not in roles["agents"]) or (not roles and "git" in argv[5::2]):
                            assert s.get("consented") == name, "login was probed before consent"
                        lines.append(s["logins"].get(name, "signed_in"))
                    else:
                        lines.append("installed")
                    s["probes"].append([name, mode, program])
            return response("\n".join(lines) + "\n")
    return activity.rpc(method, args)


def screen(**env):
    term = panel.Screen(NO_COLOR="1", **env)
    try:
        term.until("Live")
    except Exception:
        term.__exit__()
        raise
    return term


def first_check():
    earlier, = json.loads(pool.cli("run", "--name", "first-check", "--json", "cargo", "check"))
    assert earlier["machine"] == "mini", earlier
    pool.cli("rm", "--force", "first-check")


def next_check():
    later, = json.loads(pool.cli("run", "--name", "parser-check", "--json", "cargo", "check"))
    assert later["machine"] == "studio", later
    return later


def pause_and_move():
    first_check()
    before = pool.snapshot()
    with screen() as term:
        term.send(b"je ", "No new agents or jobs")
        term.send(b"s", "Enter save")
        assert b"What you share" not in term.data
        # A new reservation during the edit must not be overwritten.
        with pool.state() as s:
            pending = "7" * 32
            record = activity.reservation(activity.SUITE, "held", 0, time.time_ns() // 1_000_000)
            pool.reservations(s, "mini")[pending] = record
            s["docs"]["mini"][pool.CAP]["version"] += 1
            keep = pool.reservations(s, "mini").copy()
        pos = len(term.data)
        term.send(b"\r", "Saved on mini")
        term.until("Live", pos)
        done = pool.snapshot()
        assert pool.policy(done, "mini")["paused"] and pool.reservations(done, "mini") == keep
        assert done["writes"] == ["mini"]
        assert done["terminals"] == before["terminals"]
        assert done["docs"]["studio"] == before["docs"]["studio"]
        # The competing caller now releases its slot.
        with pool.state() as s:
            del pool.reservations(s, "mini")[pending]
            s["docs"]["mini"][pool.CAP]["version"] += 1
        next_check()
        term.send(b"r", "parser-check on studio")
        term.quit()
    assert pool.snapshot()["terminals"]["mini/t7"]["state"] == "live"
    other = pool.root / "other.toml"
    other.write_text('# different caller\n[machine.workhorse]\nmax_jobs = 1\n')
    with screen(CORE="studio", HOME=str(pool.root / "studio"), HERDR_POOL_CONFIG=str(other)) as term:
        term.send(b"je", "1 override")
        term.until("Edit participation   workhorse")
        term.until("No new agents or jobs")
        term.quit()
    assert other.read_text() == '# different caller\n[machine.workhorse]\nmax_jobs = 1\n'
    print("ok  mini keeps its existing check and reservations, the next unpinned check moves to studio, workhorse sees the pause")


def change_limits():
    before = pool.snapshot()
    with screen() as term:
        term.send(b"jejjjjjj101\r", "percentage from 0 to 100")
        term.send(b"\x1515\rj0\r", "above 0")
        term.send(b"\x150.75\r\x1b", "Draft discarded")
        assert pool.snapshot()["docs"] == before["docs"]
        term.send(b"ejjjj5\rj1\rj18\rj0.85\rs", "Enter save")
        assert b"What you share" not in term.data
        term.send(b"\r", "Saved on mini")
        term.quit()
    done = pool.snapshot()
    assert pool.policy(done, "mini")["limits"] == dict(max_agents=5, max_jobs=1, min_free_pct=18, max_load_per_core=0.85)
    assert done["writes"] == ["mini"]
    assert pool.reservations(done, "mini") == pool.reservations(before, "mini")
    assert done["terminals"] == before["terminals"]
    print("ok  invalid input, discard, four limits and narrowing below current occupancy without interrupting work")


def conflicts():
    before = pool.snapshot()
    with screen() as term:
        term.send(b"je ", "No new agents or jobs")
        with pool.state() as s:
            pool.policy(s, "mini")["limits"]["max_jobs"] = 2
            s["docs"]["mini"][pool.CAP]["version"] += 1
        term.send(b"r", "Settings changed elsewhere")
        term.send(b"l", "latest saved settings")
        with pool.state() as s:
            s["fault"] = "race"
        pos = len(term.data)
        term.send(b" s\r", "Capacity changed during save")
        term.until("Live", pos)
        assert pool.policy(pool.snapshot(), "mini")["limits"]["max_jobs"] == 6
        term.send(b"l", "latest saved settings")
        term.send(b" s", "Enter save")
        with pool.state() as s:
            s["fault"] = "away"
        term.send(b"r", "offline or renamed")
        term.send(b"\r", "Edit participation")
        assert pool.snapshot()["writes"] == ["mini"]
        with pool.state() as s:
            s["fault"] = "reject"
        term.send(b"r", "2 running")
        pos = len(term.data)
        term.send(b"s\r", "Save failed")
        term.until("Live", pos)
        after = pool.snapshot()
        assert after["writes"] == ["mini", "mini"] and not pool.policy(after, "mini")["paused"]
        with pool.state() as s:
            s["fault"] = "lost"
        term.send(b"s\r", "verified after lost reply")
        term.quit()
    after = pool.snapshot()
    assert after["writes"] == ["mini"] * 3 and pool.policy(after, "mini")["paused"]
    assert pool.policy(after, "mini")["limits"]["max_jobs"] == 6
    assert pool.reservations(after, "mini") == pool.reservations(before, "mini")
    print("ok  refresh conflict, CAS conflict, offline target, rejected write and lost reply with exactly one attempt")


def concurrent_edits():
    before = pool.snapshot()
    cfg = pool.root / "limits.toml"
    cfg.write_text(pool.cfg.read_text())
    with screen(HERDR_POOL_CONFIG=str(cfg)) as term:
        term.send(b"je s", "Enter save")
        changed = cfg.read_text().replace("max_agents = 2", "max_agents = 1")
        cfg.write_text(changed)
        term.send(b"\r", "Caller limits changed")
        term.quit()
    assert cfg.read_text() == changed and pool.snapshot()["docs"] == before["docs"]
    assert not pool.snapshot().get("writes")
    with screen() as term:
        term.send(b"je s", "Enter save")
        with pool.state() as s:
            s["fault"] = "disconnect"
        term.send(b"\r", "Save unconfirmed")
        assert pool.policy(pool.snapshot(), "mini")["paused"]
        with pool.state() as s:
            s["fault"] = None
        term.send(b"r", "Settings changed elsewhere")
        term.send(b"l", "latest saved settings")
        term.send(b"s", "No changes to save")
        pos = len(term.data)
        term.send(b" s\r", "Saved on mini")
        term.until("Live", pos)
        with pool.state() as s:
            assert s["writes"] == ["mini", "mini"] and not pool.policy(s, "mini")["paused"]
            pool.policy(s, "mini")["paused"] = True
            s["docs"]["mini"][pool.CAP]["version"] += 1
        term.send(b"r", "Settings changed again after saving")
        term.quit()
    assert pool.reservations(pool.snapshot(), "mini") == pool.reservations(before, "mini")
    print("ok  changed caller limits, disconnect after commit, reload without replay and change after confirmation")


def roles():
    with pool.state() as s:
        pool.capacity(s, "local")["policy"] = None
    with screen() as term:
        term.send(b"kej\r \r", "New hosts lend compute")
        term.send(b"s", "What you share")
        term.send(b"\r", "Edit participation")
        assert not pool.snapshot().get("writes")
        term.send(b"j ", "A cold install needs compute")
        term.send(b"s", "What you share")
        with pool.state() as s:
            s["consented"] = "local"
        term.send(b"\x1b[Fy", "Saved on local")
        term.quit()
    done = pool.snapshot()
    assert done["writes"] == ["local"] and pool.policy(done, "local")["agents"] == ["codex"]
    assert not pool.policy(done, "local")["lend_compute"]
    with pool.state() as s:
        s["logins"]["studio"] = "signed_out"
        s["fault"] = "link"
    with screen() as term:
        # A broken link and login cannot prevent revoking helper access.
        term.send(b"ejjj\r \rs", "Enter save")
        assert b"What you share" not in term.data
        pos = len(term.data)
        term.send(b"\r", "Saved on studio")
        term.until("Live", pos)
        assert pool.policy(pool.snapshot(), "studio")["helpers"] == ["mini-id"]
        term.send(b"ejjj\r \rs", "What you share")
        pos = len(term.data)
        term.send(b"\x1b[Fy", "no direct link")
        term.until("Live", pos)
        assert pool.snapshot()["writes"] == ["local", "studio"]
        with pool.state() as s:
            s["fault"] = None
        term.send(b"sy", "Saved on studio")
        term.quit()
    done = pool.snapshot()
    assert done["links"] == [["studio", ["local-id"]]] * 2
    assert set(pool.policy(done, "studio")["helpers"]) == {"local-id", "mini-id"}
    print("ok  new host, default-No consent, agent-only laptop, revoke during login failure and check a newly trusted route")


def promote_helper():
    with pool.state() as s:
        s["logins"]["mini"] = "signed_out"
    with screen() as term:
        term.send(b"jej\r \rs", "What you share")
        term.send(b"\r", "Edit participation")
        before = pool.snapshot()
        assert not before.get("writes") and not any(p[0] == "mini" and p[1] == "agent" for p in before["probes"])
        with pool.state() as s:
            s["consented"] = "mini"
        pos = len(term.data)
        term.send(b"sy", "codex login")
        term.until("Live", pos)
        assert not pool.snapshot().get("writes")
        with pool.state() as s:
            s["logins"]["mini"] = "signed_in"
        pos = len(term.data)
        term.send(b"sy", "Saved on mini")
        term.until("Live", pos)
        assert pool.policy(pool.snapshot(), "mini")["agents"] == ["codex"]
        # A saved opt-out remains off even when another agent is added.
        pos = len(term.data)
        term.send(b"ejj s\r", "Saved on mini")
        term.until("Live", pos)
        assert not pool.policy(pool.snapshot(), "mini")["lend_compute"]
        pos = len(term.data)
        term.send(b"ej\rj \rs", "What you share")
        term.send(b"\x1b[Fy", "Saved on mini")
        term.until("Live", pos)
        assert not pool.policy(pool.snapshot(), "mini")["lend_compute"]
        term.send(b"ejj s", "What you share")
        term.send(b"y", "Saved on mini")
        term.quit()
    done = pool.snapshot()
    assert done["writes"] == ["mini"] * 4
    assert pool.policy(done, "mini")["lend_compute"] and set(pool.policy(done, "mini")["agents"]) == {"codex", "claude"}
    assert pool.reservations(done, "mini") == pool.reservations(before, "mini")
    print("ok  no agent probe before consent, sign-out refusal, saved compute opt-out and separate consent to lend again")


def stalled_write():
    with pool.state() as s:
        s["fault"] = "stall"
    before = pool.snapshot()
    with screen() as term:
        term.send(b"je s\r", "Saving changes")
        term.blocked()
        elapsed = term.quit()
    assert pool.snapshot()["docs"] == before["docs"]
    print(f"ok  quit in {elapsed:.3f}s during a stalled save, terminal restored")


def exercise():
    original = pool.cfg.read_bytes()
    base = pool.snapshot()
    for action in (pause_and_move, change_limits, conflicts, concurrent_edits, roles, promote_helper, stalled_write):
        with pool.state() as s:
            s.clear()
            s.update(base)
        action()
        assert original == pool.cfg.read_bytes()
        assert not (pool.root / "errors").exists(), (pool.root / "errors").read_text()
    panel.check_connections()


if __name__ == "__main__":
    if sys.argv[1] == "connect":
        panel.serve(rpc)
    else:
        with tempfile.TemporaryDirectory(prefix="pool-editor-") as work:
            setup(Path(work).resolve(), Path(sys.argv[1]).resolve())
            exercise()
