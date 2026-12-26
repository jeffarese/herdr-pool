//! The panel, plain logs and coloured output use the same normalized fields.
use super::{name, safe_name, Activity, Kind, Outcome, State, Task, View};
use crate::config::Defaults;
use crate::policy::{Limits, Work};
use crate::pool::Machine;
use crate::ui;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct MachineInfo {
    pub core_id: String,
    pub role: &'static str,
    pub paused: bool,
    pub hosts: Vec<String>,
    pub lends_compute: bool,
    pub limits: Limits,
    pub capacity_known: bool,
    pub reserved_agents: Option<u32>,
    pub reserved_jobs: Option<u32>,
    pub stale_load: bool,
    pub agent_unavailable: Option<String>,
    pub compute_unavailable: Option<String>,
}

impl View {
    /// Use the same caller/destination intersection as placement. A failed
    /// read is distinct from a successful read of an empty native policy.
    pub fn machine(&self, m: &Machine, defaults: &Defaults, shared: bool) -> MachineInfo {
        let cap = self.peers.get(&m.id).and_then(|r| r.capacity.as_ref()).filter(|_| m.reachable());
        let policy = cap.and_then(|c| c.policy.as_ref());
        let role = match (cap, policy) {
            (None, _) => "unknown",
            (_, Some(p)) => crate::sharing::role(p),
            (_, None) if shared => "not enrolled",
            _ => "native",
        };
        let caller = Limits::for_caller(defaults, &m.conf);
        let limits = policy.map_or(caller, |p| caller.narrow(p.limits));
        let issue = |agent: bool| -> Option<String> {
            if !m.reachable() {
                return Some(
                    match m.state.as_str() {
                        "needs_login" => "hc needs login",
                        "connecting" => "connecting",
                        _ => "offline",
                    }
                    .into(),
                );
            }
            if m.conf.disabled {
                return Some("manual placement only".into());
            }
            let Some(cap) = cap else { return Some("capacity unknown".into()) };
            let Some(p) = policy else {
                return if shared {
                    Some("not enrolled".into())
                } else if m.load.is_none() {
                    Some("load unknown".into())
                } else {
                    None
                };
            };
            if p.paused {
                return Some("paused".into());
            }
            let (work, slots) = if agent {
                let Some(exe) = p.agents.first() else { return Some("no agents selected".into()) };
                (Work::Agent(exe), cap.agents)
            } else {
                (Work::Compute, cap.jobs)
            };
            p.check(work, caller, slots.used(), m.load.as_ref()).err().map(|e| e.msg)
        };
        MachineInfo {
            core_id: if super::core_id(&m.id) { m.id.clone() } else { String::new() },
            role,
            paused: policy.is_some_and(|p| p.paused),
            hosts: policy.into_iter().flat_map(|p| &p.agents).filter(|s| safe_name(s)).cloned().collect(),
            lends_compute: policy.is_some_and(|p| p.lend_compute),
            limits,
            capacity_known: cap.is_some(),
            reserved_agents: cap.map(|c| c.agents.pending),
            reserved_jobs: cap.map(|c| c.jobs.pending),
            stale_load: !m.reachable() || m.load.is_none(),
            agent_unavailable: issue(true),
            compute_unavailable: issue(false),
        }
    }

    pub fn shared(&self, caller: &str) -> bool {
        self.peers.get(caller).and_then(|r| r.capacity.as_ref()).is_some_and(|c| c.policy.is_some())
    }
}

impl MachineInfo {
    /// A configured limit is retained even while its role is turned off.
    /// Show what's available now, preserving any work still winding down.
    pub(crate) fn slots(&self, agents: bool, live: u32) -> String {
        let (off, cap, reserved, label) = if agents {
            (self.hosts.is_empty(), self.limits.max_agents, self.reserved_agents, "agents")
        } else {
            (!self.lends_compute, self.limits.max_jobs, self.reserved_jobs, "jobs")
        };
        let off = off && self.role != "native";
        let limit = if off { 0 } else { cap };
        if !self.capacity_known {
            return if ui::pretty() { ui::warn(format!("{label} ?")) } else { "?".into() };
        }
        if !ui::pretty() {
            return format!("{live}/{limit}");
        }
        let used = live.saturating_add(reserved.unwrap_or(0));
        let text = format!("{live}/{limit} {label}");
        match () {
            _ if off && used == 0 => ui::dim(format!("{label} off")),
            _ if used >= limit => ui::warn(text),
            _ if used == 0 => ui::dim(text),
            _ => text,
        }
    }

    pub(crate) fn summary(&self) -> String {
        let mut details = Vec::new();
        if self.role != "native" && self.role != "unknown" {
            details.push(self.role.to_string());
        }
        if self.paused {
            details.push("paused".into());
        }
        for (reserved, label) in [(self.reserved_agents, "agent"), (self.reserved_jobs, "job")] {
            if let Some(n) = reserved.filter(|n| *n > 0) {
                details.push(format!("{} reserved", crate::out::plural(n as usize, label)));
            }
        }
        for issue in [&self.agent_unavailable, &self.compute_unavailable].into_iter().flatten() {
            if !details.contains(issue)
                && !matches!(issue.as_str(), "no agents selected" | "does not lend compute" | "manual placement only")
            {
                details.push(issue.clone());
            }
        }
        if self.stale_load && !details.iter().any(|d| d.contains("load")) {
            details.push("load unknown".into());
        }
        details.join(" · ")
    }
}

impl Activity {
    pub fn describe(&self) -> String {
        let entry = &self.entry;
        let kind = match entry.kind {
            Kind::Preparation => "preparation",
            Kind::Check => "check",
            Kind::Fallback => "fallback",
            Kind::Install => "install",
            Kind::Shard => "shard",
        };
        let state = match entry.state {
            State::Waiting => "waiting",
            State::Dispatching => "dispatching",
            State::NeverStarted => "never started",
            State::Unknown => "unknown",
            State::Running => "running",
            State::Finished => "finished",
        };
        let place = self.address.as_deref().map(location).or_else(|| self.machine.clone()).or_else(|| entry.execution_id.clone());
        let mut parts = vec![match place {
            Some(place) => format!("{kind} on {place}"),
            None => kind.into(),
        }];
        let result = match entry.outcome {
            Some(Outcome::Exit(code)) => format!("exit {code}"),
            Some(Outcome::Signal(sig)) => format!("signal {sig}"),
            Some(Outcome::Success) => "passed".into(),
            Some(Outcome::Failed) => "failed".into(),
            Some(Outcome::Cancelled) => "cancelled".into(),
            None => state.into(),
        };
        parts.push(match entry.state {
            _ if self.stale && entry.state != State::Unknown => ui::warn(format!("{result} (stale)")),
            State::Running | State::Dispatching => ui::accent(result),
            State::Unknown | State::NeverStarted => ui::warn(result),
            State::Finished if matches!(entry.outcome, Some(Outcome::Exit(0) | Outcome::Success)) => ui::good(result),
            State::Finished if entry.outcome.is_some() => ui::bad(result),
            _ => result,
        });
        if let Some(reason) = entry.reason {
            parts.push(reason.label().to_string());
        }
        parts.join(&format!(" {} ", ui::sep()))
    }
}

fn location(address: &str) -> String {
    if address.contains('/') {
        address.into()
    } else {
        format!("local ({address})")
    }
}

impl Task {
    pub fn state_label(&self) -> String {
        if self.stale {
            format!("{} (stale)", self.state)
        } else {
            self.state.clone()
        }
    }

    pub fn title(&self) -> String {
        let agent = self.agent.as_deref().unwrap_or(&self.kind);
        format!("{}  {} on {} {} {}", ui::bold(name(&self.job)), agent, location(&self.address), ui::sep(), self.state_label())
    }

    /// Show active work first and recent results while keeping the full
    /// bounded history in JSON and the --all listing.
    pub(crate) fn details(&self, indent: usize, all: bool) {
        let limit = if all { usize::MAX } else { self.activity.iter().filter(|a| !a.entry.state.complete()).count().max(3) };
        let mut lines: Vec<_> = self.activity.iter().take(limit).map(Activity::describe).collect();
        if !all && self.activity.len() > limit {
            lines.push(ui::dim(format!("{} earlier · herdr-pool ls --all", self.activity.len() - limit)));
        }
        if self.activity_known == Some(false) {
            lines.push(ui::warn("Local activity unknown"));
        }
        for line in lines {
            let arrow = ui::dim(ui::g().arrow);
            if ui::pretty() {
                for (i, part) in ui::wrap(&line, ui::columns().saturating_sub(indent + 4).max(12)).iter().enumerate() {
                    let lead = if i == 0 { arrow.as_str() } else { " " };
                    println!("{:indent$}{lead} {part}", "");
                }
            } else {
                println!("  {}  {line}", self.job);
            }
        }
    }
}
