//! Admission for a shared core. The capacity document covers the gap between
//! choosing a machine and seeing its terminal, including preparation. A
//! checkout can live much longer than its slot. Never consult tree leases.

use crate::config::Config;
use crate::context::{is_id, JobContext};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::policy::{valid_name, Documents, Policy, Snapshot};
use crate::pool::{self, label, terminal_kind, Kind, Machine, World, JOB, KIND, OPERATION, PARENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

pub use crate::pool::{rank, Ranking, Request};
pub use crate::sync::{Install, Setup};

/// Successive terminals in a lane share a slot. An earlier shard finishing
/// must never resolve a later shard's uncertain start.
pub(crate) const STEP: &str = "herdr-pool.step";
const ATTEMPTS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slots {
    pub live: u32,
    pub pending: u32,
}

impl Slots {
    pub fn used(self) -> u32 {
        self.live.saturating_add(self.pending)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Capacity {
    pub policy: Option<Policy>,
    pub agents: Slots,
    pub jobs: Slots,
    /// Host-local, opaque keys. All callers and aliases contend on one document.
    pub(crate) devices: BTreeSet<String>,
}

impl Capacity {
    fn slots(&mut self, kind: Kind) -> &mut Slots {
        match kind {
            Kind::Agent => &mut self.agents,
            Kind::Job => &mut self.jobs,
        }
    }

    pub fn score(&self, m: &Machine, request: Request<'_>) -> Result<f64> {
        let used = match request.work.kind() {
            Kind::Agent => self.agents,
            Kind::Job => self.jobs,
        };
        request.score(m, self.policy.as_ref(), used.used())
    }
}

/// Read the document first, then the current terminal list. A client
/// participating in this protocol cannot start between those two reads
/// without changing the document version or already owning a counted slot.
pub trait Monitor: Documents {
    fn world(&mut self) -> Result<World>;
    /// False also covers inaccessible processes and lost connections.
    fn process_gone(&mut self, owner: &Machine, pid: u32) -> bool;
    fn terminal_removed(&mut self, m: &Machine, local: &str) -> bool;
}

impl Monitor for Hc {
    fn world(&mut self) -> Result<World> {
        World::discover(self, &Config::default())
    }

    fn process_gone(&mut self, owner: &Machine, pid: u32) -> bool {
        if owner.on.is_none() {
            #[cfg(windows)]
            return crate::windows::process_gone(pid);
            #[cfg(unix)]
            // SAFETY: signal zero checks existence and sends no signal. Only
            // ESRCH is evidence of absence. EPERM is inconclusive.
            return unsafe { libc::kill(pid as libc::pid_t, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        // Check the reserving CLI on its own core. Include the shell as a
        // positive control. Never send a process listing across machines.
        let check = r#"rows=$(ps -p "$$,$1" -o pid= 2>/dev/null) || exit 1
set -- "$1" $rows
[ "$#" = 2 ] && [ "$2" = "$$" ] && [ "$1" != "$$" ] && echo gone"#;
        self.sh(owner.on.as_deref(), check, &[&pid.to_string()], &Env::new(), 2.0)
            .is_ok_and(|o| o.ok() && !o.truncated && o.stdout == b"gone\n")
    }

    fn terminal_removed(&mut self, m: &Machine, local: &str) -> bool {
        self.call("terminal.get", json!({"terminal": pool::address_on(m, local)})).is_err_and(|e| e.kind == "not_found")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterExit {
    Release,
    /// A lane between shards or an install followed by a command.
    Hold,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
    /// No dispatch is permitted until the write to Starting succeeds.
    Held,
    Starting,
    /// Always a local address on the destination core.
    Running(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    parent: String,
    kind: Kind,
    owner: String,
    pid: u32,
    phase: Phase,
    step: u32,
    after: AfterExit,
    since_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    devices: BTreeSet<String>,
}

impl Record {
    /// Not work here, but a phone in use through another core, the owner.
    /// It takes no slot. No reservation looks like this: one that hasn't
    /// started is always set to be released. Older versions read it as a
    /// reservation that takes a slot.
    fn is_mark(&self) -> bool {
        self.phase == Phase::Held && self.step == 0 && self.after == AfterExit::Hold
    }
}

type Records = BTreeMap<String, Record>;

fn decode(snapshot: &Snapshot) -> Result<Records> {
    snapshot
        .reservations()
        .iter()
        .map(|(op, value)| {
            let r: Record =
                serde_json::from_value(value.clone()).map_err(|_| Error::new("unsupported capacity reservation"))?;
            if !is_id(op)
                || !is_id(&r.parent)
                || op == &r.parent
                || !valid_name(&r.owner)
                || r.devices.len() > 2
                || r.devices.iter().any(|key| !device_key(key))
                || r.pid == 0
                || r.pid > i32::MAX as u32
                || (!matches!(r.phase, Phase::Held) && r.step == 0)
                || matches!(&r.phase, Phase::Running(address) if !valid_name(address))
            {
                fail!("invalid capacity reservation");
            }
            Ok((op.clone(), r))
        })
        .collect()
}

/// Re-evaluate the entire decision on a version conflict. A lost write
/// reply is not a conflict and must not trigger a repeat or another start.
fn edit<B: Monitor, T>(
    hc: &mut B,
    m: &Machine,
    mut change: impl FnMut(&mut B, &Snapshot, &mut Records) -> Result<T>,
) -> Result<T> {
    for _ in 0..ATTEMPTS {
        let snapshot = Snapshot::read(hc, m)?;
        let mut records = decode(&snapshot)?;
        let result = change(hc, &snapshot, &mut records)?;
        let values = records.into_iter().map(|(op, r)| (op, json!(r))).collect();
        if snapshot.reservations() == &values || snapshot.save_reservations(hc, m, values)? {
            return Ok(result);
        }
    }
    fail!("capacity keeps changing on {}. Try again", m.name)
}

/// Verify the alias again. Count one copy of each local terminal, even if a
/// caller reaches this core by two names. An unavailable list is never idle.
fn terminals<'a>(world: &'a World, m: &Machine) -> Result<Vec<&'a Value>> {
    if !valid_name(&world.me.id) || !world.machines.iter().any(|peer| peer.on == m.on && peer.id == m.id && peer.reachable())
    {
        fail!("cannot confirm the connected core for {}", m.name);
    }
    let mut rows: BTreeMap<&str, &Value> = BTreeMap::new();
    for t in &world.terminals {
        let address = t["address"].as_str().ok_or("missing hc terminal address")?;
        if world.machine_of(address).is_some_and(|peer| peer.id == m.id && peer.reachable()) {
            let local = pool::split_address(address).1;
            if !valid_name(local) || !t["state"].is_string() {
                fail!("invalid hc terminal record");
            }
            if let Some(old) = rows.get(local) {
                // A stale alias may still show an exit. Preserve any live
                // owner. Inconsistent live labels cannot prove free space.
                if pool::is_live(old) && pool::is_live(t) && old["labels"] != t["labels"] {
                    fail!("conflicting terminal labels on {}", m.name);
                }
                if terminal_kind(old).is_some() || !pool::is_live(t) {
                    continue;
                }
            }
            rows.insert(local, t);
        }
    }
    Ok(rows.into_values().collect())
}

fn matches_step(t: &Value, op: &str, step: u32) -> bool {
    label(t, OPERATION) == Some(op)
        && match label(t, STEP) {
            Some(s) => s.parse() == Ok(step),
            None => step == 1,
        }
}

pub(crate) fn exited(t: &Value) -> bool {
    match t["state"].as_str() {
        Some("exited" | "finished") => true,
        // hc can recover a kept terminal in place, including after a signal.
        Some("live" | "lost" | "parked" | "recovering") | None => false,
        _ => t["exit_code"].is_i64() || t["signal"].is_i64(),
    }
}

impl Record {
    fn matches(&self, t: &Value, op: &str) -> bool {
        matches_step(t, op, self.step)
            && match &self.phase {
                Phase::Held => false,
                Phase::Starting => true,
                Phase::Running(local) => t["address"].as_str().is_some_and(|s| pool::split_address(s).1 == local),
            }
    }
}

fn count(policy: Option<&Policy>, records: &Records, rows: &[&Value]) -> Capacity {
    let mut capacity = Capacity { policy: policy.cloned(), ..Capacity::default() };
    let mut accounted = BTreeSet::new();
    for t in rows {
        let live = terminal_kind(t);
        if let Some(kind) = live {
            capacity.slots(kind).live += 1;
        }
        // A read-only view may see a confirmed exit before the next write.
        let Some(op) = label(t, OPERATION) else { continue };
        let Some(r) = records.get(op) else { continue };
        if r.matches(t, op) && (live == Some(r.kind) || (r.after == AfterExit::Release && exited(t))) {
            accounted.insert(op);
        }
    }
    for (op, r) in records {
        capacity.devices.extend(r.devices.iter().cloned());
        if !r.is_mark() && !accounted.contains(op.as_str()) {
            capacity.slots(r.kind).pending += 1;
        }
    }
    capacity
}

/// Read-only display using a previously fetched world. Use refresh before
/// ranking when abandoned reservations or newly finished jobs may make room.
pub fn inspect(world: &World, m: &Machine, snapshot: &Snapshot) -> Result<Capacity> {
    if snapshot.core_id() != m.id {
        fail!("capacity snapshot belongs to a different core");
    }
    Ok(count(snapshot.policy(), &decode(snapshot)?, &terminals(world, m)?))
}

fn reconcile(hc: &mut impl Monitor, m: &Machine, world: &World, rows: &[&Value], records: &mut Records) {
    let mut owners = BTreeMap::new();
    records.retain(|op, r| {
        if r.is_mark() {
            return still_marked(hc, world, op, r);
        }
        let mut gone = |hc: &mut _| {
            *owners.entry((r.owner.clone(), r.pid)).or_insert_with(|| {
                world
                    .machines
                    .iter()
                    .find(|peer| peer.id == r.owner && peer.reachable())
                    .is_some_and(|peer| Monitor::process_gone(hc, peer, r.pid))
            })
        };
        if r.phase == Phase::Held {
            return !gone(hc);
        }
        let mut matching = rows.iter().copied().filter(|t| r.matches(t, op));
        if let Some(t) = matching.clone().find(|t| terminal_kind(t) == Some(r.kind)) {
            let address = t["address"].as_str().expect("checked terminal address");
            r.phase = Phase::Running(pool::split_address(address).1.into());
            return true;
        }
        // An empty list, an old deadline, or a dead caller alone cannot
        // resolve a lost launch reply. Only check removal for a known address.
        let ended = matching.any(exited) || matches!(&r.phase, Phase::Running(local) if hc.terminal_removed(m, local));
        !ended || (r.after == AfterExit::Hold && !gone(hc))
    });
}

/// Reconcile even while paused, full or opted out. Existing work drains.
pub fn refresh(hc: &mut impl Monitor, m: &Machine) -> Result<Capacity> {
    edit(hc, m, |hc, snapshot, records| {
        let world = hc.world()?;
        let rows = terminals(&world, m)?;
        reconcile(hc, m, &world, &rows, records);
        Ok(count(snapshot.policy(), records, &rows))
    })
}

/// During setup a separate installer can still own the tree even if
/// the reserving agent CLI has gone away. A missing terminal isn't proof.
pub(crate) fn protects(hc: &mut impl Monitor, m: &Machine, op: &str, parent: Option<&str>) -> Result<bool> {
    edit(hc, m, |hc, _, records| {
        let world = hc.world()?;
        let rows = terminals(&world, m)?;
        reconcile(hc, m, &world, &rows, records);
        let mut work = records.iter().filter(|(_, r)| !r.is_mark());
        Ok(work.any(|(id, r)| id == op || parent == Some(r.parent.as_str())))
    })
}

/// A single owner of one slot. Dropping this token cannot establish that a
/// launch failed. Resolve it explicitly, or let a subsequent refresh recover.
#[derive(Debug)]
#[must_use]
pub struct Permit {
    core: String,
    op: String,
    record: Record,
    released: bool,
    /// Where else this claim holds a phone.
    marks: Vec<Machine>,
}

/// Call before shipping. The operation must have its own ID, including
/// a cold install alongside an agent. A command or lane reuses its job slot.
pub fn reserve(hc: &mut impl Monitor, m: &Machine, job: &JobContext, request: Request<'_>) -> Result<Permit> {
    reserve_devices(hc, m, job, request, &[])
}

fn device_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Permit {
    pub(crate) fn devices(&self) -> &BTreeSet<String> {
        &self.record.devices
    }
}

/// Choose one device per requested family inside the slot CAS. If a
/// concurrent caller wins, recompute the choice against its reservation.
pub(crate) fn reserve_devices(
    hc: &mut impl Monitor,
    m: &Machine,
    job: &JobContext,
    mut request: Request<'_>,
    choices: &[Vec<String>],
) -> Result<Permit> {
    if choices.len() > 2 || choices.iter().flatten().any(|key| !device_key(key)) {
        fail!("invalid device reservation");
    }
    job.validate()?;
    let target = job.targets.get(&m.id).ok_or("destination outside this job's approved pool")?;
    let kind = request.work.kind();
    if kind == Kind::Agent && m.id != job.host_id {
        fail!("agent must start on its selected host");
    }
    request.caller.validate()?;
    request.caller = request.caller.narrow(target.limits);
    edit(hc, m, |hc, snapshot, records| {
        let world = hc.world()?;
        let rows = terminals(&world, m)?;
        // A context can only narrow the current host's approved helper
        // list. Recheck it even if the destination won the previous race.
        if m.id != job.host_id {
            let host = world
                .machines
                .iter()
                .find(|peer| peer.id == job.host_id && peer.reachable())
                .ok_or("cannot confirm the agent host's helper policy")?;
            if Snapshot::read(hc, host)?.policy().is_none_or(|p| !p.helpers.contains(&m.id)) {
                fail!("agent host no longer approves this helper");
            }
        }
        let op = &job.operation_id;
        if records.contains_key(op) || rows.iter().any(|t| label(t, OPERATION) == Some(op)) {
            fail!("operation already reserved or dispatched on {}", m.name);
        }
        reconcile(hc, m, &world, &rows, records);
        let capacity = count(snapshot.policy(), records, &rows);
        capacity.score(m, request)?;
        let mut devices = BTreeSet::new();
        for group in choices {
            let key = group.iter().find(|k| !capacity.devices.contains(*k) && !devices.contains(*k))
                .ok_or("all matching devices are reserved")?;
            devices.insert(key.clone());
        }
        let record = Record {
            devices,
            parent: job.parent_id.clone(),
            kind,
            owner: world.me.id,
            pid: std::process::id(),
            phase: Phase::Held,
            step: 0,
            after: AfterExit::Release,
            since_ms: crate::state::now_ms(),
        };
        records.insert(op.clone(), record.clone());
        Ok(Permit { core: m.id.clone(), op: op.clone(), record, released: false, marks: vec![] })
    })
}

/// A phone for a command that already runs on this computer. Load, memory and
/// slot limits decide whether to start more work here, so they don't apply:
/// without the phone the same command would boot an emulator. It counts as one
/// job until this process ends. None when the phone is taken.
#[cfg(unix)]
pub(crate) fn hold_phone(hc: &mut impl Monitor, m: &Machine, job: &JobContext, phone: &str) -> Result<Option<Permit>> {
    job.validate()?;
    if m.on.is_some() || !device_key(phone) {
        fail!("a phone can only be held on this computer");
    }
    edit(hc, m, |hc, snapshot, records| {
        match snapshot.policy() {
            None => fail!("sharing is not configured here. See hp help sharing"),
            Some(p) if p.paused => fail!("this computer is paused"),
            _ => {}
        }
        let world = hc.world()?;
        let rows = terminals(&world, m)?;
        reconcile(hc, m, &world, &rows, records);
        if records.values().any(|r| r.devices.contains(phone)) {
            return Ok(None);
        }
        let record = Record {
            devices: [phone.to_string()].into(),
            parent: job.parent_id.clone(),
            kind: Kind::Job,
            owner: world.me.id,
            pid: std::process::id(),
            phase: Phase::Held,
            step: 0,
            after: AfterExit::Release,
            since_ms: crate::state::now_ms(),
        };
        records.insert(job.operation_id.clone(), record.clone());
        Ok(Some(Permit { core: m.id.clone(), op: job.operation_id.clone(), record, released: false, marks: vec![] }))
    })
}

/// How long to wait for a claim that has to give way to ours.
const YIELD: std::time::Duration = std::time::Duration::from_millis(1500);
/// When to forget a mark whose work can't be checked from here.
const MARK_LIFE_MS: u64 = 24 * 60 * 60 * 1000;

impl Permit {
    /// Take a phone on the other cores too, where it may also be connected.
    /// Each core guards only its own document, and a caller there may not
    /// know this one. So the claim leaves a mark on every core that shares,
    /// with the same compare-and-swap as a reservation: of two callers at
    /// least one finds the other's. The later operation ID gives way at once.
    /// The earlier one waits for that, and gives up too if the other claim
    /// stays. On false or an error the caller must cancel, which also
    /// removes the marks.
    pub(crate) fn claim_everywhere(&mut self, hc: &mut impl Monitor, world: &World, phone: &str) -> Result<bool> {
        let end = std::time::Instant::now() + YIELD;
        let mut seen = BTreeSet::from([self.core.clone()]);
        for peer in world.machines.iter().filter(|peer| peer.reachable()) {
            if !seen.insert(peer.id.clone()) {
                continue;
            }
            let mut reconciled = false;
            loop {
                let mark = Record {
                    owner: self.core.clone(),
                    phase: Phase::Held,
                    step: 0,
                    after: AfterExit::Hold,
                    devices: [phone.to_string()].into(),
                    ..self.record.clone()
                };
                // Even a lost reply may have left one behind.
                self.marks.push(peer.clone());
                let rival = edit(hc, peer, |_, snapshot, records| {
                    let rival = records.iter().find(|(op, r)| **op != self.op && r.devices.contains(phone));
                    let rival = rival.map(|(op, r)| (op.clone(), r.phase != Phase::Held || r.step > 0));
                    if rival.is_none() && snapshot.policy().is_some() {
                        records.insert(self.op.clone(), mark.clone());
                    }
                    Ok(rival)
                })?;
                let Some((op, started)) = rival else { break };
                self.marks.pop();
                if !std::mem::replace(&mut reconciled, true) {
                    // Its caller or its work may be gone.
                    if refresh(hc, peer).is_err() {
                        return Ok(false);
                    }
                    continue;
                }
                if started || op < self.op || std::time::Instant::now() >= end {
                    return Ok(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        Ok(true)
    }

    /// Best effort: whoever next sees both cores finds out as well.
    fn unmark(&mut self, hc: &mut impl Monitor) {
        for peer in std::mem::take(&mut self.marks) {
            let _ = edit(hc, &peer, |_, _, records| {
                if records.get(&self.op).is_some_and(Record::is_mark) {
                    records.remove(&self.op);
                }
                Ok(())
            });
        }
    }
}

/// Whether the work behind a mark may still have the phone. Its own core
/// knows. Never save anything there from here.
fn still_marked(hc: &mut impl Monitor, world: &World, op: &str, mark: &Record) -> bool {
    let Some(core) = world.machines.iter().find(|peer| peer.id == mark.owner && peer.reachable()) else {
        return crate::state::now_ms().saturating_sub(mark.since_ms) < MARK_LIFE_MS;
    };
    let mut look = || -> Result<bool> {
        let mut records = decode(&Snapshot::read(hc, core)?)?;
        records.retain(|id, r| id == op && !r.is_mark());
        reconcile(hc, core, world, &terminals(world, core)?, &mut records);
        Ok(!records.is_empty())
    };
    look().unwrap_or(true)
}

/// After work ended, let go of phones it had marked on other computers.
pub(crate) fn clear_marks(hc: &mut impl Monitor, world: &World) {
    let mut seen = BTreeSet::new();
    for peer in world.machines.iter().filter(|peer| peer.reachable()) {
        let marked = |hc: &mut _| Snapshot::read(hc, peer).and_then(|s| decode(&s)).is_ok_and(|all| all.values().any(Record::is_mark));
        if seen.insert(&peer.id) && marked(hc) {
            let _ = refresh(hc, peer);
        }
    }
}

/// A preparation worker can lose the write acknowledgment for its
/// reservation or its first start intent before it calls terminal.run.
/// Only that process can attest that it never sent the request. This is
/// never a way to resolve an uncertain terminal.run.
pub(crate) fn abandon_unsent(hc: &mut Hc, m: &Machine, job: &JobContext) -> Result<()> {
    edit(hc, m, |hc, _, records| {
        let Some(record) = records.get(&job.operation_id) else { return Ok(()) };
        let world = hc.world()?;
        if record.owner != world.me.id
            || record.owner != job.host_id
            || record.parent != job.parent_id
            || record.kind != Kind::Job
            || record.pid != std::process::id()
            || !matches!((&record.phase, record.step), (Phase::Held, 0) | (Phase::Starting, 1))
            || terminals(&world, m)?.iter().any(|t| label(t, OPERATION) == Some(&job.operation_id))
        {
            fail!("preparation reservation changed");
        }
        records.remove(&job.operation_id);
        Ok(())
    })
}

/// Evidence from the caller. A transport error or an empty list supplies
/// neither of these. In that case leave the reservation for reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmed {
    NeverStarted,
    Exited,
}

/// Callers may return the tree after a failed install only when they know
/// the installer never started or has stopped. Keep uncertain trees leased.
#[derive(Debug)]
pub enum SetupFailure {
    NeverStarted(Error),
    Uncertain(Error),
    Exited(Error),
}

impl From<Error> for SetupFailure {
    fn from(error: Error) -> Self {
        Self::NeverStarted(error)
    }
}

impl Permit {
    /// Hand off a local reservation to the in-sandbox supervisor before
    /// it may start the program. If the caller disappears during this
    /// transition, either reconciliation wins the CAS (no start) or the
    /// supervisor owns the slot until it has reaped the process.
    #[cfg(unix)]
    pub(crate) fn supervise_local(
        hc: &mut impl Monitor,
        m: &Machine,
        op: &str,
        parent: &str,
        caller: u32,
    ) -> Result<Self> {
        edit(hc, m, |_, _, records| {
            let r = records.get_mut(op).ok_or("missing local check reservation")?;
            if m.on.is_some() || r.owner != m.id || r.kind != Kind::Job || r.parent != parent
                || r.pid != caller || r.phase != Phase::Held || r.step != 0
            {
                fail!("local check reservation changed");
            }
            r.pid = std::process::id();
            Ok(Self { core: m.id.clone(), op: op.into(), record: r.clone(), released: false, marks: vec![] })
        })
    }

    pub(crate) fn owns_step(&self, t: &Value) -> bool {
        matches_step(t, &self.op, self.record.step)
    }

    pub(crate) fn held(&self) -> bool {
        !self.released && self.record.phase == Phase::Held
    }

    /// Only a cold agent install needs another slot. A command or test
    /// lane already holds its compute slot throughout preparation.
    pub fn setup(
        &mut self,
        hc: &mut Hc,
        m: &Machine,
        job: &JobContext,
        request: Request<'_>,
        install: &Install<'_>,
    ) -> std::result::Result<Setup, SetupFailure> {
        self.setup_watched(hc, m, job, request, install, None)
    }

    /// The agent host owns a background preparation. Observe its parent
    /// between bounded waits, without involving the original caller.
    pub(crate) fn setup_watched(
        &mut self,
        hc: &mut Hc,
        m: &Machine,
        job: &JobContext,
        request: Request<'_>,
        install: &Install<'_>,
        alive: Option<&dyn Fn() -> bool>,
    ) -> std::result::Result<Setup, SetupFailure> {
        job.validate()?;
        if self.released
            || self.core != m.id
            || self.op != job.operation_id
            || self.record.parent != job.parent_id
            || self.record.phase != Phase::Held
            || job.repo.as_ref().is_none_or(|repo| repo.key != install.key)
        {
            return Err(Error::new("setup needs the job's reserved destination and repository").into());
        }
        if install.warm(hc, m)? {
            return Ok(Setup::Warm);
        }
        if alive.is_some_and(|live| !live()) {
            return Err(Error::cancelled().into());
        }
        let mut argv = install.argv(m, false)?;
        argv[0] = "/bin/sh".into(); // An hc template named sh must not intercept setup.
        let mut separate;
        let (slot, after) = match self.record.kind {
            Kind::Agent => {
                let compute = Request { work: crate::policy::Work::Compute, ..request };
                separate = reserve(hc, m, &job.next_operation()?, compute)?;
                (&mut separate, AfterExit::Release)
            }
            Kind::Job => (self, AfterExit::Hold),
        };
        let mut labels = if alive.is_some() {
            json!({JOB: format!("prep-{}", slot.op), KIND: "preparation", pool::HOST: job.host_id})
        } else {
            json!({JOB: format!("setup-{}", slot.op), KIND: "install"})
        };
        if let Err(e) = slot.dispatch(hc, m, &mut labels, after) {
            if after == AfterExit::Release {
                let _ = slot.cancel(hc, m);
            }
            return Err(e.into());
        }
        let (address, t) = slot.run_install(hc, m, argv, labels, install.env, alive)?;
        if let Err(e) = slot.finish(hc, m, Confirmed::Exited) {
            if alive.is_none() || !hc.disconnected() {
                return Err(SetupFailure::Exited(e));
            }
            // Only replay the bookkeeping after a proven exit, never the
            // launch. The first write may already have returned us to Held.
            hc.reconnect_if_closed().map_err(SetupFailure::Exited)?;
            slot.finish(hc, m, Confirmed::Exited).map_err(SetupFailure::Exited)?;
        }
        let _ = hc.call("terminal.rm", json!({"terminal":address}));
        if t["exit_code"] != 0 {
            return Err(SetupFailure::Exited(Error::new(format!(
                "dependency setup failed on {}. Check the dependencies and setup command there",
                m.name
            ))));
        }
        Ok(Setup::Ran)
    }

    fn run_install(
        &mut self,
        hc: &mut Hc,
        m: &Machine,
        argv: Vec<String>,
        labels: Value,
        env: &Env,
        alive: Option<&dyn Fn() -> bool>,
    ) -> std::result::Result<(String, Value), SetupFailure> {
        // A terminal leaves evidence of completion even if the caller dies.
        // The script still runs the installer with empty stdin and only the
        // destination's HOME and PATH. Never include its output in errors.
        let env = crate::transfer::remote_env(env);
        let mut params = json!({"argv":argv, "labels":labels, "env":env, "no_notify":true, "keep":false});
        if let Some(on) = &m.on {
            params["on"] = on.as_str().into();
        }
        if alive.is_some() {
            if let Some(worker) = crate::hc::caller() {
                params["caller"] = worker.into();
            }
        }
        let unknown = || SetupFailure::Uncertain(Error::new(format!(
            "dependency setup outcome unknown on {}. The slot stays reserved", m.name
        )));
        let reply = match hc.call("terminal.run", params) {
            Ok(r) => r,
            Err(e) if e.rejected() => {
                self.finish(hc, m, Confirmed::NeverStarted).map_err(|_| unknown())?;
                return Err(SetupFailure::NeverStarted(Error::new(format!("dependency setup was rejected on {}", m.name))));
            }
            Err(_) => Value::Null,
        };
        let address = match reply["address"].as_str().filter(|s| !s.is_empty()) {
            Some(address) => address.to_string(),
            None => {
                hc.reconnect_if_closed().map_err(|_| unknown())?;
                self.find(hc, m)
                    .map_err(|_| unknown())?
                    .and_then(|t| t["address"].as_str().map(str::to_owned))
                    .ok_or_else(unknown)?
            }
        };
        let (alias, local) = pool::split_address(&address);
        if !valid_name(local) || (address.contains('/') && alias != m.name) {
            return Err(unknown());
        }
        let address = pool::address_on(m, local);
        // A fast exit may already have been reconciled. Always check the
        // terminal itself and never repeat terminal.run.
        let _ = self.started(hc, m, &address);
        let get = |hc: &mut Hc| -> std::result::Result<Value, SetupFailure> {
            let t = hc.call("terminal.get", json!({"terminal":address})).map_err(|_| unknown())?;
            if !matches_step(&t, &self.op, self.record.step) {
                return Err(unknown());
            }
            Ok(t)
        };
        let started = std::time::Instant::now();
        loop {
            let timeout = if alive.is_some() { 1.0 } else { 600.0 };
            let wait = hc.call("terminal.wait", json!({"terminal":address, "timeout":timeout}));
            if wait.is_err() {
                hc.reconnect_if_closed().map_err(|_| unknown())?;
            }
            let t = get(hc)?;
            if exited(&t) {
                return Ok((address, t));
            }
            let elapsed = wait.is_ok_and(|r| r["reason"] == "timeout");
            if !pool::is_live(&t) || (!elapsed && alive.is_none()) {
                return Err(unknown());
            }
            if elapsed && started.elapsed().as_secs() < 600 && alive.is_some_and(|live| live()) {
                continue;
            }
            // Only stop a live terminal after verifying its operation and
            // step. Acknowledging kill alone does not release the tree.
            let _ = hc.call("terminal.kill", json!({"terminal":address}));
            if alive.is_some() {
                let _ = hc.call("terminal.wait", json!({"terminal":address, "timeout":2.0}));
            }
            let t = get(hc)?;
            return if exited(&t) { Ok((address, t)) } else { Err(unknown()) };
        }
    }

    /// Compare the owner and step as well as the document version. A
    /// simultaneous refresh can have seen our terminal before we got its ID.
    fn change(&mut self, hc: &mut impl Monitor, m: &Machine, next: Option<Record>, proof: Option<Confirmed>) -> Result<()> {
        if m.id != self.core {
            fail!("reservation belongs to a different core");
        }
        if self.released {
            fail!("reservation already released");
        }
        let result = edit(hc, m, |_, _, records| {
            let Some(r) = records.get(&self.op) else {
                if next.is_none() {
                    return Ok(()); // A concurrent refresh already saw the exit.
                }
                fail!("reservation no longer held");
            };
            if proof == Some(Confirmed::Exited) && next.as_ref() == Some(r) {
                return Ok(()); // This owner's exact transition was already saved.
            }
            let mut observed = self.record.clone();
            if observed.phase == Phase::Starting
                && matches!(r.phase, Phase::Running(_))
                && (proof == Some(Confirmed::Exited) || next.as_ref() == Some(r))
            {
                observed.phase = r.phase.clone();
            }
            if &observed != r {
                fail!("reservation owner or step changed");
            }
            if let Some(record) = &next {
                records.insert(self.op.clone(), record.clone());
            } else {
                records.remove(&self.op);
            }
            Ok(())
        });
        if let Err(e) = result {
            // Before sending anything, a lost CAS reply can be resolved
            // by reading back this owner's exact start intent. We never
            // use this to repeat a terminal.run.
            if !matches!(&next, Some(Record { phase: Phase::Starting, .. }))
                || Snapshot::read(hc, m).and_then(|s| decode(&s))?.get(&self.op) != next.as_ref()
            {
                return Err(e);
            }
        }
        if let Some(record) = next {
            self.record = record;
        } else {
            self.released = true;
            self.unmark(hc);
        }
        Ok(())
    }

    /// Cancel preparation before any start, including between shards.
    pub fn cancel(&mut self, hc: &mut impl Monitor, m: &Machine) -> Result<()> {
        if self.record.phase != Phase::Held {
            fail!("cannot cancel a possible start without confirmation");
        }
        self.change(hc, m, None, None)
    }

    /// Call immediately before dispatch. Preserve job, kind, tree, base and
    /// run labels. Supply an empty object for a synchronous machine.exec.
    pub fn dispatch(&mut self, hc: &mut impl Monitor, m: &Machine, labels: &mut Value, after: AfterExit) -> Result<()> {
        if self.record.phase != Phase::Held {
            fail!("operation already dispatched");
        }
        if !labels.is_object()
            || (labels.get(JOB).is_some() && (labels[KIND] == "agent") != (self.record.kind == Kind::Agent))
        {
            fail!("invalid terminal labels for this slot");
        }
        let step = self.record.step.checked_add(1).ok_or("too many steps in this lane")?;
        let next = Record { phase: Phase::Starting, after, step, ..self.record.clone() };
        self.change(hc, m, Some(next), None)?;
        labels[OPERATION] = self.op.clone().into();
        labels[PARENT] = self.record.parent.clone().into();
        labels[STEP] = step.to_string().into();
        Ok(())
    }

    /// Keep the address even if the terminal is removed before the next
    /// refresh. A failure here never licenses a second launch.
    pub fn started(&mut self, hc: &mut impl Monitor, m: &Machine, address: &str) -> Result<()> {
        let (alias, local) = pool::split_address(address);
        if self.record.phase != Phase::Starting || !valid_name(local) || (address.contains('/') && alias != m.name) {
            fail!("unexpected terminal for this reservation");
        }
        let next = Record { phase: Phase::Running(local.into()), ..self.record.clone() };
        self.change(hc, m, Some(next), None)
    }

    /// After a lost reply look for exactly this dispatch, including a fast
    /// exit. None is inconclusive, never proof that the launch failed.
    pub fn find(&self, hc: &mut impl Monitor, m: &Machine) -> Result<Option<Value>> {
        if self.core != m.id || self.record.phase == Phase::Held {
            fail!("no dispatch on this core");
        }
        let world = hc.world()?;
        let mut found = terminals(&world, m)?.into_iter().filter(|t| matches_step(t, &self.op, self.record.step));
        let result = found.next().cloned();
        if found.next().is_some() {
            fail!("multiple terminals for one dispatch");
        }
        Ok(result)
    }

    /// Only after an explicit launch rejection. A contradictory terminal
    /// is different from a transport failure during the cleanup itself.
    pub(crate) fn release_rejected(&mut self, hc: &mut impl Monitor, m: &Machine) -> Result<bool> {
        if self.core != m.id || self.record.phase != Phase::Starting {
            return Ok(false);
        }
        let world = hc.world()?;
        // Check the raw rows before alias deduplication. An exited match
        // still contradicts a rejection, even if a different live terminal
        // now occupies its address. Also require a consistent core view.
        if world.terminals.iter().any(|t| matches_step(t, &self.op, self.record.step)) || terminals(&world, m).is_err() {
            return Ok(false);
        }
        self.change(hc, m, None, Some(Confirmed::NeverStarted))?;
        Ok(true)
    }

    /// Only after an authoritative non-start or confirmed exit (including
    /// a failed install). Keep the slot in place between steps of one lane.
    pub fn finish(&mut self, hc: &mut impl Monitor, m: &Machine, proof: Confirmed) -> Result<()> {
        if self.record.phase == Phase::Held {
            fail!("no start to finish");
        }
        if proof == Confirmed::NeverStarted {
            if !self.release_rejected(hc, m)? {
                fail!("terminal contradicts the reported outcome");
            }
            return Ok(());
        }
        if self.find(hc, m)?.is_some_and(|t| !exited(&t)) {
            fail!("terminal contradicts the reported outcome");
        }
        let next = (self.record.after == AfterExit::Hold)
            .then(|| Record { phase: Phase::Held, ..self.record.clone() });
        self.change(hc, m, next, Some(proof))
    }
}
