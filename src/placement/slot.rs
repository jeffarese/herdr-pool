//! Ownership moves with the lane. A held slot is safe to cancel on error.
//! Once a start is possible, only evidence from hc permits another attempt.
use crate::capacity::{self, AfterExit, Confirmed, Monitor, Permit, SetupFailure};
use crate::context::{self, JobContext};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::policy::{valid_name, Limits, Work};
use crate::pool::{self, Machine, HOST, OPERATION};
use crate::readiness::{self, Report};
use crate::sync::{self, Install, Setup};
use serde_json::Value;

pub struct Slot {
    pub index: usize,
    shared: Option<Box<Shared>>,
    /// The caller must keep the tree, including on an inconclusive watch.
    pub retain_tree: bool,
    dispatch: String,
    native_agp: Option<String>,
    binding: Option<crate::capabilities::Binding>,
}

struct Shared {
    host: Machine,
    job: JobContext,
    permit: Permit,
    agent: Option<String>,
    report: Report,
    caller: Limits,
    needs: Vec<String>,
    pinned: bool,
}

impl Slot {
    pub(super) fn native(index: usize, agp: Option<&str>) -> Self {
        Self {
            index,
            shared: None,
            retain_tree: false,
            dispatch: String::new(),
            native_agp: agp.map(str::to_owned),
            binding: None,
        }
    }

    pub(super) fn shared(index: usize, host: &Machine, job: JobContext, permit: Permit, req: capacity::Request<'_>) -> Self {
        let agent = match req.work {
            Work::Agent(exe) => Some(exe.into()),
            Work::Compute => None,
        };
        let shared = Shared {
            host: host.clone(),
            job,
            permit,
            agent,
            report: req.report.clone(),
            caller: req.caller,
            needs: req.needs.to_vec(),
            pinned: req.pinned,
        };
        Self {
            index,
            shared: Some(Box::new(shared)),
            retain_tree: false,
            dispatch: String::new(),
            native_agp: None,
            binding: None,
        }
    }

    pub(super) fn bind(&mut self, inventory: &crate::capabilities::Inventory, req: &crate::capabilities::Requirements) -> Result<()> {
        let empty = Default::default();
        let held = self.shared.as_ref().map_or(&empty, |s| s.permit.devices());
        self.binding = Some(inventory.bind(req, held)?);
        Ok(())
    }

    pub fn parent(&self) -> Option<&str> {
        self.shared.as_ref().map(|s| s.job.parent_id.as_str())
    }

    pub fn operation(&self) -> Option<&str> {
        self.shared.as_ref().map(|s| s.job.operation_id.as_str())
    }

    pub fn context(&self) -> Option<&JobContext> {
        self.shared.as_ref().map(|s| &s.job)
    }

    pub(super) fn publish(&self, hc: &mut Hc) -> Result<()> {
        if let Some(s) = &self.shared {
            s.job.publish(hc, &s.host)?;
        }
        Ok(())
    }

    pub fn setup(&mut self, hc: &mut Hc, m: &Machine, install: &Install<'_>) -> Result<Setup> {
        let cmd = self.binding.as_ref().map(|b| b.setup(install.cmd));
        let install = &Install {
            cmd: cmd.as_deref().unwrap_or(install.cmd),
            ..*install
        };
        let Some(s) = &mut self.shared else {
            return sync::setup(hc, m, install.key, install.slot, install.cmd, install.files, install.env);
        };
        // A long transfer may have outlasted the load reading. Do not
        // require compute on a host with already prepared dependencies.
        if s.agent.is_some() && s.report.fresh_load().is_none() {
            if install.warm(hc, m)? {
                return Ok(Setup::Warm);
            }
            s.report = probe(m, None, install.env)?;
        }
        let request = capacity::Request {
            work: Work::Compute,
            report: &s.report,
            caller: s.caller,
            needs: &s.needs,
            pinned: s.pinned,
        };
        match s.permit.setup(hc, m, &s.job, request, install) {
            Ok(outcome) => Ok(outcome),
            Err(SetupFailure::Uncertain(e)) => {
                self.retain_tree = true;
                Err(e)
            }
            Err(SetupFailure::NeverStarted(e)) if s.agent.is_some() => {
                let note = super::read_policy(hc, m)
                    .ok()
                    .and_then(|snap| snap.policy().and_then(|p| crate::sharing::cold_install_note(p, s.caller.max_jobs)));
                Err(e.context(note.unwrap_or("dependency setup could not start on the agent host")))
            }
            Err(SetupFailure::NeverStarted(e) | SetupFailure::Exited(e)) => Err(e),
        }
    }

    /// Issue exactly one terminal.run. Never assume a disconnected peer
    /// rejected the request, even if a subsequent list happens to be empty.
    pub fn launch(&mut self, hc: &mut Hc, m: &Machine, mut params: Value, env: &Env, after: AfterExit) -> Result<Value> {
        if let Some(binding) = &self.binding {
            let empty = Default::default();
            let held = self.shared.as_ref().map_or(&empty, |s| s.permit.devices());
            binding.verify(m, held, env, &mut params)?;
        }
        if let Some(s) = &mut self.shared {
            if let Some(exe) = &s.agent {
                let report = probe(m, Some(exe), env)?;
                let snap = super::read_policy(&mut Hc::connect_until(&readiness::deadline())?, m)?;
                if !snap.policy().is_some_and(|p| report.can_host(exe, p)) {
                    fail!(
                        "{} can no longer host this agent. Check the login with herdr-pool doctor --refresh",
                        m.name
                    );
                }
            }
            self.dispatch.clone_from(&s.job.operation_id);
            params["labels"][HOST] = s.job.host_id.clone().into();
            s.permit.dispatch(hc, m, &mut params["labels"], after)?;
        } else {
            if let Some(agent) = &self.native_agp {
                if probe(m, Some(agent), env)?.agent(agent) != readiness::AgentState::SignedIn {
                    fail!("AGP can no longer select a profile on {}", m.name);
                }
            }
            self.dispatch = context::new_id()?;
            params["labels"][OPERATION] = self.dispatch.clone().into();
        }
        self.retain_tree = true;
        let reply = hc.call("terminal.run", params);
        let mut row = match reply {
            Ok(row) if address(&row, m).is_some() => row,
            Err(e) if e.rejected() => {
                if let Some(s) = &mut self.shared {
                    s.permit.finish(hc, m, Confirmed::NeverStarted)?;
                }
                self.retain_tree = false;
                return Err(e.into());
            }
            _ => {
                hc.reconnect_if_closed()?;
                let recovered = match &self.shared {
                    Some(s) => s.permit.find(hc, m),
                    None => find_native(hc, m, &self.dispatch),
                };
                let Some(row) = recovered.ok().flatten().filter(|row| address(row, m).is_some()) else {
                    fail!(
                        "launch unconfirmed on {} (operation {}). Check herdr-pool ls before retrying. Any work tree stays leased",
                        m.name,
                        self.dispatch
                    );
                };
                if after == AfterExit::Release {
                    eprintln!(
                        "herdr-pool: recovered the terminal after losing the launch reply. Check hc read {} before resending a task.",
                        address(&row, m).unwrap()
                    );
                }
                row
            }
        };
        let address = address(&row, m).expect("checked terminal address");
        row["address"] = address.as_str().into();
        if let Some(s) = &mut self.shared {
            // A simultaneous refresh may have seen the start or even a
            // fast exit. Neither case warrants sending another request.
            let _ = s.permit.started(hc, m, &address);
            if after == AfterExit::Release && capacity::exited(&row) {
                let _ = s.permit.finish(hc, m, Confirmed::Exited);
            }
        }
        Ok(row)
    }

    pub fn exited(&mut self, hc: &mut Hc, m: &Machine, t: &Value) -> Result<()> {
        if pool::label(t, OPERATION) != Some(&self.dispatch)
            || self.shared.as_ref().is_some_and(|s| !s.permit.owns_step(t))
            || !capacity::exited(t)
        {
            fail!("cannot confirm that the shard stopped on {}. Its work tree stays leased", m.name);
        }
        if let Some(s) = &mut self.shared {
            s.permit.finish(hc, m, Confirmed::Exited)?;
        }
        self.retain_tree = false;
        Ok(())
    }
}

fn probe(m: &Machine, agent: Option<&str>, env: &Env) -> Result<Report> {
    let mut request = readiness::Request::default();
    if let Some(agent) = agent {
        request.agents.insert(agent.into());
    }
    let limit = readiness::deadline();
    readiness::fresh(&mut Hc::connect_until(&limit)?, m, &request, env, &limit)
        .map_err(|_| Error::new(format!("couldn't recheck {}. Run herdr-pool doctor --refresh", m.name)))
}

fn address(row: &Value, m: &Machine) -> Option<String> {
    let address = row["address"].as_str()?;
    let (alias, local) = pool::split_address(address);
    (valid_name(local) && (!address.contains('/') || alias == m.name)).then(|| pool::address_on(m, local))
}

fn find_native(hc: &mut Hc, m: &Machine, id: &str) -> Result<Option<Value>> {
    let world = hc.world()?;
    let mut found = world
        .terminals
        .into_iter()
        .filter(|t| pool::label(t, OPERATION) == Some(id) && t["address"].as_str().is_some_and(|a| pool::split_address(a).0 == m.name));
    let row = found.next();
    Ok(row.filter(|_| found.next().is_none()))
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(s) = &mut self.shared else { return };
        if self.retain_tree && !s.permit.held() {
            return;
        }
        if let Ok(mut hc) = Hc::connect_until(&readiness::deadline()) {
            if s.permit.held() {
                let _ = s.permit.cancel(&mut hc, &s.host);
            }
            if !self.retain_tree {
                let _ = JobContext::forget(&mut hc, &s.host, &s.job.operation_id);
            }
        }
    }
}
