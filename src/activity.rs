//! Progress for a shared agent. The host owns one bounded hc document per
//! parent. The only other input is an optional, untrusted worktree report
//! for a command run natively without contacting hc.
mod display;
mod fallback;
#[cfg(test)]
mod tests;
mod view;

use crate::context::{is_id, JobContext};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::policy::Documents;
use crate::pool::Machine;
use crate::state::now_ms;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use display::MachineInfo;
pub(crate) const MAX_ADMISSION_MS: u64 = 4_000;
pub(crate) use fallback::command;
pub use fallback::report_path;
pub(crate) use view::{child, name, safe_name};
pub use view::{read_peer, Activity, Reading, Task, View};

const MAX_ENTRIES: usize = 64;
const SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Preparation,
    Check,
    Fallback,
    Install,
    Shard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    Dispatching,
    Running,
    NeverStarted,
    Unknown,
    Finished,
}

impl State {
    pub fn complete(self) -> bool {
        matches!(self, Self::Finished | Self::NeverStarted)
    }
}

/// Only categories have a wire representation. Never store stderr, a
/// command line, a prompt, or an account or terminal response.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    SandboxBlocked,
    Environment,
    NoHelper,
    HelperBusy,
    Cold,
    SnapshotChanged,
    NoCapacity,
    TimedOut,
    MissingTool,
    MissingPython,
    MissingInput,
    LocalOnly,
    Incompatible,
    SetupFailed,
    TransferFailed,
    Disconnected,
    LostReply,
    Denied,
    Cancelled,
    ParentExited,
    ResultPending,
    ResultReturned,
    ResultSaved,
    ResultDiscarded,
    UnsafeOutput,
    Warm,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Self::SandboxBlocked => "sandbox blocked hc, outside pool limits",
            Self::Environment => "local environment override, outside pool limits",
            Self::NoHelper => "no ready helper",
            Self::HelperBusy => "helper busy",
            Self::Cold => "helper needs setup",
            Self::SnapshotChanged => "edits during transfer",
            Self::NoCapacity => "no free slot",
            Self::TimedOut => "time limit reached",
            Self::MissingTool => "tool missing",
            Self::MissingPython => "install Python 3 on the helper",
            Self::MissingInput => "input missing",
            Self::LocalOnly => "local only",
            Self::Incompatible => "incompatible helper",
            Self::SetupFailed => "setup failed",
            Self::TransferFailed => "transfer failed",
            Self::Disconnected => "disconnected",
            Self::LostReply => "reply lost",
            Self::Denied => "permission denied",
            Self::Cancelled => "cancelled",
            Self::ParentExited => "agent exited",
            Self::ResultPending => "results pending",
            Self::ResultReturned => "changes returned",
            Self::ResultSaved => "patch saved",
            Self::ResultDiscarded => "result discarded",
            Self::UnsafeOutput => "unsafe output path. Check .herdr-pool.shared.toml and file links",
            Self::Warm => "already prepared",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Exit(i32),
    Signal(i32),
    Cancelled,
    Success,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub parent_id: String,
    pub operation_id: String,
    pub host_id: String,
    pub execution_id: Option<String>,
    pub kind: Kind,
    pub state: State,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub updated_ms: u64,
    pub finished_ms: Option<u64>,
    /// Admission only. A lost final write must not leave a permanent queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until_ms: Option<u64>,
    pub outcome: Option<Outcome>,
    pub reason: Option<Reason>,
}

impl Entry {
    pub fn new(job: &JobContext, kind: Kind, state: State) -> Self {
        Self::for_ids(&job.parent_id, &job.operation_id, &job.host_id, kind, state)
    }

    pub fn for_ids(parent: &str, operation: &str, host: &str, kind: Kind, state: State) -> Self {
        let now = now_ms();
        Self {
            parent_id: parent.into(),
            operation_id: operation.into(),
            host_id: host.into(),
            execution_id: None,
            kind,
            state,
            created_ms: now,
            updated_ms: now,
            started_ms: (state == State::Running).then_some(now),
            finished_ms: state.complete().then_some(now),
            waiting_until_ms: None,
            outcome: None,
            reason: None,
        }
    }

    pub fn on(mut self, core: &str) -> Self {
        self.execution_id = Some(core.into());
        self
    }

    pub fn because(mut self, reason: Reason) -> Self {
        self.reason = Some(reason);
        self
    }

    pub fn outcome(mut self, outcome: Outcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    /// Old check writers had the same upper bound but saved no deadline.
    /// Never apply that bound to preparation, which can wait much longer.
    fn expire_admission(&mut self, now: u64) {
        if self.kind != Kind::Check || self.state != State::Waiting {
            return;
        }
        let latest = self.updated_ms.saturating_add(MAX_ADMISSION_MS);
        if now >= self.waiting_until_ms.unwrap_or(latest).min(latest) {
            self.state = State::Unknown;
            self.reason = Some(Reason::LostReply);
            self.waiting_until_ms = None;
        }
    }

    fn valid(&self) -> bool {
        is_id(&self.parent_id)
            && is_id(&self.operation_id)
            && self.parent_id != self.operation_id
            && core_id(&self.host_id)
            && self.execution_id.as_deref().is_none_or(core_id)
            && (self.state != State::Running || self.execution_id.is_some())
            && (!matches!(self.state, State::Waiting | State::Dispatching | State::NeverStarted)
                || (self.execution_id.is_none() && self.started_ms.is_none()))
            && (self.kind != Kind::Fallback || self.execution_id.as_ref() == Some(&self.host_id))
            && self.created_ms > 0
            && self.waiting_until_ms.is_none_or(|_| self.kind == Kind::Check && self.state == State::Waiting)
            && self.created_ms <= self.updated_ms
            && self.started_ms.is_none_or(|t| t >= self.created_ms && t <= self.updated_ms)
            && self.finished_ms.is_some() == self.state.complete()
            && self.finished_ms.is_none_or(|t| t == self.updated_ms)
            && (self.outcome.is_none() || self.state == State::Finished)
            && !matches!(self.outcome, Some(Outcome::Signal(n)) if !(1..=255).contains(&n))
            && !matches!(self.outcome, Some(Outcome::Exit(n)) if !(0..=255).contains(&n))
    }

    /// Convenience for a host-side worker. A worker with its own deadline
    /// should pass a connection bounded by that deadline to record_with.
    pub fn record(&self) -> Result<()> {
        self.record_with(&mut Hc::connect_until(&crate::readiness::deadline())?)
    }

    /// Best effort only. Callers must never retry execution on a report
    /// error. Re-read after a concurrent writer and keep unrelated updates.
    pub fn record_with(&self, hc: &mut impl Documents) -> Result<()> {
        self.write(hc, None)
    }

    /// After its caller dies, a confirmed terminal exit can finish an
    /// existing check on the agent's core. Never create a report remotely.
    #[cfg(unix)]
    pub(crate) fn confirm_check(&self, hc: &mut impl Documents, host: &Machine) -> Result<()> {
        if self.host_id != host.id || self.kind != Kind::Check || self.state != State::Finished {
            return Err(unavailable());
        }
        self.write(hc, Some(host))
    }

    fn write(&self, hc: &mut impl Documents, recover: Option<&Machine>) -> Result<()> {
        let on = recover.and_then(|m| m.on.as_deref());
        if !self.valid() {
            fail!("invalid activity update");
        }
        let name = document(&self.parent_id);
        for _ in 0..16 {
            let (mut book, version) = Book::read(hc, on, &self.host_id, &self.parent_id)?;
            if recover.is_some() && !book.entries.iter().any(|e| e.operation_id == self.operation_id && e.kind == self.kind) {
                return Ok(());
            }
            if self.operation_id == book.agent_operation {
                fail!("child activity needs its own operation ID");
            }
            if !merge(&mut book.entries, self.clone())? {
                return Ok(());
            }
            if hc.set(on, &name, &book.encode()?, version).map_err(|_| unavailable())? {
                return Ok(());
            }
        }
        Err(unavailable())
    }
}

fn core_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        && !crate::transfer::sensitive(id)
}

fn unavailable() -> Error {
    Error::new("activity unavailable")
}

fn document(parent: &str) -> String {
    crate::context::document("hpact-", parent)
}

/// Resolving a check can only change its pending annotation. Preserve
/// the original exit, execution core and timestamps, including on retry.
#[cfg(unix)]
pub(crate) fn resolved(hc: &mut impl Documents, host: &Machine, parent: &str, operation: &str, helper: &str, discard: bool) -> Result<()> {
    let on = host.on.as_deref();
    for _ in 0..16 {
        let (mut book, version) = Book::read(hc, on, &host.id, parent)?;
        let Some(row) = book.entries.iter_mut().find(|e| {
            e.kind == Kind::Check && e.operation_id == operation && e.execution_id.as_deref() == Some(helper)
                && e.state == State::Finished && e.reason == Some(Reason::ResultPending)
        }) else { return Ok(()) };
        row.reason = Some(if discard { Reason::ResultDiscarded } else { Reason::ResultSaved });
        if hc.set(on, &document(parent), &book.encode()?, version)? {
            return Ok(());
        }
    }
    Err(unavailable())
}

/// One row per operation, even when a write was acknowledged late. A lost
/// reply can be resolved later. A definitive end cannot revert to running.
fn merge(entries: &mut Vec<Entry>, mut next: Entry) -> Result<bool> {
    if !next.valid() {
        fail!("invalid activity");
    }
    if let Some(i) = entries.iter().position(|old| old.operation_id == next.operation_id) {
        let old = &entries[i];
        if next.parent_id != old.parent_id
            || next.host_id != old.host_id
            || (old.kind != next.kind && !(old.kind == Kind::Check && next.kind == Kind::Fallback && old.state == State::Waiting))
        {
            fail!("conflicting activity identity");
        }
        if old.state.complete()
            || (next.state == State::Waiting && old.state != State::Waiting)
            || (next.state == State::Dispatching && matches!(old.state, State::Running | State::Unknown))
            || (next.state == State::NeverStarted && old.started_ms.is_some())
        {
            return Ok(false);
        }
        if old.execution_id.is_some() && next.execution_id.is_some() && old.execution_id != next.execution_id {
            fail!("conflicting execution core");
        }
        next.created_ms = old.created_ms.min(next.created_ms);
        next.started_ms = old.started_ms.or(next.started_ms);
        next.execution_id = next.execution_id.or_else(|| old.execution_id.clone());
        if old.state == next.state || next.kind == Kind::Fallback {
            next.reason = next.reason.or(old.reason);
        }
        next.updated_ms = next.updated_ms.max(old.updated_ms);
        next.finished_ms = next.state.complete().then_some(next.updated_ms);
        if &next == old {
            return Ok(false);
        }
        if !next.valid() {
            fail!("invalid activity transition");
        }
        entries.remove(i);
    }
    if entries.len() == MAX_ENTRIES {
        // Prefer live work over old outcomes. In an all-active overflow,
        // displace the oldest observation rather than grow without bound.
        let i = entries.iter().position(|row| row.state.complete()).unwrap_or(0);
        entries.remove(i);
    }
    entries.push(next);
    Ok(true)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    schema: u32,
    parent_id: String,
    host_id: String,
    agent_operation: String,
    report: Option<fallback::Token>,
    entries: Vec<Entry>,
}

impl Book {
    fn new(job: &JobContext) -> Self {
        Self {
            schema: SCHEMA,
            parent_id: job.parent_id.clone(),
            host_id: job.host_id.clone(),
            agent_operation: job.operation_id.clone(),
            report: None,
            entries: Vec::new(),
        }
    }

    fn encode(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self).map_err(|_| unavailable())
    }

    fn read(hc: &mut impl Documents, on: Option<&str>, host: &str, parent: &str) -> Result<(Self, u64)> {
        if !is_id(parent) || !core_id(host) {
            return Err(unavailable());
        }
        let (raw, version) = hc.get(on, &document(parent)).map_err(|_| unavailable())?;
        let book: Self = serde_json::from_value(raw).map_err(|_| unavailable())?;
        let mut ids = BTreeSet::new();
        if version == 0
            || book.schema != SCHEMA
            || book.parent_id != parent
            || book.host_id != host
            || !is_id(&book.agent_operation)
            || book.agent_operation == parent
            || book.entries.len() > MAX_ENTRIES
            || book.entries.iter().any(|entry| {
                !entry.valid()
                    || entry.operation_id == book.agent_operation
                    || entry.parent_id != parent
                    || entry.host_id != host
                    || !ids.insert(&entry.operation_id)
            })
        {
            return Err(unavailable());
        }
        Ok((book, version))
    }
}

/// Set up reporting before terminal.run, even for an agent without a tree.
/// A refused write cannot change placement or the command's result.
pub(crate) fn begin(hc: &mut Hc, host: &Machine, job: &JobContext, tree: Option<(u32, &str)>, env: &Env) -> Result<()> {
    job.validate()?;
    if job.host_id != host.id {
        return Err(unavailable());
    }
    let mut book = Book::new(job);
    if let Some((slot, dir)) = tree {
        book.report = fallback::reserve(hc, host, job, slot, dir, env).ok();
    }
    let key = document(&job.parent_id);
    if !hc.set(host.on.as_deref(), &key, &book.encode()?, 0).unwrap_or(false) {
        if let Some(token) = book.report {
            let _ = fallback::remove(hc, host, job, token);
        }
        return Err(unavailable());
    }
    Ok(())
}

/// Never remove a sibling's record just because it has the same parent.
pub(crate) fn forget(hc: &mut Hc, host: &Machine, job: &JobContext) {
    for _ in 0..4 {
        let Ok((book, version)) = Book::read(hc, host.on.as_deref(), &host.id, &job.parent_id) else { return };
        if book.agent_operation != job.operation_id {
            return;
        }
        if let Some(token) = book.report {
            let _ = fallback::remove(hc, host, job, token);
        }
        if !matches!(hc.set(host.on.as_deref(), &document(&job.parent_id), &serde_json::Value::Null, version), Ok(false)) {
            return;
        }
    }
}
