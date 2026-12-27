//! At most one refresh is in flight. Its cancellable deadline includes
//! discovery, policy, activity and readiness, including the hc transport.
use crate::activity::{self, Reading};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::hc::{Deadline, Hc};
use crate::policy::Snapshot;
use crate::pool::{Machine, World};
use crate::readiness::{self, Cache, Report, Request};
use std::collections::BTreeMap;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

type Caches = BTreeMap<String, Cache>;

pub(super) enum Update {
    Discovery(Arc<World>, Vec<usize>),
    Peer(String, Box<Reading>, Report),
    Lost,
}

pub(super) struct Batch {
    deadline: Deadline,
    pub receiver: mpsc::Receiver<Update>,
    task: Option<JoinHandle<Caches>>,
}

impl Batch {
    pub fn start(cfg: Arc<Config>, caches: Caches, force: bool) -> Result<Self> {
        let deadline = readiness::deadline();
        let limit = deadline.clone();
        let (tx, receiver) = mpsc::channel();
        let task = thread::Builder::new().name("pool-read".into()).spawn(move || {
            let world = Hc::connect_until(&limit).and_then(|mut hc| World::discover(&mut hc, &cfg));
            let Ok(world) = world else {
                if !limit.cancelled() {
                    let _ = tx.send(Update::Lost);
                }
                return Caches::new();
            };
            collect(&cfg, Arc::new(world), caches, force, &limit, tx)
        })?;
        Ok(Self { deadline, receiver, task: Some(task) })
    }

    pub fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn cancel(&self) {
        self.deadline.cancel();
    }

    pub fn finish(mut self) -> Result<Caches> {
        self.task.take().expect("active refresh").join().map_err(|_| Error::new("couldn't refresh the pool"))
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            self.cancel();
            let _ = task.join();
        }
    }
}

/// Keep hc's order, even when two aliases reach a single core. A peer
/// awaiting login may have a name but no known core ID yet.
pub(super) fn computers(world: &World) -> Vec<usize> {
    let mut order = Vec::new();
    let mut seen = BTreeMap::new();
    for (i, m) in world.machines.iter().enumerate().filter(|(_, m)| !m.conf.ignore) {
        let index = *seen.entry((m.id.is_empty(), if m.id.is_empty() { &m.name } else { &m.id })).or_insert(order.len());
        if index == order.len() {
            order.push(i);
        } else if m.reachable() && !world.machines[order[index]].reachable() {
            order[index] = i;
        }
    }
    order
}

fn collect(cfg: &Config, world: Arc<World>, mut caches: Caches, force: bool, limit: &Deadline, tx: mpsc::Sender<Update>) -> Caches {
    let order = computers(&world);
    if tx.send(Update::Discovery(world.clone(), order.clone())).is_err() {
        return Caches::new();
    }
    let queue = order
        .into_iter()
        .map(|i| &world.machines[i])
        .filter(|m| m.reachable())
        .map(|m| (m, caches.remove(&m.id).unwrap_or_default()))
        .collect::<Vec<_>>();
    let workers = queue.len().min(8);
    let queue = Mutex::new(queue.into_iter());
    let saved = Mutex::new(Caches::new());
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while !limit.cancelled() {
                    let Some((m, mut cache)) = queue.lock().expect("peer queue").next() else { break };
                    let (mut reading, request) = read(cfg, &world, m, limit, force);
                    cache.retain_until(std::time::Instant::now() + super::INTERVAL);
                    cache.probe(&[m], &request, limit, |_, report| {
                        if !limit.cancelled() {
                            let _ = tx.send(Update::Peer(m.id.clone(), Box::new(std::mem::take(&mut reading)), report));
                        }
                    });
                    saved.lock().expect("login cache").insert(m.id.clone(), cache);
                }
            });
        }
    });
    saved.into_inner().expect("login cache")
}

fn read(cfg: &Config, world: &World, m: &Machine, limit: &Deadline, force: bool) -> (Reading, Request) {
    let mut request = Request { refresh: force, ..Request::default() };
    let Ok(mut hc) = Hc::connect_until(limit) else { return (Reading::default(), request) };
    let reading = activity::read_peer(&mut hc, world, m, true);
    // A compute-only helper must never receive a login check. Probe
    // legacy agents only after confirming both policies are absent.
    if let Some(cap) = &reading.capacity {
        let programs = &cfg.defaults.agents;
        if let Some(policy) = &cap.policy {
            if policy.lend_compute {
                request.tools.insert("python3".into());
            }
            for name in policy.agents.iter().filter(|n| activity::safe_name(n)) {
                let program = programs.iter().find(|p| readiness::basename(p) == name);
                request.agents.insert(program.unwrap_or(name).clone());
            }
        } else if m.on.is_none() || Snapshot::read(&mut hc, &world.machines[0]).is_ok_and(|s| s.policy().is_none()) {
            request.agents.extend(programs.iter().filter(|p| activity::safe_name(readiness::basename(p))).cloned());
        }
    }
    (reading, request)
}
