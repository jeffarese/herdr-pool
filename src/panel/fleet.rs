//! One read-only refresh. Discovery, then independent connections to the
//! computers. Publish partial results so a slow shell cannot hide a fast peer.

use crate::config::Config;
use crate::exec::{self, route::Route};
use crate::hc::Hc;
use crate::pool::agent::{Agent, Method, Readiness};
use crate::pool::{self, Kind, Load, Machine, Me, World, LOCAL};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

pub const TOOLS: [&str; 2] = ["codex", "claude"];
const DISCOVERY_LIMIT: Duration = Duration::from_secs(3);
const FIRST_REPLY_LIMIT: Duration = Duration::from_secs(3);

#[derive(Default, Clone)]
pub struct Facts {
    pub login: [Option<Readiness>; 2],
    pub route: Option<Route>,
    pub tools: exec::route::Tools,
    // Only the initiating computer resolves a bare name to a template.
    // Never retain its commands or infer a direct launcher on check failure.
    direct: [bool; 2],
    load: Option<Load>,
}

pub enum Update {
    Discovered(World),
    Capacity(usize, u32, u32),
    UnknownUsage(usize),
    NoReply(usize),
    Machine(usize, Facts),
    Done,
    DiscoveryFailed { timed_out: bool },
}

pub struct Scan {
    pub rx: mpsc::Receiver<Update>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Scan {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = thread::spawn(move || {
            let cancelled = || flag.load(Ordering::Acquire) || crate::signal::stopped();
            let mut started = false;
            let found = Hc::probe_until(DISCOVERY_LIMIT, Some(&cancelled), |hc| {
                started = true;
                World::discover_until(hc, &Config::default(), Some(&cancelled)).ok()
            });
            let Some(Some(mut world)) = found else {
                // A failed spawn never entered the check. A returned error
                // means hc closed the line or refused the request.
                let _ = tx.send(Update::DiscoveryFailed { timed_out: started && found.is_none() });
                return;
            };
            // Only the counts are needed. Never print terminal contents or
            // use host/SSH details, account identifiers or hc diagnostics.
            let terminals = std::mem::take(&mut world.terminals);
            let machines = world.machines.clone();
            if tx.send(Update::Discovered(world)).is_err() {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let queue = std::sync::Mutex::new(machines.iter().enumerate().filter(|(_, m)| m.reachable()));
            thread::scope(|s| {
                let worker = || {
                    while !cancelled() && Instant::now() < deadline {
                        let Some((i, m)) = queue.lock().unwrap().next() else { break };
                        probe_machine(i, m.clone(), &terminals, deadline, &cancelled, &tx);
                    }
                };
                for _ in 0..machines.len().min(8) {
                    s.spawn(worker);
                }
            });
            let _ = tx.send(Update::Done);
        });
        Self { rx, stop, handle: Some(handle) }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.handle.take() {
            let _ = thread.join();
        }
    }
}

fn probe_machine(
    i: usize,
    mut m: Machine,
    terminals: &[serde_json::Value],
    deadline: Instant,
    cancelled: &(dyn Fn() -> bool + Sync),
    tx: &mpsc::Sender<Update>,
) {
    // hc can still list a sleeping computer as connected. Give its one-second
    // load command extra transport time, reserving the longer login budget
    // for a peer that answers. Reuse the same cancellable connection.
    let first = Instant::now() + FIRST_REPLY_LIMIT;
    let pending = AtomicBool::new(true);
    let stop = || cancelled() || (pending.load(Ordering::Relaxed) && Instant::now() >= first);
    Hc::probe_until(deadline.saturating_duration_since(Instant::now()), Some(&stop), |hc| {
        let load = pool::load(hc, m.on.as_deref(), 1.0);
        if stop() {
            return;
        }
        let capacity = m.read_capacity(hc, terminals);
        if stop() {
            return;
        }
        pending.store(false, Ordering::Relaxed);
        if capacity.is_err() {
            let _ = tx.send(Update::UnknownUsage(i));
            return;
        }
        let _ = tx.send(Update::Capacity(i, m.agents, m.jobs));
        inspect(hc, &m, deadline, load, |facts| {
            let _ = tx.send(Update::Machine(i, facts.clone()));
        });
    });
    if pending.into_inner() && !cancelled() {
        let _ = tx.send(Update::NoReply(i));
    }
}

fn inspect(hc: &mut Hc, m: &Machine, deadline: Instant, load: Option<Load>, emit: impl Fn(&Facts)) {
    let mut facts = Facts { load, ..Facts::default() };
    emit(&facts);
    let env = match exec::route::path(hc, m) {
        Ok(env) => env,
        Err(status) => {
            facts.login.fill(Some(status));
            emit(&facts);
            return;
        }
    };
    facts.tools = exec::route::tools(hc, m, &env);
    emit(&facts);
    if m.on.is_none() {
        if let Ok(result) = hc.call("templates.list", serde_json::json!({})) {
            if let Some(list) = result["templates"].as_array() {
                facts.direct = TOOLS.map(|tool| !list.iter().any(|t| t["name"] == tool));
            }
        }
    }
    if Instant::now() >= deadline {
        return; // No working connection reached the login checks.
    }
    for (i, tool) in TOOLS.into_iter().enumerate() {
        let agent = Agent::direct(tool);
        let status = agent.check(hc, m, &agent.launch_env(m, env.clone()));
        // The panel's watchdog also closes the line. An interrupted login
        // check is unverified, not evidence that the computer is offline.
        if status == Readiness::Unavailable && Instant::now() >= deadline {
            facts.login[i..].fill(Some(Readiness::TimedOut));
            emit(&facts);
            break;
        }
        facts.login[i] = Some(status);
        emit(&facts);
    }
    if facts.login.iter().flatten().any(|s| s.usable()) && Instant::now() < deadline {
        facts.route = if m.on.is_some() {
            Some(exec::route::inspect(hc, m, None, &env))
        } else {
            // Local placement reflects the unsaved draft, so compute it
            // below. The remote host uses its own settings and hc links.
            crate::hc::on_path("herdr-pool").is_none().then_some(Route::Missing)
        };
        emit(&facts);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Starting,
    Checking,
    Ready,
    NoCore,
    TimedOut,
}

impl Stage {
    pub fn has_snapshot(self) -> bool {
        matches!(self, Self::Checking | Self::Ready)
    }
}

pub struct Fleet {
    pub machines: Vec<Machine>,
    pub facts: Vec<Facts>,
    pub stage: Stage,
}

impl Fleet {
    pub fn new(cfg: &Config) -> Self {
        let mut f = Self { machines: Vec::new(), facts: Vec::new(), stage: Stage::Starting };
        f.include_config(cfg);
        f
    }

    fn include_config(&mut self, cfg: &Config) {
        // Keep configured computers editable without a running core. Don't
        // advertise zero usage or reachability for an unobserved machine.
        for name in std::iter::once(LOCAL).chain(cfg.machine.keys().map(String::as_str)) {
            if self.machines.iter().any(|m| m.name == name) {
                continue;
            }
            self.machines.push(Machine {
                name: name.into(),
                on: Some(name.into()),
                state: "unlinked".into(),
                readiness: Readiness::Unavailable,
                ..Machine::default()
            });
        }
        self.facts.resize_with(self.machines.len(), Facts::default);
        self.configure(cfg);
    }

    pub fn apply(&mut self, update: Update, cfg: &Config) {
        match update {
            Update::Discovered(world) => {
                self.machines = world.machines;
                // A connected link alone says nothing about free slots.
                for m in self.machines.iter_mut().filter(|m| m.reachable()) {
                    m.state = "checking".into();
                }
                self.facts.clear();
                self.stage = Stage::Checking;
                self.include_config(cfg);
            }
            Update::Capacity(i, agents, jobs) => {
                let m = &mut self.machines[i];
                m.state = "connected".into();
                m.agents = agents;
                m.jobs = jobs;
            }
            Update::UnknownUsage(i) => self.machines[i].state = "usage_unknown".into(),
            Update::Machine(i, mut facts) => {
                self.machines[i].load = facts.load.take();
                self.facts[i] = facts;
            }
            Update::NoReply(i) => self.machines[i].state = "unresponsive".into(),
            Update::Done => {
                self.stage = Stage::Ready;
                for (m, f) in self.machines.iter_mut().zip(&mut self.facts) {
                    if m.state == "checking" {
                        m.state = "unresponsive".into();
                    }
                    if m.reachable() {
                        for login in &mut f.login {
                            login.get_or_insert(Readiness::Unavailable);
                        }
                    }
                }
            }
            Update::DiscoveryFailed { timed_out } => {
                *self = Self::new(cfg);
                self.stage = if timed_out { Stage::TimedOut } else { Stage::NoCore };
            }
        }
    }

    pub fn configure(&mut self, cfg: &Config) {
        for m in &mut self.machines {
            m.conf = cfg.machine(&m.name);
            m.conf.disabled |= m.name == LOCAL && !cfg.defaults.local;
        }
    }

    pub fn compatible(&self, index: usize) -> Option<bool> {
        Some(self.facts[index].tools.platform.as_ref()? == self.facts.first()?.tools.platform.as_ref()?)
    }

    pub fn preview(&self, cfg: &Config) -> [Pick; 3] {
        let mut world = World {
            me: Me { name: LOCAL.into(), id: String::new(), version: String::new() },
            machines: self.machines.clone(),
            terminals: Vec::new(),
        };
        for m in &mut world.machines {
            m.conf = cfg.machine(&m.name);
            m.conf.disabled |= m.name == LOCAL && !cfg.defaults.local;
        }
        let compatible: Vec<_> = (0..world.machines.len()).map(|i| self.compatible(i) == Some(true)).collect();
        let worker = world.worker_decision(&[], &cfg.defaults, &compatible).pick;
        let build = worker.or_else(|| {
            let m = &world.machines[0];
            (m.issue.is_none() && exec::room(m, cfg, &[]) && self.stage == Stage::Ready).then_some(0)
        });
        std::array::from_fn(|task| {
            let Some(&tool) = TOOLS.get(task) else {
                return self.choose(&world, cfg, Kind::Job, build, None);
            };
            for (i, m) in world.machines.iter_mut().enumerate() {
                // Include the initiating computer even if automatic local
                // placement is disabled. Its login is the billing baseline.
                m.readiness = self.facts[i].login[task].unwrap_or(Readiness::Unavailable);
            }
            let decision = world.decision(Kind::Agent, &[], &cfg.defaults, Some(tool));
            let mut pick = self.choose(&world, cfg, Kind::Agent, decision.pick, Some(tool));
            if let Some(i) = decision.pick {
                pick.route = self.facts[i].route.clone().or_else(|| {
                    if self.stage != Stage::Ready {
                        None
                    } else if i == 0 {
                        Some(worker.map_or(Route::NoWorker, |j| Route::Ready(world.machines[j].name.clone())))
                    } else {
                        Some(Route::Unknown)
                    }
                });
                pick.worker_setup = self.facts[0].direct[task]
                    && Agent::prefers_worker_setup(&world.machines[i], tool)
                    && matches!(pick.route, Some(Route::Ready(_)));
            }
            pick
        })
    }

    fn choose(&self, world: &World, cfg: &Config, kind: Kind, selected: Option<usize>, tool: Option<&str>) -> Pick {
        if self.stage == Stage::NoCore {
            return Pick::none("Connect to herdr-core to check placement");
        }
        if self.stage == Stage::TimedOut {
            return Pick::none("Discovery timed out. Refresh to retry.");
        }
        if self.stage == Stage::Starting {
            return Pick::none("Finding computers");
        }
        let d = &cfg.defaults;
        let Some(i) = selected else {
            let mut eligible = world.machines.iter().filter(|m| m.eligible(&[]));
            let why = if self.stage == Stage::Checking {
                "Checking computers"
            } else if eligible.clone().next().is_none() {
                if kind == Kind::Job {
                    "No compatible computer enabled"
                } else {
                    "No automatic destination"
                }
            } else if eligible.clone().all(|m| m.cap(kind, d) == 0) {
                "Limits set to zero"
            } else if !eligible.clone().any(|m| m.used(kind) < m.cap(kind, d)) {
                if kind == Kind::Job {
                    "All job slots in use"
                } else {
                    "All agent slots in use"
                }
            } else if kind == Kind::Job {
                "No compatible worker or local slot"
            } else if eligible.clone().any(|m| {
                m.used(kind) < m.cap(kind, d)
                    && m.readiness == Readiness::Ready(Method::Provider)
                    && tool.is_some_and(|t| !world.provider_allowed(m, t))
            }) {
                "Check API billing permission"
            } else if eligible.clone().all(|m| m.readiness == Readiness::Missing) {
                "CLI missing on enabled computers"
            } else if eligible.clone().any(|m| m.readiness.verified() && m.used(kind) >= m.cap(kind, d)) {
                "Signed-in computers are full"
            } else if eligible.any(|m| m.readiness == Readiness::SignedOut) {
                "Sign in on a computer with room"
            } else {
                "No usable login with room"
            };
            return Pick::none(why);
        };
        let m = &world.machines[i];
        let open = m.cap(kind, d) - m.used(kind);
        let reason = match kind {
            Kind::Job if i == 0 => "Local fallback",
            Kind::Job => "Compatible worker",
            Kind::Agent if !m.readiness.verified() => "Login unverified",
            Kind::Agent if m.readiness == Readiness::Ready(Method::Provider) => "Usage billing possible",
            Kind::Agent if m.readiness == Readiness::Ready(Method::Unknown) => "Signed in, method unknown",
            Kind::Agent => "Signed in",
        };
        Pick {
            machine: Some(m.name.clone()),
            route: None,
            worker_setup: false,
            reason: format!("{reason}, {open} free slot{}", if open == 1 { "" } else { "s" }),
        }
    }
}

pub struct Pick {
    pub machine: Option<String>,
    pub route: Option<Route>,
    pub worker_setup: bool,
    pub reason: String,
}

impl Pick {
    fn none(reason: &str) -> Self {
        Self { machine: None, reason: reason.into(), route: None, worker_setup: false }
    }
}
