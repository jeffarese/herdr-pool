//! One explicit save, one destination, one versioned write. Admission
//! changing the reservations during editing is normal. Use the latest
//! reservations and refuse to overwrite a policy that changed underneath us.
use super::Proposal;
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::fleet;
use crate::hc::{Deadline, Hc};
use crate::policy::{Limits, Snapshot};
use crate::pool::{Machine, World};
use crate::readiness::Request;
use crate::sharing;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const OFFLINE: &str = "Couldn't verify this computer. Nothing sent. Reconnect and press r.";
const CHANGED: &str = "Settings changed elsewhere. Nothing saved. Press l to load the latest settings.";
const UNKNOWN: &str = "Save unconfirmed. Press r and check the saved values before retrying.";

pub(in crate::panel) struct Writer {
    limit: Deadline,
    task: Option<JoinHandle<Result<String>>>,
}

impl Writer {
    pub(super) fn start(change: Proposal) -> Result<Self> {
        let limit = Deadline::new(Instant::now() + Duration::from_secs(7));
        let budget = limit.clone();
        let task = thread::Builder::new().name("pool-edit".into()).spawn(move || save(&change, &budget))?;
        Ok(Self { limit, task: Some(task) })
    }

    pub(in crate::panel) fn finished(&self) -> bool {
        self.task.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub(in crate::panel) fn finish(mut self) -> Result<String> {
        self.task.take().expect("active save").join().map_err(|_| Error::new(UNKNOWN))?
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            self.limit.cancel();
            let _ = task.join();
        }
    }
}

fn target<'a>(world: &'a World, change: &Proposal) -> Option<&'a Machine> {
    if world.me.id != change.caller_id {
        return None;
    }
    world.machines.iter().find(|m| m.id == change.id && m.name == change.name && m.reachable())
}

fn current(hc: &mut Hc, cfg: &Config, change: &Proposal) -> Result<World> {
    let world = World::discover(hc, cfg).map_err(|_| Error::new(OFFLINE))?;
    let machine = target(&world, change).ok_or(OFFLINE)?;
    if Limits::for_caller(&cfg.defaults, &machine.conf) != change.caller || change.manual != machine.conf.disabled {
        fail!("Caller limits changed. Nothing sent. Reopen the panel to review them.");
    }
    Ok(world)
}

fn check_grants(change: &Proposal, world: &World, cfg: &Config, m: &Machine, limit: &Deadline) -> Result<bool> {
    let mut request = Request { tools: ["git".to_string()].into(), refresh: true, ..Request::default() };
    for agent in change.draft.agents.iter().filter(|a| change.new_agent(a)) {
        let path = change.programs.get(agent).ok_or("Unknown agent. Check defaults.agents or use herdr-pool init --share.")?;
        if !cfg.defaults.agents.contains(path) {
            fail!("Configured agents changed. Reopen the panel before saving.");
        }
        request.agents.insert(path.clone());
    }
    let granting_host = !request.agents.is_empty();
    let granting_compute = change.draft.lend_compute && change.before.as_ref().is_none_or(|p| !p.lend_compute);
    if granting_host || granting_compute {
        sharing::prerequisites(m, request, false, &world.me.version, limit)?;
    }
    let helpers: Vec<_> =
        change.draft.helpers.iter().filter(|id| change.before.as_ref().is_none_or(|old| !old.helpers.contains(*id))).cloned().collect();
    if granting_host || !helpers.is_empty() {
        for id in &helpers {
            if !world.machines.iter().any(|h| h.id == *id && h.name == change.helper(id) && h.reachable()) {
                fail!("Reconnect {} and review the helper list before saving.", change.helper(id));
            }
        }
        let routes = sharing::routes(m, &helpers, limit)?;
        for (id, route) in helpers.iter().zip(routes) {
            if !route.connected() {
                fail!("{}. {}", route.label(), route.remedy(&change.name, change.helper(id)));
            }
        }
    }
    Ok(granting_host)
}

fn save(change: &Proposal, budget: &Deadline) -> Result<String> {
    change.draft.validate()?;
    let cfg = config::load().map_err(|_| Error::new("Check the caller config and reopen the panel. Nothing sent."))?;
    // Leave time to check a lost reply on a separate connection.
    let limit = budget.capped(Duration::from_secs(5));
    let mut hc = Hc::connect_until(&limit).map_err(|_| Error::new(OFFLINE))?;
    let mut world = current(&mut hc, &cfg, change)?;
    let mut new_agent = false;
    if change.grants() {
        let m = target(&world, change).ok_or(OFFLINE)?;
        if sharing::snapshot(&mut hc, m)?.policy() != change.before.as_ref() {
            fail!("{CHANGED}");
        }
        new_agent = check_grants(change, &world, &cfg, m, &limit)?;
        world = current(&mut hc, &cfg, change)?;
    }
    let m = target(&world, change).ok_or(OFFLINE)?;
    let latest = sharing::snapshot(&mut hc, m)?;
    if latest.policy() != change.before.as_ref() {
        fail!("{CHANGED}");
    }
    if limit.remaining().is_zero() {
        fail!("{OFFLINE}");
    }
    let mut message = format!("Saved on {}", change.name);
    match latest.try_save_policy(&mut hc, m, Some(change.draft.clone())) {
        Ok(true) => {}
        Ok(false) => fail!("Capacity changed during save. Nothing written. Review the latest values with s or reload with l."),
        Err(_) => {
            // No blind replay, even on a timeout. Drop the old connection
            // and confirm the exact policy on the same core.
            drop(hc);
            hc = Hc::connect_until(budget).map_err(|_| Error::new(UNKNOWN))?;
            current(&mut hc, &cfg, change).map_err(|_| Error::new(UNKNOWN))?;
            let observed = Snapshot::read(&mut hc, m).map_err(|_| Error::new(UNKNOWN))?;
            if observed.policy() == change.before.as_ref() {
                fail!("Save failed. Previous settings still visible. Check hc and press s to retry.");
            }
            if observed.policy() != Some(&change.draft) {
                fail!("Different settings are saved. Press l to load them before editing again.");
            }
            message += " (verified after lost reply)";
        }
    }
    if new_agent
        && m.on.is_some()
        && fleet::prepare_for(&mut hc, &world.machines[0], m, &fleet::local_templates(), Some(&change.draft)).is_err()
    {
        message += &format!(". Retry templates with herdr-pool refresh --on {}", change.name);
    } else if change.draft.paused {
        message += " · Paused";
    }
    Ok(message)
}
