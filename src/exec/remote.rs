//! One dispatch. Only reads, renewals and ownership-checked cleanup may
//! retry after a broken connection. The supervisor expires independently.
use super::admit::Snapshot;
use super::streams::Cursor;
use super::tree::Tree;
use super::{describe, Call, Failure, Project};
use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::capacity::{self, AfterExit, Confirmed, Permit};
use crate::error::Result;
use crate::hc::Hc;
use crate::policy::valid_name;
use crate::pool::{self, Machine, World, BASE, HOST, JOB, KIND, TREE};
use crate::prepare::Destination;
use crate::{transfer, ui};
use serde_json::{json, Value};
use std::time::Duration;

pub(super) enum Attempt {
    Done(Outcome),
    Unavailable(Reason),
}

impl Call<'_> {
    pub fn remote(
        &self,
        project: &Project,
        snap: &Snapshot,
        dest: Destination,
    ) -> std::result::Result<Attempt, Failure> {
        let Destination { machine: m, mut permit, .. } = dest;
        let mut tree = Tree::new(&m, &project.repo.key, &self.job.operation_id, &snap.sha);
        let unsent = |tree: &Tree, why: Reason| {
            let limit = self.budget.cleanup();
            let release = || Hc::connect_until(&limit).and_then(|mut hc| capacity::abandon_unsent(&mut hc, &m, &self.job));
            let released = release().or_else(|_| release());
            tree.cleanup_before_start(&limit);
            if released.is_err() {
                return Err(self.stopped(Reason::LostReply));
            }
            if self.budget.start.as_ref().is_some_and(|d| d.remaining().is_zero()) {
                return Err(self.stopped(Reason::TimedOut));
            }
            if matches!(
                why,
                Reason::Cancelled
                    | Reason::ParentExited
                    | Reason::TimedOut
                    | Reason::Denied
                    | Reason::LostReply
                    | Reason::UnsafeOutput
            ) {
                return Err(self.stopped(why));
            }
            Ok(Attempt::Unavailable(why))
        };
        let Ok(mut hc) = self.budget.transport() else {
            return unsent(&tree, Reason::Disconnected);
        };
        self.parent.supervise();
        if let Err(why) = tree.checkout(&mut hc, self, project, snap) {
            return unsent(&tree, why);
        }
        let mut labels = json!({
            JOB: tree.name, KIND: "check", HOST: self.job.host_id,
            TREE: format!("{}/{}", tree.key, tree.slot), BASE: tree.sha
        });
        if permit.dispatch(&mut hc, &m, &mut labels, AfterExit::Release).is_err() {
            return unsent(&tree, Reason::LostReply);
        }
        let _ = self.entry(State::Dispatching).record_with(&mut hc);
        if hc.disconnected() {
            return unsent(&tree, Reason::LostReply);
        }
        if let Err(why) = self.parent.check() {
            return unsent(&tree, why);
        }
        if self.budget.start.as_ref().is_some_and(|d| d.remaining().is_zero()) {
            return unsent(&tree, Reason::TimedOut);
        }

        let params = json!({
            "on": m.name, "caller": self.parent.local, "labels":labels,
            "argv":tree.program("run", &project.relative, self.argv),
            "env":transfer::remote_env(&tree.env), "no_notify":true, "keep":false, "outlive_parent":true
        });
        hc.supervise();
        let reply = match hc.call("terminal.run", params) {
            Ok(t) => t,
            Err(e) if e.rejected() || e.kind == "permission_denied" => {
                let limit = self.budget.cleanup();
                // The rejection is definitive even if a later cleanup RPC
                // stalls. Only contrary terminal evidence changes the outcome.
                // Retry the ownership check, never the command.
                let mut release = |d| Hc::connect_until(d).and_then(|mut hc| permit.release_rejected(&mut hc, &m));
                // Half of a short window is less than one attempt takes.
                let first = limit.capped((limit.remaining() / 2).max(Duration::from_millis(250)));
                match release(&first).or_else(|_| release(&limit)) {
                    Ok(true) => tree.cleanup_before_start(&limit),
                    Ok(false) => return Err(self.unknown(&m)),
                    Err(_) => eprintln!("herdr-pool: could not confirm slot cleanup after rejection. Check herdr-pool ls."),
                }
                return Err(self.stopped(Reason::Denied));
            }
            Err(_) => Value::Null,
        };
        let address = match reply["address"].as_str().filter(|s| !s.is_empty()) {
            Some(address) => address.to_string(),
            None => {
                hc.reconnect_if_closed().map_err(|_| self.unknown(&m))?;
                permit
                    .find(&mut hc, &m)
                    .ok()
                    .flatten()
                    .and_then(|t| t["address"].as_str().map(str::to_owned))
                    .ok_or_else(|| self.unknown(&m))?
            }
        };
        let (alias, local) = pool::split_address(&address);
        if !valid_name(local) || (address.contains('/') && alias != m.name) {
            return Err(self.unknown(&m));
        }
        let address = pool::address_on(&m, local);
        let _ = permit.started(&mut hc, &m, &address);
        let _ = tree.started(&mut hc, local);
        let (outcome, reason) = self.follow(&mut hc, &tree, &mut permit, &address).map_err(|_| self.unknown(&m))?;
        let returned = tree.collect(self, project, snap);
        let mut done = self.entry(State::Finished).on(&m.id).outcome(outcome);
        if let Err(why) = &returned {
            done = done.because(Reason::ResultPending);
            let passed = if outcome == Outcome::Exit(0) { "check passed, but " } else { "" };
            let warning = format!("herdr-pool: {passed}{why}.");
            let command = format!("herdr-pool results {}", tree.op);
            eprintln!("{}", if ui::live() { ui::warn(warning) } else { warning });
            eprintln!("Changes kept on {}.", crate::activity::name(&m.name));
            eprintln!("Recover the patch with {}", if ui::live() { ui::accent(command) } else { command });
        } else if let Some(reason) = reason {
            done = done.because(reason);
        } else if returned == Ok(true) {
            done = done.because(Reason::ResultReturned);
        }
        let _ = done.record();
        describe(&m, outcome);
        // History records the actual command exit. Only convert success to
        // failure for the caller when its results couldn't be returned.
        Ok(Attempt::Done(if returned.is_err() && outcome == Outcome::Exit(0) { Outcome::Failed } else { outcome }))
    }

    fn follow(
        &self,
        hc: &mut Hc,
        tree: &Tree,
        permit: &mut Permit,
        address: &str,
    ) -> Result<(Outcome, Option<Reason>)> {
        let m = tree.m;
        let terminal = json!({"terminal":address});
        let mut cursor = Cursor::default();
        let mut cancel = None;
        let mut exited = false;
        let mut running = false;
        loop {
            if !exited {
                let get = |hc: &mut Hc| hc.call("terminal.get", terminal.clone());
                let t = get(hc).or_else(|_| {
                    hc.reconnect_if_closed()?;
                    Ok::<_, crate::error::Error>(get(hc)?)
                })?;
                if !permit.owns_step(&t)
                    || pool::label(&t, JOB) != Some(&tree.name)
                    || pool::label(&t, KIND) != Some("check")
                    || pool::label(&t, HOST) != Some(&self.job.host_id)
                    || pool::label(&t, pool::PARENT) != Some(&self.job.parent_id)
                {
                    fail!("wrong check terminal");
                }
                if !running {
                    let _ = self.entry(State::Running).on(&m.id).record();
                    running = true;
                }
                if capacity::exited(&t) {
                    // Results can be much larger than one RPC. Let the next
                    // check use compute immediately, but retain this tree.
                    if permit.finish(hc, m, Confirmed::Exited).is_err() {
                        hc.reconnect_if_closed()?;
                        permit.finish(hc, m, Confirmed::Exited)?;
                    }
                    exited = true;
                } else if cancel.is_none() {
                    cancel = self.parent.check().err();
                }
            }

            let read = |hc: &mut Hc| cursor.read(hc, tree, cancel.is_some());
            let frame = read(hc).or_else(|_| {
                hc.reconnect_if_closed()?;
                read(hc)
            })?;
            let result = match cursor.forward(frame) {
                Ok(result) => result,
                Err(e) => {
                    let _ = cursor.read(hc, tree, true);
                    return Err(e);
                }
            };
            if cursor.more() {
                continue;
            }
            if exited {
                let outcome = result.ok_or("missing check outcome")?;
                let _ = hc.call("terminal.rm", terminal.clone());
                return Ok((outcome, cancel));
            }
            if hc.call("terminal.wait", json!({"terminal":address,"timeout":0.15})).is_err() {
                hc.reconnect_if_closed()?;
            }
        }
    }
}

/// Called by cleanup only after confirming the original caller is gone.
/// Keep the exit evidence in the host's history before removing a terminal.
pub(crate) fn reconcile(hc: &mut Hc, world: &World, m: &Machine, lease: &crate::sync::Lease, pending: bool) {
    let (Some(parent), Some(op)) = (&lease.parent, &lease.operation) else { return };
    let Some(host) = world.machines.iter().find(|peer| peer.id == lease.by && peer.reachable()) else { return };
    let mut matched = world.terminals.iter().filter(|t| {
        let Some(address) = t["address"].as_str() else { return false };
        world.machine_of(address).is_some_and(|peer| peer.id == m.id)
            && lease.terminal.as_deref().is_none_or(|id| id == pool::split_address(address).1)
            && pool::label(t, pool::OPERATION) == Some(op)
            && pool::label(t, pool::PARENT) == Some(parent)
            && pool::label(t, capacity::STEP) == Some("1")
            && pool::label(t, KIND) == Some("check")
            && pool::label(t, HOST) == Some(&host.id)
            && pool::label(t, JOB) == Some(&lease.job)
    });
    let Some(t) = matched.next() else { return };
    if matched.next().is_some() || !capacity::exited(t) {
        return;
    }
    let mut done = Entry::for_ids(parent, op, &host.id, Kind::Check, State::Finished).on(&m.id).because(if pending {
        Reason::ResultPending
    } else {
        Reason::Disconnected
    });
    if let Some(sig @ 1..=64) = t["signal"].as_i64() {
        done = done.outcome(Outcome::Signal(sig as i32));
    } else if let Some(code @ 0..=255) = t["exit_code"].as_i64() {
        done = done.outcome(Outcome::Exit(code as i32));
    }
    let _ = done.confirm_check(hc, host);
}
