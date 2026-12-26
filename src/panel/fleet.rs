//! One read-only refresh. Discovery, then independent connections to the
//! computers. Publish partial results so a slow shell cannot hide a fast peer.

use crate::config::Config;
use crate::hc::{Env, Hc};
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
    platform: Option<Vec<u8>>,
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
    let on = m.on.as_deref();
    let mut facts = Facts { load, ..Facts::default() };
    emit(&facts);
    facts.platform = hc
        .exec(on, &["uname".into(), "-sm".into()], None, &Env::new(), None, 1.0)
        .ok()
        .filter(|o| o.ok() && !o.stdout.is_empty())
        .map(|o| o.stdout);
    emit(&facts);
    // Use the same PATH as a launch, but don't update the pool cache.
    let env = match pool::known_env(m) {
        Some(env) => env,
        None => match pool::login_path(hc, m, 2) {
            None => return,
            Some(out) if out.timed_out => {
                facts.login.fill(Some(Readiness::SlowPath));
                emit(&facts);
                return;
            }
            Some(out) => {
                pool::parse_login_path(&out.text()).map(|p| Env::from([("PATH".into(), p)])).unwrap_or_default()
            }
        },
    };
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
        Some(self.facts[index].platform.as_ref()? == self.facts.first()?.platform.as_ref()?)
    }

    pub fn preview(&self, cfg: &Config) -> [Pick; 3] {
        let mut world = World {
            me: Me { name: LOCAL.into(), id: String::new(), version: String::new() },
            machines: self.machines.clone(),
            terminals: Vec::new(),
        };
        std::array::from_fn(|task| {
            let kind = if task < TOOLS.len() { Kind::Agent } else { Kind::Job };
            let mut worker = false;
            for (i, m) in world.machines.iter_mut().enumerate() {
                m.conf = cfg.machine(&m.name);
                m.conf.disabled |= m.name == LOCAL && !cfg.defaults.local;
                if kind == Kind::Agent {
                    m.readiness = self.facts[i].login[task].unwrap_or(Readiness::Unavailable);
                    // A provider login can incur usage charges. A subscription
                    // or unknown local method must never imply consent.
                    if m.readiness == Readiness::Ready(Method::Provider)
                        && self.facts[0].login[task] != Some(Readiness::Ready(Method::Provider))
                    {
                        m.conf.disabled = true;
                    }
                } else if i > 0 {
                    m.conf.disabled |= self.compatible(i) != Some(true) || m.load.is_none();
                    worker |= m.eligible(&[]) && m.jobs < m.cap(kind, &cfg.defaults);
                }
            }
            if worker {
                // exec prefers a compatible worker. Keep the local computer
                // for fallback only, even when it would win on score.
                world.machines[0].conf.disabled = true;
            }
            self.choose(&world, cfg, kind)
        })
    }

    fn choose(&self, world: &World, cfg: &Config, kind: Kind) -> Pick {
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
        let Some(&i) = world.spread(kind, &[], 1, d).first() else {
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
            Kind::Agent => "Signed in",
        };
        Pick {
            machine: Some(m.name.clone()),
            reason: format!("{reason}, {open} free slot{}", if open == 1 { "" } else { "s" }),
        }
    }
}

pub struct Pick {
    pub machine: Option<String>,
    pub reason: String,
}

impl Pick {
    fn none(reason: &str) -> Self {
        Self { machine: None, reason: reason.into() }
    }
}
