//! A slot covers the gap between choosing a machine and its terminal going
//! live. Tree leases have a different lifetime (unpulled work can stay for
//! days) and older versions write that document, so use a separate one.
//!
//! Read the target's document BEFORE listing live terminals. A competing
//! launch, handoff or release changes the version, forcing a fresh count.
//! During handoff a terminal and a claim share a unique label and count once.

use super::{is_live, label, split_address, Kind, Machine, JOB, KIND, TREE};
use crate::config::Defaults;
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::signal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) const LABEL: &str = "herdr-pool.slot";
pub(super) const DOC: &str = "herdr-pool-slots";
const TTL: u64 = 24;
const LIMIT: Duration = Duration::from_secs(3);
// Leave time for a slow reply and for the one-second clock granularity.
const SAFE_FOR: Duration = Duration::from_secs(TTL - LIMIT.as_secs() - 1);

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    claims: BTreeMap<String, Claim>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    kind: Kind,
    until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

fn read(hc: &mut Hc, on: Option<&str>) -> Result<(Document, u64)> {
    let (value, version) = hc.doc_get(on, DOC)?;
    let doc = if value.is_null() && version == 0 {
        Document::default()
    } else {
        serde_json::from_value(value).map_err(|_| Error::new("invalid slot document"))?
    };
    Ok((doc, version))
}

fn write(hc: &mut Hc, on: Option<&str>, doc: &Document, version: u64) -> Result<bool> {
    match hc.doc_set(on, DOC, &json!(doc), version) {
        Ok(_) => Ok(true),
        Err(e) if e.kind == "conflict" => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// All writers and readers use the same clock, including when a worker is
/// local to one caller and remote to another. Never guess a remote time.
pub(super) fn now(hc: &mut Hc, on: Option<&str>) -> Result<u64> {
    if on.is_none() {
        return Ok(crate::state::now_ms() / 1000);
    }
    let out = hc.exec(on, &["/bin/date".into(), "+%s".into()], None, &Env::new(), None, 1.5)?;
    if out.ok() {
        return seconds(out.text().trim());
    }
    Err("worker clock unavailable".into())
}

pub(super) fn seconds(value: &str) -> Result<u64> {
    value.parse().ok().filter(|s| *s > 0 && *s <= u64::MAX - TTL).ok_or_else(|| "worker clock unavailable".into())
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Usage {
    agents: u32,
    jobs: u32,
}

impl Usage {
    fn add(&mut self, kind: Kind) {
        match kind {
            Kind::Agent => self.agents += 1,
            Kind::Job => self.jobs += 1,
        }
    }

    fn used(&self, kind: Kind) -> u32 {
        match kind {
            Kind::Agent => self.agents,
            Kind::Job => self.jobs,
        }
    }

    fn set(&self, m: &mut Machine) {
        m.agents = self.agents;
        m.jobs = self.jobs;
    }
}

pub(super) fn live_kind(t: &Value) -> Option<Kind> {
    if !is_live(t) {
        return None;
    }
    match label(t, JOB) {
        Some(_) if label(t, KIND) == Some("agent") => Some(Kind::Agent),
        Some(_) => Some(Kind::Job),
        None if t["status"]["state"] == "working" => Some(Kind::Agent),
        None => None,
    }
}

fn usage(name: &str, terminals: &[Value], doc: &Document, now: u64) -> Usage {
    let mut used = Usage::default();
    let mut seen = HashSet::new();
    for t in terminals {
        let (host, _) = split_address(t["address"].as_str().unwrap_or_default());
        if host != name {
            continue;
        }
        let Some(kind) = live_kind(t) else { continue };
        used.add(kind);
        if let Some(id) = label(t, LABEL) {
            seen.insert(id);
        }
    }
    for (id, claim) in &doc.claims {
        if claim.until > now && !seen.contains(id.as_str()) {
            used.add(claim.kind);
        }
    }
    used
}

fn bounded<T>(check: impl FnOnce(&mut Hc) -> Result<T>) -> Result<T> {
    Hc::probe(LIMIT, check).ok_or("slot check timed out")?
}

/// A lane can finish one terminal and be about to start another. Only
/// the owner releases the reservation while it can still use the tree.
pub fn held(m: &Machine, id: &str) -> Result<bool> {
    let on = m.on.as_deref();
    bounded(|hc| {
        let (doc, _) = read(hc, on)?;
        let Some(claim) = doc.claims.get(id) else { return Ok(false) };
        Ok(claim.until > now(hc, on)?)
    })
}

impl Machine {
    /// Read-only, for status, previews and scheduling. A successful claim
    /// still requires a new live count inside the compare-and-swap loop.
    pub(crate) fn read_capacity(&mut self, hc: &mut Hc, terminals: &[Value]) -> Result<()> {
        let on = self.on.as_deref();
        let (doc, _) = read(hc, on)?;
        let clock = if doc.claims.is_empty() { 0 } else { now(hc, on)? };
        usage(&self.name, terminals, &doc, clock).set(self);
        Ok(())
    }

    pub fn refresh_capacity(&mut self, terminals: &[Value]) {
        if bounded(|hc| self.read_capacity(hc, terminals)).is_err() {
            self.state = "usage_unknown".into();
            self.why = Some("Could not check slot reservations.".into());
            self.issue = Some("slot check unavailable".into());
        }
    }

    /// Keep the latest counts on a lost race so another eligible machine
    /// can be chosen without repeating any work that may have started.
    pub fn reserve(&mut self, kind: Kind, defaults: &Defaults) -> Option<Slot> {
        let cap = self.cap(kind, defaults);
        if self.issue.is_some() || cap == 0 || signal::stopped() {
            return None;
        }
        match take(self, kind, cap) {
            Ok((used, slot)) => {
                used.set(self);
                slot
            }
            Err(_) => {
                self.issue = Some("could not reserve a slot".into());
                None
            }
        }
    }
}

fn take(m: &Machine, kind: Kind, cap: u32) -> Result<(Usage, Option<Slot>)> {
    let mut random = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let id: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let owner = Owner { on: m.on.clone(), core: m.id.clone(), scoped: m.scoped, cap, id };
    let on = owner.on.as_deref();
    let began = Instant::now();
    let (used, held) = bounded(|hc| {
        for _ in 0..24 {
            let (mut doc, version) = read(hc, on)?;
            let (clock, mut used) = owner.current(hc, &doc, None)?;
            if used.used(kind) >= cap {
                return Ok((used, false));
            }
            doc.claims.retain(|_, claim| claim.until > clock);
            doc.claims.insert(owner.id.clone(), Claim { kind, until: clock + TTL, name: None });
            if write(hc, on, &doc, version)? {
                used.add(kind);
                return Ok((used, true));
            }
        }
        Err("slot document kept changing".into())
    })?;
    Ok((used, held.then(|| Slot::start(owner, began))))
}

#[derive(Clone)]
struct Owner {
    on: Option<String>,
    core: String,
    scoped: bool,
    cap: u32,
    id: String,
}

enum Edit<'a> {
    Name(&'a str),
    Renew,
    Confirm,
    Release,
}

impl Owner {
    fn current(&self, hc: &mut Hc, doc: &Document, name: Option<&str>) -> Result<(u64, Usage)> {
        let (clock, terminals) = super::snapshot::current(hc, self.on.as_deref(), &self.core, self.scoped, name.is_some())?;
        let host = self.on.as_deref().unwrap_or(super::LOCAL);
        if let Some(name) = name {
            let exists = terminals.iter().any(|t| {
                split_address(t["address"].as_str().unwrap_or_default()).0 == host
                    && (label(t, JOB) == Some(name) || is_live(t) && t["name"] == name)
            });
            if exists || doc.claims.iter().any(|(id, c)| *id != self.id && c.until > clock && c.name.as_deref() == Some(name)) {
                fail!("{name} is already in use on {host}. Choose a different --name");
            }
        }
        Ok((clock, usage(host, &terminals, doc, clock)))
    }

    /// Only touch our own entry. An expired or removed claim is never
    /// recreated by a late heartbeat, including after suspend/resume.
    fn change(&self, edit: Edit<'_>) -> Result<bool> {
        let on = self.on.as_deref();
        bounded(|hc| {
            for _ in 0..24 {
                let (mut doc, version) = read(hc, on)?;
                let Some(held) = doc.claims.get(&self.id) else { return Ok(false) };
                if matches!(edit, Edit::Release) {
                    doc.claims.remove(&self.id);
                } else {
                    // Manual agents can become busy during a long install.
                    // Our own claim already occupies one of these places.
                    let clock = match edit {
                        Edit::Name(name) => self.current(hc, &doc, Some(name))?.0,
                        Edit::Confirm => {
                            let (clock, used) = self.current(hc, &doc, None)?;
                            if used.used(held.kind) > self.cap {
                                fail!("machine reached its limit during preparation");
                            }
                            clock
                        }
                        _ => now(hc, on)?,
                    };
                    if held.until <= clock {
                        return Ok(false);
                    }
                    let claim = doc.claims.get_mut(&self.id).expect("checked above");
                    claim.until = clock + TTL;
                    if let Edit::Name(name) = edit {
                        claim.name = Some(name.into());
                    }
                }
                if write(hc, on, &doc, version)? {
                    return Ok(true);
                }
            }
            Err("slot document kept changing".into())
        })
    }
}

pub struct Launched {
    pub address: String,
    pub first_message: Value,
}

/// Owned by a single run, foreground command or lane. Its refresh thread
/// ends when the claim is released or handed off to a live terminal.
pub struct Slot {
    owner: Owner,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    valid: Arc<Mutex<Option<Instant>>>,
    uncertain: bool,
}

impl Slot {
    fn start(owner: Owner, began: Instant) -> Self {
        let valid = Arc::new(Mutex::new(Some(began)));
        let (stop, done) = mpsc::channel();
        let worker = {
            let owner = owner.clone();
            let valid = valid.clone();
            std::thread::spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = done.recv_timeout(Duration::from_secs(TTL / 4)) {
                    let began = Instant::now();
                    match owner.change(Edit::Renew) {
                        Ok(true) => *valid.lock().unwrap() = Some(began),
                        Ok(false) => {
                            *valid.lock().unwrap() = None;
                            break;
                        }
                        Err(_) => {} // a transient failure gets another chance within the lease
                    }
                }
            })
        };
        Self { owner, stop: Some(stop), worker: Some(worker), valid, uncertain: false }
    }

    pub fn id(&self) -> &str {
        &self.owner.id
    }

    pub fn check(&self) -> Result<()> {
        if signal::stopped() {
            return Err(Error::cancelled());
        }
        if !self.valid.lock().unwrap().is_some_and(|last| last.elapsed() < SAFE_FOR) {
            fail!("lost the reserved slot");
        }
        Ok(())
    }

    /// Serialize a new name with pending launches and terminal handoff.
    /// A tree lease keeps that name protected after the slot goes away.
    pub fn name(&self, name: &str) -> Result<()> {
        self.check()?;
        if !self.owner.change(Edit::Name(name))? {
            fail!("lost the reserved slot before naming the job");
        }
        self.check()
    }

    /// Keep a stalled document request from holding a slot indefinitely.
    /// Preparation itself may legitimately take much longer.
    pub fn metadata<T>(&self, work: impl FnOnce(&mut Hc) -> Result<T>) -> Result<T> {
        let began = Instant::now();
        Hc::interruptible(|| {
            self.check()?;
            if began.elapsed() >= LIMIT {
                fail!("tree lease request timed out");
            }
            Ok(())
        }, work)
    }

    /// Fence a launch after slow preparation, even if the caller was paused.
    pub fn confirm(&self) -> Result<()> {
        self.check()?;
        let began = Instant::now();
        if !self.owner.change(Edit::Confirm)? {
            fail!("lost the reserved slot before launch");
        }
        if let Some(last) = self.valid.lock().unwrap().as_mut() {
            *last = began;
        }
        self.check()
    }

    /// Abort a blocked checkout or setup on Ctrl-C or a lost heartbeat.
    pub fn prepare<T>(&self, work: impl FnOnce(&mut Hc) -> Result<T>) -> Result<T> {
        Hc::interruptible(|| self.check(), work)
    }

    /// One dispatch for all three schedulers. Only the acknowledgement
    /// has a deadline, never the program. The original hc line remains
    /// available for cleanup or following a successful launch.
    pub fn launch(&mut self, m: &Machine, mut params: Value) -> Result<Launched> {
        params["labels"][LABEL] = self.id().into();
        self.confirm()?;
        // Cleanup refuses a preparing lease throughout this interval.
        // Also catch a replaced lease or a legacy writer that dropped its
        // identity while we were setting up, before submitting any work.
        if let Some(tree) = label(&params, TREE) {
            self.metadata(|hc| {
                let (doc, _) = crate::sync::leases(hc, m)?;
                let held = tree.rsplit_once('/').and_then(|(key, slot)| doc.held(key, slot.parse().ok()?));
                if !held.is_some_and(|l| l.terminal.is_none() && l.matches(&params)) {
                    fail!("the tree lease changed during preparation on {}", m.name);
                }
                Ok(())
            })?;
        }
        let reply = Hc::probe(Duration::from_secs(45), |hc| {
            self.check()?;
            // Once the request can have left this process, only a definite
            // refusal permits callers to release the tree or requeue work.
            self.uncertain = true;
            match hc.call("terminal.run", params) {
                Ok(r) => {
                    let address = r["address"].as_str().filter(|a| !a.is_empty()).ok_or("hc returned no terminal address")?;
                    Ok(Launched { address: address.into(), first_message: r["first_message"].clone() })
                }
                Err(e) => {
                    if matches!(e.kind.as_str(), "invalid_params" | "spawn_failed" | "conflict" | "not_found") {
                        self.uncertain = false;
                    }
                    Err(Error::from(e))
                }
            }
        });
        let launched = reply.ok_or("hc did not acknowledge the launch")??;
        self.uncertain = false;
        Ok(launched)
    }

    /// An unanswered terminal.run may still create a terminal. Do not retry
    /// or release early. Its label deduplicates the claim until expiry.
    pub fn uncertain(&mut self) {
        self.uncertain = true;
    }

    pub fn is_uncertain(&self) -> bool {
        self.uncertain
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if !self.uncertain {
            let _ = self.owner.change(Edit::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_and_live_occupy_one_slot() {
        let doc = Document {
            claims: [
                ("started".into(), Claim { kind: Kind::Job, until: 124, name: None }),
                ("starting".into(), Claim { kind: Kind::Agent, until: 124, name: None }),
                ("expired".into(), Claim { kind: Kind::Job, until: 100, name: None }),
            ]
            .into(),
        };
        let terminals = [
            json!({"address":"studio/t1","state":"live","labels":{JOB:"build",KIND:"cmd",LABEL:"started"}}),
            json!({"address":"studio/t2","state":"live","status":{"state":"working"}}),
            json!({"address":"studio/t3","state":"live","status":{"state":"idle"}}),
            json!({"address":"studio/t4","state":"finished","labels":{JOB:"old"}}),
            json!({"address":"t1","state":"live","labels":{JOB:"elsewhere"}}),
        ];
        assert_eq!(usage("studio", &terminals, &doc, 100), Usage { agents: 2, jobs: 1 });
        assert_eq!(usage("studio", &terminals, &doc, 124), Usage { agents: 1, jobs: 1 });
    }
}
