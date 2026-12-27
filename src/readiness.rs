//! Small, bounded questions about a candidate, independent of placement.
//! The caller owns a cache for repeated views of the same fleet. No account
//! output, terminal contents or credentials are returned or persisted.

mod program;
#[cfg(all(test, unix))]
mod tests;

pub use crate::hc::Deadline;
use crate::hc::{Env, Hc};
use crate::policy::Policy;
use crate::pool::{self, Kind, Load, Machine};
use crate::state::{self, State};
pub(crate) use program::basename;
pub use program::Program;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

pub const BUDGET: Duration = Duration::from_millis(2400);
const TTL: Duration = Duration::from_secs(5);
const MAX_WORKERS: usize = 8;
const HOST: &str = include_str!("readiness/host.sh");
const AUTH: &str = include_str!("readiness/auth.sh");
const PYTHON: &str = include_str!("readiness/python.sh");
const RUNTIME: &str = include_str!("readiness/runtime.sh");
pub const PYTHON_HINT: &str = "Install Python 3 on the login PATH for agent checks. Run herdr-pool doctor --refresh.";

pub fn deadline() -> Deadline {
    Deadline::new(Instant::now() + BUDGET)
}

pub fn has_login_check(executable: &str) -> bool {
    matches!(basename(executable), "codex" | "claude" | "agp" | "agp-codex")
}

/// A load-only request is cheap. Ask about only the program being placed,
/// or supply the configured agent list for setup and diagnostics.
#[derive(Default)]
pub struct Request {
    pub agents: BTreeSet<String>,
    pub tools: BTreeSet<String>,
    pub refresh: bool,
}

impl Request {
    pub fn for_program(program: &Program) -> Self {
        let mut request = Self::default();
        if program.executable.is_empty() {
            return request;
        }
        match program.kind {
            Kind::Agent => request.agents.insert(program.executable.clone()),
            Kind::Job => request.tools.insert(program.executable.clone()),
        };
        request
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Missing,
    SignedIn,
    SignedOut,
    Expired,
    Unverified,
    Unavailable,
}

impl AgentState {
    pub fn installed(self) -> Option<bool> {
        match self {
            Self::Missing => Some(false),
            Self::Unavailable => None,
            _ => Some(true),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::SignedIn => "signed in",
            Self::SignedOut => "signed out",
            Self::Expired => "expired",
            Self::Unverified => "unverified",
            Self::Unavailable => "unavailable",
        }
    }
}

/// hc connection state and the result of this request are separate. A
/// connected machine may time out or lack a signed-in agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Connection {
    Connected,
    Connecting,
    NeedsLogin,
    Unreachable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Disconnected,
    Transport,
    TimedOut,
    Cancelled,
    InvalidResponse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    MacOs,
    Linux,
    Wsl,
    Windows,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    Arm64,
    X86_64,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct Agent {
    pub state: AgentState,
    pub checked_at: Instant,
}

impl Agent {
    pub fn fresh(&self) -> bool {
        self.checked_at.elapsed() < TTL
    }
}

#[derive(Clone, Debug)]
pub struct Report {
    pub core_id: String,
    pub connection: Connection,
    pub failure: Option<Failure>,
    pub observed_at: Instant,
    pub os: Os,
    pub arch: Arch,
    /// None means missing or invalid readings, never a guess at idle capacity.
    pub load: Option<Load>,
    pub tools: BTreeMap<String, bool>,
    /// Key by executable, including its absolute path when specified.
    pub agents: BTreeMap<String, Agent>,
}

impl Report {
    /// Leave room in the five-second load TTL for scoring and reservation.
    pub(crate) fn refresh_after_discovery(&self) -> bool {
        self.observed_at.elapsed() >= Duration::from_secs(3)
    }

    /// Admission reuses the original observation time across CAS retries.
    pub fn fresh_load(&self) -> Option<&Load> {
        self.load.as_ref().filter(|_| {
            self.connection == Connection::Connected && self.failure.is_none() && self.observed_at.elapsed() < TTL
        })
    }

    fn new(m: &Machine) -> Self {
        let connection = match m.state.as_str() {
            _ if m.reachable() => Connection::Connected,
            "needs_login" => Connection::NeedsLogin,
            "connecting" => Connection::Connecting,
            _ => Connection::Unreachable,
        };
        Self {
            core_id: m.id.clone(),
            connection,
            failure: None,
            observed_at: Instant::now(),
            os: Os::Unknown,
            arch: Arch::Unknown,
            load: None,
            tools: BTreeMap::new(),
            agents: BTreeMap::new(),
        }
    }

    pub fn agent(&self, executable: &str) -> AgentState {
        self.agents.get(executable).filter(|a| a.fresh()).map_or(AgentState::Unavailable, |a| a.state)
    }

    /// Check only capability and designation here. Admission must separately
    /// check policy limits, a fresh load and current occupancy.
    pub fn can_host(&self, executable: &str, policy: &Policy) -> bool {
        let name = basename(executable);
        if self.failure.is_some() || policy.paused || !policy.agents.contains(name) {
            return false;
        }
        match self.agent(executable) {
            AgentState::SignedIn => true,
            AgentState::Unverified => !has_login_check(name),
            _ => false,
        }
    }
}

/// Single writer, even with multiple worker threads. A newer refresh cannot
/// race a late worker from the preceding batch. Never reuse failures or
/// extend a successful login's lifetime on a cache hit.
#[derive(Default)]
pub struct Cache {
    logins: BTreeMap<String, BTreeMap<String, Agent>>,
}

impl Cache {
    pub fn invalidate(&mut self, core_id: &str) {
        self.logins.remove(core_id);
    }

    /// A live reader can recheck early when a cached success would expire
    /// before the next frame of data. Never extend the original lifetime.
    pub(crate) fn retain_until(&mut self, until: Instant) {
        self.logins.retain(|_, entries| {
            entries.retain(|_, a| until.saturating_duration_since(a.checked_at) < TTL);
            !entries.is_empty()
        });
    }

    /// One callback per candidate, in completion order. Use a shorter deadline
    /// when a caller has its own budget. Clones of the deadline can cancel it.
    pub fn probe<'a>(&mut self, machines: &[&'a Machine], request: &Request, limit: &Deadline, publish: impl FnMut(&'a Machine, Report)) {
        let limit = limit.capped(BUDGET);
        let known =
            if !request.refresh && (!request.agents.is_empty() || !request.tools.is_empty()) { state::load() } else { State::default() };
        self.probe_with(machines, request, &limit, publish, |m, checks| {
            let mut hc = Hc::connect_until(&limit).map_err(|_| Failure::Transport)?;
            let path = known.machines.get(&m.id).and_then(|k| k.path.as_deref());
            fetch(&mut hc, m, checks, path, &limit)
        });
    }

    fn probe_with<'a>(
        &mut self,
        machines: &[&'a Machine],
        request: &Request,
        limit: &Deadline,
        mut publish: impl FnMut(&'a Machine, Report),
        fetch: impl Fn(&Machine, &[Check]) -> Result<String, Failure> + Sync,
    ) {
        let mut groups = BTreeMap::<&str, Vec<&Machine>>::new();
        for &m in machines {
            if !m.reachable() || !crate::policy::valid_name(&m.id) {
                self.invalidate(&m.id);
                let mut report = Report::new(m);
                report.failure = Some(if m.reachable() { Failure::InvalidResponse } else { Failure::Disconnected });
                publish(m, report);
            } else {
                groups.entry(&m.id).or_default().push(m);
            }
        }
        self.retain_until(Instant::now());
        let workers = groups.len().min(MAX_WORKERS);
        let work: Vec<_> = groups
            .into_iter()
            .map(|(id, group)| {
                if request.refresh {
                    self.invalidate(id);
                }
                (group, checks(request, self.logins.get(id)))
            })
            .collect();
        let work = Mutex::new(work.into_iter());
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            for _ in 0..workers {
                let (tx, fetch, work) = (tx.clone(), &fetch, &work);
                scope.spawn(move || loop {
                    let Some((group, checks)) = work.lock().expect("probe queue").next() else { break };
                    let m = group[0];
                    let result = if limit.remaining().is_zero() {
                        Err(Failure::TimedOut)
                    } else {
                        fetch(m, &checks).and_then(|text| parse(m, &checks, &text))
                    };
                    let result = if limit.cancelled() {
                        Err(Failure::Cancelled)
                    } else if limit.remaining().is_zero() {
                        Err(Failure::TimedOut)
                    } else {
                        result
                    };
                    let report = result.unwrap_or_else(|failure| Report { failure: Some(failure), ..Report::new(m) });
                    let _ = tx.send((group, report));
                });
            }
            drop(tx);
            for (group, report) in rx {
                self.remember(&report);
                for m in group {
                    publish(m, report.clone());
                }
            }
        });
    }

    fn remember(&mut self, report: &Report) {
        if report.failure.is_some() {
            self.invalidate(&report.core_id);
            return;
        }
        if report.agents.is_empty() {
            return;
        }
        let entries = self.logins.entry(report.core_id.clone()).or_default();
        entries.extend(report.agents.iter().filter(|(_, a)| a.state == AgentState::SignedIn).map(|(k, a)| (k.clone(), *a)));
        // A confirmed negative must win regardless of lexical order, even
        // when an absolute path and a cached bare name refer to one login.
        entries.retain(|other, _| {
            !report.agents.iter().any(|(name, agent)| basename(other) == basename(name) && agent.state != AgentState::SignedIn)
        });
    }
}

/// Diagnostics already have a timed connection and know which programs
/// were installed on this host. Reuse it for a fresh, uncached observation.
pub(crate) fn fresh(hc: &mut Hc, m: &Machine, request: &Request, env: &Env, limit: &Deadline) -> Result<Report, Failure> {
    let checks = checks(request, None);
    let text = fetch(hc, m, &checks, env.get("PATH").map(String::as_str), limit)?;
    parse(m, &checks, &text)
}

fn fetch(hc: &mut Hc, m: &Machine, checks: &[Check], path: Option<&str>, limit: &Deadline) -> Result<String, Failure> {
    let (script, env) = script_for(m, path, checks);
    let args = checks.iter().flat_map(Check::args).collect::<Vec<_>>();
    let timeout = limit.remaining().as_secs_f64();
    let out = hc.sh(m.on.as_deref(), &script, &args, &env, timeout).map_err(|_| Failure::Transport)?;
    if out.timed_out {
        return Err(Failure::TimedOut);
    }
    if !out.ok() || out.truncated {
        return Err(Failure::InvalidResponse);
    }
    Ok(out.text())
}

#[derive(Clone, Copy)]
enum CheckKind {
    Tool,
    Login,
    Cached(Agent),
}

struct Check<'a> {
    program: &'a str,
    kind: CheckKind,
}

impl<'a> Check<'a> {
    fn args(&self) -> [&'a str; 2] {
        let mode = if matches!(self.kind, CheckKind::Login) { "agent" } else { "tool" };
        [mode, self.program]
    }
}

fn checks<'a>(request: &'a Request, cached: Option<&BTreeMap<String, Agent>>) -> Vec<Check<'a>> {
    let mut checks = vec![];
    for program in &request.agents {
        let cached = cached.and_then(|entries| entries.get(program)).copied();
        // Always recheck installation, even when skipping the login command.
        checks.push(Check { program, kind: cached.map_or(CheckKind::Login, CheckKind::Cached) });
    }
    for program in &request.tools {
        checks.push(Check { program, kind: CheckKind::Tool });
    }
    checks
}

fn script_for(m: &Machine, path: Option<&str>, checks: &[Check]) -> (String, Env) {
    let mut env = Env::new();
    let mut script = String::from("exec 2>/dev/null\nhp_login=\n");
    if !checks.is_empty() {
        let path =
            if m.on.is_none() { std::env::var("PATH").ok() } else { path.filter(|p| crate::transfer::valid_path(p)).map(str::to_string) };
        if let Some(path) = path {
            env.insert("PATH".into(), path);
        } else if m.on.is_some() {
            // Capture login shell startup noise and PATH *there*. Neither is
            // part of the probe reply. Match pool::env_for on a cold machine.
            script.push_str(&format!("hp_login=$(\n{}\n)\n", pool::LOGIN_PATH));
        }
        let auth = checks.iter().any(|c| matches!(c.kind, CheckKind::Login) && has_login_check(c.program));
        let runtime = checks.iter().any(|c| matches!(c.kind, CheckKind::Tool) && c.program == "python3");
        if auth || runtime {
            script.push_str(PYTHON);
        }
        if runtime {
            script.push_str(RUNTIME);
        }
        if auth {
            script.push_str(AUTH);
        }
    }
    script.push_str(HOST);
    (script, env)
}

fn parse(m: &Machine, checks: &[Check], text: &str) -> Result<Report, Failure> {
    let mut lines = text.lines();
    let mut report = Report::new(m);
    let (os, arch) = lines.next().and_then(|l| l.split_once(' ')).ok_or(Failure::InvalidResponse)?;
    report.os = match os {
        "Darwin" => Os::MacOs,
        "Linux" => Os::Linux,
        "WSL" => Os::Wsl,
        "Windows" => Os::Windows,
        _ => Os::Unknown,
    };
    report.arch = match arch {
        "arm64" | "aarch64" => Arch::Arm64,
        "x86_64" | "amd64" => Arch::X86_64,
        _ => Arch::Unknown,
    };
    report.load = pool::parse_load(lines.next().ok_or(Failure::InvalidResponse)?);
    for check in checks {
        let line = lines.next().ok_or(Failure::InvalidResponse)?;
        let state = match (check.kind, line) {
            (CheckKind::Tool, "installed" | "missing") => {
                report.tools.insert(check.program.into(), line == "installed");
                continue;
            }
            (CheckKind::Cached(agent), "installed") => {
                report.agents.insert(check.program.into(), agent);
                continue;
            }
            (_, "missing") => AgentState::Missing,
            (CheckKind::Login, "signed_in") => AgentState::SignedIn,
            (CheckKind::Login, "signed_out") => AgentState::SignedOut,
            (CheckKind::Login, "expired") => AgentState::Expired,
            (CheckKind::Login, "unverified") => AgentState::Unverified,
            _ => return Err(Failure::InvalidResponse),
        };
        report.agents.insert(check.program.into(), Agent { state, checked_at: report.observed_at });
    }
    if lines.next().is_some() {
        return Err(Failure::InvalidResponse);
    }
    // Drop a cached alias in this report too, before any admission decision.
    for check in checks.iter().filter(|c| matches!(c.kind, CheckKind::Cached(_))) {
        if report.agents.iter().any(|(name, agent)| {
            basename(name) == basename(check.program) && matches!(agent.state, AgentState::SignedOut | AgentState::Expired)
        }) {
            report.agents.remove(check.program);
        }
    }
    Ok(report)
}
