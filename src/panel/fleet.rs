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

#[derive(Default, Clone)]
pub struct Facts {
    pub login: [Option<Readiness>; 2],
    platform: Option<Vec<u8>>,
    load: Option<Load>,
}

pub enum Update {
    Discovered(World),
    Machine(usize, Facts),
    Done,
    NoCore,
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
            let found = Hc::probe_until(Duration::from_secs(2), Some(&cancelled), |hc| {
                World::discover(hc, &Config::default()).ok()
            });
            let Some(mut world) = found.flatten() else {
                let _ = tx.send(Update::NoCore);
                return;
            };
            // Only the counts are needed. Never print terminal contents or
            // use host/SSH details, account identifiers or hc diagnostics.
            world.terminals.clear();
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
                        let emit = |facts: &Facts| {
                            let _ = tx.send(Update::Machine(i, facts.clone()));
                        };
                        Hc::probe_until(deadline.saturating_duration_since(Instant::now()), Some(&cancelled), |hc| {
                            inspect(hc, m, emit);
                        });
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

fn inspect(hc: &mut Hc, m: &Machine, emit: impl Fn(&Facts)) {
    let on = m.on.as_deref();
    let mut facts = Facts { load: pool::load(hc, on, 1.0), ..Facts::default() };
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
    for (i, tool) in TOOLS.into_iter().enumerate() {
        let agent = Agent::direct(tool);
        facts.login[i] = Some(agent.check(hc, m, &agent.launch_env(m, env.clone())));
        emit(&facts);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Starting,
    Checking,
    Ready,
    NoCore,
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
                self.facts.clear();
                self.stage = Stage::Checking;
                self.include_config(cfg);
            }
            Update::Machine(i, mut facts) => {
                self.machines[i].load = facts.load.take();
                self.facts[i] = facts;
            }
            Update::Done => {
                self.stage = Stage::Ready;
                for (m, f) in self.machines.iter().zip(&mut self.facts) {
                    if m.reachable() {
                        for login in &mut f.login {
                            login.get_or_insert(Readiness::Unavailable);
                        }
                    }
                }
            }
            Update::NoCore => {
                *self = Self::new(cfg);
                self.stage = Stage::NoCore;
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
