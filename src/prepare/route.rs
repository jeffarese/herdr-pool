//! Select a direct, compatible destination on the agent's core.
//! The caller can narrow this list, never add a route or raise a limit.
use crate::activity::Reason;
use crate::capacity::{self, Capacity, Permit};
use crate::config::Config;
use crate::context::{JobContext, Repository};
use crate::git::{git, Repo};
use crate::hc::{Deadline, Hc};
use crate::policy::{Limits, Snapshot, Work};
use crate::pool::{Machine, World};
use crate::readiness::{self, Arch, Os, Report};
use crate::{sharing, sync};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

#[derive(PartialEq, Eq)]
pub(crate) struct Plan {
    pub setup: Option<(String, Vec<String>)>,
    pub(crate) tools: BTreeSet<String>,
}

impl Plan {
    /// Pass the actual program when reusing this for a check. A successful
    /// warm-up cannot establish that the check, or a later snapshot, fits.
    pub fn new(repo: &Repo, sha: &str, settings: &Repository, program: Option<&str>) -> Result<Self, Reason> {
        let rules = &settings.rules;
        if rules.local_only || program.is_some_and(|p| rules.requires_local(p)) {
            return Err(Reason::LocalOnly);
        }
        let mut inputs = rules.requires.clone();
        if repo.root.join(".env").symlink_metadata().is_ok() {
            inputs.insert(".env".into());
        }
        // Check Git objects, never read or copy files from the host to make
        // a missing prerequisite fit. Match exactly, even for glob names.
        if !inputs.is_empty() {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", sha, "--"];
            args.extend(inputs.iter().map(String::as_str));
            let listing = git(&repo.root, &args).map_err(|_| Reason::MissingInput)?;
            let found: BTreeSet<_> = listing
                .split('\0')
                .filter(|s| s.starts_with("100644 blob ") || s.starts_with("100755 blob "))
                .filter_map(|s| s.split_once('\t').map(|(_, file)| file))
                .collect();
            if !inputs.iter().all(|file| found.contains(file.as_str())) {
                return Err(Reason::MissingInput);
            }
        }
        let files = sync::root_files(repo, sha).map_err(|_| Reason::MissingInput)?;
        let setup = sync::setup_plan(&files, settings.setup.clone(), settings.setup_when.clone());
        let mut tools = BTreeSet::from(["git".into(), "python3".into()]);
        if let Some((cmd, _)) = &setup {
            tools.insert("sh".into());
            // Only a simple executable name is meaningful on PATH. The
            // actual setup in the leased tree is authoritative for shell
            // expressions, builtins and project-relative scripts.
            if let Some(tool) = cmd.split_whitespace().next() {
                if rules.requires_local(tool) {
                    return Err(Reason::LocalOnly);
                }
                if simple_tool(tool) {
                    tools.insert(tool.to_string());
                }
            }
        }
        if let Some(tool) = program {
            if tool.contains('/') && !tool.starts_with('/') {
                // Check a project tool after setup, in its actual tree.
                if !crate::context::relative_file(tool.trim_start_matches("./")) {
                    return Err(Reason::LocalOnly);
                }
            } else {
                tools.insert(tool.to_string());
            }
        }
        Ok(Self { setup, tools })
    }

    pub(super) fn compatible(&self, host: &Report, dest: &Report) -> Result<(), Reason> {
        if host.os == Os::Unknown || host.arch == Arch::Unknown || host.os != dest.os || host.arch != dest.arch {
            return Err(Reason::Incompatible);
        }
        if dest.tools.get("python3") != Some(&true) {
            return Err(Reason::MissingPython);
        }
        if !self.tools.iter().all(|tool| dest.tools.get(tool) == Some(&true)) {
            return Err(Reason::MissingTool);
        }
        Ok(())
    }
}

fn simple_tool(word: &str) -> bool {
    word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && !matches!(
            word,
            "cd" | "export"
                | "set"
                | "if"
                | "for"
                | "while"
                | "case"
                | "command"
                | "exec"
                | "umask"
                | "read"
                | "exit"
                | "unset"
                | "trap"
                | "eval"
                | "."
        )
}

pub(crate) struct Destination {
    pub machine: Machine,
    pub permit: Permit,
    pub report: Report,
    pub caller: Limits,
}

fn request(caller: Limits, report: &Report) -> capacity::Request<'_> {
    capacity::Request { work: Work::Compute, caller, needs: &[], pinned: false, report }
}

fn inspect(world: &World, m: &Machine, limit: &Deadline) -> Option<Capacity> {
    let mut hc = Hc::connect_until(limit).ok()?;
    let snap = Snapshot::read(&mut hc, m).ok()?;
    if !snap.policy().is_some_and(|p| p.lend_compute && !p.paused) {
        return None;
    }
    if snap.reservations().is_empty() {
        capacity::inspect(world, m, &snap).ok()
    } else {
        capacity::refresh(&mut hc, m).ok()
    }
}

pub(crate) fn reserve(job: &JobContext, plan: &Plan, cfg: &Config, limit: &Deadline) -> Result<Destination, Reason> {
    let mut hc = Hc::connect_until(limit).map_err(|_| Reason::Disconnected)?;
    let world = World::discover(&mut hc, cfg).map_err(|_| Reason::Disconnected)?;
    let host = &world.machines[0];
    if host.id != job.host_id {
        return Err(Reason::Denied);
    }
    let snapshot = Snapshot::read(&mut hc, host).map_err(|_| Reason::Denied)?;
    let policy = snapshot.policy().ok_or(Reason::Denied)?;
    let ids =
        policy.helpers.iter().filter(|id| job.targets.contains_key(*id) && *id != &job.host_id).cloned().collect::<Vec<_>>();
    let mut machines = sharing::direct(&mut hc, &world, &ids)
        .map_err(|_| Reason::Disconnected)?
        .into_iter()
        .flatten()
        .filter(|m| m.reachable() && m.version == host.version && !m.conf.disabled)
        .cloned()
        .collect::<Vec<_>>();
    if machines.is_empty() {
        return Err(Reason::NoHelper);
    }
    for m in &mut machines {
        m.conf.root = Some(job.targets[&m.id].root.clone());
    }

    // One slow core cannot consume the entire budget for a working core.
    let metadata = limit.capped(Duration::from_millis(900));
    let mut capacities = Vec::new();
    for group in machines.chunks(8) {
        std::thread::scope(|s| {
            let workers = group.iter().map(|m| s.spawn(|| inspect(&world, m, &metadata))).collect::<Vec<_>>();
            capacities.extend(workers.into_iter().map(|w| w.join().ok().flatten()));
        });
    }
    let mut peers = vec![host];
    peers.extend(machines.iter().zip(&capacities).filter_map(|(m, c)| c.as_ref().map(|_| m)));
    if peers.len() == 1 {
        return Err(Reason::NoHelper);
    }
    let mut reports = BTreeMap::new();
    let probes = readiness::Request { tools: plan.tools.clone(), ..Default::default() };
    let remaining = limit.remaining();
    let for_reservation = Duration::from_millis(600).min(remaining / 3);
    let probe_limit = limit.capped(remaining - for_reservation);
    readiness::Cache::default().probe(&peers, &probes, &probe_limit, |m, report| {
        reports.insert(m.id.clone(), report);
    });
    let local = reports.get(&host.id).ok_or(Reason::Disconnected)?;
    let caller = |m: &Machine| Limits::for_caller(&cfg.defaults, &m.conf).narrow(job.targets[&m.id].limits);
    let mut reason = Reason::NoHelper;
    let ranking = capacity::rank(&machines, |i, m| {
        let cap = capacities[i].as_ref().ok_or("not lending compute")?;
        let report = reports.get(&m.id).ok_or("no report")?;
        if let Err(why) = plan.compatible(local, report) {
            if reason == Reason::NoHelper {
                reason = why;
            }
            fail!("incompatible helper");
        }
        let req = request(caller(m), report);
        let score = cap.score(m, req);
        if score.is_err() && req.score(m, cap.policy.as_ref(), 0).is_ok() {
            reason = Reason::HelperBusy;
        } else if score.is_err() && reason != Reason::HelperBusy {
            reason = Reason::NoCapacity;
        }
        score
    });
    let i = *ranking.eligible.first().ok_or(reason)?;
    let machine = machines.swap_remove(i);
    let caller = caller(&machine);
    let report = reports.remove(&machine.id).ok_or(Reason::Disconnected)?;
    // Only a confirmed race for the last slot is retryable. A lost
    // reservation reply is not permission to try a second destination.
    let permit = capacity::reserve(&mut hc, &machine, job, request(caller, &report)).map_err(|e| {
        if e.msg == "job limit reached" {
            return Reason::HelperBusy;
        }
        if let Ok(mut hc) = Hc::connect_until(limit) {
            let _ = capacity::abandon_unsent(&mut hc, &machine, job);
        }
        if hc.disconnected() {
            Reason::LostReply
        } else {
            Reason::Denied
        }
    })?;
    Ok(Destination { machine, permit, report, caller })
}
