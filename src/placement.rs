//! Candidate selection for both run and test. Read both sides of a route.
//! The caller can opt in to sharing, but cannot enroll a destination.
use crate::capabilities::{self, Inventory, Requirements};
use crate::capacity::{self, Capacity};
use crate::config::Config;
use crate::context::{JobContext, Repository};
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::hc::{Deadline, Hc};
use crate::policy::{Limits, Work};
use crate::pool::{self, Kind, Machine, World};
use crate::readiness::{self, Cache, Program, Report};
use crate::sharing::snapshot as read_policy;
use crate::sync;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

mod android;
mod slot;
pub use slot::Slot;

/// A zero budget still permits one immediate placement attempt.
pub fn wait_until(seconds: Option<f64>) -> Result<Option<Instant>> {
    let Some(seconds) = seconds.filter(|s| *s != 0.0) else {
        return Ok(None);
    };
    let invalid = || Error::usage("--wait-slot needs a finite, nonnegative number of seconds");
    let duration = Duration::try_from_secs_f64(seconds).map_err(|_| invalid())?;
    Instant::now().checked_add(duration).map(Some).ok_or_else(invalid)
}

pub fn budget(until: Option<Instant>) -> Deadline {
    let limit = readiness::deadline();
    match until {
        Some(end) => limit.capped(end.saturating_duration_since(Instant::now())),
        None => limit,
    }
}

pub struct Source<'a> {
    pub repo: Option<&'a Repo>,
    pub fresh: bool,
    pub setup: bool,
}

pub struct Planner<'a> {
    pub cfg: &'a Config,
    /// None means a test lane, whose shell line runs after checkout.
    program: Option<&'a Program>,
    on: &'a [String],
    needs: &'a [String],
    source: Source<'a>,
    pub until: Option<Instant>,
    pub taken: HashSet<String>,
    pub requirements: Requirements,
    /// Jobs still to place one by one, this one included. Only a hint.
    pub copies: usize,
    exclusions: Vec<serde_json::Value>,
    cache: Cache,
    inventories: BTreeMap<String, (Instant, Inventory)>,
    repo: Option<Repository>,
}

struct Candidate {
    reusable: usize,
    shared: Option<Capacity>,
    report: Option<Report>,
    extra: u32,
    inventory: Inventory,
}

impl Candidate {
    fn inspect(
        hc: &mut Hc,
        world: &World,
        m: &Machine,
        work: Work<'_>,
        configured: bool,
        local: Option<&crate::policy::Snapshot>,
    ) -> Result<Self> {
        let remote;
        let snap = match local {
            Some(local) => local,
            None => {
                remote = read_policy(hc, m)?;
                &remote
            }
        };
        let shared = match snap.policy() {
            None if matches!(work, Work::Agent(exe) if matches!(readiness::basename(exe), "agp" | "agp-codex")) => {
                fail!("AGP requires an explicit provider role on the destination");
            }
            None if configured => fail!("sharing is not configured"),
            None => None,
            Some(p) => {
                if p.paused {
                    fail!("paused");
                }
                match work {
                    Work::Agent(exe) if !p.agents.contains(readiness::basename(exe)) => fail!("does not host this agent"),
                    Work::Compute if !p.lend_compute => fail!("does not lend compute"),
                    _ => {}
                }
                Some(if snap.reservations().is_empty() {
                    capacity::inspect(world, m, snap)?
                } else {
                    capacity::refresh(hc, m)?
                })
            }
        };
        Ok(Self {
            reusable: 0,
            shared,
            report: None,
            extra: 0,
            inventory: Inventory::default(),
        })
    }
}

impl<'a> Planner<'a> {
    pub fn new(
        cfg: &'a Config,
        program: Option<&'a Program>,
        on: &'a [String],
        needs: &'a [String],
        source: Source<'a>,
        until: Option<Instant>,
    ) -> Self {
        Self {
            cfg,
            program,
            on,
            needs,
            source,
            until,
            taken: HashSet::new(),
            cache: Cache::default(),
            requirements: Requirements::default(),
            copies: 1,
            exclusions: Vec::new(),
            inventories: BTreeMap::new(),
            repo: None,
        }
    }

    fn work(&self) -> Work<'a> {
        match self.program {
            Some(p) if p.kind == Kind::Agent => Work::Agent(&p.executable),
            _ => Work::Compute,
        }
    }

    fn request<'b>(&'b self, m: &Machine, report: &'b Report) -> capacity::Request<'b> {
        capacity::Request {
            work: self.work(),
            caller: Limits::for_caller(&self.cfg.defaults, &m.conf),
            needs: self.needs,
            pinned: !self.on.is_empty(),
            report,
        }
    }

    /// Slots left for this work under everyone's limits.
    fn room(&self, m: &Machine, cap: &Capacity) -> u32 {
        let kind = self.work().kind();
        let used = if kind == Kind::Agent { cap.agents } else { cap.jobs };
        let caller = Limits::for_caller(&self.cfg.defaults, &m.conf);
        cap.policy.as_ref().map_or(0, |p| p.limits.narrow(caller).cap(kind).saturating_sub(used.used()))
    }

    /// Keep a hung peer's metadata and probes on a common deadline. Do
    /// not run login checks on helpers or unconfigured machines.
    fn scan(&mut self, world: &World, retry: bool) -> Result<Vec<Result<Candidate>>> {
        let limit = budget(self.until);
        let local = &world.machines[0];
        let first = limit.capped(Duration::from_millis(1200));
        let local_policy = read_policy(&mut Hc::connect_until(&first)?, local)?;
        let configured = local_policy.policy().is_some();
        // A slow coordinator lookup should not consume every peer's metadata
        // budget. The overall placement deadline still covers all phases.
        let metadata = limit.capped(Duration::from_millis(1300));
        let pins = self.on.iter().map(|name| world.find(name)).collect::<Result<HashSet<_>>>()?;
        let pinned = !pins.is_empty();
        let names = self.program.is_some() && self.taken.is_empty();
        if self.program.is_some() {
            for t in &world.terminals {
                if let Some(name) = t["name"].as_str().filter(|_| pool::is_live(t)) {
                    self.taken.insert(name.into());
                }
                if let Some(job) = pool::label(t, pool::JOB) {
                    self.taken.insert(job.into());
                }
            }
        }
        // A tree can outlive its terminal, including on a machine that
        // isn't eligible for this job. Preserve names across the whole pool.
        let work = self.work();
        let key = self.source.repo.filter(|_| !self.source.fresh).map(|r| r.key.as_str());
        let mut candidates = Vec::with_capacity(world.machines.len());
        for group in world.machines.chunks(8) {
            let peers = std::thread::scope(|s| {
                let mut handles = Vec::new();
                for m in group {
                    let i = candidates.len() + handles.len();
                    let excluded = if pinned && !pins.contains(&i) {
                        Some(Error::new("outside selected machines"))
                    } else if !m.reachable() {
                        Some(Error::new(format!("hc {}", m.state)))
                    } else if !pinned && m.conf.disabled {
                        Some(Error::new("disabled for automatic placement"))
                    } else if !(pinned && self.program.is_some()) && !self.needs.iter().all(|t| m.conf.tags.contains(t)) {
                        Some(Error::new("missing a required tag"))
                    } else {
                        None
                    };
                    let deadline = &metadata;
                    let local = (i == 0).then_some(&local_policy);
                    handles.push(s.spawn(move || {
                        if let Some(e) = excluded.as_ref().filter(|_| !m.reachable() || !names) {
                            return (Err(Error::new(&e.msg)), Vec::new());
                        }
                        let mut hc = match Hc::connect_until(deadline) {
                            Ok(hc) => hc,
                            Err(e) => return (Err(e), Vec::new()),
                        };
                        let mut candidate = match excluded {
                            Some(e) => Err(e),
                            None => Candidate::inspect(&mut hc, world, m, work, configured, local),
                        };
                        let mut used = Vec::new();
                        if names || (key.is_some() && candidate.is_ok()) {
                            if let Ok((leases, _)) = sync::leases(&mut hc, m) {
                                if names {
                                    used.extend(leases.trees.values().flat_map(|t| t.values()).flatten().map(|l| l.job.clone()));
                                }
                                if let (Ok(c), Some(slots)) = (&mut candidate, key.and_then(|k| leases.trees.get(k))) {
                                    c.reusable = slots.iter().filter(|(k, l)| k.parse::<u32>().is_ok() && l.is_none()).count();
                                }
                            }
                        }
                        (candidate, used)
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| (Err("couldn't inspect this machine".into()), Vec::new()))
                    })
                    .collect::<Vec<_>>()
            });
            for (candidate, used) in peers {
                self.taken.extend(used);
                candidates.push(candidate);
            }
        }
        // Read this before a full machine drops out: its phones may be
        // connected to others too.
        let held: BTreeSet<String> = candidates
            .iter()
            .flatten()
            .filter_map(|c| c.shared.as_ref())
            .flat_map(|cap| cap.devices.iter().cloned())
            .collect();
        // Poll cheap, current capacity on every wait iteration. Avoid waking
        // a provider or SDK while its host has no slots to offer.
        if self.agp().is_some() || !self.requirements.is_empty() {
            for (m, candidate) in world.machines.iter().zip(&mut candidates) {
                let Some(cap) = candidate.as_ref().ok().and_then(|c| c.shared.as_ref()) else {
                    continue;
                };
                if cap.policy.is_some() && self.room(m, cap) == 0 {
                    let role = if work.kind() == Kind::Agent { "agent" } else { "job" };
                    *candidate = Err(Error::new(format!("{role} limit reached")));
                }
            }
        }
        self.probe_candidates(world, &mut candidates, &limit, retry);
        if !self.requirements.is_empty() {
            self.discover_capabilities(world, &mut candidates);
            capabilities::share_phones(
                candidates.iter_mut().flatten().filter_map(|c| Some((&c.inventory, c.shared.as_mut()?))),
                &held,
            );
            // A slow peer must not invalidate everyone else's load or
            // login. Leave enough of the five-second TTL for reservation.
            if candidates
                .iter()
                .flatten()
                .filter_map(|c| c.report.as_ref())
                .any(|r| r.refresh_after_discovery())
            {
                self.probe_candidates(world, &mut candidates, &budget(self.until), true);
                for c in candidates.iter_mut().flatten() {
                    if let Some(r) = &c.report {
                        c.inventory.host(r);
                    }
                }
            }
        }
        Ok(candidates)
    }

    fn probe_candidates(&mut self, world: &World, candidates: &mut [Result<Candidate>], limit: &Deadline, retry: bool) {
        let pinned = !self.on.is_empty();
        for shared in [true, false] {
            let mut ids = BTreeMap::new();
            let machines: Vec<_> = candidates
                .iter()
                .enumerate()
                .filter_map(|(i, result)| {
                    let candidate = result.as_ref().ok()?;
                    if candidate.shared.is_some() != shared || (!shared && pinned && self.program.is_some() && self.requirements.is_empty())
                    {
                        return None;
                    }
                    let m = &world.machines[i];
                    ids.insert(m.name.as_str(), i);
                    Some(m)
                })
                .collect();
            if machines.is_empty() {
                continue;
            }
            let mut request = readiness::Request::default();
            if let Some(p) = self.program.filter(|_| shared) {
                if p.kind == Kind::Agent || !relative_command(&p.executable) {
                    request = readiness::Request::for_program(p);
                }
            }
            // Reuse a still-fresh provider observation while polling. Slot
            // always verifies the selected account again at dispatch.
            request.refresh = retry && self.agp().is_none();
            self.cache.probe(&machines, &request, limit, |m, report| {
                if let Ok(c) = &mut candidates[ids[m.name.as_str()]] {
                    c.report = Some(report);
                }
            });
        }
    }

    fn discover_capabilities(&mut self, world: &World, candidates: &mut [Result<Candidate>]) {
        let limit = capabilities::deadline(self.until);
        let req = &self.requirements;
        for (base, chunk) in candidates.chunks_mut(8).enumerate() {
            let inventory = &self.inventories;
            let results = std::thread::scope(|s| {
                let mut tasks = Vec::new();
                for (offset, candidate) in chunk.iter().enumerate() {
                    let Ok(c) = candidate else { continue };
                    let m = &world.machines[base * 8 + offset];
                    let limit = &limit;
                    tasks.push((
                        offset,
                        m,
                        s.spawn(move || {
                            if req.device() && c.shared.is_none() {
                                fail!("device work requires shared capacity on the destination");
                            }
                            let r = c.report.as_ref().ok_or("no current readiness check")?;
                            if let Some((at, inv)) = inventory.get(&m.id).filter(|(at, _)| at.elapsed() < Duration::from_secs(3)) {
                                let mut cached = inv.clone();
                                cached.host(r);
                                return Ok((*at, cached));
                            }
                            let inv = capabilities::inspect(m, req, r, limit)?;
                            Ok((Instant::now(), inv))
                        }),
                    ));
                }
                tasks
                    .into_iter()
                    .map(|(i, m, worker)| (i, m, worker.join().unwrap_or_else(|_| Err(Error::new("capability probe failed")))))
                    .collect::<Vec<_>>()
            });
            for (i, m, result) in results {
                match result {
                    Ok((at, inv)) => {
                        self.inventories.insert(m.id.clone(), (at, inv.clone()));
                        chunk[i].as_mut().expect("selected candidate").inventory = inv;
                    }
                    Err(e) => chunk[i] = Err(e),
                }
            }
        }
    }

    fn agp(&self) -> Option<&'a str> {
        self.program
            .filter(|p| matches!(p.name(), "agp" | "agp-codex"))
            .map(|p| p.executable.as_str())
    }

    fn score(&self, m: &Machine, c: &Candidate) -> Result<f64> {
        c.inventory.check(&self.requirements)?;
        if let Some(cap) = &c.shared {
            if c.inventory.busy(&self.requirements, cap) {
                fail!("all matching devices are reserved");
            }
        }
        let kind = self.work().kind();
        if let Some(cap) = &c.shared {
            let report = c.report.as_ref().ok_or("missing readiness check")?;
            let score = cap.score(m, self.request(m, report))?;
            if let Some(p) = self.program.filter(|p| p.kind == Kind::Job && !relative_command(&p.executable)) {
                if !self.requirements.checks_tool(&p.executable) && report.tools.get(&p.executable) != Some(&true) {
                    fail!("requested command is missing");
                }
            }
            return Ok(score);
        }
        if self.program.is_some() && !self.on.is_empty() {
            return Ok(0.0); // Explicit, legacy manual-only target.
        }
        let used = m.used(kind).saturating_add(c.extra);
        let cap = m.cap(kind, &self.cfg.defaults);
        if used >= cap {
            fail!("{} limit reached", if kind == Kind::Agent { "agent" } else { "job" });
        }
        Ok(m.pressure(kind, c.report.as_ref().and_then(|r| r.load.as_ref()), used, cap))
    }

    /// The next computer and Android device, for work that may use a phone.
    fn next_android(
        &self,
        world: &World,
        candidates: &[Result<Candidate>],
        eligible: &[usize],
        lanes: usize,
        once: bool,
    ) -> Option<(usize, android::Pick)> {
        let req = &self.requirements;
        let hosts: Vec<_> = eligible
            .iter()
            .map(|&i| {
                let (c, cap) = candidates[i].as_ref().ok().and_then(|c| Some((c, c.shared.as_ref()?)))?;
                let free = |keys: Vec<String>| keys.into_iter().filter(|k| !cap.devices.contains(k)).collect::<Vec<_>>();
                let (phones, emulators) = c.inventory.androids(req);
                // A lane may need another kind of device as well.
                let others = c.inventory.other_choices(req).into_iter().map(|keys| free(keys).len()).min();
                let room = (self.room(&world.machines[i], cap) as usize).min(others.unwrap_or(usize::MAX));
                Some(android::Host { room: if once { room.min(1) } else { room }, phones: free(phones), emulators: free(emulators) })
            })
            .map(|host| host.unwrap_or(android::Host { room: 0, phones: vec![], emulators: vec![] }))
            .collect();
        let pick = android::next(&hosts, lanes)?;
        Some((eligible[pick.host], pick))
    }

    /// None when another caller got the planned device first.
    fn claim(
        &mut self,
        world: &World,
        i: usize,
        c: &mut Candidate,
        parent: Option<&str>,
        device: Option<&android::Pick>,
    ) -> Result<Option<Slot>> {
        let m = &world.machines[i];
        let Some(cap) = &mut c.shared else {
            c.extra += 1;
            let mut slot = Slot::native(i);
            if !self.requirements.is_empty() {
                slot.bind(&c.inventory, &self.requirements)?;
            }
            return Ok(Some(slot));
        };
        let report = c.report.as_ref().ok_or("no current readiness check")?;
        if self.repo.is_none() {
            if let Some(repo) = self.source.repo {
                self.repo = Some(Repository::capture(repo, self.cfg, self.source.fresh, self.source.setup)?);
            }
        }
        let mut job = JobContext::new(&world.me.id, m, &self.cfg.defaults, self.repo.clone())?;
        if let Some(parent) = parent {
            job.parent_id = parent.into();
        }
        let req = self.request(m, report);
        if req.work.kind() == Kind::Agent {
            let policy = cap.policy.as_ref().ok_or("host participation changed")?;
            for peer in &world.machines {
                if !peer.conf.disabled && peer.id != m.id && policy.helpers.contains(&peer.id) {
                    job.add_helper(policy, peer, &self.cfg.defaults)?;
                }
            }
        }
        let mut hc = Hc::connect_until(&budget(self.until))?;
        let choices = match device {
            Some(pick) => {
                let mut choices = c.inventory.other_choices(&self.requirements);
                choices.push(vec![pick.key.clone()]);
                choices
            }
            None => c.inventory.choices(&self.requirements),
        };
        let mut permit = match capacity::reserve_devices(&mut hc, m, &job, req, &choices) {
            Ok(permit) => permit,
            Err(e) => {
                let Some(pick) = device else { return Err(e) };
                let now = capacity::refresh(&mut hc, m).map_err(|_| Error::new(&e.msg))?;
                if !now.devices.contains(&pick.key) {
                    return Err(e);
                }
                (cap.agents, cap.jobs) = (now.agents, now.jobs);
                return Ok(None);
            }
        };
        if let Some(pick) = device.filter(|pick| pick.phone) {
            let sole = capacity::sole_claim(&mut hc, world, m, &permit, &pick.key);
            if !matches!(sole, Ok(true)) {
                permit.cancel(&mut hc, m)?;
                if let Err(e) = sole {
                    let e = e.context("couldn't check whether another computer uses this phone");
                    if !self.requirements.either_android() {
                        return Err(e);
                    }
                    eprintln!("herdr-pool: skipped a phone on {}: {}", m.name, e.msg);
                }
                return Ok(None);
            }
        }
        cap.devices.extend(permit.devices().iter().cloned());
        let mut slot = Slot::shared(i, m, job, permit, req);
        if !self.requirements.is_empty() {
            slot.bind(&c.inventory, &self.requirements)?;
        }
        slot.publish(&mut hc)?;
        match req.work.kind() {
            Kind::Agent => cap.agents.pending += 1,
            Kind::Job => cap.jobs.pending += 1,
        }
        Ok(Some(slot))
    }

    fn unavailable(&self, world: &World, ranking: &capacity::Ranking) -> Error {
        let reasons = &ranking.excluded;
        let mut message = match self.program.filter(|p| p.kind == Kind::Agent) {
            Some(p) if readiness::has_login_check(&p.executable) => format!("no eligible host for {}", p.name()),
            _ => String::from("no machine has room for this work"),
        };
        for (i, why) in reasons.iter().filter(|(i, s)| !world.machines[*i].conf.ignore && s != "outside selected machines") {
            message.push_str(&format!("\n  {}  {why}", world.machines[*i].name));
        }
        let login = reasons.iter().any(|(_, s)| {
            matches!(
                s.as_str(),
                "agent signed out" | "agent expired" | "agent unverified" | "agent unavailable" | "agent missing"
            )
        });
        let hint = match self.program {
            Some(p) if login && p.name() == "codex" => "On the host, run codex login. Then run hp doctor --refresh.",
            Some(p) if login && p.name() == "claude" => "On the host, run claude auth login. Then run hp doctor --refresh.",
            Some(_) if reasons.iter().any(|(_, s)| s.ends_with("limit reached")) => {
                "Use --wait-slot to wait for room or hp ls to see active work."
            }
            Some(p) if p.kind == Kind::Agent => "Check the selected agent and its hosts with hp doctor --refresh.",
            _ => "Check hp status and the sharing limits.",
        };
        Error::new(format!("{message}\n{hint}"))
    }

    pub fn report_failure(&self, json: bool) {
        if json && !self.requirements.is_empty() {
            println!("{}", serde_json::json!({"error":"placement_failed","excluded":self.exclusions}));
        }
    }

    /// One slot for run, one per eligible core for --each, or as many
    /// lanes as fit for a split test. A lane can process multiple shards.
    pub fn select(&mut self, world: &World, count: Option<usize>, each: bool, retry: bool) -> Result<Vec<Slot>> {
        let mut candidates = self.scan(world, retry)?;
        let mut slots = Vec::new();
        let mut target = count.map(|n| n.max(1));
        // Without a count there are as many lanes as machines. Work that can
        // use a phone or an emulator may put two of them on one machine, so
        // that no phone is left for an emulator elsewhere.
        let once = each || (count.is_none() && !self.requirements.either_android());
        let mut parent = None;
        loop {
            // A free tree is only a hint. Admission, pressure and configured
            // weights win first. Setup still validates the SDK and inputs.
            let ranking = pool::rank_with_preference(
                &world.machines,
                |i, m| match &candidates[i] {
                    Ok(c) => self.score(m, c),
                    Err(e) => Err(Error::new(&e.msg)),
                },
                |i| candidates[i].as_ref().is_ok_and(|c| c.reusable > 0),
            );
            if !self.requirements.is_empty() {
                self.exclusions = ranking
                    .excluded
                    .iter()
                    .filter(|(i, s)| !world.machines[*i].conf.ignore && s != "outside selected machines" && s != "already selected")
                    .map(|(i, reason)| {
                        let candidate = candidates[*i].as_ref().ok();
                        let age = candidate
                            .and_then(|c| c.report.as_ref())
                            .map(|r| r.observed_at.elapsed().as_millis());
                        let status = candidate.map_or("unavailable", |c| c.inventory.assessment(&self.requirements, c.shared.as_ref()));
                        serde_json::json!({"name":world.machines[*i].name,"reason":crate::transfer::diagnostic(reason),
                            "capabilities":status,"age_ms":age})
                    })
                    .collect();
            }
            if each && !self.on.is_empty() {
                for name in self.on {
                    let i = world.find(name)?;
                    let already = slots.iter().any(|slot: &Slot| slot.index == i);
                    if !already && !ranking.eligible.contains(&i) {
                        let why = ranking
                            .excluded
                            .iter()
                            .find(|(j, _)| *j == i)
                            .map(|(_, why)| why.as_str())
                            .unwrap_or("unavailable");
                        fail!("test --each needs {name} ({why}). No tests started");
                    }
                }
            }
            let n = *target.get_or_insert(ranking.eligible.len().max(1));
            let (next, device) = if self.requirements.may_use_phone() {
                let lanes = (n - slots.len()).max(self.copies);
                self.next_android(world, &candidates, &ranking.eligible, lanes, once).unzip()
            } else {
                (ranking.eligible.first().copied(), None)
            };
            let Some(i) = next else {
                if slots.is_empty() {
                    return Err(self.unavailable(world, &ranking));
                }
                if each && self.requirements.may_use_phone() {
                    fail!("test --each needs a different Android device for each machine. No tests started");
                }
                break;
            };
            let candidate = candidates[i].as_mut().expect("ranked candidate");
            let claimed = self.claim(world, i, candidate, parent.as_deref(), device.as_ref());
            if let (Ok(_), Some(pick)) = (&claimed, &device) {
                // Ours now, or someone else's. A phone is on every computer
                // that sees it, an emulator only on this one.
                for (j, c) in candidates.iter_mut().enumerate() {
                    if let Some(cap) = c.as_mut().ok().filter(|_| pick.phone || i == j).and_then(|c| c.shared.as_mut()) {
                        cap.devices.insert(pick.key.clone());
                    }
                }
            }
            let candidate = candidates[i].as_mut().expect("ranked candidate");
            match claimed {
                Ok(None) => {}
                Ok(Some(slot)) => {
                    candidate.reusable = candidate.reusable.saturating_sub(1);
                    if parent.is_none() {
                        parent = slot.parent().map(str::to_owned);
                    }
                    slots.push(slot);
                    if slots.len() == n {
                        break;
                    }
                    if once {
                        for (j, m) in world.machines.iter().enumerate() {
                            if m.id == world.machines[i].id {
                                candidates[j] = Err("already selected".into());
                            }
                        }
                    }
                }
                Err(e) if each => fail!("test --each couldn't reserve {} ({e}). No tests started", world.machines[i].name),
                Err(e) => candidates[i] = Err(e),
            }
        }
        Ok(slots)
    }
}

fn relative_command(executable: &str) -> bool {
    executable.contains('/') && !executable.starts_with('/')
}
