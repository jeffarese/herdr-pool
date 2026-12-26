//! Jobs: an agent or a command placed on a machine, usually in a work tree
//! holding a snapshot of your repository. `run` starts them; `ls`, `wait`,
//! `diff`, `cat` look at them; `pull` brings their work back; `rm` and `gc`
//! clean up.

use crate::args;
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::exec::{self, route::Route as WorkerRoute};
use crate::git::{Repo, Snap};
use crate::hc::{self, Hc};
use crate::out;
use crate::pool::agent::{Agent, Method, Readiness};
use crate::pool::reservation::{self, Slot};
use crate::pool::{self, Kind, World, BASE, JOB, KIND, PROBE_LABEL, RUN, TREE};
use crate::signal;
use crate::state::now_ms;
use crate::sync::{self, Lease, Outcome, Setup, Then};
use crate::ui::{self, Tone};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

pub const RUN_HELP: &str = "herdr-pool run [options] <program|template> [task...]

Checks Codex or Claude login before choosing a machine with room. Inside a git
repository it runs in a work tree there holding a snapshot of yours
(uncommitted and untracked files included); `pull` brings the work back.
Agents get a footer on their task saying where they are and how to report.
Setup runs beside the agent by default. A host route cannot verify agent
sandbox access. The footer explains how to check and use herdr-pool exec.
Claude Code is told to trust the repository's pool trees on that machine
first, so it doesn't stop to ask (trust = false in the config: it asks).

  --name N         job name (default: from the task)
  --on M           this machine (`local` is this one)
  --needs T        only machines tagged T (repeatable)
  --count N        N copies (name-1..N), each placed on its own
  --here           no work tree: run in this folder
  --cwd DIR        no work tree: run in DIR on that machine
  --clean          snapshot HEAD only, not uncommitted changes
  --fresh          a reused tree also loses ignored files (deps, caches)
  --no-setup       skip dependency setup here and in the agent's exec calls
  --setup-on-agent install beside the agent even with worker setup saved
  --setup-on-worker defer until first exec if you verified access in the agent
  --raw            don't add the footer to the task
  --keep           restart a lost program as a shell (hc --keep)
  --outlive        keep running when the terminal that started it ends
  --wait-slot[=S]  wait up to S seconds (default 600) for room
  --json           JSON output";

pub fn run(argv: &[String]) -> Result<i32> {
    let flags = [
        "here", "clean", "fresh", "no-setup", "setup-on-agent", "setup-on-worker",
        "raw", "keep", "outlive", "wait-slot", "json",
    ];
    let a = args::parse(argv, &flags, &["name", "on", "needs", "count", "cwd"], true)?;
    if a.flag("help") || a.rest.is_empty() {
        println!("{RUN_HELP}");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let setup = match (a.flag("no-setup"), a.flag("setup-on-agent"), a.flag("setup-on-worker")) {
        (false, false, false) => None,
        (true, false, false) => Some(SetupPlan::Skip),
        (false, true, false) => Some(SetupPlan::Agent),
        (false, false, true) => Some(SetupPlan::Worker),
        _ => return Err(Error::usage("choose one of --no-setup, --setup-on-agent or --setup-on-worker")),
    };
    let cfg = config::load()?;
    signal::install();
    let mut world = World::for_placement(&cfg)?;
    // Each template's name and the command it runs.
    let templates: Vec<(String, String)> = Hc::probe(Duration::from_secs(3), |hc| hc.call("templates.list", json!({})))
        .ok_or("template check timed out")??["templates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t["name"].as_str()?.to_string(), t["command"].as_str().unwrap_or_default().to_string())))
        .collect();
    let mut program = a.rest.clone();
    let base = basename(&program[0]);
    let runs = templates.iter().find(|(name, _)| *name == program[0]).map(|(_, command)| command.as_str());
    let template = runs.is_some();
    let kind = match template || cfg.defaults.agents.iter().any(|g| *g == base || *g == program[0]) {
        true => Kind::Agent,
        false => Kind::Job,
    };
    // Codex's commands otherwise run in its daemon, outside the terminal hc
    // watches. (A template's words are its task, not codex's flags.)
    if base == "codex" && !template && !program.iter().any(|w| w == "--no-daemon") {
        program.insert(1, "--no-daemon".into());
    }
    let on = match (a.flag("here"), a.value("on")) {
        (true, Some(m)) if world.find(m)? != 0 => {
            return Err(Error::usage("--here runs in this folder, on this machine; elsewhere use --cwd DIR with --on"))
        }
        (true, _) => Some(pool::LOCAL),
        (false, on) => on,
    };
    let here = std::env::current_dir()?;
    let repo = match a.flag("here") || a.value("cwd").is_some() {
        true => None,
        false => Repo::find(&here),
    };
    let cwd = a.value("cwd").map(String::from).or_else(|| a.flag("here").then(|| here.to_string_lossy().into_owned()));
    let agent = match runs {
        Some(command) => Agent::template(&program[0], command),
        None if kind == Kind::Agent => Agent::direct(&program[0]).arguments(program.iter().skip(1).map(String::as_str)),
        None => None,
    }
    .and_then(|agent| agent.in_dir(cwd.as_deref()));
    let count = a.num::<u32>("count")?.unwrap_or(1).max(1);
    let stem = git_safe(a.value("name").map(String::from).unwrap_or_else(|| job_name(&program)));
    let wait_slot = if a.flag("wait-slot") {
        Some(Duration::try_from_secs_f64(a.num::<f64>("wait-slot")?.unwrap_or(600.0))
            .map_err(|_| Error::usage("--wait-slot needs a nonnegative number of seconds"))?)
    } else {
        None
    };
    let mut route = Route { kind, needs: a.list("needs"), on, wait_slot, agent: agent.as_ref(), slow_paths: HashSet::new() };
    let first = route.place(&mut world, &cfg)?;
    let snap = match &repo {
        Some(r) => {
            let s = ui::spin("Taking a snapshot of your work tree");
            let snap = r.snapshot(a.flag("clean"))?;
            let with = if snap.dirty { ui::dim(" with your uncommitted changes") } else { String::new() };
            s.ok(format!("Snapshot {}{with}", out::short(&snap.sha)));
            Some(snap)
        }
        None => None,
    };
    let mut taken = taken_names(&world, &first.1);
    let mut first = Some(first);
    // --here and --cwd can run without Git. Inside a repository they
    // still shouldn't hide a pinned result on an unreachable machine.
    let pins = Repo::pins(&here);
    taken.extend(if repo.is_some() { pins? } else { pins.unwrap_or_default() });
    let mut hc = Hc::connect()?;
    let mut started: Vec<Started> = Vec::new();
    for n in 1..=count {
        let partial = |mut e: Error| {
            if !started.is_empty() {
                let jobs = started.iter().map(|j| format!("{} on {} ({})", j.job, j.machine, j.address)).collect::<Vec<_>>();
                e.msg += &format!("\nAlready started: {}. Check herdr-pool ls before retrying.", jobs.join(", "));
            }
            e
        };
        let wanted = if count == 1 { stem.clone() } else { format!("{stem}-{n}") };
        let job = unique(&wanted, &taken);
        taken.insert(job.clone());
        let (i, slot) = match first.take() {
            Some(first) => first,
            None => {
                world = World::for_placement(&cfg).map_err(partial)?;
                route.place(&mut world, &cfg).map_err(partial)?
            }
        };
        let launch = Launch {
            job: &job,
            kind,
            agent: agent.as_ref(),
            program: &program,
            repo: repo.as_ref(),
            snap: snap.as_ref(),
            cwd: cwd.clone(),
            fresh: a.flag("fresh"),
            setup: setup.unwrap_or_else(|| SetupPlan::saved(&world.machines[i], &a.rest, template)),
            task: task_at(&program).filter(|_| kind == Kind::Agent && !a.flag("raw")),
            keep: a.flag("keep"),
            outlive: a.flag("outlive"),
        };
        let done = launch.start(&mut hc, &world, i, &cfg, slot).map_err(partial)?;
        match (a.flag("json"), ui::pretty()) {
            (true, _) => {}
            (false, true) => done.card(kind),
            (false, false) => println!("{}", done.line()),
        }
        started.push(done);
    }
    if a.flag("json") {
        println!("{}", Value::Array(started.iter().map(Started::json).collect()));
    }
    Ok(0)
}

struct Route<'a> {
    kind: Kind,
    needs: Vec<String>,
    on: Option<&'a str>,
    wait_slot: Option<Duration>,
    agent: Option<&'a Agent>,
    /// Spend the cold shell budget at most once per host during --count or --wait-slot.
    slow_paths: HashSet<String>,
}

impl Route<'_> {
    /// Capacity may change while we wait. A missing executable or login
    /// won't be fixed by a free slot, so report those before starting a wait.
    fn place(&mut self, world: &mut World, cfg: &Config) -> Result<(usize, Slot)> {
        let began = Instant::now();
        let mut waiting: Option<ui::Spin> = None;
        // Even a zero timeout gets one immediate attempt. After a full
        // pool, both rediscovery and the reservation itself can finish late.
        let mut last_full = None;
        let limit = self.wait_slot.unwrap_or_default();
        let check_deadline = |reason: &Option<String>| -> Result<()> {
            if let Some(reason) = reason {
                if began.elapsed() >= limit {
                    fail!("{reason}\nNo slot opened within {}s. Check running work with herdr-pool ls.", limit.as_secs_f64());
                }
            }
            Ok(())
        };
        let native = self.agent.filter(|a| a.has_login()).map(Agent::name);
        loop {
            if signal::stopped() {
                return Err(Error::cancelled());
            }
            check_deadline(&last_full)?;
            let pin = self.on.map(|name| world.find(name)).transpose()?;
            if let Some(i) = pin {
                let m = &world.machines[i];
                if !m.reachable() {
                    fail!("{} is {}{}", m.name, m.state, m.why.as_ref().map(|w| format!(": {w}")).unwrap_or_default());
                }
                if !self.needs.iter().all(|t| m.conf.tags.contains(t)) {
                    fail!("{} needs {} to match --needs", m.name, self.needs.join(", "));
                }
            }
            let pinned = pin.map(|i| world.machines[i].name.clone());
            let candidate = |m: &pool::Machine| pinned.as_ref().map_or_else(|| m.eligible(&self.needs), |name| m.name == *name);
            if let Some(agent) = self.agent {
                let s = waiting.is_none().then(|| ui::spin(format!("Checking {} on the pool", agent.name())));
                let checked = world.probe_agent(agent, &self.needs, pin, &self.slow_paths);
                if let Some(s) = s {
                    s.clear();
                }
                checked?;
                for m in &world.machines {
                    if m.readiness == Readiness::SlowPath && self.slow_paths.insert(m.name.clone()) {
                        if let Some(s) = waiting.take() {
                            s.clear();
                        }
                        if ui::live() {
                            ui::step(Tone::Warn, &m.slow_path_notice(), &[]);
                        } else {
                            eprintln!("{}", m.slow_path_notice());
                        }
                    }
                }
                world.refresh_capacity(candidate);
            } else if pin.is_none() {
                let s = waiting.is_none().then(|| ui::spin("Looking for room"));
                world.probe(candidate);
                if let Some(s) = s {
                    s.clear();
                }
            } else {
                world.refresh_capacity(candidate);
            }
            // Only rerank before any work is sent. A lost race has updated
            // the live count (or marked the slot check unavailable).
            let decision = loop {
                if signal::stopped() {
                    return Err(Error::cancelled());
                }
                let decision = world.placement(self.kind, &self.needs, &cfg.defaults, native, pin);
                let Some(i) = decision.pick else { break decision };
                check_deadline(&last_full)?;
                if let Some(slot) = world.machines[i].reserve(self.kind, &cfg.defaults) {
                    check_deadline(&last_full)?;
                    if let Some(s) = waiting.take() {
                        s.ok(format!("Room on {}", world.machines[i].name));
                    }
                    self.explain(world, i, &decision);
                    return Ok((i, slot));
                }
            };
            if self.wait_slot.is_none() || !decision.waitable {
                let mut reason = decision.reason;
                if decision.waitable {
                    reason += "\nCheck running work with herdr-pool ls, or wait with --wait-slot.";
                }
                return Err(Error::new(reason));
            }
            last_full = Some(decision.reason);
            check_deadline(&last_full)?;
            if waiting.is_none() {
                let summary = last_full.as_deref().and_then(|r| r.lines().next()).unwrap_or_default();
                waiting = Some(ui::spin(format!("Waiting for room · {summary}")));
            }
            let left = limit.saturating_sub(began.elapsed());
            std::thread::sleep(left.min(Duration::from_millis(350)));
            check_deadline(&last_full)?;
            *world = World::for_placement(cfg)?;
        }
    }

    fn explain(&self, world: &World, selected: usize, decision: &pool::Decision) {
        let m = &world.machines[selected];
        let Some(agent) = self.agent.filter(|a| a.has_login()) else {
            if ui::live() && self.on.is_none() {
                ui::step(Tone::Good, &ui::fit(&decision.reason, ui::columns().saturating_sub(4)), &[]);
            }
            return;
        };
        let provider = m.readiness == Readiness::Ready(Method::Provider);
        let msg = if m.readiness == Readiness::TimedOut {
            format!("{} login check timed out on {} · starting unverified", agent.name(), m.name)
        } else {
            format!("{} on {} · {}", agent.name(), m.name, m.login_reason())
        };
        if !ui::live() {
            if self.on.is_some() || provider || m.readiness == Readiness::TimedOut {
                eprintln!("herdr-pool: {msg}");
            }
            return;
        }
        let width = ui::columns().saturating_sub(4);
        let mut reasons = Vec::new();
        if self.on.is_none() {
            for (i, other) in world.machines.iter().enumerate().filter(|(i, o)| *i != selected && o.eligible(&self.needs)) {
                let blocked = other.readiness == Readiness::Ready(Method::Provider) && !world.provider_allowed(other, agent.name());
                let skipped = !other.readiness.usable() || other.readiness == Readiness::TimedOut || other.issue.is_some() || blocked;
                if skipped && other.readiness != Readiness::SlowPath {
                    reasons.push(ui::dim(ui::fit(&format!("{} · {}", other.name, decision.reasons[i]), width)));
                }
            }
        }
        let tone = if m.readiness.verified() && !provider { Tone::Good } else { Tone::Warn };
        ui::step(tone, &ui::fit(&msg, width), &reasons);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupPlan {
    Skip,
    Agent,
    Worker,
}

impl SetupPlan {
    /// Match only the plain invocation the panel describes. A template,
    /// absolute path, subcommand or alternate profile may run in a different
    /// sandbox even when it happens to be called codex or claude.
    fn saved(machine: &pool::Machine, args: &[String], template: bool) -> Self {
        if !template && args.len() == 2 && task_at(args) == Some(1)
            && !args[0].contains('/') && Agent::prefers_worker_setup(machine, &args[0])
        {
            Self::Worker
        } else {
            Self::Agent
        }
    }
}

struct Launch<'a> {
    job: &'a str,
    kind: Kind,
    agent: Option<&'a Agent>,
    program: &'a [String],
    repo: Option<&'a Repo>,
    snap: Option<&'a Snap>,
    cwd: Option<String>,
    fresh: bool,
    setup: SetupPlan,
    task: Option<usize>,
    keep: bool,
    outlive: bool,
}

struct Started {
    job: String,
    address: String,
    machine: String,
    dir: Option<String>,
    base: Option<String>,
    dirty: bool,
    reply: Option<String>,
    first_message: Value,
}

impl Launch<'_> {
    fn start(&self, hc: &mut Hc, world: &World, i: usize, cfg: &Config, mut claim: Slot) -> Result<Started> {
        claim.name(self.job)?;
        let m = &world.machines[i];
        if self.repo.is_none() {
            claim.metadata(|line| sync::leases(line, m)?.0.check_name(self.job, m))?;
        }
        let mut terminal_env = match &m.launch_env {
            Some(env) => env.clone(),
            None => claim.prepare(|line| Ok(pool::env_for(line, m)))?,
        };
        let mut env = terminal_env.clone();
        env.retain(|key, _| key == "PATH");
        let claude = self.agent.filter(|a| a.name() == "claude");
        let mut trust_warning = None;
        let mut default_trust = false;
        let reply = hc::caller().and_then(|c| pool::reply_address(hc, world, m, &c));
        let mut labels = json!({JOB: self.job, KIND: self.kind.label()});
        let mut tree = None;
        let mut worker = None;
        let mut cwd = self.cwd.clone();
        if let (Some(repo), Some(snap)) = (self.repo, self.snap) {
            claim.check()?;
            repo.pin(self.job, &snap.sha)?;
            let lease = Lease {
                job: self.job.into(),
                kind: self.kind.label().into(),
                terminal: None,
                base: snap.sha.clone(),
                since: now_ms(),
                by: world.me.id.clone(),
                claim: Some(claim.id().into()),
                collector: None,
                pulled: None,
            };
            let slot = sync::take(&claim, m, &repo.key, &lease).inspect_err(|_| repo.unpin(self.job, &snap.sha))?;
            let s = ui::spin(format!("Sending the snapshot to {}", m.name));
            let prepared = claim.prepare(|line| {
                let sent = sync::ship(line, m, repo, self.job, &snap.sha, &env)?;
                match (m.on.is_some(), sent) {
                    (false, _) => s.clear(),
                    (true, 0) => s.ok(format!("{} has the snapshot already", m.name)),
                    (true, n) => s.ok(format!("Sent the snapshot to {}  {}", m.name, ui::dim(out::bytes(n)))),
                }
                let s = ui::spin(format!("Getting a work tree on {}", m.name));
                claim.check()?;
                self.prepare(line, m, repo, snap, slot, cfg, &env, s, &claim)
            });
            let (dir, route) = prepared.inspect_err(|_| {
                let _ = sync::bounded(|line| sync::release(line, m, &repo.key, slot, &lease));
                repo.unpin(self.job, &snap.sha);
            })?;
            if let Some(trust_env) = claude.filter(|_| cfg.defaults.trust).and_then(|a| a.trust_env(&terminal_env)) {
                default_trust = !trust_env.contains_key("CLAUDE_CONFIG_DIR");
                match crate::trust::ensure(hc, m, &repo.key, &trust_env) {
                    // A person's terminal only: stdout is the job's line (or JSON).
                    Ok(crate::trust::Trust::Added) if ui::live() => {
                        ui::done(&format!("Claude Code on {} trusts this repository's trees now", m.name))
                    }
                    Ok(_) => {}
                    Err(e) => trust_warning = Some(e),
                }
            }
            if self.kind == Kind::Agent {
                // Only the agent needs this context. Keep it out of shipping,
                // setup, login checks and the trust helper.
                exec::agent_env(&mut terminal_env, repo, &dir);
                worker = route;
                match self.setup {
                    SetupPlan::Skip => exec::agent_setup(&mut terminal_env, self.job, false),
                    SetupPlan::Worker if worker.is_some() => exec::agent_setup(&mut terminal_env, self.job, true),
                    _ => {}
                }
            }
            labels[TREE] = format!("{}/{slot}", repo.key).into();
            labels[BASE] = snap.sha.clone().into();
            cwd = Some(dir.clone());
            tree = Some((repo.key.clone(), slot, dir, lease));
        }
        let mut argv = self.program.to_vec();
        if let Some(i) = self.task {
            argv[i] += &footer(
                self.job, &m.name, self.snap.filter(|_| tree.is_some()), reply.as_deref(), worker.as_deref(), self.setup,
            );
        }
        let mut params = json!({
            "argv": argv, "name": self.job, "labels": labels, "env": terminal_env,
            "keep": self.keep, "outlive_parent": self.outlive,
        });
        if let Some(on) = &m.on {
            params["on"] = on.as_str().into();
        }
        if let Some(cwd) = &cwd {
            params["cwd"] = cwd.as_str().into();
        }
        if let Some(caller) = hc::caller() {
            params["caller"] = caller.into();
        }
        let s = ui::spin(format!("Starting {} on {}", self.job, m.name));
        let launched = claim.launch(m, params);
        s.clear();
        let launched = match launched {
            Ok(r) => r,
            Err(_) if claim.is_uncertain() => {
                fail!("{} on {} may have started. Check herdr-pool ls --all before retrying", self.job, m.name);
            }
            Err(e) => {
                if let (Some(repo), Some((key, slot, _, lease))) = (self.repo, &tree) {
                    let _ = sync::bounded(|line| sync::release(line, m, key, *slot, lease));
                    repo.unpin(self.job, &lease.base);
                }
                return Err(e.context(&format!("starting {} on {}", self.job, m.name)));
            }
        };
        let local = launched.address;
        let address = match (&m.on, local.contains('/')) {
            (Some(on), false) => format!("{on}/{local}"),
            _ => local.clone(),
        };
        if let Some(reason) = trust_warning {
            let title = format!("Check Claude Code folder trust on {}", m.name);
            let help = format!("Run hc attach {address} and review the folder prompt.");
            if ui::live() {
                ui::step(Tone::Warn, &title, &[reason.msg, help]);
            } else {
                eprintln!("herdr-pool: {title}. {reason} {help}");
            }
        }
        if let Some((key, slot, _, lease)) = &tree {
            let there = pool::split_address(&local).1.to_string();
            if let Err(e) = sync::bounded(|line| sync::update(line, m, key, *slot, lease, |l| l.terminal = Some(there.clone()))) {
                // It runs all the same, and gc knows it by its labels.
                eprintln!("herdr-pool: {} started, but its lease doesn't name its terminal: {e}", self.job);
            }
        }
        // Claude Code didn't take its task: if it is asking about trust after
        // all (its config was reset), the next run looks again.
        if default_trust && launched.first_message["sent"] == false {
            if let Some(repo) = self.repo {
                crate::trust::forget(m, &repo.key);
            }
        }
        Ok(Started {
            job: self.job.into(),
            address,
            machine: m.name.clone(),
            dir: tree.map(|t| t.2).or(cwd),
            base: self.snap.map(|s| s.sha.clone()),
            dirty: self.snap.is_some_and(|s| s.dirty),
            reply,
            first_message: launched.first_message,
        })
    }

    /// The host check sees the actual checkout but runs outside any agent
    /// sandbox. By itself it must never move setup off the agent machine.
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        hc: &mut Hc,
        m: &pool::Machine,
        repo: &Repo,
        snap: &Snap,
        slot: u32,
        cfg: &Config,
        env: &hc::Env,
        spin: ui::Spin,
        claim: &Slot,
    ) -> Result<(String, Option<String>)> {
        let branch = (self.kind == Kind::Agent).then(|| format!("pool/{}", self.job));
        let dir = sync::checkout(hc, m, &repo.key, slot, &snap.sha, branch.as_deref(), self.fresh, self.job, env)?;
        claim.check()?;
        spin.ok(format!("Work tree {}#{slot} on {}", repo.key, m.name));
        let mut worker = None;
        if self.task.is_some() && self.agent.is_some_and(Agent::uses_launch_path) {
            let s = ui::spin(format!("Checking for a build worker from {}", m.name));
            let route = exec::route::check(m, Some(&dir), env, &|| claim.check().is_err());
            claim.check()?;
            if let WorkerRoute::Ready(name) = route {
                let setup = match self.setup {
                    SetupPlan::Skip => "setup skipped".into(),
                    SetupPlan::Agent => format!("setup on {} · agent access unverified", m.name),
                    SetupPlan::Worker => format!("setup on {name} at first exec"),
                };
                s.ok(format!("{} can reach {name} · {setup}", m.name));
                worker = Some(name);
            } else {
                s.clear();
                if ui::live() {
                    let setup = if self.setup == SetupPlan::Skip { "Setup skipped".into() } else { format!("Setup stays on {}", m.name) };
                    ui::step(Tone::Warn, &setup, &[route.advice(&m.name)]);
                }
            }
        }
        if self.setup == SetupPlan::Agent || (self.setup == SetupPlan::Worker && worker.is_none()) {
            if let Some((cmd, files)) = setup_for(cfg, repo, &snap.sha) {
                let s = ui::spin(format!("Installing dependencies on {}  {}", m.name, ui::dim(&cmd)));
                match sync::setup(hc, m, &repo.key, slot, &cmd, &files, env) {
                    Ok(Setup::Warm) => s.ok(format!("Dependencies already there  {}", ui::dim(&cmd))),
                    Ok(Setup::Ran) => s.ok(format!("Installed dependencies  {}", ui::dim(&cmd))),
                    Err(e) => {
                        match ui::live() {
                            true => s.fail(format!("Setup failed on {}", m.name)),
                            false => s.clear(),
                        }
                        return Err(e);
                    }
                }
            }
        }
        Ok((dir, worker))
    }
}

impl Started {
    fn line(&self) -> String {
        let mut line = format!("{}  {}  on {}", self.job, self.address, self.machine);
        if let Some(base) = &self.base {
            line += &format!(" · tree {}{}", out::short(base), if self.dirty { "+uncommitted" } else { "" });
        } else if let Some(dir) = &self.dir {
            line += &format!(" · in {dir}");
        }
        if let Some(reply) = &self.reply {
            line += &format!(" · reports to {reply}");
        }
        if self.first_message["sent"] == false {
            let why = self.first_message["reason"].as_str().unwrap_or("not ready");
            line += &format!(
                "\n  task NOT sent ({why}): hc read {a}; answer any dialog (hc keys {a} enter), then hc send {a} \"<task>\"",
                a = self.address
            );
        }
        line
    }

    /// What a person reads: where it runs, and the next commands.
    fn card(&self, kind: Kind) {
        let g = ui::g();
        let lead = if self.first_message["sent"] == false { ui::warn(g.warn) } else { ui::good(g.dot) };
        println!("{lead} {} runs on {}  {}", ui::bold(&self.job), ui::bold(&self.machine), ui::dim(&self.address));
        let mut rows: Vec<(&str, String)> = Vec::new();
        if let Some(base) = &self.base {
            rows.push(("tree", format!("{}{}", out::short(base), if self.dirty { " with uncommitted changes" } else { "" })));
        } else if let Some(dir) = &self.dir {
            rows.push(("in", dir.clone()));
        }
        if let Some(reply) = &self.reply {
            rows.push(("reports", format!("to {reply}")));
        }
        if self.first_message["sent"] == false {
            let why = self.first_message["reason"].as_str().unwrap_or("not ready");
            rows.push(("task", ui::warn(format!("not sent ({why}): answer it with hc attach {}, then send the task", self.address))));
        }
        rows.push(("watch", ui::accent(format!("hc attach {}", self.address))));
        rows.push(("wait", ui::accent(format!("herdr-pool wait {}", self.job))));
        if self.base.is_some() && kind == Kind::Agent {
            rows.push(("bring", ui::accent(format!("herdr-pool pull {}", self.job))));
        }
        for (k, v) in rows {
            println!("  {}  {v}", ui::dim(format!("{k:<7}")));
        }
    }

    fn json(&self) -> Value {
        json!({
            "job": self.job, "address": self.address, "machine": self.machine, "dir": self.dir,
            "base": self.base, "uncommitted": self.dirty, "reports_to": self.reply, "first_message": self.first_message,
        })
    }
}

/// What the job reads at the end of its task: where it is and how to report.
fn footer(job: &str, machine: &str, snap: Option<&Snap>, reply: Option<&str>, worker: Option<&str>, setup: SetupPlan) -> String {
    let mut s = format!("\n\n[herdr-pool] You are job {job} on {machine}");
    if let Some(snap) = snap {
        let what = if snap.dirty { "a snapshot of the repository with uncommitted changes" } else { "a snapshot of the repository" };
        s += &format!(", in a work tree holding {what} ({}). Edit there. Uncommitted changes are collected too. Never push", out::short(&snap.sha));
    }
    s += ". ";
    if let Some(worker) = worker {
        match setup {
            SetupPlan::Agent => s += "Setup stays beside you. ",
            SetupPlan::Skip => s += "Automatic setup was skipped. ",
            SetupPlan::Worker => s += "Dependencies may be absent here. ",
        }
        s += &format!("The host can reach {worker}. Check `herdr-pool exec --check` here. If allowed, use `herdr-pool exec -- <command>` for dependency tools, builds and tests. ");
        s += "If blocked, request one-time approval for that exact command. Never retry an uncertain start. ";
        s += "Only start another agent if asked. ";
    }
    s += &match reply {
        Some(to) => format!("When done or stuck, report with: hc send {to} \"<short result>\" (put long output in a file and send its path)."),
        None => "When done, end with a short summary.".into(),
    };
    s
}

/// The repo's dependency install: configured, else from its lockfile.
fn setup_for(cfg: &Config, repo: &Repo, sha: &str) -> Option<(String, Vec<String>)> {
    let conf = cfg.repo(&repo.names, &repo.root);
    let files: Vec<String> = crate::git::git(&repo.root, &["ls-tree", "--name-only", sha])
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    match conf.setup {
        Some(cmd) if cmd.trim().is_empty() => None,
        Some(cmd) => {
            let when = conf.setup_when.unwrap_or_else(|| sync::default_setup(&files).map(|d| d.1).unwrap_or_default());
            Some((cmd, when))
        }
        None => sync::default_setup(&files),
    }
}

fn basename(program: &str) -> &str {
    Path::new(program).file_name().and_then(|f| f.to_str()).unwrap_or(program)
}

/// Where the task is: the last argument after the program that isn't a flag
/// (`claude --model opus "Fix it" --verbose`).
fn task_at(program: &[String]) -> Option<usize> {
    let codex = basename(&program[0]) == "codex";
    (1..program.len()).rev().find(|&i| {
        // A bare subcommand, session id or option value isn't a prompt.
        // In particular, keep normal setup for an interactive resume.
        if codex
            && (matches!(program[i].as_str(), "exec" | "resume" | "fork")
                || matches!(
                    program[i - 1].as_str(),
                    "resume" | "fork" | "-c" | "-p" | "--sandbox" | "-s" | "--ask-for-approval" | "-a"
                        | "--cd" | "-C" | "--image" | "-i"
                ))
        {
            return false;
        }
        !program[i].starts_with('-')
            && !program[i].trim().is_empty()
            && !matches!(
                program[i - 1].as_str(),
                "--model"
                    | "-m"
                    | "--profile"
                    | "--config"
                    | "--settings"
                    | "--setting-sources"
                    | "--cwd"
                    | "--add-dir"
                    | "--resume"
                    | "--system-prompt"
                    | "--append-system-prompt"
                    | "--permission-mode"
                    | "--effort"
                    | "--output-format"
            )
    })
}

/// A name from the task's first words: `fix-the-failing` for "Fix the failing
/// test".
pub fn job_name(program: &[String]) -> String {
    let task = task_at(program).map(|i| program[i].as_str()).unwrap_or_default();
    let words: Vec<String> = task
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() > 1)
        .take(3)
        .map(str::to_ascii_lowercase)
        .collect();
    let name = if words.is_empty() { basename(&program[0]).to_string() } else { words.join("-") };
    git_safe(name)
}

/// A name hc takes (1-32 of a-z 0-9 - _ ., starting with a letter or digit,
/// not shaped like an id such as `t7`) that is also a fine git ref component.
/// 26 at most, so a `-12` from `unique` still fits.
fn git_safe(name: String) -> String {
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        return "job".into();
    }
    let slug = crate::git::slug(&name).replace('.', "-");
    let mut s = slug.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).to_string();
    s.truncate(26);
    let s = s.trim_end_matches(['-', '_']);
    let id_shaped = s.strip_prefix('t').is_some_and(|r| {
        r.starts_with(|c: char| ('1'..='9').contains(&c)) && r.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if id_shaped {
        format!("{s}-job")
    } else {
        s.into()
    }
}

fn unique(wanted: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(wanted) {
        return wanted.into();
    }
    (2..).map(|n| format!("{wanted}-{n}")).find(|n| !taken.contains(n)).expect("some number is free")
}

/// Names in use: live terminals' names, past pool jobs hc still lists, and
/// jobs that still hold a tree anywhere.
fn taken_names(world: &World, claim: &Slot) -> HashSet<String> {
    let mut taken = HashSet::new();
    let mut remember = |t: &Value| {
        if let Some(n) = t["name"].as_str().filter(|_| pool::is_live(t)) {
            taken.insert(n.to_string());
        }
        if let Some(j) = pool::label(t, JOB) {
            taken.insert(j.to_string());
        }
    };
    for t in &world.terminals {
        remember(t);
    }
    // hc can still remember a job on a sleeping computer. A stale record
    // may protect its name, never establish availability or permit cleanup.
    if unconfirmed(world).is_some() {
        if let Some(Ok(cached)) = Hc::probe(Duration::from_millis(350), |hc| hc.call("events.subscribe", json!({}))) {
            for t in cached["terminals"].as_array().into_iter().flatten() {
                let host = t["address"].as_str().and_then(|a| world.machine_of(a));
                if host.is_some_and(|m| !m.reachable()) {
                    remember(t);
                }
            }
        }
    }
    std::thread::scope(|s| {
        let lines: Vec<_> = world
            .machines
            .iter()
            .filter(|m| m.reachable())
            .map(|m| s.spawn(move || claim.metadata(|hc| sync::leases(hc, m))))
            .collect();
        for line in lines {
            if let Ok(Ok((doc, _))) = line.join() {
                taken.extend(doc.trees.values().flat_map(|s| s.values()).flatten().map(|l| l.job.trim_start_matches('-').to_string()));
            }
        }
    });
    taken
}

/// A job as found: its machine, its terminal if hc still has it, its tree if
/// it still holds one.
pub struct JobRef {
    pub job: String,
    pub machine: usize,
    pub terminal: Option<Value>,
    pub tree: Option<TreeRef>,
    /// It had a tree and gave it back (rm, gc): maybe another job's now.
    pub gave_back: bool,
}

pub struct TreeRef {
    pub key: String,
    pub slot: u32,
    pub base: String,
    pub lease: Lease,
}

impl JobRef {
    pub fn address(&self) -> Option<&str> {
        self.terminal.as_ref().and_then(|t| t["address"].as_str())
    }

    /// Its tree, or why there is none.
    pub fn tree(&self) -> Result<&TreeRef> {
        match (&self.tree, self.gave_back) {
            (Some(tree), _) => Ok(tree),
            (None, true) => Err(Error::new(format!("{} gave its work tree back already (herdr-pool rm or gc)", self.job))),
            (None, false) => Err(Error::new(format!("{} ran without a work tree", self.job))),
        }
    }
}

/// The terminal `local` on `m`, if it is still `job`'s (hc reuses ids).
fn terminal_of(m: &pool::Machine, lease: &Lease) -> Result<Option<Value>> {
    let Some(local) = &lease.terminal else { return Ok(None) };
    sync::bounded(|hc| match hc.terminal_at(&pool::address_on(m, local)) {
        Ok(t) => Ok(pool::belongs(&t, &lease.job).then_some(t)),
        Err(e) if e.kind == "not_found" => Ok(None),
        Err(e) => Err(e.into()),
    })
}

/// A timeout gives us no evidence that a name is unused or a terminal
/// has gone. This stays true if hc has already begun reconnecting. A
/// fully qualified address still identifies a healthy target.
fn unconfirmed(world: &World) -> Option<&str> {
    world.machines.iter().find(|m| !m.reachable()).map(|m| m.name.as_str())
}

/// A link can stop answering after discovery. Check the remaining hosts
/// in parallel and keep read failures distinct from empty documents.
fn lease_documents(world: &World, skip: Option<usize>) -> Vec<(usize, Result<sync::Doc>)> {
    std::thread::scope(|s| {
        let readers: Vec<_> = world.machines.iter().enumerate()
            .filter(|(i, m)| Some(*i) != skip && m.reachable())
            .map(|(i, m)| (i, s.spawn(move || sync::bounded(|hc| sync::leases(hc, m).map(|(doc, _)| doc)))))
            .collect();
        readers.into_iter().map(|(i, reader)| {
            (i, reader.join().unwrap_or_else(|_| Err(Error::new("could not check jobs"))))
        }).collect()
    })
}

/// Finds `name` (a job name or a terminal address) on any machine.
pub fn find(hc: &mut Hc, world: &World, name: &str) -> Result<JobRef> {
    let ours = |t: &&Value| pool::label(t, JOB).is_some() && pool::label(t, PROBE_LABEL).is_none();
    let by_address = world.terminals.iter().filter(ours).find(|t| t["address"] == name);
    let by_job = || {
        let mut all: Vec<&Value> = world.terminals.iter().filter(ours).filter(|t| pool::label(t, JOB) == Some(name)).collect();
        all.sort_by_key(|t| (pool::is_live(t), t["created_ms"].as_u64().unwrap_or(0)));
        all.last().copied()
    };
    if let Some(t) = by_address.or_else(by_job) {
        let job = pool::label(t, JOB).unwrap_or(name).to_string();
        let address = t["address"].as_str().unwrap_or_default();
        let host = pool::split_address(address).0;
        let machine = world.machines.iter().position(|m| m.name == host).ok_or("unknown terminal host")?;
        let labelled = pool::label(t, TREE).and_then(|v| v.rsplit_once('/')).and_then(|(key, slot)| Some((key.to_string(), slot.parse().ok()?)));
        let mut tree = None;
        if let Some((key, slot)) = &labelled {
            // Only while the job holds it: a tree given back may be another job's now.
            let (doc, _) = sync::leases(hc, &world.machines[machine])?;
            tree = doc.held(key, *slot).filter(|l| l.job == job).map(|l| TreeRef {
                key: key.clone(),
                slot: *slot,
                base: l.base.clone(),
                lease: l.clone(),
            });
        }
        let gave_back = labelled.is_some() && tree.is_none();
        return Ok(JobRef { job, machine, terminal: Some(t.clone()), tree, gave_back });
    }
    let mut missing = unconfirmed(world);
    for (i, result) in lease_documents(world, None) {
        let m = &world.machines[i];
        let Ok(doc) = result else {
            missing = Some(&m.name);
            continue;
        };
        for (key, slots) in &doc.trees {
            for (slot, lease) in slots {
                if let Some(l) = lease.as_ref().filter(|l| l.job == name) {
                    // hc's list leaves out a machine that answers slowly: ask it.
                    let terminal = terminal_of(m, l)?;
                    let tree = TreeRef { key: key.clone(), slot: slot.parse().unwrap_or(0), base: l.base.clone(), lease: l.clone() };
                    return Ok(JobRef { job: name.into(), machine: i, terminal, tree: Some(tree), gave_back: false });
                }
            }
        }
    }
    if let Some(host) = missing {
        fail!("cannot rule out {name:?} on {host}. Check its connection and herdr-pool ls --all before retrying");
    }
    Err(Error::new(format!("no job {name:?} (herdr-pool ls lists them)")))
}

pub fn ls(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["all", "json"], &[], false)?;
    if a.flag("help") {
        println!("herdr-pool ls [--all] [--json]: pool jobs on every machine (--all: finished ones too)");
        return Ok(0);
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let mut held: Vec<(usize, String, String, Lease)> = Vec::new();
    let mut missing = world.machines.iter().filter(|m| !m.reachable()).map(|m| m.name.as_str()).collect::<Vec<_>>();
    for (i, result) in lease_documents(&world, None) {
        let Ok(doc) = result else {
            missing.push(&world.machines[i].name);
            continue;
        };
        for (key, slots) in doc.trees {
            for (slot, lease) in slots {
                if let Some(l) = lease.filter(|l| l.kind != "cleanup") {
                    held.push((i, key.clone(), slot, l));
                }
            }
        }
    }
    if !missing.is_empty() {
        eprintln!("herdr-pool: could not check all jobs on {}. Only confirmed jobs are shown.", missing.join(", "));
    }
    let mut rows = vec![["JOB", "ADDRESS", "MACHINE", "KIND", "STATE", "AGE", "TREE"].map(String::from).to_vec()];
    let mut json_rows = Vec::new();
    let (mut shown, mut shown_jobs) = (HashSet::new(), HashSet::new());
    for t in world.terminals.iter().filter(|t| pool::label(t, JOB).is_some() && pool::label(t, PROBE_LABEL).is_none()) {
        let job = pool::label(t, JOB).unwrap_or_default();
        let machine = world.machine_of(t["address"].as_str().unwrap_or_default()).map(|m| m.name.as_str()).unwrap_or("?");
        let lease = held.iter().find(|(i, _, _, l)| world.machines[*i].name == machine && l.job == job).map(|h| &h.3);
        if !pool::is_live(t) && lease.is_none() && !a.flag("all") {
            continue;
        }
        shown.insert(t["address"].as_str().unwrap_or_default().to_string());
        shown_jobs.insert((machine.to_string(), job.to_string()));
        let (row, json) = terminal_row(&world, t, lease);
        rows.push(row);
        json_rows.push(json);
    }
    // Trees whose job hc didn't list: a test lane between shards, a job
    // still being set up, one on a machine that answered too slowly, or
    // one whose terminal is gone while its tree still holds work.
    for (i, key, slot, l) in &held {
        let m = &world.machines[*i];
        let address = l.terminal.as_ref().map(|t| pool::address_on(m, t));
        if shown_jobs.contains(&(m.name.clone(), l.job.clone())) || address.is_some_and(|a| shown.contains(&a)) {
            continue;
        }
        let state = match terminal_of(m, l) {
            Ok(Some(t)) => {
                let (row, json) = terminal_row(&world, &t, Some(l));
                rows.push(row);
                json_rows.push(json);
                continue;
            }
            Ok(None) if l.terminal.is_some() => "gone",
            Ok(None) if now_ms().saturating_sub(l.since) < 3_600_000 => "starting",
            _ => "unconfirmed",
        };
        let tree = describe_tree(Some(&format!("{key}/{slot}")), Some(&l.base), Some(l));
        json_rows.push(json!({"job": l.job, "address": null, "machine": m.name, "kind": l.terminal_kind(), "state": state, "tree": tree}));
        rows.push(vec![l.job.clone(), "-".into(), m.name.clone(), l.terminal_kind().into(), state.into(), out::ago(l.since), tree]);
    }
    if a.flag("json") {
        println!("{}", Value::Array(json_rows));
    } else if rows.len() == 1 && !missing.is_empty() {
        println!("no jobs confirmed on responding computers");
    } else if ui::pretty() {
        ls_pretty(&json_rows, &rows, a.flag("all"));
    } else if rows.len() == 1 {
        println!("no pool jobs{}", if a.flag("all") { "" } else { " running (--all for finished ones)" });
    } else {
        print!("{}", out::table(&rows));
    }
    Ok(0)
}

/// A job's state as a glyph and a colour: at work, waiting on you, done well, failed.
fn state_mark(state: &str) -> (String, String) {
    let g = ui::g();
    match state {
        "working" | "running" | "starting" => (ui::accent(g.dot), ui::accent(state)),
        "blocked" => (ui::warn(g.warn), ui::warn("blocked: needs you")),
        "idle" | "done" => (ui::good(g.dot), ui::good(state)),
        "exited" => (ui::good(g.ok), ui::good("exited")),
        "gone" => (ui::dim(g.ring), ui::dim("gone")),
        s if s.starts_with("exit ") || s.starts_with("signal") => (ui::bad(g.bad), ui::bad(s)),
        s => (ui::dim(g.ring), ui::dim(s)),
    }
}

fn ls_pretty(json_rows: &[Value], rows: &[Vec<String>], all: bool) {
    if json_rows.is_empty() {
        let more = if all { String::new() } else { ui::dim(" (--all shows finished ones)") };
        println!("{} No pool jobs running{more}", ui::dim(ui::g().ring));
        println!("  {} {}", ui::accent(ui::g().arrow), ui::dim("herdr-pool run claude \"<task>\""));
        return;
    }
    let mut t = ui::Table { flex: Some(5), ..ui::Table::default() };
    t.rows.push(["", "JOB", "MACHINE", "STATE", "AGE", "TREE", "ADDRESS"].map(ui::dim).to_vec());
    for (j, row) in json_rows.iter().zip(rows.iter().skip(1)) {
        let state = j["state"].as_str().unwrap_or_default();
        let (glyph, word) = state_mark(state);
        let kind = j["kind"].as_str().unwrap_or_default();
        let job = match kind {
            "agent" => ui::bold(j["job"].as_str().unwrap_or_default()),
            _ => j["job"].as_str().unwrap_or_default().to_string(),
        };
        let tree = j["tree"].as_str().unwrap_or("-");
        t.rows.push(vec![glyph, job, row[2].clone(), word, ui::dim(&row[5]), ui::dim(tree), ui::dim(&row[1])]);
    }
    t.print();
    let live = json_rows.iter().filter(|j| matches!(j["state"].as_str(), Some("working" | "running" | "starting" | "blocked" | "idle"))).count();
    println!(
        "{}",
        ui::dim(format!(
            "  {live} live {} hc attach <address> to watch {} herdr-pool pull <job> for changes",
            ui::g().sep,
            ui::g().sep
        ))
    );
}

fn terminal_row(world: &World, t: &Value, lease: Option<&Lease>) -> (Vec<String>, Value) {
    let job = pool::label(t, JOB).unwrap_or_default();
    let address = t["address"].as_str().unwrap_or_default();
    let machine = world.machine_of(address).map(|m| m.name.clone()).unwrap_or_else(|| "?".into());
    // A finished job without a lease gave its tree back: it isn't its tree now.
    let tree = match lease.is_none() && !pool::is_live(t) {
        true => "-".into(),
        false => describe_tree(pool::label(t, TREE), pool::label(t, BASE), lease),
    };
    let (kind, word) = (pool::label(t, KIND).unwrap_or("?"), pool::word(t));
    let json = json!({"job": job, "address": address, "machine": machine, "kind": kind, "state": word, "tree": tree});
    let age = out::ago(t["created_ms"].as_u64().unwrap_or(0));
    (vec![job.into(), address.into(), machine, kind.into(), word, age, tree], json)
}

fn describe_tree(tree: Option<&str>, base: Option<&str>, lease: Option<&Lease>) -> String {
    let Some(tree) = tree else { return "-".into() };
    let mut s = tree.replacen('/', "#", 1);
    if let Some(base) = base.filter(|b| !b.is_empty()) {
        s += &format!(" @{}", out::short(base));
    }
    if lease.is_some_and(|l| l.pulled.is_some()) {
        s += " pulled";
    }
    s
}

pub fn wait(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["any", "json"], &["timeout", "tail"], false)?;
    if a.flag("help") {
        println!(
            "herdr-pool wait [job...] [--any] [--timeout S] [--tail N]\n\nWaits until the jobs stop working (agents: their turn ends; commands: they exit).\nNo jobs: every live pool job that is not a test shard. Inside an hc terminal,\n`hc wait --children any` does this for your own children."
        );
        return Ok(0);
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let mut targets: Vec<(String, String)> = Vec::new();
    if a.rest.is_empty() {
        if let Some(host) = unconfirmed(&world) {
            fail!("{host} did not answer. Name a job or terminal address to wait on a responding computer.");
        }
        for t in world.terminals.iter().filter(|t| pool::is_live(t) && pool::label(t, JOB).is_some()) {
            if pool::label(t, KIND) != Some("shard") && pool::label(t, PROBE_LABEL).is_none() {
                targets.push((pool::label(t, JOB).unwrap_or_default().into(), t["address"].as_str().unwrap_or_default().into()));
            }
        }
        if targets.is_empty() {
            println!("no live pool jobs");
            return Ok(0);
        }
    }
    for name in &a.rest {
        let j = find(&mut hc, &world, name)?;
        let Some(address) = j.address() else { fail!("{name} has no terminal any more") };
        targets.push((j.job.clone(), address.to_string()));
    }
    let timeout = a.num::<f64>("timeout")?;
    let deadline = timeout.map(|s| Instant::now() + Duration::from_secs_f64(s));
    let (tx, rx) = std::sync::mpsc::channel();
    for (job, address) in targets.clone() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((job, address.clone(), wait_one(&address, deadline)));
        });
    }
    drop(tx);
    let tail = a.num::<usize>("tail")?.unwrap_or(0);
    let pretty = ui::pretty() && !a.flag("json");
    // Who is still being waited for, for the board.
    let pending = std::sync::Arc::new(std::sync::Mutex::new(targets.clone()));
    let began = Instant::now();
    // The jobs still waited for, live, under how long it has been.
    let waiting = || {
        let pending = pending.clone();
        ui::board(move |frame| {
            let left = pending.lock().map(|p| p.clone()).unwrap_or_default();
            let mut lines = vec![ui::dim(format!("  waiting for {} {}", count(left.len(), "job"), ui::secs(began.elapsed().as_millis() as u64)))];
            lines.extend(left.iter().map(|(job, address)| format!("  {} {}  {}", ui::accent(frame), job, ui::dim(address))));
            lines
        })
    };
    let mut board = match pretty {
        true => waiting(),
        false => ui::board(|_| Vec::new()),
    };
    let mut results = Vec::new();
    for (job, address, r) in rx.iter() {
        let r = r.unwrap_or_else(|e| json!({"reason": "error", "error": e.msg}));
        if let Ok(mut p) = pending.lock() {
            p.retain(|(_, a)| *a != address);
        }
        let mut line = format!("{job}  {address}  {}", describe_wait(&r));
        let mut text = String::new();
        if tail > 0 && r["reason"] != "message" {
            if let Ok(read) = hc.call("terminal.read", json!({"terminal": address, "lines": tail})) {
                text = out::tail(read["text"].as_str().unwrap_or_default(), tail);
                line += &format!("\n{text}");
            }
        }
        let stop = a.flag("any") || r["reason"] == "message";
        results.push(json!({"job": job, "address": address, "wait": r}));
        if pretty {
            board.close();
            let (glyph, _) = state_mark(&wait_state(&r));
            println!("{glyph} {}  {}  {}", ui::bold(&job), describe_wait(&r), ui::dim(&address));
            for l in text.lines() {
                println!("  {} {}", ui::dim(ui::g().pipe), ui::fit(l, ui::columns().saturating_sub(5)));
            }
            if !stop && !pending.lock().map(|p| p.is_empty()).unwrap_or(true) {
                board = waiting();
            }
        } else if !a.flag("json") {
            println!("{line}");
        }
        if stop {
            break;
        }
    }
    board.close();
    if a.flag("json") {
        println!("{}", Value::Array(results));
    }
    Ok(0)
}

/// Waits on one terminal in check-ins of at most ten minutes, until it stops
/// working, a message for us arrives, or the deadline passes.
fn wait_one(address: &str, deadline: Option<Instant>) -> Result<Value> {
    let mut hc = Hc::connect()?;
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs_f64());
        let mut p = json!({"terminal": address, "timeout": left.unwrap_or(600.0).clamp(1.0, 600.0)});
        if let Some(caller) = hc::caller() {
            p["caller"] = caller.into();
        }
        let r = hc.call("terminal.wait", p)?;
        let timed_out = r["ended"] == false && r["reason"] == "timeout";
        if !timed_out || deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(r);
        }
    }
}

/// A wait's end as a job state word, for its glyph.
fn wait_state(r: &Value) -> String {
    match r["reason"].as_str().unwrap_or_default() {
        "exit" => match r["exit_code"].as_i64() {
            Some(0) => "exited".into(),
            Some(c) => format!("exit {c}"),
            None => "signal".into(),
        },
        "timeout" => "working".into(),
        "error" => "exit ?".into(),
        _ => r["status"].as_str().unwrap_or("idle").into(),
    }
}

fn describe_wait(r: &Value) -> String {
    match r["reason"].as_str().unwrap_or_default() {
        "exit" => match (r["exit_code"].as_i64(), r["signal"].as_i64()) {
            (Some(0), _) => "exited (0)".into(),
            (Some(c), _) => format!("exited ({c})"),
            (None, Some(s)) => format!("killed (signal {s})"),
            _ => "ended".into(),
        },
        "timeout" => format!("still {} (timeout)", r["status"].as_str().unwrap_or("working")),
        "message" => format!("stopped waiting: a message from {} is in your input", r["from"].as_str().unwrap_or("someone")),
        "error" => format!("error: {}", r["error"].as_str().unwrap_or_default()),
        _ => r["status"].as_str().unwrap_or("stopped").into(),
    }
}

pub fn pull(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["apply", "force"], &["branch"], false)?;
    if a.flag("help") || a.rest.len() != 1 {
        println!(
            "herdr-pool pull <job> [--apply] [--branch NAME] [--force]\n\nBrings the job's work (commits and uncommitted changes) back as branch\npool/<job>. --apply also applies it to your work tree. --force moves an\nexisting branch that has diverged."
        );
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let repo = Repo::find(&std::env::current_dir()?).ok_or("run pull inside the job's repository")?;
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let j = find(&mut hc, &world, &a.rest[0])?;
    let tree = j.tree()?;
    // A concurrent pull would replace and delete exec's result bundle.
    if let Some(reason) = tree.lease.collection_hold(&world.me.id) {
        fail!("Kept {}. {reason}", j.job);
    }
    if tree.key != repo.key {
        fail!("{} worked on {}, not this repository ({})", j.job, tree.key, repo.key);
    }
    let base = repo.pinned(&j.job).unwrap_or_else(|| tree.base.clone());
    if repo.have(std::slice::from_ref(&base))?.is_empty() {
        fail!("the snapshot {} isn't in this repository any more", out::short(&base));
    }
    let m = &world.machines[j.machine];
    let branch = a.value("branch").map(String::from).unwrap_or_else(|| format!("pool/{}", j.job));
    let env = pool::env_for(&mut hc, m);
    let dst = format!("refs/heads/{branch}");
    let outcome = sync::bring_back(&mut hc, m, Some(&repo), &tree.key, tree.slot, &j.job, &base, &dst, a.flag("force"), &env);
    let res = match outcome.map_err(|e| e.context("bringing the work back"))? {
        Outcome::Same | Outcome::Changed(_) => {
            let state = j.terminal.as_ref().map(pool::word).unwrap_or_else(|| "gone".into());
            match ui::pretty() {
                true => println!("{} {} has no changes yet  {}", ui::dim(ui::g().ring), ui::bold(&j.job), ui::dim(format!("still {state}"))),
                false => println!("{}: no changes yet (still {state})", j.job),
            }
            return Ok(0);
        }
        Outcome::Fetched(res) => res,
    };
    let _ = sync::update(&mut hc, m, &tree.key, tree.slot, &tree.lease, |l| l.pulled = Some(res.clone()));
    let summary = repo.summary(&base, &res);
    if !ui::pretty() {
        println!("{branch}  {summary}  (from {}, base {})", m.name, out::short(&base));
        match a.flag("apply") {
            true => println!("{}", repo.apply(&base, &res)?),
            false => println!("next: git diff {}..{branch}  ·  herdr-pool pull {} --apply", out::short(&base), j.job),
        }
        return Ok(0);
    }
    let g = ui::g();
    println!("{} {} {} {}  {}", ui::good(g.ok), ui::bold(&j.job), ui::dim(g.arrow), ui::bold(&branch), ui::dim(format!("from {}, base {}", m.name, out::short(&base))));
    println!("  {}", summary);
    if a.flag("apply") {
        let applied = repo.apply(&base, &res)?;
        println!("{} {applied}", ui::good(g.ok));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent("git diff"), ui::dim(format!("then herdr-pool rm {}", j.job)));
    } else {
        println!("  {} {}", ui::accent(g.arrow), ui::accent(format!("git diff {}..{branch}", out::short(&base))));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent(format!("herdr-pool pull {} --apply", j.job)), ui::dim("into your work tree"));
    }
    Ok(0)
}

pub fn diff(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["stat"], &["lines"], false)?;
    if a.flag("help") || a.rest.len() != 1 {
        println!("herdr-pool diff <job> [--stat] [--lines N]: the job's changes so far, committed or not");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let j = find(&mut hc, &world, &a.rest[0])?;
    let tree = j.tree()?;
    let m = &world.machines[j.machine];
    let env = pool::env_for(&mut hc, m);
    let (text, cut) = sync::diff(&mut hc, m, &tree.key, tree.slot, &tree.base, a.flag("stat"), &env)?;
    if text.trim().is_empty() {
        match ui::pretty() {
            true => println!("{} {} has no changes", ui::dim(ui::g().ring), ui::bold(&j.job)),
            false => println!("{}: no changes", j.job),
        }
    } else {
        let shown = out::head(&text, a.num("lines")?.unwrap_or(400));
        match ui::pretty() {
            true => shown.lines().for_each(|l| println!("{}", colour_diff(l))),
            false => println!("{shown}"),
        }
        if cut {
            println!("[the diff goes on past 8 MB; herdr-pool pull {} brings all of it]", j.job);
        }
    }
    Ok(0)
}

fn colour_diff(line: &str) -> String {
    match line {
        l if l.starts_with("+++") || l.starts_with("---") || l.starts_with("diff ") || l.starts_with("index ") => ui::bold(l),
        l if l.starts_with('+') => ui::good(l),
        l if l.starts_with('-') => ui::bad(l),
        l if l.starts_with("@@") => ui::accent(l),
        l => l.to_string(),
    }
}

pub fn cat(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &[], &[], false)?;
    if a.flag("help") || a.rest.len() != 2 {
        println!("herdr-pool cat <job> <path>: a file from the job's work tree (a report it wrote, a build output)");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let j = find(&mut hc, &world, &a.rest[0])?;
    let tree = j.tree()?;
    let m = &world.machines[j.machine];
    let env = pool::env_for(&mut hc, m);
    let bytes = sync::cat(&mut hc, m, &tree.key, tree.slot, &a.rest[1], &env)?;
    use std::io::Write;
    std::io::stdout().write_all(&bytes)?;
    Ok(0)
}

pub fn rm(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["force", "purge"], &[], false)?;
    if a.flag("help") || a.rest.is_empty() {
        println!(
            "herdr-pool rm <job...> [--force] [--purge]\n\nEnds the job and gives its tree back (kept warm for the next job; --purge\ndeletes it). Refuses while the tree has work you haven't pulled, unless --force.\nTo cancel a foreground command, use Ctrl-C where you started exec."
        );
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let here = Repo::find(&std::env::current_dir()?);
    let mut code = 0;
    for name in &a.rest {
        let s = ui::spin(format!("Removing {name}"));
        match remove(&mut hc, &world, here.as_ref(), name, a.flag("force"), a.flag("purge")) {
            Ok(msg) if ui::live() && ui::pretty() => s.ok(capitalised(&msg)),
            Ok(msg) => {
                s.clear();
                println!("{msg}");
            }
            Err(e) => {
                s.clear();
                match ui::live() {
                    true => ui::error(&e.msg),
                    false => eprintln!("herdr-pool: {e}"),
                }
                code = 1;
            }
        }
    }
    Ok(code)
}

fn remove(hc: &mut Hc, world: &World, here: Option<&Repo>, name: &str, force: bool, purge: bool) -> Result<String> {
    let j = find(hc, world, name)?;
    let m = &world.machines[j.machine];
    let terminals = removal_targets(world, &j, name)?;
    let Some(tree) = &j.tree else {
        end(hc, &terminals)?;
        return Ok(format!("removed {} ({})", j.job, m.name));
    };
    let lease = &tree.lease;
    if let Some(reason) = lease.collection_hold(&world.me.id) {
        fail!("Kept {} on {}. {reason}", j.job, m.name);
    }
    if starting(m, lease, j.terminal.as_ref()) {
        fail!(
            "{} on {} is still starting or unconfirmed. Cancel setup with Ctrl-C where you started it, or check herdr-pool ls --all.",
            j.job, m.name
        );
    }
    if let Some(t) = &j.terminal {
        if !lease.matches(t) || lease.terminal.as_ref().is_some_and(|id| pool::address_on(m, id) != t["address"]) {
            fail!("{} no longer matches its tree on {}. Check herdr-pool ls --all", j.job, m.name);
        }
    } else if let Some(id) = &lease.terminal {
        // A missing entry in terminal.list can mean an incomplete read.
        // Require an explicit not_found before releasing a detached tree.
        match hc.terminal_at(&pool::address_on(m, id)) {
            Err(e) if e.kind == "not_found" => {}
            _ => fail!("cannot confirm {}'s terminal is gone on {}. Check herdr-pool ls --all", j.job, m.name),
        }
    }
    let env = pool::env_for(hc, m);
    if !force {
        let state = sync::bring_back(hc, m, None, &tree.key, tree.slot, &j.job, &tree.base, "", false, &env)?;
        if let Outcome::Changed(res) = state {
            if tree.lease.pulled.as_deref() != Some(res.as_str()) {
                fail!("{} has work you haven't pulled: herdr-pool pull {} (or rm --force to drop it)", j.job, j.job);
            }
        }
    }
    // The tree is ours alone from here: no other rm or gc cleans it, and no
    // new job checks out into it until it is given back.
    let me = sync::cleaner(&tree.lease, &world.me.id);
    if !sync::swap(hc, m, &tree.key, tree.slot, Some(&tree.lease), Then::Held(&me))? {
        fail!("{}'s tree changed hands just now (another rm or gc?): herdr-pool ls", j.job);
    }
    if let Err(e) = end(hc, &terminals) {
        let _ = sync::swap(hc, m, &tree.key, tree.slot, Some(&me), Then::Held(&tree.lease));
        return Err(e);
    }
    sync::drop_tree(hc, m, &tree.key, tree.slot, &me, purge, &env)?;
    if let Some(repo) = here.filter(|r| r.key == tree.key) {
        repo.unpin(&j.job, &tree.lease.base);
    }
    Ok(format!("removed {} ({})", j.job, m.name))
}

/// An address always identifies just one terminal. Only a test run's
/// explicit run label groups multiple terminals under one name.
fn removal_targets(world: &World, j: &JobRef, name: &str) -> Result<Vec<Value>> {
    if j.address() == Some(name) {
        return Ok(j.terminal.iter().cloned().collect());
    }
    if let Some(host) = unconfirmed(world) {
        fail!("cannot check {name} on {host}. Use a terminal address from herdr-pool ls --all or wake {host}");
    }
    let mut matches: Vec<_> = world.terminals.iter()
        .filter(|t| pool::label(t, JOB) == Some(name) && pool::label(t, PROBE_LABEL).is_none())
        .cloned()
        .collect();
    if let Some(t) = j.terminal.as_ref().filter(|t| !matches.iter().any(|x| x["address"] == t["address"])) {
        matches.push(t.clone());
    }
    let shards = !matches.is_empty() && matches.iter().all(|t| pool::label(t, KIND) == Some("shard") && pool::label(t, RUN) == Some(name));
    if matches.len() > 1 && !shards {
        let addresses = matches.iter().filter_map(|t| t["address"].as_str()).collect::<Vec<_>>().join(", ");
        fail!("{name} matches several jobs. Choose an address from herdr-pool ls --all ({addresses})");
    }
    // A second job may have only a tree left, with no listed terminal.
    for (i, result) in lease_documents(world, j.tree.is_some().then_some(j.machine)) {
        let m = &world.machines[i];
        let doc = result.map_err(|e| e.context(&format!("cannot check {name} on {}. Use a terminal address", m.name)))?;
        if doc.trees.values().flat_map(|slots| slots.values()).flatten().any(|l| l.job == name) {
            fail!("{name} also holds a tree on {}. Choose a terminal address from herdr-pool ls --all", m.name);
        }
    }
    Ok(matches)
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Ends a job's terminals, then removes them.
fn end(hc: &mut Hc, terminals: &[Value]) -> Result<()> {
    for t in terminals.iter().filter(|t| pool::is_live(t)) {
        if !still_there(hc, t)? {
            continue;
        }
        match hc.call("terminal.kill", json!({"terminal": t["address"]})) {
            Ok(_) => {}
            Err(e) if e.kind == "not_found" => {}
            Err(e) => return Err(Error::from(e).context(&format!("ending {}", t["address"].as_str().unwrap_or("its terminal")))),
        }
    }
    for t in terminals {
        if still_there(hc, t)? {
            let _ = hc.call("terminal.rm", json!({"terminal": t["address"]}));
        }
    }
    Ok(())
}

/// hc can reuse a short address after removal. Never act on its new owner.
pub(crate) fn still_there(hc: &mut Hc, expected: &Value) -> Result<bool> {
    let address = expected["address"].as_str().ok_or("missing terminal address")?;
    let t = match hc.terminal_at(address) {
        Ok(t) => t,
        Err(e) if e.kind == "not_found" => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if t["created_ms"] != expected["created_ms"] || pool::label(&t, JOB) != pool::label(expected, JOB)
        || pool::label(&t, reservation::LABEL) != pool::label(expected, reservation::LABEL)
    {
        fail!("{address} now belongs to another job. Check herdr-pool ls --all");
    }
    Ok(true)
}

pub fn gc(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["force", "purge"], &[], false)?;
    if a.flag("help") {
        println!(
            "herdr-pool gc [--force] [--purge]\n\nGives back trees of jobs that ended and whose work is pulled or empty, and\nremoves finished pool terminals. --force also drops unpulled work; --purge\nalso deletes free trees (their dependencies with them) to free disk. The\nrepositories' mirrors stay: herdr-pool repos rm deletes those.\nEven with --force, results stay while exec may still be collecting them."
        );
        return Ok(0);
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let here = Repo::find(&std::env::current_dir()?);
    let (purge, force) = (a.flag("purge"), a.flag("force"));
    let s = ui::spin("Cleaning up finished work");
    let (mut freed, mut purged) = (0, 0);
    let (mut kept, mut unsure, mut keep) = (Vec::new(), Vec::new(), HashSet::new());
    let mut collecting = std::collections::BTreeMap::<_, Vec<_>>::new();
    let mut checked = HashSet::new();
    for m in world.machines.iter().filter(|m| m.reachable()) {
        let Ok((doc, _)) = sync::leases(&mut hc, m) else { continue };
        checked.insert(m.name.as_str());
        let env = pool::env_for(&mut hc, m);
        for (key, slots) in &doc.trees {
            for (slot, lease) in slots {
                let Ok(slot) = slot.parse::<u32>() else { continue };
                let Some(l) = lease else {
                    if purge && purge_free(&mut hc, &world, m, key, slot, &env) {
                        purged += 1;
                    }
                    continue;
                };
                let job = match give_back(&mut hc, &world, m, key, slot, l, force, purge, &env, here.as_ref()) {
                    GaveBack::Freed(_) => {
                        freed += 1;
                        continue;
                    }
                    GaveBack::Busy(job) => job,
                    GaveBack::Protected(job, reason) => {
                        collecting.entry(reason).or_default().push(format!("{job} ({})", m.name));
                        job
                    }
                    GaveBack::Kept(job) => {
                        kept.push(format!("{job} ({})", m.name));
                        job
                    }
                    GaveBack::Unsure(job, why) => {
                        unsure.push(format!("{job} ({}): {why}", m.name));
                        job
                    }
                };
                // A just-finished shard still belongs to the lane reading
                // its result. Its terminal carries the shared run name.
                let name = match (l.kind.as_str(), job.rsplit_once("-lane")) {
                    ("shard", Some((run, _))) => run.to_string(),
                    _ => job,
                };
                keep.insert((m.name.as_str(), name));
            }
        }
    }
    let mut removed = 0;
    for t in world.terminals.iter().filter(|t| !pool::is_live(t)) {
        let probe = pool::label(t, PROBE_LABEL).is_some();
        let host = pool::split_address(t["address"].as_str().unwrap_or_default()).0;
        if !checked.contains(host) || !probe && pool::label(t, JOB).is_none_or(|j| keep.contains(&(host, j.to_string()))) {
            continue;
        }
        if matches!(still_there(&mut hc, t), Ok(true)) && hc.call("terminal.rm", json!({"terminal": t["address"]})).is_ok() {
            removed += 1;
        }
    }
    let mut msg = format!("gave back {freed} tree(s), removed {removed} finished terminal(s)");
    if purged > 0 {
        msg += &format!(", deleted {purged} free tree(s)");
    }
    let hold = || {
        for (reason, jobs) in &collecting {
            let label = if ui::pretty() { ui::warn("Kept") } else { "kept".into() };
            println!("{label} {}\n{reason}", jobs.join(", "));
        }
    };
    if !ui::pretty() {
        s.clear();
        println!("{msg}");
        hold();
        if !kept.is_empty() {
            println!("kept, with unpulled work: {} (herdr-pool pull <job>, or gc --force)", kept.join(", "));
        }
        if !unsure.is_empty() {
            println!("kept, couldn't look for unpulled work: {} (gc --force drops them)", unsure.join("; "));
        }
        return Ok(0);
    }
    s.clear();
    let g = ui::g();
    let mut parts = vec![format!("gave back {}", count(freed, "tree")), format!("removed {}", count(removed, "finished terminal"))];
    if purged > 0 {
        parts.push(format!("deleted {}", count(purged, "free tree")));
    }
    println!("{} {}", ui::good(g.ok), capitalised(&parts.join(&format!(" {} ", g.sep))));
    hold();
    if !kept.is_empty() {
        println!("{} Kept, with work you haven't pulled: {}", ui::warn(g.warn), kept.join(", "));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent("herdr-pool pull <job>"), ui::dim("or gc --force to drop it"));
    }
    if !unsure.is_empty() {
        println!("{} Kept, couldn't look for unpulled work: {}", ui::warn(g.warn), unsure.join("; "));
        println!("  {} {}", ui::accent(g.arrow), ui::dim("gc --force drops them"));
    }
    Ok(0)
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The launcher owns the tree until it records a terminal. No time
/// estimate or --force can turn that into a free checkout. A finished,
/// matching terminal also proves dispatch after a lost acknowledgement.
fn starting(m: &pool::Machine, l: &Lease, terminal: Option<&Value>) -> bool {
    if l.kind == "shard" && l.claim.as_deref().is_some_and(|id| reservation::held(m, id).unwrap_or(true)) {
        return true;
    }
    l.terminal.is_none() && !terminal.is_some_and(|t| t["state"] == "finished" && l.matches(t))
}

/// Whether the job holding a lease may still be at work.
fn active(hc: &mut Hc, world: &World, m: &pool::Machine, l: &Lease) -> bool {
    if l.kind == "cleanup" {
        return now_ms().saturating_sub(l.since) < 3_600_000;
    }
    let confirmed = world.terminals.iter()
        .filter(|t| pool::split_address(t["address"].as_str().unwrap_or_default()).0 == m.name && l.matches(t))
        .max_by_key(|t| pool::is_live(t));
    if confirmed.is_some_and(pool::is_live) {
        return true;
    }
    if starting(m, l, confirmed) {
        return true;
    }
    match &l.terminal {
        Some(t) => match hc.terminal_at(&pool::address_on(m, t)) {
            Ok(t) => pool::belongs(&t, &l.job) && (t["state"] != "finished" || !l.matches(&t)),
            Err(e) => e.kind != "not_found",
        },
        None => false, // a confirmed finished terminal above
    }
}

/// What became of a tree a job held (gc, repos rm), and that job's name.
pub enum GaveBack {
    /// The job ended and none of its work is lost (or --force): the tree
    /// is free again, or deleted with `purge`.
    Freed(String),
    /// The job still runs, or someone else is cleaning its tree up.
    Busy(String),
    /// Delivery or cleanup could not be verified. Force cannot override it.
    Protected(String, String),
    /// The job ended with work you haven't pulled.
    Kept(String),
    /// The job ended; whether you pulled its work couldn't be told.
    Unsure(String, String),
}

/// Gives back the tree `l` holds, when its job ended and its work was
/// pulled or is empty, or with `force`.
#[allow(clippy::too_many_arguments)]
pub fn give_back(
    hc: &mut Hc,
    world: &World,
    m: &pool::Machine,
    key: &str,
    slot: u32,
    l: &Lease,
    force: bool,
    purge: bool,
    env: &hc::Env,
    here: Option<&Repo>,
) -> GaveBack {
    // What it held for: a cleanup that never finished cleans up its job.
    let job = match l.kind.as_str() {
        "cleanup" => l.job.strip_prefix('-').unwrap_or_default(),
        _ => l.job.as_str(),
    }
    .to_string();
    if let Some(reason) = l.collection_hold(&world.me.id) {
        return GaveBack::Protected(job, reason);
    }
    if active(hc, world, m, l) {
        return GaveBack::Busy(job);
    }
    if l.kind != "shard" && l.kind != "cleanup" && !force {
        match sync::bring_back(hc, m, None, key, slot, &job, &l.base, "", false, env) {
            Ok(Outcome::Same) => {}
            Ok(Outcome::Changed(res)) if l.pulled.as_deref() == Some(res.as_str()) => {}
            Ok(_) => return GaveBack::Kept(job),
            Err(e) => return GaveBack::Unsure(job, e.msg),
        }
    }
    let me = sync::cleaner(l, &world.me.id);
    if !matches!(sync::swap(hc, m, key, slot, Some(l), Then::Held(&me)), Ok(true)) {
        return GaveBack::Busy(job); // someone else is at it
    }
    if let Err(e) = sync::drop_tree(hc, m, key, slot, &me, purge, env) {
        return GaveBack::Protected(job, e.msg);
    }
    if let Some(repo) = here.filter(|r| r.key == key) {
        repo.unpin(&job, &l.base);
    }
    GaveBack::Freed(job)
}

/// Deletes a free tree, holding its slot meanwhile so nobody checks out
/// into a tree on its way out.
fn purge_free(hc: &mut Hc, world: &World, m: &pool::Machine, key: &str, slot: u32, env: &hc::Env) -> bool {
    let free = Lease {
        job: String::new(), kind: String::new(), terminal: None, base: String::new(),
        since: 0, by: String::new(), claim: None, collector: None, pulled: None,
    };
    let me = sync::cleaner(&free, &world.me.id); // job `-`: no job's refs to drop
    if !matches!(sync::swap(hc, m, key, slot, None, Then::Held(&me)), Ok(true)) {
        return false;
    }
    if let Err(e) = sync::drop_tree(hc, m, key, slot, &me, true, env) {
        eprintln!("herdr-pool: {} {key}/{slot}: {e}", m.name);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn names_come_from_the_task() {
        assert_eq!(job_name(&s(&["claude", "Fix the failing test in x.rs"])), "fix-the-failing");
        assert_eq!(job_name(&s(&["claude", "--model", "opus", "Review: auth.ts"])), "review-auth-ts");
        assert_eq!(job_name(&s(&["/usr/bin/cargo"])), "cargo");
        let taken: HashSet<String> = ["a".into(), "a-2".into()].into();
        assert_eq!(unique("a", &taken), "a-3");
        assert_eq!(git_safe("Weird Name!!".into()), "weird-name");
        // Names hc would refuse: shaped like an id, or not starting with a letter or digit.
        assert_eq!(git_safe("T2".into()), "t2-job");
        assert_eq!(git_safe("_x".into()), "x");
        assert_eq!(git_safe("!!".into()), "job");
        assert_eq!(job_name(&s(&["claude", "t42"])), "t42-job");
    }

    #[test]
    fn the_task_is_the_last_word_that_is_not_a_flag() {
        assert_eq!(task_at(&s(&["claude", "Fix it", "--verbose"])), Some(1));
        assert_eq!(task_at(&s(&["claude", "--model", "opus", "Fix it"])), Some(3));
        assert_eq!(task_at(&s(&["claude", "Fix it", "--effort", "high"])), Some(1));
        assert_eq!(task_at(&s(&["claude", "--effort", "high"])), None);
        assert_eq!(task_at(&s(&["claude", "Review", "--setting-sources", "user"])), Some(1));
        for flag in ["--ask-for-approval", "-a"] {
            assert_eq!(task_at(&s(&["codex", "Review", flag, "on-request"])), Some(1));
            assert_eq!(task_at(&s(&["codex", flag, "on-request"])), None);
        }
        assert_eq!(task_at(&s(&["claude"])), None);
        assert_eq!(task_at(&s(&["claude", "--continue"])), None);
        assert_eq!(task_at(&s(&["codex", "--model", "fast"])), None);
        assert_eq!(task_at(&s(&["codex", "--no-daemon", "exec", "-"])), None);
        assert_eq!(task_at(&s(&["codex", "exec", "Fix it"])), Some(2));
        assert_eq!(task_at(&s(&["codex", "resume", "some-session"])), None);
        assert_eq!(task_at(&s(&["codex", "resume", "--last"])), None);
        assert_eq!(task_at(&s(&["claude", "-c", "Fix it"])), Some(2));
        assert_eq!(task_at(&s(&["pi", "  "])), None);
    }

    #[test]
    fn saved_setup_is_only_for_this_plain_launcher() {
        let mut m = pool::Machine { on: Some("studio".into()), ..Default::default() };
        m.conf.allow_provider_agents.push("codex".into());
        let plain = s(&["codex", "Review"]);
        assert!(SetupPlan::saved(&m, &plain, false) == SetupPlan::Agent);
        m.conf.worker_setup_agents.push("codex".into());
        assert!(SetupPlan::saved(&m, &plain, false) == SetupPlan::Worker);
        assert!(SetupPlan::saved(&m, &plain, true) == SetupPlan::Agent);
        for other in [
            s(&["claude", "Review"]),
            s(&["/opt/bin/codex", "Review"]),
            s(&["codex", "--profile", "other", "Review"]),
            s(&["codex", "--sandbox", "workspace-write", "Review"]),
            s(&["codex", "--ask-for-approval", "on-request", "Review"]),
            s(&["codex", "--config", "model=other", "Review"]),
            s(&["codex", "exec"]),
            s(&["codex", "exec", "Review"]),
        ] {
            assert!(SetupPlan::saved(&m, &other, false) == SetupPlan::Agent);
        }
        m.conf.worker_setup_agents.push("claude".into());
        assert!(SetupPlan::saved(&m, &s(&["claude", "Review"]), false) == SetupPlan::Worker);
        assert!(SetupPlan::saved(&m, &s(&["claude", "-p"]), false) == SetupPlan::Agent);
        assert!(SetupPlan::saved(&m, &s(&["claude", "-p", "Review"]), false) == SetupPlan::Agent);
    }

    #[test]
    fn the_footer_says_where_and_how_to_report() {
        let snap = Snap { sha: "1234567890".into(), dirty: true };
        let f = footer("fix", "studio", Some(&snap), Some("laptop/t5"), Some("mini"), SetupPlan::Agent);
        assert!(f.contains("job fix on studio"));
        assert!(f.contains("uncommitted changes (1234567)"));
        assert!(f.contains("hc send laptop/t5"));
        assert!(f.contains("herdr-pool exec --") && f.contains("mini"));
        assert!(f.contains("Setup stays") && f.contains("approval") && !f.contains("Edit and commit"));
        let local = footer("fix", "local", None, None, None, SetupPlan::Agent);
        assert!(local.ends_with("end with a short summary.") && !local.contains("herdr-pool exec"));
    }
}
