use super::*;
use crate::config::{Defaults, MachineConf};
use crate::context::Repository;
use crate::policy::{Limits, Work, DOC};
use crate::pool::{Load, Me, PROBE_LABEL, RUN, TREE};
use crate::readiness::{Agent, AgentState, Arch, Connection, Os, Report};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

static LIGHT: Load = Load { ncpu: 4, load1: 0.4, mem_free: 80, mem_gb: 16.0, model: String::new() };
const AGENT: Work<'_> = Work::Agent("codex");
const COMPUTE: Work<'_> = Work::Compute;

fn ready(core: &str) -> Report {
    let now = Instant::now();
    Report {
        core_id: core.into(),
        connection: Connection::Connected,
        failure: None,
        observed_at: now,
        os: Os::Linux,
        arch: Arch::X86_64,
        load: Some(LIGHT.clone()),
        tools: BTreeMap::new(),
        agents: [("codex".into(), Agent { state: AgentState::SignedIn, checked_at: now })].into(),
    }
}

fn request<'a>(work: Work<'a>, report: &'a Report) -> Request<'a> {
    Request { work, caller: Limits::default(), needs: &[], pinned: false, report }
}

fn machine(name: &str, id: &str) -> Machine {
    Machine {
        name: name.into(),
        on: (name != "local").then(|| name.into()),
        id: id.into(),
        host: "computer".into(),
        ssh: None,
        state: "connected".into(),
        why: None,
        version: String::new(),
        conf: MachineConf::default(),
        load: None,
        agents: 0,
        jobs: 0,
    }
}

fn both(cap: u32) -> Policy {
    Policy {
        agents: ["codex".into()].into(),
        lend_compute: true,
        limits: Limits { max_agents: cap, max_jobs: cap, ..Limits::default() },
        ..Policy::default()
    }
}

fn capacity(cap: u32) -> Capacity {
    Capacity { policy: Some(both(cap)), ..Capacity::default() }
}

#[test]
fn busy_laptop_hosts_the_only_login_and_helper_takes_the_compute() {
    let machines = [machine("local", "laptop"), machine("mini", "desktop")];
    let busy = Report { load: Some(Load { load1: 40.0, ..LIGHT.clone() }), ..ready("laptop") };
    let idle = ready("laptop");
    let mut helper_report = ready("desktop");
    helper_report.agents.get_mut("codex").unwrap().state = AgentState::SignedOut;
    let mut laptop = capacity(1);
    laptop.jobs.live = 1;
    let helper = capacity(1);
    let agent = request(AGENT, &busy);
    let compute = Request { work: COMPUTE, ..agent };
    let agents = rank(&machines, |i, m| match i {
        0 => laptop.score(m, agent),
        _ => helper.score(m, request(AGENT, &helper_report)),
    });
    assert_eq!(agents.eligible, [0]);
    assert_eq!(agents.excluded, [(1, "agent signed out".into())]);
    let jobs = rank(&machines, |i, m| match i {
        0 => laptop.score(m, compute),
        _ => helper.score(m, request(COMPUTE, &helper_report)),
    });
    assert_eq!(jobs.eligible, [1]);
    assert_eq!(jobs.excluded[0].1, "job limit reached");
    let host = &machines[0];
    laptop.jobs.live = 0;
    assert_eq!(laptop.score(host, compute).unwrap_err().msg, "high CPU load");
    assert!(laptop.score(host, request(COMPUTE, &idle)).is_ok());
    laptop.agents.pending = 1;
    assert_eq!(laptop.score(host, agent).unwrap_err().msg, "agent limit reached");
    laptop.agents.pending = 0;
    let low = Report { load: Some(Load { mem_free: 9, ..LIGHT.clone() }), ..busy.clone() };
    let low_mem = request(AGENT, &low);
    assert_eq!(laptop.score(host, low_mem).unwrap_err().msg, "low free memory");
    laptop.policy.as_mut().unwrap().limits.max_jobs = 0;
    assert!(laptop.score(host, agent).is_ok());
    assert!(laptop.score(host, request(COMPUTE, &idle)).is_err());
    laptop.policy.as_mut().unwrap().limits = Limits { max_agents: 0, ..Limits::default() };
    assert!(laptop.score(host, agent).is_err());
    assert!(laptop.score(host, request(COMPUTE, &idle)).is_ok());
}

#[test]
fn ranking_is_stable_and_uses_effective_fill_cpu_memory_weight_and_all_tags() {
    let mut machines = [machine("z", "z"), machine("b", "a"), machine("alias", "a")];
    let mut loads = [LIGHT.clone(), LIGHT.clone()];
    let mut caps = [capacity(1), capacity(2)];
    let choose = |machines: &[Machine], loads: &[Load], caps: &[Capacity]| {
        rank(machines, |i, m| {
            let at = i.min(1);
            let report = Report { load: Some(loads[at].clone()), ..ready(&m.id) };
            caps[at].score(m, request(COMPUTE, &report))
        })
        .eligible
    };
    assert_eq!(choose(&machines, &loads, &caps), [2, 0], "tie broken by core ID, then alias");
    loads[1] = Load { ncpu: 2, ..LIGHT.clone() };
    assert_eq!(choose(&machines, &loads, &caps), [0, 2]);
    loads[1] = Load { mem_free: 20, ..LIGHT.clone() };
    assert_eq!(choose(&machines, &loads, &caps), [0, 2]);
    machines[1].conf.weight = Some(3.0);
    assert_eq!(choose(&machines, &loads, &caps), [1, 0]);
    machines[1].conf.weight = None;
    loads[1] = LIGHT.clone();
    caps[1].jobs.pending = 1;
    assert_eq!(choose(&machines, &loads, &caps), [0, 2]);
    caps[1].jobs = Slots { live: 1, pending: 0 };
    assert_eq!(choose(&machines, &loads, &caps), [0, 2]);
    caps[0].jobs.live = 1;
    assert_eq!(choose(&machines, &loads, &caps), [2]);
    let tags = ["gpu".into(), "mac".into()];
    machines[0].conf.tags = tags.to_vec();
    machines[1].conf.tags = vec!["mac".into()];
    machines[2].state = "unreachable".into();
    let result = rank(&machines, |_, m| capacity(1).score(m, Request { needs: &tags, ..request(COMPUTE, &ready(&m.id)) }));
    assert_eq!(result.eligible, [0]);
    assert_eq!(result.excluded, [(1, "missing a required tag".into()), (2, "unreachable".into())]);
}

#[test]
fn a_pin_only_overrides_manual_only_placement() {
    let mut m = machine("studio", "target");
    m.conf.disabled = true;
    let mut cap = capacity(1);
    let good = ready(&m.id);
    for work in [AGENT, COMPUTE] {
        let pinned = Request { pinned: true, ..request(work, &good) };
        assert!(cap.score(&m, request(work, &good)).is_err());
        assert!(cap.score(&m, pinned).is_ok());
        let old = Instant::now() - Duration::from_secs(60);
        for report in [Report { load: None, ..good.clone() }, Report { observed_at: old, ..good.clone() }] {
            let err = cap.score(&m, Request { report: &report, ..pinned }).unwrap_err();
            assert!(err.msg.contains("stale"));
        }
        let p = cap.policy.as_mut().unwrap();
        p.paused = true;
        assert_eq!(cap.score(&m, pinned).unwrap_err().msg, "paused");
        cap.policy.as_mut().unwrap().paused = false;
    }
    let missing_cpu = Load { ncpu: 0, load1: f64::NAN, ..LIGHT.clone() };
    let report = Report { load: Some(missing_cpu), ..good };
    let agent = Request { pinned: true, ..request(AGENT, &report) };
    assert!(cap.score(&m, agent).unwrap().is_finite());
    assert!(cap.score(&m, Request { work: COMPUTE, ..agent }).is_err());
    cap.policy = None;
    assert!(cap.score(&m, agent).is_err());
}

#[test]
fn admission_binds_policy_to_the_resolved_executable_and_a_fresh_report_on_this_core() {
    let (mut hc, m) = Client::new(1);
    let mut report = ready(&m.id);
    let executable = "/opt/tools/codex";
    let work = Work::Agent(executable);
    let ctx = job(&m, "shop");
    let admit = |hc: &mut Client, report: &Report| reserve(hc, &m, &ctx, Request { pinned: true, ..request(work, report) });
    // A cached result for a different executable does not authorize it.
    assert!(admit(&mut hc, &report).is_err());
    let mut login = report.agents["codex"];
    login.checked_at -= Duration::from_secs(60);
    report.agents.insert(executable.into(), login);
    assert!(admit(&mut hc, &report).is_err());
    report.agents.insert(executable.into(), report.agents["codex"]);
    assert!(admit(&mut hc, &Report { core_id: "elsewhere".into(), ..report.clone() }).is_err());
    assert!(admit(&mut hc, &Report { failure: Some(crate::readiness::Failure::TimedOut), ..report.clone() }).is_err());
    assert_eq!(hc.core().doc["reservations"], json!({}));
    let mut permit = admit(&mut hc, &report).unwrap();
    permit.cancel(&mut hc, &m).unwrap();
}

// One destination with real version checks shared by callers with distinct
// names for it. No tree document or repository-specific lock exists here.
#[derive(Default)]
struct Core {
    doc: Value,
    version: u64,
    host: Option<Policy>,
    host_reads: usize,
    rows: Vec<Value>,
    reads: usize,
    lists: usize,
    conflicts: usize,
    peak: usize,
    gone: bool,
    removed: bool,
    race: Option<fn(&mut Core)>,
    lose_reply: bool,
}

#[derive(Clone, Default)]
struct Client {
    core: Arc<Mutex<Core>>,
    first: Option<Arc<Barrier>>,
}

impl Client {
    fn new(cap: u32) -> (Self, Machine) {
        let mut hc = Self::default();
        let m = machine("studio", "destination");
        hc.policy(&m, Some(both(cap)));
        (hc, m)
    }

    fn policy(&mut self, m: &Machine, p: Option<Policy>) {
        Snapshot::read(self, m).unwrap().save_policy(self, m, p).unwrap();
    }

    fn core(&self) -> std::sync::MutexGuard<'_, Core> {
        self.core.lock().unwrap()
    }
}

impl Documents for Client {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)> {
        assert_eq!(name, DOC);
        if on.is_none() {
            let mut c = self.core();
            c.host_reads += 1;
            return Ok((json!({"schema":1,"core_id":"caller","policy":c.host,"reservations":{}}), 1));
        }
        assert!(matches!(on, Some("office" | "studio")));
        let result = {
            let mut c = self.core();
            c.reads += 1;
            (c.doc.clone(), c.version)
        };
        // Both readers see the same version before either can try to write.
        if let Some(first) = self.first.take() {
            first.wait();
        }
        Ok(result)
    }

    fn set(&mut self, _: Option<&str>, name: &str, doc: &Value, version: u64) -> Result<bool> {
        assert_eq!(name, DOC);
        let mut c = self.core();
        if let Some(race) = c.race.take() {
            race(&mut c);
            c.version += 1;
        }
        if c.version != version {
            c.conflicts += 1;
            return Ok(false);
        }
        c.version += 1;
        c.doc = doc.clone();
        c.peak = c.peak.max(doc["reservations"].as_object().unwrap().len());
        if c.lose_reply {
            c.lose_reply = false;
            fail!("lost write reply");
        }
        Ok(true)
    }
}

impl Monitor for Client {
    fn world(&mut self) -> Result<World> {
        let mut c = self.core();
        c.lists += 1;
        Ok(World {
            me: Me { name: "home".into(), id: "caller".into(), version: String::new() },
            machines: vec![machine("local", "caller"), machine("office", "destination"), machine("studio", "destination")],
            terminals: c.rows.clone(),
        })
    }

    fn process_gone(&mut self, owner: &Machine, pid: u32) -> bool {
        assert_eq!(owner.id, "caller");
        assert_eq!(pid, std::process::id());
        self.core().gone
    }

    fn terminal_removed(&mut self, m: &Machine, local: &str) -> bool {
        assert_eq!(m.id, "destination");
        assert_eq!(local, "t7");
        self.core().removed
    }
}

fn job(m: &Machine, key: &str) -> JobContext {
    let repo = Repository {
        key: key.into(),
        fresh: false,
        setup: Some("echo private-setup".into()),
        setup_when: None,
        rules: Default::default(),
    };
    JobContext::new("caller", m, &Defaults::default(), Some(repo)).unwrap()
}

fn live(local: &str, labels: Value) -> Value {
    json!({"address": format!("studio/{local}"), "state": "live", "labels": labels})
}

#[test]
fn two_callers_race_across_repos_at_agent_and_job_caps_of_one_and_two() {
    for work in [AGENT, COMPUTE] {
        for (cap, existing) in [(1, 0), (2, 0), (2, 1)] {
            let (mut client, m) = Client::new(cap);
            let mut winners = Vec::new();
            if existing == 1 {
                winners.push(reserve(&mut client, &m, &job(&m, "another"), request(work, &ready(&m.id))).unwrap());
            }
            client.first = Some(Arc::new(Barrier::new(2)));
            let results = std::thread::scope(|s| {
                let handles = [("studio", "shop"), ("office", "inventory")].map(|(alias, repo)| {
                    let mut hc = client.clone();
                    s.spawn(move || {
                        let m = machine(alias, "destination");
                        reserve(&mut hc, &m, &job(&m, repo), request(work, &ready(&m.id)))
                    })
                });
                handles.map(|h| h.join().unwrap())
            });
            client.first = None;
            for result in results {
                match result {
                    Ok(permit) => winners.push(permit),
                    Err(e) => assert!(e.msg.ends_with("limit reached"), "{e}"),
                }
            }
            assert_eq!(winners.len(), cap as usize);
            assert_eq!(client.core().peak, cap as usize);
            assert_eq!(client.core().conflicts, 1);
            assert!(reserve(&mut client, &m, &job(&m, "third"), request(work, &ready(&m.id))).is_err());
            let saved = client.core().doc.to_string();
            assert!(!saved.contains("private-setup") && !saved.contains("inventory"));
            for mut permit in winners {
                permit.cancel(&mut client, &m).unwrap();
            }
            assert_eq!(client.core().doc["reservations"], json!({}));
        }
    }
}

#[test]
fn conflicts_recheck_policy_and_actual_terminals_instead_of_replaying_a_write() {
    type Race = fn(&mut Core);
    for (race, why) in [
        ((|c: &mut Core| c.doc["policy"]["paused"] = true.into()) as Race, "paused"),
        (|c| c.doc["policy"]["limits"]["max_jobs"] = 0.into(), "job limit reached"),
        (|c| c.rows.push(live("t1", json!({JOB:"old", KIND:"cmd"}))), "job limit reached"),
    ] {
        let (mut hc, m) = Client::new(1);
        hc.core().race = Some(race);
        assert_eq!(reserve(&mut hc, &m, &job(&m, "a"), request(COMPUTE, &ready(&m.id))).unwrap_err().msg, why);
        let c = hc.core();
        assert_eq!((c.reads, c.lists, c.conflicts), (3, 2, 1));
        assert_eq!(c.doc["reservations"], json!({}));
    }
}

#[test]
fn a_helper_retry_rechecks_both_cores_and_intersects_the_original_limits() {
    let (mut hc, m) = Client::new(1);
    let host = machine("local", "caller");
    let mut ctx = job(&host, "shop");
    assert!(reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).is_err());
    let approved = Policy { helpers: [m.id.clone()].into(), ..both(1) };
    ctx.add_helper(&approved, &m, &Defaults::default()).unwrap();
    hc.core().host = Some(approved);
    ctx.targets.get_mut(&m.id).unwrap().limits.max_jobs = 0;
    assert_eq!(reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap_err().msg, "job limit reached");
    ctx.targets.get_mut(&m.id).unwrap().limits.max_jobs = 2;
    hc.core().race = Some(|c| c.host = None);
    assert!(reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap_err().msg.contains("no longer approves"));
    let c = hc.core();
    assert_eq!((c.host_reads, c.conflicts), (3, 1));
    assert_eq!(c.doc["reservations"], json!({}));
}

#[test]
fn a_lost_start_intent_reply_is_read_back_before_dispatch_and_never_replayed() {
    let (mut hc, m) = Client::new(1);
    let mut permit = reserve(&mut hc, &m, &job(&m, "shop"), request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"check", KIND:"cmd"});
    hc.core().lose_reply = true;
    permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    assert_eq!(hc.core().version, 3);
    assert!(permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).is_err());
    let mut stale = live("t7", labels.clone());
    stale["address"] = "office/t7".into();
    stale["state"] = "exited".into();
    hc.core().rows = vec![stale, live("t7", labels)];
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs, Slots { live: 1, pending: 0 });
    // A competing reader already witnessed t7. A stale acknowledgement
    // cannot substitute a different terminal, even if the list goes empty.
    hc.core().rows.clear();
    assert!(permit.started(&mut hc, &m, "t9").is_err());
    assert!(permit.finish(&mut hc, &m, Confirmed::NeverStarted).is_err());
    permit.started(&mut hc, &m, "t7").unwrap();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 1);
}

#[test]
fn lost_reservation_reply_is_not_a_retry_and_unknown_records_fail_closed() {
    let (mut hc, m) = Client::new(1);
    let ctx = job(&m, "repo");
    hc.core().lose_reply = true;
    assert_eq!(reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap_err().msg, "lost write reply");
    assert_eq!(hc.core().lists, 1);
    assert!(reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap_err().msg.contains("already"));
    hc.core().doc["reservations"][&ctx.operation_id]["future_setting"] = true.into();
    let before = hc.core().version;
    assert!(refresh(&mut hc, &m).is_err());
    assert!(reserve(&mut hc, &m, &job(&m, "other"), request(COMPUTE, &ready(&m.id))).is_err());
    assert_eq!(hc.core().version, before);
}

#[test]
fn pending_manual_legacy_and_labeled_work_count_once_even_through_two_aliases() {
    let (mut hc, m) = Client::new(6);
    let ctx = job(&m, "repo");
    let mut p = reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"job", KIND:"cmd", TREE:"repo/1"});
    p.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    assert_eq!(labels[OPERATION], ctx.operation_id);
    assert_eq!(labels[PARENT], ctx.parent_id);
    assert_eq!(labels[TREE], "repo/1");
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs, Slots { live: 0, pending: 1 });
    hc.core().rows = vec![
        live("t7", labels.clone()),
        json!({"address":"office/t7","state":"live","labels":labels}),
        live("t8", json!({JOB:"old-job"})),
        live("t9", json!({JOB:"tests", KIND:"shard", RUN:"tests"})),
        live("ta", json!({JOB:"tests", KIND:"shard", RUN:"tests"})),
        live("tb", json!({JOB:"old-agent", KIND:"agent"})),
        live("tc", json!({PROBE_LABEL:"1"})),
        json!({"address":"studio/td","state":"live","status":{"state":"working"}}),
        json!({"address":"studio/te","state":"live","status":{"state":"idle"}}),
        json!({"address":"studio/tf","state":"exited","labels":{JOB:"old"}}),
        json!({"address":"t1","state":"live","labels":{JOB:"another-core"}}),
    ];
    let snap = Snapshot::read(&mut hc, &m).unwrap();
    let seen = inspect(&hc.world().unwrap(), &m, &snap).unwrap();
    assert_eq!(seen.jobs, Slots { live: 4, pending: 0 });
    assert_eq!(seen.agents, Slots { live: 2, pending: 0 });
    assert!(
        reserve(&mut hc, &m, &job(&m, "other"), request(COMPUTE, &ready(&m.id))).is_err(),
        "caller also caps jobs at two"
    );
    let current = refresh(&mut hc, &m).unwrap();
    assert_eq!(seen.jobs, current.jobs);
    p.started(&mut hc, &m, "studio/t7").unwrap();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 4);
}

#[test]
fn cold_agent_install_has_a_separate_compute_slot_only_until_setup_finishes() {
    let (mut hc, m) = Client::new(1);
    let agent = job(&m, "shop");
    let mut host = reserve(&mut hc, &m, &agent, request(AGENT, &ready(&m.id))).unwrap();
    let install = agent.next_operation().unwrap();
    let mut setup = reserve(&mut hc, &m, &install, request(COMPUTE, &ready(&m.id))).unwrap();
    setup.dispatch(&mut hc, &m, &mut json!({}), AfterExit::Release).unwrap();
    let during = refresh(&mut hc, &m).unwrap();
    assert_eq!((during.agents.pending, during.jobs.pending), (1, 1));
    let other = job(&m, "other");
    assert!(reserve(&mut hc, &m, &other, request(COMPUTE, &ready(&m.id))).is_err());
    setup.finish(&mut hc, &m, Confirmed::Exited).unwrap();
    let after = refresh(&mut hc, &m).unwrap();
    assert_eq!((after.agents.pending, after.jobs.used()), (1, 0));
    let mut next = reserve(&mut hc, &m, &other, request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"codex", KIND:"agent"});
    host.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    hc.core().rows.push(live("t7", labels));
    let running = refresh(&mut hc, &m).unwrap();
    assert_eq!((running.agents.live, running.agents.pending, running.jobs.pending), (1, 0, 1));
    next.cancel(&mut hc, &m).unwrap();
    assert_eq!(refresh(&mut hc, &m).unwrap().agents.used(), 1);
}

#[test]
fn a_lane_holds_one_job_slot_between_shards_and_a_late_exit_cannot_take_it() {
    let (mut hc, m) = Client::new(1);
    let mut lane = reserve(&mut hc, &m, &job(&m, "app"), request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"suite", RUN:"suite", KIND:"shard"});
    lane.dispatch(&mut hc, &m, &mut labels, AfterExit::Hold).unwrap();
    hc.core().rows.push(live("t6", labels.clone()));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs, Slots { live: 1, pending: 0 });
    assert!(lane.finish(&mut hc, &m, Confirmed::Exited).is_err());
    hc.core().rows[0]["state"] = "exited".into();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs, Slots { live: 0, pending: 1 });
    lane.finish(&mut hc, &m, Confirmed::Exited).unwrap();
    assert!(reserve(&mut hc, &m, &job(&m, "other"), request(COMPUTE, &ready(&m.id))).is_err());
    lane.dispatch(&mut hc, &m, &mut labels, AfterExit::Hold).unwrap();
    assert!(lane.find(&mut hc, &m).unwrap().is_none(), "old exit belongs to a different step");
    hc.core().gone = true;
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    hc.core().rows.push(live("t7", labels));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs, Slots { live: 1, pending: 0 });
    hc.core().rows[1]["state"] = "exited".into();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0);
}

#[test]
fn old_live_preparation_is_preserved_and_provably_abandoned_preparation_is_fenced() {
    let (mut hc, m) = Client::new(1);
    let ctx = job(&m, "shop");
    let mut old = reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap();
    hc.core().doc["reservations"][&ctx.operation_id]["since_ms"] = 0.into();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 1);
    assert!(reserve(&mut hc, &m, &job(&m, "other"), request(COMPUTE, &ready(&m.id))).is_err());
    hc.core().gone = true;
    let mut other = reserve(&mut hc, &m, &job(&m, "other"), request(COMPUTE, &ready(&m.id))).unwrap();
    hc.core().gone = false;
    assert!(old.dispatch(&mut hc, &m, &mut json!({}), AfterExit::Release).is_err());
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 1);
    other.cancel(&mut hc, &m).unwrap();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0);
}

#[test]
fn uncertain_start_stays_counted_until_confirmed_exit_or_verified_removal() {
    let (mut hc, m) = Client::new(1);
    let ctx = job(&m, "shop");
    let mut permit = reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"check", KIND:"cmd"});
    permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    assert!(permit.cancel(&mut hc, &m).is_err());
    assert!(permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).is_err());
    hc.core().gone = true;
    assert!(permit.find(&mut hc, &m).unwrap().is_none());
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    assert!(reserve(&mut hc, &m, &job(&m, "second"), request(COMPUTE, &ready(&m.id))).is_err());
    hc.core().rows.push(live("t7", labels));
    assert_eq!(permit.find(&mut hc, &m).unwrap().unwrap()["address"], "studio/t7");
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.live, 1);
    assert!(permit.finish(&mut hc, &m, Confirmed::NeverStarted).is_err());
    {
        let mut c = hc.core();
        c.rows[0]["state"] = "lost".into();
        c.rows[0]["signal"] = 9.into();
    }
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1, "kept terminal may recover");
    hc.core().rows.clear();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    hc.core().removed = true;
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0);
}

#[test]
fn rejected_dispatch_with_duplicate_or_conflicting_terminals_keeps_the_slot() {
    let (mut hc, m) = Client::new(1);
    let ctx = job(&m, "shop");
    let mut permit = reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"check", KIND:"cmd"});
    permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    for conflicting in [live("t8", labels.clone()), live("t7", json!({JOB:"other", KIND:"cmd"}))] {
        hc.core().rows = vec![live("t7", labels.clone()), conflicting];
        assert!(!permit.release_rejected(&mut hc, &m).unwrap());
        hc.core().rows.clear();
        assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    }
    let mut exited = live("t7", labels);
    exited["state"] = "exited".into();
    exited["exit_code"] = 0.into();
    let replacement = live("t7", json!({JOB:"replacement", KIND:"cmd"}));
    for rows in [vec![exited.clone(), replacement.clone()], vec![replacement, exited]] {
        hc.core().rows = rows;
        assert!(!permit.release_rejected(&mut hc, &m).unwrap());
        hc.core().rows.clear();
        assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    }
}

#[test]
fn confirmed_non_start_and_exit_drain_through_pause_lower_limit_and_opt_out() {
    let (mut hc, m) = Client::new(2);
    let mut no = reserve(&mut hc, &m, &job(&m, "app"), request(COMPUTE, &ready(&m.id))).unwrap();
    let mut ok = reserve(&mut hc, &m, &job(&m, "lib"), request(COMPUTE, &ready(&m.id))).unwrap();
    let mut labels = json!({JOB:"cli", KIND:"cmd"});
    no.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    ok.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).unwrap();
    ok.started(&mut hc, &m, "t7").unwrap();
    hc.core().rows.push(live("t7", labels));
    hc.policy(&m, Some(Policy { paused: true, ..both(1) }));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 2);
    no.finish(&mut hc, &m, Confirmed::NeverStarted).unwrap();
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.live, 1);
    assert_eq!(reserve(&mut hc, &m, &job(&m, "b"), request(COMPUTE, &ready(&m.id))).unwrap_err().msg, "paused");
    hc.policy(&m, Some(both(1)));
    assert_eq!(reserve(&mut hc, &m, &job(&m, "b"), request(COMPUTE, &ready(&m.id))).unwrap_err().msg, "job limit reached");
    hc.policy(&m, None);
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 1);
    hc.core().rows[0]["state"] = "finished".into();
    let snap = Snapshot::read(&mut hc, &m).unwrap();
    assert_eq!(inspect(&hc.world().unwrap(), &m, &snap).unwrap().jobs.used(), 0);
    assert_eq!(snap.reservations().len(), 1, "the passive view never writes");
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0);
    ok.finish(&mut hc, &m, Confirmed::Exited).unwrap();
    assert_eq!(hc.core().doc["reservations"], json!({}));
}

/// Separate CLI processes test real Hc framing, process death and the actual
/// checksum / installer shell. Only the core is simulated.
#[test]
fn shared_install_rpc() {
    let Ok(mode) = std::env::var("HERDR_POOL_FIXTURE_INSTALL") else {
        let run = std::process::Command::new("python3")
            .args(["-I", "-S", "tests/capacity_hc.py"])
            .arg(std::env::current_exe().unwrap())
            .output();
        match run {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("install fixture needs Python 3"),
            other => {
                let out = other.unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        return;
    };
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(std::env::var_os("HERDR_POOL_HC").unwrap(), home.join("hc"));
    let mut hc = Hc::connect().unwrap();
    let m = machine("studio", "destination");
    let ctx = job(&m, "shop");
    if mode == "interrupted" {
        Snapshot::read(&mut hc, &m).unwrap().save_policy(&mut hc, &m, Some(both(1))).unwrap();
        let _lost = reserve(&mut hc, &m, &ctx, request(COMPUTE, &ready(&m.id))).unwrap();
        assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
        return;
    }
    assert_eq!(mode, "setup");
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0, "the previous caller exited before dispatch");
    let env = Env::from([("PATH".into(), "/usr/bin:/bin".into()), ("PRIVATE".into(), "fixture-canary".into())]);
    let install = Install { key: "shop", slot: 1, cmd: "cat lock >> runs", files: &["lock".into()], env: &env };
    let busy = Report { load: Some(Load { load1: 20.0, ..LIGHT.clone() }), ..ready(&m.id) };
    let idle = ready(&m.id);
    let cpu = request(AGENT, &busy);
    let mut agent = reserve(&mut hc, &m, &ctx, cpu).unwrap();
    let setup = |permit: &mut Permit, hc: &mut Hc, req| permit.setup(hc, &m, &ctx, req, &install);
    let blocked = setup(&mut agent, &mut hc, cpu).err().unwrap();
    assert!(matches!(blocked, SetupFailure::NeverStarted(e) if e.msg == "high CPU load"));
    assert!(matches!(setup(&mut agent, &mut hc, request(AGENT, &idle)).unwrap(), Setup::Ran));
    let after = refresh(&mut hc, &m).unwrap();
    assert_eq!((after.agents.pending, after.jobs.used()), (1, 0));
    let other = job(&m, "shop");
    let mut lane = reserve(&mut hc, &m, &other, request(COMPUTE, &ready(&m.id))).unwrap();
    assert!(matches!(setup(&mut agent, &mut hc, cpu).unwrap(), Setup::Warm));
    let tree = home.join(".herdr-pool/trees/shop/1");
    assert_eq!(std::fs::read_to_string(tree.join("runs")).unwrap(), "one\n");
    std::fs::write(tree.join("lock"), "two\n").unwrap();
    let full = setup(&mut agent, &mut hc, request(AGENT, &idle)).err().unwrap();
    assert!(matches!(full, SetupFailure::NeverStarted(e) if e.msg == "job limit reached"));
    agent.cancel(&mut hc, &m).unwrap();
    assert!(matches!(lane.setup(&mut hc, &m, &other, request(COMPUTE, &ready(&m.id)), &install).unwrap(), Setup::Ran));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1);
    lane.cancel(&mut hc, &m).unwrap();
    assert_eq!(std::fs::read_to_string(tree.join("runs")).unwrap(), "one\ntwo\n");
    let failed = Install { cmd: "exit 17", ..install };
    let mut next = reserve(&mut hc, &m, &ctx, request(AGENT, &ready(&m.id))).unwrap();
    let result = next.setup(&mut hc, &m, &ctx, request(AGENT, &ready(&m.id)), &failed);
    assert!(matches!(result, Err(SetupFailure::Exited(_))));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0);
    let uncertain = Install { cmd: "echo once >> delayed", ..install };
    let result = next.setup(&mut hc, &m, &ctx, request(AGENT, &ready(&m.id)), &uncertain);
    assert!(matches!(result, Err(SetupFailure::Uncertain(_))));
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, 1, "the terminal is still invisible");
    assert_eq!(refresh(&mut hc, &m).unwrap().jobs.used(), 0, "hc confirmed the delayed exit");
    assert_eq!(std::fs::read_to_string(tree.join("delayed")).unwrap(), "once\n");
    next.cancel(&mut hc, &m).unwrap();

    // Two independent hc connect processes share the destination document.
    // The fixture gives their first reads the very same version.
    for cap in [1, 2] {
        Snapshot::read(&mut hc, &m).unwrap().save_policy(&mut hc, &m, Some(both(cap))).unwrap();
        std::fs::copy(home.join("capacity.json"), home.join("simultaneous.json")).unwrap();
        let results = std::thread::scope(|s| {
            let handles = [("studio", "shop"), ("office", "inventory")].map(|(alias, repo)| {
                s.spawn(move || {
                    let mut caller = Hc::connect().unwrap();
                    let m = machine(alias, "destination");
                    reserve(&mut caller, &m, &job(&m, repo), request(COMPUTE, &ready(&m.id)))
                })
            });
            handles.map(|h| h.join().unwrap())
        });
        assert_eq!(refresh(&mut hc, &m).unwrap().jobs.pending, cap);
        for result in results {
            match result {
                Ok(mut permit) => permit.cancel(&mut hc, &m).unwrap(),
                Err(e) => assert_eq!(e.msg, "job limit reached"),
            }
        }
    }
}

#[test]
fn device_claim_is_atomic_across_aliases_and_held_until_a_proven_exit() {
    let (mut client, m) = Client::new(4);
    client.first = Some(Arc::new(Barrier::new(2)));
    let choices = vec![vec!["a".repeat(64), "b".repeat(64)]];
    let mut winners = std::thread::scope(|s| {
        let handles = ["studio", "office"].map(|alias| {
            let mut hc = client.clone();
            let choices = &choices;
            s.spawn(move || {
                let m = machine(alias, "destination");
                reserve_devices(&mut hc, &m, &job(&m, alias), request(COMPUTE, &ready(&m.id)), choices).unwrap()
            })
        });
        handles.map(|h| h.join().unwrap())
    });
    client.first = None;
    assert_ne!(winners[0].devices(), winners[1].devices());
    assert_eq!(client.core().conflicts, 1);
    let req = ready(&m.id);
    let conflict = |client:&mut Client| {
        reserve_devices(client, &m, &job(&m,"third"), request(AGENT, &req), &choices)
    };
    assert!(conflict(&mut client).unwrap_err().msg.contains("reserved"));
    let mut labels = json!({JOB:"device", KIND:"cmd"});
    winners[0].dispatch(&mut client, &m, &mut labels, AfterExit::Hold).unwrap();
    // A caller cannot release a lost start by waiting or seeing an empty list.
    assert_eq!(refresh(&mut client, &m).unwrap().devices.len(), 2);
    assert!(conflict(&mut client).is_err());
    winners[0].finish(&mut client, &m, Confirmed::NeverStarted).unwrap();
    let mut replacement = conflict(&mut client).unwrap();
    assert_eq!(replacement.devices(),winners[0].devices());
    replacement.cancel(&mut client,&m).unwrap();
    winners[1].cancel(&mut client,&m).unwrap();
    let mut plain = reserve(&mut client,&m,&job(&m,"plain"),request(COMPUTE,&req)).unwrap();
    assert!(!client.core().doc.to_string().contains("devices"));
    plain.cancel(&mut client,&m).unwrap();
}

/// Several cores, each with its own document. A caller sees some of them.
#[derive(Clone)]
struct Cores {
    docs: Arc<Mutex<BTreeMap<String, (Value, u64)>>>,
    sees: Vec<&'static str>,
}

impl Cores {
    fn new() -> Self {
        let mut hc = Self { docs: Arc::default(), sees: vec!["local", "studio", "mini"] };
        for name in ["studio", "mini"] {
            let m = machine(name, name);
            Snapshot::read(&mut hc, &m).unwrap().save_policy(&mut hc, &m, Some(both(1))).unwrap();
        }
        hc
    }

    /// Reserve a phone on one core. The caller hasn't looked elsewhere yet.
    fn reserve(&mut self, name: &str, op: &str, phone: &str) -> Result<(Machine, Permit)> {
        let m = machine(name, name);
        let mut ctx = JobContext::new("local", &m, &Defaults::default(), None).unwrap();
        ctx.operation_id = op.repeat(32);
        let choices = [vec![phone.to_string()]];
        let permit = reserve_devices(self, &m, &ctx, request(COMPUTE, &ready(name)), &choices)?;
        Ok((m, permit))
    }

    fn everywhere(&mut self, permit: &mut Permit, phone: &str) -> Result<bool> {
        let world = self.world().unwrap();
        permit.claim_everywhere(self, &world, phone)
    }

    fn records(&self, name: &str) -> usize {
        self.docs.lock().unwrap().get(name).map_or(0, |(doc, _)| doc["reservations"].as_object().unwrap().len())
    }
}

impl Documents for Cores {
    fn get(&mut self, on: Option<&str>, _: &str) -> Result<(Value, u64)> {
        Ok(self.docs.lock().unwrap().get(on.unwrap_or("local")).cloned().unwrap_or_default())
    }

    fn set(&mut self, on: Option<&str>, _: &str, doc: &Value, version: u64) -> Result<bool> {
        let mut docs = self.docs.lock().unwrap();
        let now = docs.entry(on.unwrap_or("local").into()).or_default();
        if now.1 != version {
            return Ok(false);
        }
        *now = (doc.clone(), version + 1);
        Ok(true)
    }
}

impl Monitor for Cores {
    fn world(&mut self) -> Result<World> {
        let me = Me { name: "local".into(), id: "local".into(), version: String::new() };
        Ok(World { me, machines: self.sees.iter().map(|name| machine(name, name)).collect(), terminals: vec![] })
    }

    fn process_gone(&mut self, _: &Machine, pid: u32) -> bool {
        pid != std::process::id()
    }

    fn terminal_removed(&mut self, _: &Machine, _: &str) -> bool {
        true
    }
}

#[test]
fn a_phone_connected_to_two_computers_goes_to_exactly_one_of_two_racing_callers() {
    let phone = "a".repeat(64);
    let hc = Cores::new();
    for (studio, mini) in [("1", "2"), ("2", "1")].repeat(5) {
        // Both reservations are saved before either caller looks further.
        let saved = Barrier::new(2);
        let won = std::thread::scope(|s| {
            let handles = [("studio", studio), ("mini", mini)].map(|(name, op)| {
                let (mut hc, phone, saved) = (hc.clone(), &phone, &saved);
                s.spawn(move || {
                    let (m, mut permit) = hc.reserve(name, op, phone).unwrap();
                    saved.wait();
                    let won = hc.everywhere(&mut permit, phone).unwrap();
                    if !won {
                        permit.cancel(&mut hc, &m).unwrap();
                    }
                    won.then_some((m, permit))
                })
            });
            handles.map(|h| h.join().unwrap())
        });
        assert_eq!([won[0].is_some(), won[1].is_some()], [studio < mini, mini < studio]);
        assert_eq!((hc.records("studio"), hc.records("mini")), (1, 1), "the work and its mark");
        for (m, mut permit) in won.into_iter().flatten() {
            permit.cancel(&mut hc.clone(), &m).unwrap();
        }
        assert_eq!((hc.records("studio"), hc.records("mini")), (0, 0));
    }
}

#[test]
fn a_mark_holds_the_phone_for_callers_that_cannot_see_its_work_and_takes_no_slot() {
    let phone = "a".repeat(64);
    let mut hc = Cores::new();
    let mut alone = Cores { sees: vec!["mini"], ..hc.clone() };
    let (mini, studio) = (machine("mini", "mini"), machine("studio", "studio"));
    let (_, mut permit) = hc.reserve("studio", "2", &phone).unwrap();
    assert!(hc.everywhere(&mut permit, &phone).unwrap());
    assert_eq!(hc.records("local"), 0, "a computer that doesn't share is only read");
    permit.dispatch(&mut hc, &studio, &mut json!({}), AfterExit::Release).unwrap();
    for caller in [&mut alone, &mut hc] {
        let seen = refresh(caller, &mini).unwrap();
        assert_eq!((seen.jobs.used(), seen.devices.len()), (0, 1));
        assert_eq!(caller.reserve("mini", "1", &phone).unwrap_err().msg, "all matching devices are reserved");
        // Its one job slot is free for something else.
        let (m, mut other) = caller.reserve("mini", "3", &"b".repeat(64)).unwrap();
        other.cancel(caller, &m).unwrap();
    }
    // Without a mark, work that started still never gives way. Don't wait for it.
    hc.docs.lock().unwrap().get_mut("mini").unwrap().0["reservations"] = json!({});
    let (m, mut late) = hc.reserve("mini", "1", &phone).unwrap();
    let asked = Instant::now();
    assert!(!hc.everywhere(&mut late, &phone).unwrap() && asked.elapsed() < YIELD);
    late.cancel(&mut hc, &m).unwrap();
    assert!(hc.everywhere(&mut permit, &phone).unwrap());
    // The work ended, and its caller left long ago. Whoever sees both clears the mark.
    hc.docs.lock().unwrap().get_mut("studio").unwrap().0["reservations"] = json!({});
    refresh(&mut alone, &mini).unwrap();
    assert_eq!(hc.records("mini"), 1);
    let world = hc.world().unwrap();
    clear_marks(&mut hc, &world);
    assert_eq!(hc.records("mini"), 0);
}

#[test]
fn an_old_mark_expires_and_an_unreadable_core_blocks_the_phone() {
    let phone = "a".repeat(64);
    let mut hc = Cores::new();
    let mut alone = Cores { sees: vec!["mini"], ..hc.clone() };
    let mini = machine("mini", "mini");
    let (studio, mut permit) = hc.reserve("studio", "1", &phone).unwrap();
    assert!(hc.everywhere(&mut permit, &phone).unwrap());
    let op = permit.op.clone();
    let age = |ms: u64| {
        let since = crate::state::now_ms() - ms;
        hc.docs.lock().unwrap().get_mut("mini").unwrap().0["reservations"][&op]["since_ms"] = since.into();
    };
    age(MARK_LIFE_MS - 60_000);
    assert_eq!(refresh(&mut alone, &mini).unwrap().devices.len(), 1);
    age(MARK_LIFE_MS + 1);
    // Only for a caller that can't check.
    assert_eq!(refresh(&mut hc.clone(), &mini).unwrap().devices.len(), 1);
    assert!(refresh(&mut alone, &mini).unwrap().devices.is_empty());
    permit.cancel(&mut hc, &studio).unwrap();
    hc.docs.lock().unwrap().get_mut("mini").unwrap().0["schema"] = 9.into();
    let (studio, mut permit) = hc.reserve("studio", "1", &phone).unwrap();
    assert!(hc.everywhere(&mut permit, &phone).is_err());
    permit.cancel(&mut hc, &studio).unwrap();
    assert_eq!(hc.records("studio"), 0);
}
