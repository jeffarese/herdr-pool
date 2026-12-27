//! Presentation data for one core. Join by stable ID, including work
//! dispatched by a host that uses a different name for the helper.
use super::Panel;
use crate::activity::{self, Activity, MachineInfo, Task};
use crate::capacity::{Capacity, Slots};
use crate::pool::{Load, Machine};
use crate::readiness::{self, AgentState};
use crate::ui::{self, Tone};
use std::collections::BTreeMap;

pub(super) struct Group<'a> {
    pub task: &'a Task,
    pub hosted: bool,
    pub entries: Vec<&'a Activity>,
}

pub(super) struct Computer<'a> {
    pub machine: &'a Machine,
    pub name: &'a str,
    pub info: MachineInfo,
    pub capacity: Option<&'a Capacity>,
    pub load: Option<&'a Load>,
    pub agents: BTreeMap<&'a str, AgentState>,
    pub python: Option<bool>,
    pub helpers: Vec<&'a str>,
    pub work: Vec<Group<'a>>,
    pub checking: bool,
    pub stale: bool,
    pub lost: bool,
}

impl Panel {
    pub(super) fn computers(&self) -> Vec<Computer<'_>> {
        let Some(world) = &self.world else { return Vec::new() };
        let shared = self.view.peers.get(&world.me.id).and_then(|r| r.capacity.as_ref()).is_none_or(|c| c.policy.is_some());
        self.order
            .iter()
            .map(|&i| {
                let m = &world.machines[i];
                let reading = self.view.peers.get(&m.id);
                let report = self.reports.get(&m.id);
                let load = report.and_then(|r| r.fresh_load()).filter(|_| !self.lost);
                let capacity = reading.and_then(|r| r.capacity.as_ref()).filter(|_| m.reachable());
                let mut observed = m.clone();
                observed.load = load.cloned();
                let info = self.view.machine(&observed, &self.cfg.defaults, shared);
                let mut agents = BTreeMap::new();
                if let Some(policy) = capacity.and_then(|cap| cap.policy.as_ref()) {
                    for name in policy.agents.iter().filter(|n| activity::safe_name(n)) {
                        agents.insert(name.as_str(), AgentState::Unavailable);
                    }
                }
                if let Some(r) = report {
                    for program in r.agents.keys() {
                        let state = if self.lost { AgentState::Unavailable } else { r.agent(program) };
                        // Don't bury a native machine's installed agents in a
                        // long list of unconfigured programs it doesn't have.
                        if state != AgentState::Missing || info.role != "native" {
                            agents.insert(readiness::basename(program), state);
                        }
                    }
                }
                let helpers = capacity
                    .and_then(|cap| cap.policy.as_ref())
                    .into_iter()
                    .flat_map(|p| &p.helpers)
                    .map(|id| {
                        self.order
                            .iter()
                            .map(|&k| &world.machines[k])
                            .find(|h| h.id == *id)
                            .map_or("unreachable", |h| activity::name(&h.name))
                    })
                    .collect();
                let mut work = Vec::new();
                for task in &self.view.tasks {
                    let hosted = !m.id.is_empty() && task.core_id == m.id;
                    let entries: Vec<_> =
                        task.activity.iter().filter(|a| hosted || a.entry.execution_id.as_deref() == Some(m.id.as_str())).collect();
                    if (hosted || !entries.is_empty())
                        && (task.live || task.state == "unknown" || entries.iter().any(|a| !a.entry.state.complete()))
                    {
                        work.push(Group { task, hosted, entries });
                    }
                }
                work.sort_by_key(|g| (g.task.kind != "agent", !g.hosted, &g.task.job));
                Computer {
                    machine: m,
                    name: activity::name(&m.name),
                    info,
                    capacity,
                    load,
                    python: report.and_then(|r| r.tools.get("python3").copied()),
                    agents,
                    helpers,
                    work,
                    checking: self.pending.contains(&m.id) && report.is_none(),
                    stale: self.lost || report.is_some_and(|r| r.failure.is_some() || (r.load.is_some() && load.is_none())),
                    lost: self.lost,
                }
            })
            .collect()
    }
}

impl Computer<'_> {
    pub fn role(&self) -> &'static str {
        match self.info.role {
            "agent host + compute" => "Host + jobs",
            "agent host" => "Agent host",
            "compute only" => "Compute",
            "coordinator" => "Coordinator",
            "native" => "Native",
            "not enrolled" => "Unshared",
            _ => "-",
        }
    }

    pub fn enabled(&self, agents: bool) -> bool {
        self.info.role == "native" || if agents { !self.info.hosts.is_empty() } else { self.info.lends_compute }
    }

    pub fn slots(&self, agents: bool) -> Option<(Slots, u32)> {
        let cap = self.capacity?;
        if self.lost {
            return None;
        }
        Some(if agents { (cap.agents, self.info.limits.max_agents) } else { (cap.jobs, self.info.limits.max_jobs) })
    }

    pub fn occupancy(&self, agents: bool) -> String {
        let Some((slots, max)) = self.slots(agents) else { return ui::dim("?") };
        if !self.enabled(agents) && slots.used() == 0 {
            return ui::dim("off");
        }
        let pending = if slots.pending > 0 { format!("+{}", slots.pending) } else { String::new() };
        let text = format!("{}{pending}/{max}", slots.live);
        if slots.used() >= max || !self.enabled(agents) {
            ui::warn(text)
        } else {
            text
        }
    }

    pub fn load_per_core(&self) -> Option<f64> {
        self.load.map(|l| l.load1 / f64::from(l.ncpu.max(1)))
    }

    pub fn status(&self) -> (Tone, &'static str) {
        use Tone::{Accent, Bad, Dim, Good, Warn};
        if self.lost {
            return (Warn, "Stale");
        }
        if !self.machine.reachable() {
            return match self.machine.state.as_str() {
                "needs_login" => (Bad, "hc login"),
                "connecting" => (Warn, "Connecting"),
                _ => (Bad, "Offline"),
            };
        }
        if self.checking {
            return (Dim, "Checking");
        }
        if self.stale {
            return (Warn, "Stale");
        }
        if !self.info.capacity_known {
            return (Warn, "No capacity data");
        }
        if self.info.paused {
            return (Warn, "Paused");
        }
        if self.machine.conf.disabled {
            return (Dim, "Manual only");
        }
        if self.info.role == "coordinator" {
            return (Dim, "Sends work");
        }
        if self.info.role == "not enrolled" {
            return (Dim, "Not enrolled");
        }
        let Some(load) = self.load else { return (Warn, "Load unknown") };
        if load.mem_free < self.info.limits.min_free_pct {
            return (Warn, "Low memory");
        }
        if self.agents.values().any(|s| matches!(s, AgentState::SignedOut | AgentState::Expired)) {
            return (Warn, "Login needed");
        }
        if self.agents.values().any(|s| *s == AgentState::Missing) {
            return (Warn, "Agent missing");
        }
        if self.python == Some(false) {
            return (Warn, "Needs Python 3");
        }
        if self
            .agents
            .iter()
            .any(|(name, s)| *s == AgentState::Unavailable || (*s == AgentState::Unverified && readiness::has_login_check(name)))
        {
            return (Warn, "Check login");
        }
        if self.enabled(false) && self.load_per_core().is_some_and(|cpu| cpu > self.info.limits.max_load_per_core) {
            return (Warn, "High CPU");
        }
        for agents in [true, false] {
            if self.enabled(agents) && self.slots(agents).is_some_and(|(s, max)| s.used() >= max) {
                return (Warn, if agents { "Agent limit" } else { "Job limit" });
            }
        }
        if self.capacity.is_some_and(|cap| cap.agents.used() > 0 || cap.jobs.used() > 0) {
            (Accent, "Working")
        } else {
            (Good, "Ready")
        }
    }

    pub fn state(&self) -> String {
        let (tone, label) = self.status();
        ui::paint(tone, label)
    }
}
