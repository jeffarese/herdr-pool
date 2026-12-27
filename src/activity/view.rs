//! Build a safe, read-only view. hc terminal addresses are local to the
//! observer. Only the core ID and operation cross the host/helper boundary.
use super::{core_id, fallback, is_id, Book, Entry, Kind, Outcome, State};
use crate::capacity::{self, Capacity};
use crate::hc::{Deadline, Hc};
use crate::policy::Snapshot;
use crate::pool::{self, label, Machine, World, AGENT, HOST, JOB, KIND, OPERATION, PARENT, PROBE_LABEL};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn safe_name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 80
        && !crate::transfer::sensitive(s)
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
}

pub(crate) fn name(s: &str) -> &str {
    if safe_name(s) {
        s
    } else {
        "unknown"
    }
}

pub(crate) fn child(t: &Value) -> bool {
    matches!(label(t, KIND), Some("check" | "preparation" | "prepare" | "install" | "fallback"))
        && label(t, PARENT).is_some_and(is_id)
        && label(t, OPERATION).is_some_and(is_id)
}

pub(crate) fn word(t: &Value) -> String {
    if pool::is_live(t) {
        return t["status"]["state"]
            .as_str()
            .filter(|s| matches!(*s, "working" | "idle" | "blocked" | "done" | "starting" | "waiting" | "running"))
            .unwrap_or("running")
            .into();
    }
    if !capacity::exited(t) {
        return "unknown".into();
    }
    match (t["exit_code"].as_i64(), t["signal"].as_i64()) {
        (Some(0), _) => "exited".into(),
        (Some(code), _) => format!("exit {code}"),
        (_, Some(sig)) => format!("signal {sig}"),
        _ => "finished".into(),
    }
}

fn identity(t: &Value, key: &str) -> Option<String> {
    label(t, key).filter(|id| is_id(id)).map(String::from)
}

fn step(t: &Value) -> u32 {
    label(t, capacity::STEP).and_then(|s| s.parse().ok()).unwrap_or(1)
}

#[derive(Clone, Debug, Serialize)]
pub struct Activity {
    #[serde(flatten)]
    pub entry: Entry,
    pub machine: Option<String>,
    pub address: Option<String>,
    pub step: Option<u32>,
    pub stale: bool,
}

impl Activity {
    fn new(world: &World, mut entry: Entry) -> Self {
        // A missing transition might mean either a stopped caller or a
        // lost start report. Never infer a launch, free a slot or retry.
        // A confirmed terminal still takes precedence in reconcile().
        entry.expire_admission(crate::state::now_ms());
        let peer = entry.execution_id.as_ref().and_then(|id| world.machines.iter().filter(|m| m.id == *id).max_by_key(|m| m.reachable()));
        let stale = !entry.state.complete()
            && (entry.state == State::Unknown || (entry.execution_id.is_some() && peer.is_none_or(|m| !m.reachable())));
        Self { entry, machine: peer.map(|m| name(&m.name).to_string()), address: None, step: None, stale }
    }

    /// The latest step supersedes an earlier install or shard. A terminal
    /// on the actual executor takes precedence over an untrusted fallback.
    fn reconcile(&mut self, world: &World, t: &Value, kind: Kind) {
        let Some(address) = t["address"].as_str() else { return };
        let Some(m) = world.machine_of(address) else { return };
        if !core_id(&m.id) || !safe_name(pool::split_address(address).1) || !safe_name(&m.name) {
            return;
        }
        let step = step(t);
        if self.step.is_some_and(|old| old > step || (step == old && self.entry.state == State::Running && !pool::is_live(t))) {
            return;
        }
        let entry = &mut self.entry;
        let install = kind == Kind::Install && matches!(entry.kind, Kind::Preparation | Kind::Check);
        if install && !pool::is_live(t) {
            return; // the installer finishing says nothing about the check
        }
        if entry.kind == Kind::Fallback && kind != Kind::Fallback {
            entry.reason = None;
            entry.started_ms = None;
            entry.created_ms = t["created_ms"].as_u64().unwrap_or_else(crate::state::now_ms);
        }
        if !install {
            entry.kind = kind;
        }
        self.address = Some(address.into());
        self.step = Some(step);
        self.machine = Some(m.name.clone());
        entry.execution_id = Some(m.id.clone());
        entry.waiting_until_ms = None;
        if matches!(entry.state, State::Waiting | State::Unknown) {
            entry.reason = None;
        }
        self.stale = !m.reachable();
        let start = t["created_ms"].as_u64().unwrap_or(entry.created_ms);
        entry.started_ms = Some(start);
        entry.created_ms = entry.created_ms.min(start);
        entry.updated_ms = entry.updated_ms.max(start);
        entry.outcome = None;
        entry.finished_ms = None;
        if pool::is_live(t) {
            entry.state = State::Running;
        } else if capacity::exited(t) {
            entry.state = State::Finished;
            entry.outcome = t["exit_code"]
                .as_i64()
                .and_then(|c| i32::try_from(c).ok())
                .map(Outcome::Exit)
                .or_else(|| t["signal"].as_i64().and_then(|s| i32::try_from(s).ok()).map(Outcome::Signal));
            let end = t["finished_ms"].as_u64().or_else(|| t["exited_ms"].as_u64());
            entry.updated_ms = entry.updated_ms.max(end.unwrap_or(0));
            entry.finished_ms = Some(entry.updated_ms);
        } else {
            entry.state = State::Unknown;
            self.stale = true;
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Task {
    pub job: String,
    pub kind: String,
    pub agent: Option<String>,
    pub address: String,
    pub machine: String,
    pub core_id: String,
    pub host_id: Option<String>,
    pub parent_id: Option<String>,
    pub operation_id: Option<String>,
    pub state: String,
    pub created_ms: u64,
    pub step: u32,
    pub live: bool,
    pub stale: bool,
    pub activity_known: Option<bool>,
    pub activity: Vec<Activity>,
}

impl Task {
    pub(crate) fn terminal(world: &World, t: &Value) -> Option<Self> {
        if label(t, PROBE_LABEL).is_some() {
            return None;
        }
        let job = name(label(t, JOB)?);
        let address = t["address"].as_str()?;
        let m = world.machine_of(address)?;
        if !safe_name(&m.name) || !safe_name(pool::split_address(address).1) {
            return None;
        }
        let kind = label(t, KIND).filter(|k| child(t) || matches!(*k, "agent" | "cmd" | "shard" | "install")).unwrap_or("?");
        let parent_id = identity(t, PARENT);
        let operation_id = identity(t, OPERATION);
        let shared_agent = kind == "agent" && parent_id.is_some() && operation_id.is_some();
        Some(Self {
            job: job.into(),
            kind: kind.into(),
            agent: label(t, AGENT).filter(|s| kind == "agent" && safe_name(s)).map(String::from),
            address: address.into(),
            machine: m.name.clone(),
            core_id: if core_id(&m.id) { m.id.clone() } else { String::new() },
            host_id: label(t, HOST).filter(|id| core_id(id)).map(String::from),
            parent_id,
            operation_id,
            state: word(t),
            created_ms: t["created_ms"].as_u64().unwrap_or(0),
            step: step(t),
            live: pool::is_live(t),
            stale: !m.reachable() && !capacity::exited(t),
            activity_known: shared_agent.then_some(false),
            activity: Vec::new(),
        })
    }
}

/// One peer's independently refreshable information. Keep the last reading
/// marked stale while disconnected, never manufacture zero reservations.
#[derive(Clone, Default, Debug)]
pub struct Reading {
    pub capacity: Option<Capacity>,
    parents: BTreeMap<String, History>,
}

#[derive(Clone, Default, Debug)]
struct History {
    known: bool,
    entries: Vec<Entry>,
}

fn history(hc: &mut Hc, host: &Machine, parent: &str, operation: &str) -> History {
    let Ok((book, _)) = Book::read(hc, host.on.as_deref(), &host.id, parent) else { return History::default() };
    if book.agent_operation != operation {
        return History::default();
    }
    let mut history = History { known: false, entries: book.entries };
    if let Some(token) = book.report {
        if let Ok(rows) = fallback::read(hc, host, operation, parent, token) {
            history.known = true;
            add_fallbacks(&mut history.entries, operation, rows);
        }
    }
    history
}

pub(super) fn add_fallbacks(entries: &mut Vec<Entry>, operation: &str, rows: Vec<Entry>) {
    for local in rows {
        if local.operation_id == operation {
            continue;
        }
        // A sandbox cannot overwrite an accepted launch, choose a different
        // execution core, or evict host history.
        if let Some(old) = entries.iter_mut().find(|r| r.operation_id == local.operation_id) {
            if old.kind == Kind::Check && old.state == State::Waiting && old.execution_id.is_none() {
                *old = local;
            }
        } else {
            entries.push(local);
        }
    }
}

/// Call from a panel worker with its own deadline-bound connection. No
/// terminal output, command line, or context is copied into a reading.
pub fn read_peer(hc: &mut Hc, world: &World, m: &Machine, capacity: bool) -> Reading {
    let mut reading = Reading::default();
    if !m.reachable() {
        return reading;
    }
    if capacity {
        reading.capacity = Snapshot::read(hc, m).and_then(|s| capacity::inspect(world, m, &s)).ok();
    }
    for t in world.terminals.iter().filter(|t| label(t, KIND) == Some("agent") && label(t, HOST) == Some(&m.id)) {
        let (Some(parent), Some(op)) = (identity(t, PARENT), identity(t, OPERATION)) else { continue };
        if world.machine_of(t["address"].as_str().unwrap_or("")).is_some_and(|peer| peer.id == m.id) {
            reading.parents.entry(parent.clone()).or_insert_with(|| history(hc, m, &parent, &op));
        }
    }
    reading
}

#[derive(Default, Debug)]
pub struct View {
    pub tasks: Vec<Task>,
    pub peers: BTreeMap<String, Reading>,
}

impl View {
    /// No new connections for a legacy ls. For shared jobs fetch host
    /// history in parallel, even when another core has stopped responding.
    pub fn collect(world: &World, limit: &Deadline, capacity: bool) -> Self {
        let hosts: BTreeSet<_> =
            world.terminals.iter().filter(|t| label(t, KIND) == Some("agent")).filter_map(|t| label(t, HOST)).collect();
        let mut unique = BTreeSet::new();
        let queue = world
            .machines
            .iter()
            .filter(|m| m.reachable() && (capacity || hosts.contains(m.id.as_str())) && unique.insert(&m.id))
            .collect::<Vec<_>>();
        let count = queue.len().min(8);
        let queue = std::sync::Mutex::new(queue.into_iter());
        let peers = std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            for _ in 0..count {
                let (queue, tx) = (&queue, tx.clone());
                s.spawn(move || loop {
                    let Some(m) = queue.lock().expect("activity queue").next() else { break };
                    let Ok(mut hc) = Hc::connect_until(limit) else { break };
                    let _ = tx.send((m.id.clone(), read_peer(&mut hc, world, m, capacity)));
                });
            }
            drop(tx);
            rx.into_iter().collect()
        });
        Self::from_readings(world, peers)
    }

    pub fn from_readings(world: &World, peers: BTreeMap<String, Reading>) -> Self {
        let mut tasks: Vec<Task> = Vec::new();
        let mut seen = BTreeMap::new();
        let rows: Vec<_> = world.terminals.iter().filter_map(|row| Task::terminal(world, row).map(|t| (row, t))).collect();
        let parents: BTreeMap<_, _> =
            rows.iter().filter(|(_, t)| t.kind == "agent").filter_map(|(_, t)| Some((t.parent_id.clone()?, t.core_id.clone()))).collect();
        for (row, task) in rows {
            // A helper can still be visible while the agent host is offline.
            // Group it again as soon as its parent comes back into view.
            if child(row)
                && task.parent_id.as_ref().and_then(|id| parents.get(id)).is_some_and(|host| label(row, HOST).is_none_or(|id| id == host))
            {
                continue;
            }
            let key = (task.core_id.clone(), task.operation_id.clone().unwrap_or_else(|| task.address.clone()));
            let index = *seen.entry(key).or_insert(tasks.len());
            if let Some(old) = tasks.get_mut(index) {
                if (task.step, task.live, task.created_ms) > (old.step, old.live, old.created_ms) {
                    *old = task;
                }
            } else {
                tasks.push(task);
            }
        }
        for task in &mut tasks {
            let Some(parent) = task.parent_id.as_ref().filter(|_| task.kind == "agent") else { continue };
            let mut work = BTreeMap::<String, Activity>::new();
            if let Some(history) = peers.get(&task.core_id).and_then(|p| p.parents.get(parent)) {
                task.activity_known = Some(history.known);
                for entry in &history.entries {
                    work.insert(entry.operation_id.clone(), Activity::new(world, entry.clone()));
                }
            }
            for t in world.terminals.iter().filter(|t| child(t) && label(t, PARENT) == Some(parent.as_str())) {
                if label(t, HOST).is_some_and(|id| id != task.core_id) {
                    continue;
                }
                let op = label(t, OPERATION).expect("validated child");
                if task.operation_id.as_deref() == Some(op) {
                    continue;
                }
                let kind = match label(t, KIND) {
                    Some("install") => Kind::Install,
                    Some("check") => Kind::Check,
                    Some("fallback") => Kind::Fallback,
                    _ => Kind::Preparation,
                };
                let item = work.entry(op.into()).or_insert_with(|| {
                    let mut entry = Entry::for_ids(parent, op, &task.core_id, kind, State::Unknown);
                    entry.created_ms = t["created_ms"].as_u64().unwrap_or(entry.created_ms);
                    entry.updated_ms = entry.created_ms;
                    Activity::new(world, entry)
                });
                item.reconcile(world, t, kind);
            }
            task.activity = work.into_values().collect();
            task.activity.sort_by_key(|a| (a.entry.state.complete(), std::cmp::Reverse(a.entry.updated_ms)));
            // hc may retain more exited terminals than both histories
            // combined. Limit earlier results, keeping every active row.
            let active = task.activity.partition_point(|a| !a.entry.state.complete());
            task.activity.truncate(active + 2 * super::MAX_ENTRIES);
        }
        Self { tasks, peers }
    }

    pub fn at(&self, address: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.address == address)
    }
}
