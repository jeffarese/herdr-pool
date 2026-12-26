use super::*;
use crate::activity::Reading;
use crate::capacity::{Capacity, Slots};
use crate::policy::Policy;
use crate::pool::{Load, Me, AGENT, HOST, JOB, KIND, OPERATION, PARENT};
use crate::readiness::{Agent, AgentState, Arch, Connection, Os};
use serde_json::json;

const PARENT_ID: &str = "11111111111111111111111111111111";
const AGENT_ID: &str = "22222222222222222222222222222222";
const CHECK_ID: &str = "33333333333333333333333333333333";

fn machine(name: &str) -> Machine {
    Machine {
        name: name.into(),
        id: format!("{name}-id"),
        on: (name != "local").then(|| name.into()),
        host: name.into(),
        state: "connected".into(),
        why: None,
        version: "1".into(),
        conf: Default::default(),
        load: None,
        agents: 0,
        jobs: 0,
        ssh: None,
    }
}

pub(super) fn world() -> World {
    let machines = ["local", "studio", "mini"].map(machine).into();
    let agent = json!({"address":"studio/t1","state":"live","labels":{
        JOB:"parser", KIND:"agent", AGENT:"codex", HOST:"studio-id", PARENT:PARENT_ID, OPERATION:AGENT_ID
    }, "status":{"state":"working","detail":"private-marker"}});
    let check = json!({"address":"mini/t7","state":"live","labels":{
        JOB:"parser", KIND:"check", HOST:"studio-id", PARENT:PARENT_ID, OPERATION:CHECK_ID
    },"argv":["private-marker"]});
    World { me: Me { id: "local-id".into(), name: "laptop".into(), version: "1".into() }, machines, terminals: vec![agent, check] }
}

fn report(id: &str) -> Report {
    let now = Instant::now();
    let mut agents = BTreeMap::new();
    if id == "studio-id" {
        for (name, state) in [("codex", AgentState::SignedIn), ("claude", AgentState::SignedOut)] {
            agents.insert(name.into(), Agent { state, checked_at: now });
        }
    }
    Report {
        core_id: id.into(),
        connection: Connection::Connected,
        failure: None,
        observed_at: now,
        os: Os::Linux,
        arch: Arch::X86_64,
        load: Some(Load { ncpu: 8, load1: 2.0, mem_free: 64, mem_gb: 16.0, model: "Fixture".into() }),
        tools: Default::default(),
        agents,
    }
}

pub(super) fn discover(p: &mut Panel, w: World) {
    let order = refresh::computers(&w);
    p.apply(Update::Discovery(Arc::new(w), order));
    p.rebuild();
}

pub(super) fn fixture() -> Panel {
    let mut p = Panel::default();
    discover(&mut p, world());
    for id in ["local-id", "studio-id", "mini-id"] {
        let mut policy = Policy { lend_compute: id != "local-id", ..Default::default() };
        let mut cap = Capacity::default();
        if id == "studio-id" {
            policy.agents = ["codex".into(), "claude".into()].into();
            policy.helpers.insert("mini-id".into());
            cap.agents.live = 1;
        } else if id == "mini-id" {
            cap.jobs = Slots { live: 1, pending: 1 };
        }
        cap.policy = Some(policy);
        let mut reading = Reading::default();
        reading.capacity = Some(cap);
        p.apply(Update::Peer(id.into(), Box::new(reading), report(id)));
    }
    p.rebuild();
    p
}

pub(super) fn frame(p: &mut Panel, cols: usize, rows: usize) -> String {
    let lines = render::frame(p, cols.saturating_sub(1), rows);
    assert!(lines.len() <= rows);
    for line in &lines {
        assert!(ui::width(line) < cols, "{cols} columns: {line}");
    }
    let text = ui::strip(&lines.join("\n"));
    assert!(!text.contains("private-marker"));
    text
}

#[test]
fn same_job_on_host_and_helper_in_both_layouts() {
    let mut p = fixture();
    for (width, height) in [(80, 24), (120, 36)] {
        p.key(Key::Home);
        p.key(Key::Down);
        let host = frame(&mut p, width, height);
        for expected in [
            "> studio",
            "1+1/2",
            "64%",
            "25%",
            "codex signed in",
            "claude signed out",
            "claude auth login",
            "parser",
            "studio/t1",
            "mini/t7",
            "Max load/core",
            "q quit",
        ] {
            assert!(host.contains(expected), "missing {expected} in {host}");
        }
        p.key(Key::Char('j'));
        let helper = frame(&mut p, width, height);
        assert!(helper.contains("> mini") && helper.contains("1 reserved") && helper.contains("studio/t1"));
        assert_eq!(helper.matches("mini/t7").count(), 1, "{helper}");
        assert!(helper.contains("codex signed in"));
    }
}

#[test]
fn selection_follows_core_id_through_reorder_rename_and_loss() {
    let mut p = fixture();
    assert_eq!(p.selected().unwrap().name, "studio");
    p.key(Key::End);
    let mut w = world();
    w.machines.swap(1, 2);
    w.machines[1].name = "worker".into();
    w.machines[1].state = "unreachable".into();
    discover(&mut p, w);
    assert_eq!(p.selected().unwrap().name, "worker");
    let offline = frame(&mut p, 80, 24);
    assert!(offline.contains("Offline") && offline.contains("hc machine ls"));
    assert!(offline.contains("Activity incomplete") && !offline.contains("0 jobs"));
    let mut w = world();
    w.machines.push(w.machines[2].clone());
    w.machines[2].state = "unreachable".into();
    discover(&mut p, w);
    assert_eq!(p.order.len(), 3);
    assert!(p.selected().unwrap().reachable());
    let mut w = world();
    w.machines.pop();
    discover(&mut p, w);
    assert_eq!(p.selected().unwrap().name, "studio");
}

#[test]
fn pending_login_has_its_own_row_until_the_core_is_known() {
    let mut p = fixture();
    p.key(Key::End);
    let mut w = world();
    w.machines.push(machine("other"));
    for m in &mut w.machines[2..] {
        m.id.clear();
        m.state = "needs_login".into();
    }
    discover(&mut p, w);
    let pending = frame(&mut p, 80, 24);
    assert_eq!(p.order.len(), 4);
    assert!(pending.contains("hc machine login mini") && pending.contains("other"), "{pending}");
    let mut w = world();
    w.machines.swap(1, 2);
    discover(&mut p, w);
    assert_eq!(p.selected().unwrap().id, "mini-id");
    assert!(frame(&mut p, 80, 24).contains("Checking capacity"));
}

#[test]
fn distinguish_checking_empty_paused_partial_stale_and_offline() {
    let mut p = Panel::default();
    assert!(frame(&mut p, 80, 24).contains("Reading computers"));
    let mut w = world();
    w.machines.truncate(1);
    w.terminals.clear();
    discover(&mut p, w);
    assert!(frame(&mut p, 80, 24).contains("Checking"));
    p.apply(Update::Peer("local-id".into(), Box::default(), report("local-id")));
    let empty = frame(&mut p, 80, 24);
    assert!(empty.contains("Capacity unknown") && empty.contains("herdr-pool init"));
    let mut p = fixture();
    let policy = p.view.peers.get_mut("studio-id").unwrap().capacity.as_mut().unwrap().policy.as_mut().unwrap();
    policy.paused = true;
    let paused = frame(&mut p, 80, 24);
    assert!(paused.contains("Paused") && paused.contains("Current work") && paused.contains("mini/t7"));
    p.reports.get_mut("mini-id").unwrap().observed_at -= Duration::from_secs(30);
    p.key(Key::End);
    assert!(frame(&mut p, 80, 24).contains("Stale reading"));
    p.apply(Update::Lost);
    let stale = frame(&mut p, 80, 24);
    assert!(stale.contains("Disconnected") && stale.contains("Last known work") && !stale.contains("25%"));
}

#[test]
fn limits_and_each_login_explain_what_can_start() {
    let mut p = fixture();
    for (state, remedy) in [
        (AgentState::Expired, "claude auth login"),
        (AgentState::Missing, "Install claude on studio"),
        (AgentState::Unverified, "herdr-pool doctor --refresh"),
        (AgentState::SignedIn, "Working"),
    ] {
        p.reports.get_mut("studio-id").unwrap().agents.get_mut("claude").unwrap().state = state;
        let host = frame(&mut p, 80, 24);
        assert!(host.contains(&format!("claude {}", state.label())) && host.contains(remedy), "{host}");
    }
    p.reports.get_mut("studio-id").unwrap().load.as_mut().unwrap().load1 = 16.0;
    let busy = frame(&mut p, 80, 24);
    assert!(busy.contains("High CPU") && busy.contains("high CPU load blocks compute only"), "{busy}");
    assert!(busy.contains("7 free") && !busy.contains("2 free"), "{busy}");
    assert!(p.computers()[1].info.agent_unavailable.is_none());
    p.reports.get_mut("studio-id").unwrap().load.as_mut().unwrap().mem_free = 5;
    let low = frame(&mut p, 120, 36);
    assert!(low.contains("Low memory") && low.contains("low free memory") && !low.contains("7 free"), "{low}");
    let mut w = world();
    w.machines[1].conf.disabled = true;
    discover(&mut p, w);
    let manual = frame(&mut p, 80, 24);
    assert!(manual.contains("Manual only") && manual.contains("--on studio"), "{manual}");
    p.key(Key::End);
    let full = frame(&mut p, 80, 24);
    assert!(full.contains("Job limit") && full.contains("1 reserved, 0 free"), "{full}");
}

#[test]
fn narrow_resize_help_scrolling_and_long_names() {
    let mut p = fixture();
    let mut w = world();
    for n in 0..28 {
        w.machines.push(machine(&format!("computer-with-a-very-long-name-number-{n}")));
    }
    discover(&mut p, w);
    for (width, height) in [(80, 24), (65, 16), (40, 12), (21, 6), (10, 4), (1, 1), (120, 36)] {
        frame(&mut p, width, height);
        p.key(Key::End);
        let last = frame(&mut p, width, height);
        if width >= 40 {
            assert!(last.lines().any(|l| l.contains("> comp") && l.contains("r-27")), "{last}");
        }
        assert_eq!(p.selected, 30);
        p.key(Key::Home);
    }
    p.key(Key::Down);
    p.key(Key::Enter);
    frame(&mut p, 40, 9);
    assert_eq!(p.focus, Focus::Details);
    p.key(Key::PageDown);
    assert!(p.scroll > 0);
    p.key(Key::End);
    assert!(frame(&mut p, 40, 9).contains("herdr-pool ls --all"));
    p.key(Key::PageUp);
    assert!(frame(&mut p, 40, 9).contains("mini/t7"));
    frame(&mut p, 120, 36);
    assert_eq!(p.scroll, 0);
    p.key(Key::Right);
    assert_eq!(p.selected().unwrap().name, "mini");
    p.key(Key::Char('?'));
    assert!(frame(&mut p, 80, 24).contains("Keyboard controls"));
    p.key(Key::Esc);
    assert_eq!(p.focus, Focus::Overview);
    assert_eq!(p.key(Key::Char('r')), Action::Refresh);
    assert_eq!(p.key(Key::Char('q')), Action::Quit(0));
    assert_eq!(p.key(Key::Quit), Action::Quit(130));
}
