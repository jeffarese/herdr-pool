//! Pure placement shared by the launcher and the configuration preview.
//! Choosing a machine here never reserves it or changes the user's limits.

use super::agent::{Method, Readiness};
use super::{Kind, Machine, World};
use crate::config::Defaults;

pub struct Decision {
    pub pick: Option<usize>,
    pub reason: String,
    /// One reason per machine, in the same order as World::machines.
    pub reasons: Vec<String>,
    pub waitable: bool,
}

enum Targets<'a> {
    Pool,
    Pin(usize),
    Workers(&'a [bool]),
}

impl Machine {
    pub fn constrained(&self) -> bool {
        self.load.as_ref().is_some_and(|l| l.load1 >= 0.85 * f64::from(l.ncpu.max(1)) || l.mem_free <= 15)
    }

    fn reason(&self, kind: Kind, d: &Defaults) -> String {
        let noun = if kind == Kind::Agent { "agents" } else { "jobs" };
        let room = format!("{}/{} {noun}", self.used(kind), self.cap(kind, d));
        match &self.load {
            Some(l) => format!("{room} · {:.0}% CPU load · {}% memory free", l.load1 * 100.0 / f64::from(l.ncpu.max(1)), l.mem_free),
            None => room,
        }
    }

    pub fn login_reason(&self) -> &'static str {
        match self.readiness {
            Readiness::Ready(Method::Subscription) => "signed in · subscription",
            Readiness::Ready(Method::Provider) => "signed in · API or provider charges may apply",
            Readiness::Ready(Method::Unknown) => "signed in · method unknown",
            Readiness::Unknown => "login unverified",
            other => other.label(),
        }
    }
}

impl World {
    /// Readiness is scoped to the requested program. A different agent's
    /// login or an allowance on another machine never grants permission.
    pub fn provider_allowed(&self, m: &Machine, agent: &str) -> bool {
        m.conf.allow_provider_agents.iter().any(|v| v == agent)
            || self.machines.iter().any(|h| h.on.is_none() && h.readiness == Readiness::Ready(Method::Provider))
    }

    /// The agent is the native program's basename. Wrappers and ordinary
    /// commands have no native billing classification.
    pub fn decision(&self, kind: Kind, needs: &[String], d: &Defaults, agent: Option<&str>) -> Decision {
        self.placement(kind, needs, d, agent, None)
    }

    pub fn placement(&self, kind: Kind, needs: &[String], d: &Defaults, agent: Option<&str>, pin: Option<usize>) -> Decision {
        self.select(kind, needs, d, agent, pin.map_or(Targets::Pool, Targets::Pin))
    }

    /// Remote phase of exec. Compatibility flags follow machines in order.
    /// Falling back locally is a separate choice before any worker launch.
    pub fn worker_decision(&self, needs: &[String], d: &Defaults, compatible: &[bool]) -> Decision {
        self.select(Kind::Job, needs, d, None, Targets::Workers(compatible))
    }

    fn select(&self, kind: Kind, needs: &[String], d: &Defaults, agent: Option<&str>, targets: Targets<'_>) -> Decision {
        let pin = match targets {
            Targets::Pin(i) => Some(i),
            _ => None,
        };
        let mut reasons = Vec::with_capacity(self.machines.len());
        let mut waitable = false;
        let mut choices = Vec::new();
        let mut provider = None;
        let native = agent.filter(|a| matches!(*a, "codex" | "claude"));
        for (i, m) in self.machines.iter().enumerate() {
            let reason = match () {
                _ if pin.is_some_and(|p| p != i) => "not selected".into(),
                _ if pin.is_none() && m.conf.disabled => "disabled".into(),
                _ if !m.reachable() => m.state.clone(),
                _ if !needs.iter().all(|t| m.conf.tags.contains(t)) => format!("needs {}", needs.join(", ")),
                _ if matches!(targets, Targets::Workers(_)) && m.on.is_none() => "fallback only".into(),
                _ if kind == Kind::Agent && !m.readiness.usable() => m.readiness.label().into(),
                _ if kind == Kind::Agent
                    && pin.is_none()
                    && m.readiness == Readiness::Ready(Method::Provider)
                    && native.is_some_and(|a| !self.provider_allowed(m, a)) =>
                {
                    provider.get_or_insert(&m.name);
                    "API or provider billing not allowed".into()
                }
                _ if m.issue.is_some() => m.issue.clone().unwrap(),
                _ if m.used(kind) >= m.cap(kind, d) => {
                    waitable |= m.cap(kind, d) > 0;
                    let what = if kind == Kind::Agent { "agents" } else { "jobs" };
                    let mut why = format!("{what} {}/{}", m.used(kind), m.cap(kind, d));
                    if m.cap(kind, d) == 0 {
                        why += &format!(" (max_{what} is zero)");
                    }
                    why
                }
                _ if matches!(targets, Targets::Workers(ok) if m.load.is_none() || !ok.get(i).copied().unwrap_or(false)) => {
                    "worker check unavailable or different OS or architecture".into()
                }
                _ => {
                    choices.push(i);
                    let room = m.reason(kind, d);
                    if kind == Kind::Agent && native.is_some() {
                        format!("{} · {room}", m.login_reason())
                    } else {
                        room
                    }
                }
            };
            reasons.push(reason);
        }
        let pick = self.best(&choices, kind, d, &[]);
        let reason = match pick {
            Some(i) => {
                let m = &self.machines[i];
                let mut reason = format!("{} · {}", m.name, reasons[i]);
                if pin.is_none() && m.on.is_some() && self.machines.iter().any(|h| h.on.is_none() && h.eligible(needs) && h.constrained()) {
                    reason += " · local is busy";
                }
                reason
            }
            None => {
                let rows = self
                    .machines
                    .iter()
                    .zip(&reasons)
                    .enumerate()
                    .filter(|(i, _)| pin.is_none_or(|p| p == *i))
                    .map(|(_, (m, why))| format!("{} {why}", m.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut reason = if provider.is_some() && !waitable {
                    format!("no approved login available ({rows})")
                } else {
                    format!("no machine has room ({rows})")
                };
                if let (Some(host), Some(name)) = (provider, native) {
                    reason += &format!("\nUse --on {host} once, or allow possible charges by setting allow_provider_agents = [\"{name}\"] under [machine.{host}].");
                }
                reason
            }
        };
        Decision { pick, reason, reasons, waitable }
    }

    pub(super) fn best(&self, choices: &[usize], kind: Kind, d: &Defaults, extra: &[u32]) -> Option<usize> {
        choices
            .iter()
            .copied()
            .filter_map(|i| {
                let m = &self.machines[i];
                let more = extra.get(i).copied().unwrap_or_default();
                if m.used(kind) + more >= m.cap(kind, d) {
                    return None;
                }
                let rank = if kind == Kind::Agent { m.readiness.rank() } else { 0 };
                Some((i, rank, m.constrained(), m.score(kind, d, more)))
            })
            .min_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)).then_with(|| a.3.total_cmp(&b.3)))
            .map(|x| x.0)
    }
}
