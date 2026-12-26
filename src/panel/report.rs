//! Only the fields useful for placement leave this module. In particular,
//! never dump Config, hc records, login output or an environment.

use super::fleet::{Pick, Stage, TOOLS};
use super::{clean, Panel};
use crate::exec::route::Route;
use crate::out;
use crate::pool::agent::{Agent, Method, Readiness};
use crate::pool::{Kind, Load, Machine, LOCAL};
use serde_json::{json, Value};

pub const CORE_HELP: &str = "Cannot reach herdr-core. Run herdr-pool init, then refresh.";
pub const SLOW_HELP: &str = "Discovery timed out. A computer may be asleep. Refresh to try again.";
pub const FIRST: &str = "Add a computer with herdr-pool init or herdr-pool add <ssh-host>.";

pub fn cpu(l: &Load) -> f64 {
    l.load1 / f64::from(l.ncpu.max(1))
}

pub fn memory(l: &Load) -> f64 {
    f64::from(100 - l.mem_free.min(100)) / 100.0
}

pub fn state(m: &Machine) -> &'static str {
    match m.state.as_str() {
        "connected" => "connected",
        "checking" => "checking",
        "usage_unknown" => "usage_unknown",
        "connecting" => "connecting",
        "needs_login" => "needs_login",
        "unlinked" => "unlinked",
        "unresponsive" => "unresponsive",
        _ => "offline",
    }
}

pub fn connection(m: &Machine) -> String {
    let name = out::quote(&clean(&m.name));
    match state(m) {
        "checking" => "Checking running jobs and reservations.".into(),
        "usage_unknown" => "Could not check slot reservations. Refresh to retry.".into(),
        "needs_login" => format!("Run hc machine login {name}"),
        "unlinked" => "Not linked. Run herdr-pool add <ssh-host>.".into(),
        "connecting" => "Connecting to hc. Refresh to check again.".into(),
        "unresponsive" => "Wake it or check the network, then refresh.".into(),
        _ => "Check the network. Run herdr-pool doctor.".into(),
    }
}

pub fn remedy(tool: &str, status: Readiness, m: &Machine) -> String {
    let name = clean(&m.name);
    match status {
        Readiness::Ready(Method::Provider) => format!("{tool} on {name} may incur API usage charges."),
        Readiness::Ready(_) => String::new(),
        Readiness::Missing => {
            let host = if name == LOCAL { "here".into() } else { format!("on {name}") };
            let (cli, command) = match tool {
                "claude" => ("Claude Code", "claude auth login"),
                _ => ("Codex", "codex login"),
            };
            format!("Install {cli} {host} and run {command} to use it.")
        }
        Readiness::SignedOut if tool == "codex" => {
            format!("On {name}, run codex login or codex login --device-auth if enabled.")
        }
        Readiness::SlowPath => format!("Run herdr-pool refresh --on {}", out::quote(&name)),
        _ => format!("On {name}, {}.", Agent::direct(tool).remedy(status)),
    }
}

pub fn login(status: Option<Readiness>) -> &'static str {
    match status {
        Some(Readiness::Ready(Method::Subscription)) => "Subscription",
        Some(Readiness::Ready(Method::Provider)) => "API billing?",
        Some(Readiness::Ready(Method::Unknown)) => "Signed in",
        Some(Readiness::SignedOut) => "Signed out",
        Some(Readiness::Missing) => "Missing",
        Some(Readiness::Unknown) => "Unverified",
        Some(Readiness::TimedOut) => "Timed out",
        Some(Readiness::Unavailable) => "Unavailable",
        Some(Readiness::SlowPath) => "Slow shell",
        Some(Readiness::Refresh) => "Check path",
        None => "Checking",
    }
}

fn agent_json(tool: &str, s: Option<Readiness>, m: &Machine) -> Value {
    let Some(status) = s else { return Value::Null };
    let method = match status {
        Readiness::Ready(Method::Subscription) => Some("subscription"),
        Readiness::Ready(Method::Provider) => Some("provider"),
        Readiness::Ready(Method::Unknown) => Some("unknown"),
        _ => None,
    };
    json!({"status":status.label(), "method":method, "verified":status.verified(), "remedy":remedy(tool, status, m)})
}

fn choice(pick: &Pick) -> Value {
    let mut choice = json!({"machine":pick.machine, "reason":pick.reason});
    if let (Some(host), Some(route)) = (&pick.machine, &pick.route) {
        choice["worker"] = json!(route.worker());
        // A preview runs on the host. A future agent may have a different
        // sandbox, so the preview cannot promise permission to use hc.
        choice["agent_access"] = json!("unverified");
        choice["setup"] = json!(if pick.worker_setup { "worker" } else { "agent" });
        choice["worker_help"] = json!(route.advice(host));
    }
    choice
}

/// A host may see workers absent from the laptop's list. Two agents on
/// that host can have different setup preferences.
pub fn routes(picks: &[Pick; 3]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut reachable = false;
    for (tool, pick) in ["Codex", "Claude"].into_iter().zip(picks) {
        let Some(host) = pick.machine.as_deref().map(clean) else { continue };
        let line = match &pick.route {
            Some(Route::Ready(worker)) => {
                reachable = true;
                let worker = clean(worker);
                let setup = if pick.worker_setup { &worker } else { &host };
                format!("{tool} host   {host} → {worker}   ·   Setup on {setup}")
            }
            Some(route) => format!("Setup on {host}   {}", route.advice(&host)),
            None => format!("Checking workers from {host}"),
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    if reachable {
        lines.push("Host check only. If blocked, request one-time approval for that command.".into());
    }
    lines
}

impl Panel {
    pub fn report(&self, as_json: bool) {
        let cfg = &self.draft.current;
        let d = &cfg.defaults;
        let core = self.fleet.stage.has_snapshot();
        let timed_out = self.fleet.stage == Stage::TimedOut;
        let picks = self.fleet.preview(cfg);
        let hint = if timed_out {
            SLOW_HELP
        } else if !core {
            CORE_HELP
        } else if self.fleet.machines.len() == 1 {
            FIRST
        } else {
            ""
        };
        if as_json {
            let machines: Vec<_> = self.fleet.machines.iter().enumerate().map(|(i, m)| {
                let [codex, claude] = self.fleet.facts[i].login;
                let l = m.load.as_ref();
                json!({
                    "name": m.name, "state": if core { state(m) } else { "unknown" },
                    "connection_help": (!m.reachable() && core).then(|| connection(m)),
                    "automatic": !m.conf.disabled, "weight": m.conf.weight.unwrap_or(1.0), "tags": m.conf.tags,
                    "allow_provider_agents": TOOLS.into_iter().filter(|tool| m.conf.allow_provider_agents.iter().any(|v| v == tool)).collect::<Vec<_>>(),
                    "worker_setup_agents": TOOLS.into_iter().filter(|tool| m.conf.worker_setup(tool)).collect::<Vec<_>>(),
                    "cpus":l.map(|l| l.ncpu), "load":l.map(|l| l.load1), "mem_free":l.map(|l| l.mem_free),
                    "mem_gb":l.map(|l| l.mem_gb), "compatible":self.fleet.compatible(i), "git":self.fleet.facts[i].tools.git,
                    "agents":m.reachable().then_some(m.agents), "max_agents":m.cap(Kind::Agent, d),
                    "jobs":m.reachable().then_some(m.jobs), "max_jobs":m.cap(Kind::Job, d),
                    "overrides":{"max_agents":m.conf.max_agents, "max_jobs":m.conf.max_jobs, "weight":m.conf.weight},
                    "codex":agent_json("codex", codex, m), "claude":agent_json("claude", claude, m),
                })
            }).collect();
            let mut away = picks[..2].iter().filter(|p| p.machine.as_deref().is_some_and(|m| m != LOCAL));
            let remote = away
                .next()
                .and_then(|p| p.route.as_ref()?.worker())
                .filter(|&worker| away.all(|p| p.route.as_ref().and_then(Route::worker) == Some(worker)));
            println!(
                "{}",
                json!({
                    "core_available":(!timed_out).then_some(core), "discovery_timed_out":timed_out,
                    "hint":hint, "defaults":{"max_agents":d.max_agents, "max_jobs":d.max_jobs, "local":d.local},
                    "machines":machines,
                    "preview":{"codex":choice(&picks[0]), "claude":choice(&picks[1]), "build_from_here":choice(&picks[2]),
                        "remote_agent_worker":remote}
                })
            );
            return;
        }

        println!("Defaults   {} agent slots   {} job slots", d.max_agents, d.max_jobs);
        let mut rows = vec![[
            "Computer",
            "State",
            "Placement",
            "CPU",
            "RAM used",
            "Agents",
            "Jobs",
            "Codex",
            "Claude",
            "Weight",
            "Tags",
        ]
        .map(String::from)
        .to_vec()];
        let mut help = Vec::new();
        for (i, m) in self.fleet.machines.iter().enumerate() {
            let load = |what: fn(&Load) -> f64| {
                m.load.as_ref().map(|l| format!("{:.0}%", what(l) * 100.0)).unwrap_or("-".into())
            };
            let slots =
                |k| format!("{}/{}", if m.reachable() { m.used(k).to_string() } else { "?".into() }, m.cap(k, d));
            let statuses = self.fleet.facts[i].login;
            let [codex, claude] = statuses.map(|s| if s.is_some() { login(s) } else { "-" });
            rows.push(vec![
                clean(&m.name),
                if core { state(m) } else { "unknown" }.into(),
                if m.conf.disabled { "manual" } else { "auto" }.into(),
                load(cpu),
                load(memory),
                slots(Kind::Agent),
                slots(Kind::Job),
                codex.into(),
                claude.into(),
                m.conf.weight.unwrap_or(1.0).to_string(),
                clean(&m.conf.tags.join(",")),
            ]);
            if core && !m.reachable() {
                help.push(format!("{}  {}", clean(&m.name), connection(m)));
            }
            if self.fleet.facts[i].tools.git == Some(false) {
                help.push(format!("{}  Install Git or check the login PATH.", clean(&m.name)));
                continue;
            }
            if statuses == [Some(Readiness::Missing); 2] && picks[..2].iter().any(|p| p.machine.is_some()) {
                help.push(format!("{} can run builds and tests without an agent login.", clean(&m.name)));
                continue;
            }
            for (tool, s) in TOOLS.into_iter().zip(statuses) {
                if let Some(s) = s {
                    help.push(remedy(tool, s, m));
                }
            }
        }
        print!("{}", out::table(&rows));
        for (name, p) in ["Codex", "Claude", "Build/test from Git here"].into_iter().zip(&picks) {
            println!("{name}  {}  {}", clean(p.machine.as_deref().unwrap_or("-")), p.reason);
        }
        for line in routes(&picks) {
            println!("{line}");
        }
        for line in help.iter().filter(|s| !s.is_empty()) {
            println!("{line}");
        }
        if !hint.is_empty() {
            println!("{hint}");
        }
    }
}
