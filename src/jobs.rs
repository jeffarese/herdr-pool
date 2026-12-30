//! Jobs: an agent or a command placed on a machine, usually in a work tree
//! holding a snapshot of your repository. `run` starts them; `ls`, `wait`,
//! `diff`, `cat` look at them; `pull` brings their work back; `rm` and `gc`
//! clean up.

use crate::activity;
use crate::args;
use crate::capacity;
use crate::context::JobContext;
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::git::{Landed, Repo, Snap};
use crate::hc::{self, Hc};
use crate::memory;
use crate::out;
use crate::placement::{self, Planner, Slot, Source};
use crate::pool::{self, Kind, World, BASE, JOB, KIND, PROBE_LABEL, TREE};
use crate::readiness::{basename, Program};
use crate::state::now_ms;
use crate::sync::{self, Lease, Outcome, Setup, Then};
use crate::trust::Via;
use crate::ui;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const RUN_HELP: &str = "hp run [options] <program|template> [task...]

Start an agent or command where there is room. In a Git repo the job gets
a work tree with your uncommitted and untracked files. Use pull to collect it.
The task footer tells the agent where it runs and how to report to its parent.
For Claude Code and Codex, trust = false in the config lets you answer the
folder prompt via hc attach.

After init --share, use run codex or run claude to find a signed-in host.
Ordinary checks in its pool tree can use approved helpers automatically.
See hp ls --all for locations and addresses. Even --on honors limits,
roles and login checks. See hp help sharing for a walkthrough.

  --name N         job name (shared jobs default to the agent name or job)
  --on M           this machine (`local` is this one)
  --needs T        only machines tagged T (repeatable)
  --require F      require a verified capability (see capabilities --help);
                   android takes a free real device, or else an emulator
  --project DIR    the agent shares the project memory of the repository at
                   DIR here (default: the one you run from); see memory
  --count N        N copies (name-1..N), each placed on its own
  --here           no work tree: run in this folder
  --cwd DIR        no work tree: run in DIR on that machine
  --clean          snapshot HEAD only, not uncommitted changes
  --fresh          a reused tree also loses ignored files (deps, caches)
  --no-setup       skip installing dependencies in the tree
  --raw            don't add the footer to the task
  --keep           restart a lost program as a shell (hc --keep)
  --outlive        keep running when the terminal that started it ends
  --wait-slot[=S]  wait up to S seconds (default 600) for room
  --json           JSON output";

pub const RUN_FLAGS: [&str; 9] = ["here", "clean", "fresh", "no-setup", "raw", "keep", "outlive", "wait-slot", "json"];
pub const RUN_OPTIONS: [&str; 7] = ["name", "on", "needs", "count", "cwd", "require", "project"];

pub fn run(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &RUN_FLAGS, &RUN_OPTIONS, true)?;
    if a.flag("help") || a.rest.is_empty() {
        println!("{RUN_HELP}");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    start(&a, false)?;
    Ok(0)
}

/// Starts what `hp run` was asked to. For `hp go` (`go`): None when this
/// machine has the most room, so it starts here, natively; nothing printed.
pub(crate) fn start(a: &args::Args, go: bool) -> Result<Option<Vec<Started>>> {
    let mut requirements = crate::capabilities::Requirements::from_args(a)?;
    let cfg = config::load()?;
    let wait = if a.flag("wait-slot") { Some(a.num::<f64>("wait-slot")?.unwrap_or(600.0)) } else { None };
    let until = placement::wait_until(wait)?;
    let (mut world, templates) = {
        let mut hc = Hc::connect_until(&placement::budget(until)).map_err(|e| selection_error(e, until))?;
        let world = World::discover(&mut hc, &cfg).map_err(|e| selection_error(e, until))?;
        let templates = hc.call("templates.list", json!({})).map_err(|e| selection_error(e.into(), until))?;
        (world, templates)
    };
    let mut program = a.rest.clone();
    let resolved = Program::launch(&program, &templates, &cfg.defaults)?;
    // Claude Code, which asks before working in a folder it hasn't seen.
    let claude = match resolved.name() {
        "claude" => Some(Via::Claude),
        "agp" => Some(Via::Agp(&resolved.executable)),
        _ => None,
    };
    // A template's words are its task, so it can't take Codex's own flag.
    let codex = matches!(resolved.name(), "codex" | "agp-codex") && !resolved.template;
    let kind = resolved.kind;
    if kind == Kind::Job {
        requirements.include_sdk_command(&resolved.executable);
    }
    // Codex's commands otherwise run in its daemon, outside the terminal hc
    // watches. AGP adds this itself.
    if resolved.name() == "codex" && codex && !program.iter().any(|w| w == "--no-daemon") {
        program.insert(1, "--no-daemon".into());
    }
    let on = match (a.flag("here"), a.value("on")) {
        (true, Some(m)) if world.find(m)? != 0 => {
            return Err(Error::usage("--here runs in this folder, on this machine; elsewhere use --cwd DIR with --on"))
        }
        (true, _) => Some(pool::LOCAL),
        (false, on) => on,
    };
    // A machine that isn't there fails before any work is done.
    if let Some(on) = on {
        world.find(on)?;
    }
    let here = std::env::current_dir()?;
    let repo = match a.flag("here") || a.value("cwd").is_some() {
        true => None,
        false => Repo::find(&here),
    };
    let mut snap = None;
    let count = a.num::<u32>("count")?.unwrap_or(1).max(1);
    let needs = a.list("needs");
    let pins: Vec<_> = on.into_iter().map(str::to_string).collect();
    let source = Source { repo: repo.as_ref(), fresh: a.flag("fresh"), setup: !a.flag("no-setup") };
    let mut planner = Planner::new(&cfg, Some(&resolved), &pins, &needs, source, until);
    planner.requirements = requirements;
    let explicit = a.value("name");
    if explicit.is_some_and(crate::transfer::sensitive) {
        return Err(Error::usage("choose a short --name without credential or account details"));
    }
    let agent = (kind == Kind::Agent).then_some(resolved.name()).filter(|name| activity::safe_name(name));
    let memory = follows_memory(&cfg, claude, repo.as_ref(), a.value("project"))?;
    let mut started = Vec::new();
    let mut native = false;
    let result = (1..=count).try_for_each(|n| -> Result<()> {
        planner.copies = (count - n + 1) as usize;
        let mut place = place(&mut planner, &mut world, n > 1)
            .inspect_err(|_| planner.report_failure(a.flag("json") && started.is_empty()))?;
        if go && world.machines[place.index].on.is_none() {
            native = true;
            return Ok(());
        }
        if let Some(r) = repo.as_ref().filter(|_| snap.is_none()) {
            let s = ui::spin("Taking a snapshot of your work tree");
            let taken = r.snapshot(a.flag("clean"))?;
            let with = if taken.dirty { ui::dim(" with your uncommitted changes") } else { String::new() };
            s.ok(format!("Snapshot {}{with}", out::short(&taken.sha)));
            snap = Some(taken);
        }
        // Never derive a shared terminal label or tree lease from a prompt.
        let stem = git_safe(match (explicit, place.context()) {
            (Some(name), _) => name.into(),
            (None, Some(_)) => agent.unwrap_or("job").into(),
            (None, None) => job_name(&program),
        });
        let wanted = if count == 1 { stem } else { format!("{stem}-{n}") };
        let job = unique(&wanted, &planner.taken);
        planner.taken.insert(job.clone());
        let launch = Launch {
            job: &job,
            agent,
            kind,
            claude,
            codex,
            program: &program,
            repo: repo.as_ref(),
            snap: snap.as_ref(),
            cwd: a.value("cwd").map(String::from).or_else(|| a.flag("here").then(|| here.to_string_lossy().into_owned())),
            fresh: a.flag("fresh"),
            setup: !a.flag("no-setup"),
            footer: !a.flag("raw"),
            keep: a.flag("keep"),
            outlive: a.flag("outlive"),
            subdir: if go { repo.as_ref().zip(snap.as_ref()).and_then(|(r, s)| r.folder_in(&here, &s.sha)) } else { None },
            memory: memory.as_ref(),
        };
        let done = launch.start(&mut Hc::connect()?, &world, &mut place, &cfg)?;
        match (a.flag("json") || go, ui::pretty()) {
            (true, _) => {}
            (false, true) => done.card(kind),
            (false, false) => println!("{}", done.line()),
        }
        started.push(done);
        Ok(())
    });
    // Preserve the addresses already launched if a later copy fails.
    if !started.is_empty() && a.flag("json") {
        println!("{}", Value::Array(started.iter().map(Started::json).collect()));
    }
    result.map_err(|e| {
        if started.is_empty() { e } else { e.context(&format!("started {} of {count} copies", started.len())) }
    })?;
    Ok((!native).then_some(started))
}

fn selection_error(e: Error, until: Option<Instant>) -> Error {
    if until.is_some_and(|end| Instant::now() >= end) {
        Error::new("--wait-slot timed out before the pool answered")
    } else {
        e
    }
}

/// A retry is still selecting a destination. Once preparation or launch
/// starts, an error is returned to the caller without repeating their work.
fn place(planner: &mut Planner<'_>, world: &mut World, mut refresh: bool) -> Result<Slot> {
    let mut spin = ui::spin("Looking for room");
    let mut last = None;
    let mut delay = Duration::from_millis(100);
    loop {
        if refresh {
            let fresh = Hc::connect_until(&placement::budget(planner.until))
                .and_then(|mut hc| World::discover(&mut hc, planner.cfg));
            *world = match fresh {
                Ok(world) => world,
                Err(e) if planner.until.is_some_and(|end| Instant::now() >= end) => {
                    return Err(last.unwrap_or(e).context("--wait-slot timed out"));
                }
                Err(e) => return Err(e),
            };
        }
        let error = match planner.select(world, Some(1), false, last.is_some()) {
            Ok(mut slots) => {
                spin.clear();
                return Ok(slots.remove(0));
            }
            Err(e) => e,
        };
        let Some(until) = planner.until else { return Err(error) };
        let left = until.saturating_duration_since(Instant::now());
        if left <= Duration::from_millis(40) {
            // A deadline can cut off metadata or readiness halfway through
            // the last refresh. Keep the last complete placement diagnosis.
            let error = if left.is_zero() { last.unwrap_or(error) } else { error };
            std::thread::sleep(left);
            return Err(error.context("--wait-slot timed out"));
        }
        spin.clear();
        let why = error.msg.lines().next().unwrap_or_default();
        spin = ui::spin(format!("Waiting for room: {why}"));
        std::thread::sleep(delay.min(left / 2));
        delay = (delay * 2).min(Duration::from_millis(400));
        refresh = true;
        last = Some(error);
    }
}

struct Launch<'a> {
    job: &'a str,
    agent: Option<&'a str>,
    kind: Kind,
    /// It runs Claude Code, started this way: its tree gets trusted first.
    claude: Option<Via<'a>>,
    /// It runs Codex, which is told about its tree when it starts.
    codex: bool,
    program: &'a [String],
    repo: Option<&'a Repo>,
    snap: Option<&'a Snap>,
    cwd: Option<String>,
    fresh: bool,
    setup: bool,
    footer: bool,
    keep: bool,
    outlive: bool,
    /// For hp go: the folder of the tree matching where you are in yours.
    subdir: Option<String>,
    /// Claude Code's project memory here, and who reads it on the host.
    memory: Option<&'a (std::path::PathBuf, memory::Reader)>,
}

/// Where the memory an agent shares lives here: Claude Code only, in a tree,
/// unless the config keeps it home. `--project` names another repository's.
fn follows_memory(
    cfg: &Config,
    claude: Option<Via<'_>>,
    repo: Option<&Repo>,
    project: Option<&str>,
) -> Result<Option<(std::path::PathBuf, memory::Reader)>> {
    if project.is_some() && repo.is_none() {
        return Err(Error::usage("--project needs a work tree: leave out --here and --cwd"));
    }
    let (Some(via), Some(repo)) = (claude, repo) else { return Ok(None) };
    let (dir, names) = match project {
        Some(p) => {
            let path = std::path::Path::new(p);
            let found = Repo::find(path).ok_or_else(|| Error::usage(format!("--project {p}: not a Git repository")))?;
            (found.root.clone(), found.names)
        }
        None => (repo.root.clone(), repo.names.clone()),
    };
    if !memory::wanted(cfg, &names, &dir) {
        return Ok(None);
    }
    let reader = match via {
        Via::Claude => memory::Reader::Claude,
        Via::Agp(program) => memory::Reader::Agp(program.to_string()),
    };
    Ok(memory::local_dir(&dir).map(|local| (local, reader)))
}

pub(crate) struct Started {
    pub job: String,
    pub address: String,
    pub machine: String,
    dir: Option<String>,
    base: Option<String>,
    dirty: bool,
    reply: Option<String>,
    first_message: Value,
}

impl Launch<'_> {
    fn start(&self, hc: &mut Hc, world: &World, place: &mut Slot, cfg: &Config) -> Result<Started> {
        let m = &world.machines[place.index];
        let env = pool::env_for(hc, m);
        let reply = hc::caller().and_then(|c| pool::reply_address(hc, world, m, &c));
        let mut labels = json!({JOB: self.job, KIND: self.kind.label()});
        if let Some(agent) = self.agent {
            labels[pool::AGENT] = agent.into();
        }
        let mut tree = None;
        let mut trust_warning = None;
        let mut cwd = self.cwd.clone();
        if let (Some(repo), Some(snap)) = (self.repo, self.snap) {
            repo.pin(self.job, &snap.sha)?;
            let lease = Lease {
                job: self.job.into(),
                kind: self.kind.label().into(),
                terminal: None,
                operation: place.operation().map(str::to_owned),
                parent: place.parent().map(str::to_owned),
                base: snap.sha.clone(),
                since: now_ms(),
                by: world.me.id.clone(),
                pulled: None,
                check: None,
            };
            let s = ui::spin(format!("Sending the snapshot to {}", m.name));
            let prepared = sync::ship(hc, m, repo, self.job, &snap.sha, &env).and_then(|sent| {
                match (m.on.is_some(), sent) {
                    (false, _) => s.clear(),
                    (true, 0) => s.ok(format!("{} has the snapshot already", m.name)),
                    (true, n) => s.ok(format!("Sent the snapshot to {}  {}", m.name, ui::dim(out::bytes(n)))),
                }
                let s = ui::spin(format!("Getting a work tree on {}", m.name));
                let slot = sync::take(hc, m, &repo.key, &lease)?;
                match self.prepare(hc, m, repo, snap, slot, cfg, &env, s, place) {
                    Ok(dir) => Ok((slot, dir)),
                    Err(e) => {
                        if !place.retain_tree {
                            let _ = sync::release(hc, m, &repo.key, slot, self.job);
                        }
                        Err(e)
                    }
                }
            });
            let (slot, dir) = prepared.inspect_err(|_| {
                if !place.retain_tree {
                    repo.unpin(self.job);
                }
            })?;
            if let Some(via) = self.claude.filter(|_| cfg.defaults.trust) {
                match crate::trust::ensure(hc, m, &repo.key, via, &env) {
                    // A person's terminal only: stdout is the job's line (or JSON).
                    Ok(crate::trust::Trust::Added) if ui::live() => {
                        ui::done(&format!("Claude Code on {} trusts this repository's trees now", m.name))
                    }
                    Ok(crate::trust::Trust::NoClaude) => trust_warning = Some("Claude Code isn't set up yet".into()),
                    Ok(_) => {}
                    Err(e) => trust_warning = Some(e.msg),
                }
            }
            if let Some((local, reader)) = self.memory {
                if let Some(line) = memory::start(hc, m, &env, self.job, local, &repo.key, reader) {
                    tell(&format!("{}: {line}", m.name));
                }
            }
            labels[TREE] = format!("{}/{slot}", repo.key).into();
            labels[BASE] = snap.sha.clone().into();
            cwd = Some(match self.subdir.as_deref() {
                Some(sub) => format!("{}/{sub}", dir.trim_end_matches('/')),
                None => dir.clone(),
            });
            tree = Some((repo.key.clone(), slot, dir));
        }
        if self.kind == Kind::Agent {
            // Never a reason not to start the agent.
            match crate::mirror::sync(hc, m, cfg, &world.me.id, &env) {
                Ok(Some(said)) if ui::live() => ui::done(&format!("{}: {said}", m.name)),
                Ok(_) => {}
                Err(e) => eprintln!("herdr-pool: {}", e.msg),
            }
        }
        #[cfg(windows)]
        let wrapped: Option<crate::hc::Env> = None;
        #[cfg(unix)]
        let wrapped = place.context().filter(|_| self.kind == Kind::Agent).and_then(|job| {
            crate::wrappers::for_agent(hc, m, job, self.agent?, &tree.as_ref()?.2, &env)
        });
        let mut argv = self.program.to_vec();
        if let Some((key, _, dir)) = tree.as_ref().filter(|_| self.codex && cfg.defaults.trust) {
            let at = codex_options(&argv);
            argv.splice(at..at, crate::trust::codex(dir));
            // Its git folder is the pool's mirror, outside the tree: without
            // it Codex can't commit in a workspace-write sandbox.
            if !argv.iter().any(|w| w.contains("writable_roots")) {
                if let Some(roots) = crate::trust::codex_git(dir, key) {
                    argv.splice(at + 2..at + 2, roots);
                }
            }
        }
        if let Some(i) = task_at(&argv).filter(|_| self.kind == Kind::Agent && self.footer) {
            argv[i] += &footer(self.job, &m.name, self.snap.filter(|_| tree.is_some()), reply.as_deref());
            if wrapped.is_some() {
                argv[i] += " Run checks normally. Supported checks use hp exec under your usual permissions. Check shell lookup with hp doctor --checks.";
            }
        }
        let mut params = json!({
            "argv": argv, "name": self.job, "labels": labels, "env": wrapped.as_ref().unwrap_or(&env),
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
        if let Some(job) = place.context().filter(|_| self.kind == Kind::Agent) {
            let leased = tree.as_ref().map(|(_, slot, dir)| (*slot, dir.as_str()));
            let _ = activity::begin(hc, m, job, leased, &env);
        }
        let s = ui::spin(format!("Starting {} on {}", self.job, m.name));
        let r = match place.launch(hc, m, params, &env, capacity::AfterExit::Release) {
            Ok(r) => {
                s.clear();
                r
            }
            Err(e) => {
                // Without a terminal the error says it all, once.
                match ui::live() {
                    true => s.fail(format!("Couldn't confirm {} on {}", self.job, m.name)),
                    false => s.clear(),
                }
                if !place.retain_tree {
                    if let (Some(repo), Some((key, slot, _))) = (self.repo, &tree) {
                        let _ = sync::release(hc, m, key, *slot, self.job);
                        repo.unpin(self.job);
                    }
                }
                return Err(e.context(&format!("starting {} on {}", self.job, m.name)));
            }
        };
        let address = r["address"].as_str().expect("checked terminal address").to_string();
        if let Some(reason) = trust_warning {
            eprintln!("herdr-pool: {reason}. Use hc attach {address} to answer Claude Code's trust question.");
        }
        if let Some((key, slot, dir)) = &tree {
            let there = pool::split_address(&address).1.to_string();
            if let Err(e) = sync::update(hc, m, key, *slot, self.job, |l| l.terminal = Some(there.clone())) {
                // It runs all the same, and gc knows it by its labels.
                eprintln!("herdr-pool: {} started, but its lease doesn't name its terminal: {e}", self.job);
            } else if let Some(job) = place.context().filter(|_| self.kind == Kind::Agent) {
                crate::prepare::start(m, job, &there, dir, &env);
            }
        }
        // Claude Code didn't take its task: if it is asking about trust after
        // all (its config was reset), the next run looks again.
        if self.claude.is_some() && r["first_message"]["sent"] == false {
            if let Some(repo) = self.repo {
                crate::trust::forget(m, &repo.key);
            }
        }
        let mut first_message = r["first_message"].clone();
        if let Some(reason) = first_message["reason"].as_str() {
            first_message["reason"] = crate::transfer::diagnostic(reason).into();
        }
        Ok(Started {
            job: self.job.into(),
            address,
            machine: m.name.clone(),
            dir: tree.map(|t| t.2).or(cwd),
            base: self.snap.map(|s| s.sha.clone()),
            dirty: self.snap.is_some_and(|s| s.dirty),
            reply,
            first_message,
        })
    }

    /// The tree on `m`: snapshot checked out, dependencies installed.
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
        place: &mut Slot,
    ) -> Result<String> {
        let branch = (self.kind == Kind::Agent).then(|| format!("pool/{}", self.job));
        let dir = sync::checkout(hc, m, &repo.key, slot, &snap.sha, branch.as_deref(), self.fresh, self.job, env)?;
        spin.ok(format!("Work tree {}#{slot} on {}", repo.key, m.name));
        if self.setup {
            if let Some((cmd, files)) = sync::setup_for(cfg, repo, &snap.sha) {
                let s = ui::spin(format!("Installing dependencies on {}", m.name));
                let install = sync::Install { key: &repo.key, slot, cmd: &cmd, files: &files, env };
                match place.setup(hc, m, &install) {
                    Ok(Setup::Warm) => s.ok("Dependencies already there"),
                    Ok(Setup::Ran) => s.ok("Installed dependencies"),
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
        Ok(dir)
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
        rows.push(("wait", ui::accent(format!("hp wait {}", self.job))));
        if self.base.is_some() && kind == Kind::Agent {
            rows.push(("bring", ui::accent(format!("hp pull {}", self.job))));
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
fn footer(job: &str, machine: &str, snap: Option<&Snap>, reply: Option<&str>) -> String {
    let mut s = format!("\n\n[herdr-pool] You are job {job} on {machine}");
    if let Some(snap) = snap {
        let what = if snap.dirty { "a snapshot of the repository with uncommitted changes" } else { "a snapshot of the repository" };
        s += &format!(", in a work tree holding {what} ({}). Edit and commit there; never push: your work is collected from the tree", out::short(&snap.sha));
    }
    s += ". ";
    s += &match reply {
        Some(to) => format!("When done or stuck, report with: hc send {to} \"<short result>\" (put long output in a file and send its path)."),
        None => "When done, end with a short summary.".into(),
    };
    s
}

/// Where Codex's own options start: after `codex --no-daemon`, or after AGP's
/// options in `agp codex`, which only count in front of them.
fn codex_options(argv: &[String]) -> usize {
    if basename(&argv[0]) != "agp" {
        return 1 + usize::from(argv.get(1).is_some_and(|w| w == "--no-daemon"));
    }
    let mut at = 2;
    while let Some(word) = argv.get(at) {
        let flag = word.split('=').next().unwrap_or_default();
        match flag {
            "--" => return at + 1,
            _ if AGP_OPTIONS.contains(&flag) => at += if word.contains('=') { 1 } else { 2 },
            _ => break,
        }
    }
    at.min(argv.len())
}

const AGP_OPTIONS: [&str; 8] = ["--on-limit", "--max-wait", "--dock", "--policy", "--accounts", "--exclude", "--as", "--max-usage"];

/// Keep a footer out of option values even on an interactive launch that
/// supplies a model, approval mode or sandbox policy but no initial task.
fn task_at(program: &[String]) -> Option<usize> {
    let launcher = basename(program.first()?);
    let agp = launcher == "agp";
    let agp_codex = agp && program.get(1).is_some_and(|word| word == "codex");
    let codex = launcher == "codex" || agp_codex;
    let mut args = program.iter().enumerate().skip(1 + usize::from(agp_codex));
    let mut task = None;
    while let Some((i, word)) = args.next() {
        match word.as_str() {
            "--" => return args.next_back().map(|(i, _)| i).or(task),
            flag if agp && AGP_OPTIONS.contains(&flag) => { args.next(); }
            "exec" | "e" | "resume" | "review" if codex && task.is_none() => {}
            "--effort" | "--model" | "-m" | "--permission-mode" | "--allowedTools" | "--allowed-tools" | "--disallowedTools"
            | "--disallowed-tools" | "--tools" | "--add-dir" | "--append-system-prompt" | "--system-prompt"
            | "--settings" | "--mcp-config" | "--agent" | "--sandbox" | "--ask-for-approval" | "--profile"
            | "--config" | "--cd" => { args.next(); }
            "-a" | "-s" | "-p" | "-c" | "-C" if codex => { args.next(); }
            _ if !word.starts_with('-') => task = Some(i),
            _ => {}
        }
    }
    task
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
            (None, true) => Err(Error::new(format!("{} gave its work tree back already (hp rm or gc)", self.job))),
            (None, false) => Err(Error::new(format!("{} ran without a work tree", self.job))),
        }
    }
}

/// The terminal `local` on `m`, if it is still `job`'s (hc reuses ids).
fn terminal_of(hc: &mut Hc, m: &pool::Machine, local: &str, job: &str) -> Option<Value> {
    let t = hc.call("terminal.get", json!({"terminal": pool::address_on(m, local)})).ok()?;
    pool::belongs(&t, job).then_some(t)
}

/// Finds `name` (a job name or a terminal address) on any machine.
pub fn find(hc: &mut Hc, world: &World, name: &str) -> Result<JobRef> {
    let ours = |t: &&Value| pool::label(t, JOB).is_some() && pool::label(t, PROBE_LABEL).is_none() && !activity::child(t);
    let by_address = world.terminals.iter().filter(ours).find(|t| t["address"] == name);
    let by_job = || {
        let mut all: Vec<&Value> = world.terminals.iter().filter(ours).filter(|t| pool::label(t, JOB) == Some(name)).collect();
        all.sort_by_key(|t| (pool::is_live(t), t["created_ms"].as_u64().unwrap_or(0)));
        all.last().copied()
    };
    if let Some(t) = by_address.or_else(by_job) {
        let job = pool::label(t, JOB).unwrap_or(name).to_string();
        let address = t["address"].as_str().unwrap_or_default();
        let machine = world.machine_of(address).and_then(|m| world.find(&m.name).ok()).unwrap_or(0);
        let labelled = pool::label(t, TREE).and_then(|v| v.rsplit_once('/')).and_then(|(key, slot)| Some((key.to_string(), slot.parse().ok()?)));
        let mut tree = None;
        if let Some((key, slot)) = &labelled {
            // Only while the job holds it: a tree given back may be another job's now.
            let (doc, _) = sync::leases(hc, &world.machines[machine])?;
            tree = doc.held(key, *slot).filter(|l| {
                l.job == job && l.operation.as_deref().is_none_or(|op| Some(op) == pool::label(t, pool::OPERATION))
            }).map(|l| TreeRef {
                key: key.clone(),
                slot: *slot,
                base: l.base.clone(),
                lease: l.clone(),
            });
        }
        let gave_back = labelled.is_some() && tree.is_none();
        return Ok(JobRef { job, machine, terminal: Some(t.clone()), tree, gave_back });
    }
    for (i, m) in world.machines.iter().enumerate().filter(|(_, m)| m.reachable()) {
        let Ok((doc, _)) = sync::leases(hc, m) else { continue };
        for (key, slots) in &doc.trees {
            for (slot, lease) in slots {
                if let Some(l) = lease.as_ref().filter(|l| l.job == name && !nested_lease(l)) {
                    // hc's list leaves out a machine that answers slowly: ask it.
                    let terminal = l.terminal.as_ref().and_then(|t| terminal_of(hc, m, t, &l.job))
                        .filter(|t| l.operation.as_deref().is_none_or(|op| Some(op) == pool::label(t, pool::OPERATION)));
                    let tree = TreeRef { key: key.clone(), slot: slot.parse().unwrap_or(0), base: l.base.clone(), lease: l.clone() };
                    return Ok(JobRef { job: name.into(), machine: i, terminal, tree: Some(tree), gave_back: false });
                }
            }
        }
    }
    Err(Error::new(format!("no job {name:?} (hp ls lists them)")))
}

fn nested_lease(lease: &Lease) -> bool {
    lease.parent.is_some() && matches!(lease.kind.as_str(), "preparation" | "prepare" | "check" | "install" | "fallback")
}

pub fn ls(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["all", "json"], &[], false)?;
    if a.flag("help") {
        println!("hp ls [--all] [--json]\n\nList agents with their checks, commands and test lanes. Include finished jobs\nand earlier activity with --all.");
        return Ok(0);
    }
    let cfg = config::load()?;
    let limit = crate::readiness::deadline();
    let mut hc = Hc::connect_until(&limit)?;
    let mut world = World::discover(&mut hc, &cfg)?;
    // A stalled lease read must not starve other hosts' history.
    let (held, missed, mut view) = std::thread::scope(|s| {
        let worker = s.spawn(|| activity::View::collect(&world, &limit, false));
        let mut held = Vec::new();
        let mut missed = Vec::new();
        for (i, m) in world.machines.iter().enumerate().filter(|(_, m)| m.reachable()) {
            let Ok((doc, _)) = sync::leases(&mut hc, m) else { continue };
            for (key, slots) in doc.trees {
                for (slot, lease) in slots {
                    let Some(l) = lease.filter(|l| l.kind != "cleanup" && !nested_lease(l)) else { continue };
                    // hc can omit slow peers or reuse an address. Check the
                    // operation as well as the name before restoring a row.
                    if let Some(local) = &l.terminal {
                        let address = pool::address_on(m, local);
                        if !world.terminals.iter().any(|t| t["address"] == address) {
                            if let Some(mut t) = terminal_of(&mut hc, m, local, &l.job)
                                .filter(|t| l.operation.as_deref().is_none_or(|op| pool::label(t, pool::OPERATION) == Some(op)))
                            {
                                t["address"] = address.into();
                                missed.push(t);
                            }
                        }
                    }
                    held.push((i, key.clone(), slot, l));
                }
            }
        }
        (held, missed, worker.join().expect("activity worker"))
    });
    if !missed.is_empty() {
        world.terminals.extend(missed);
        view = activity::View::collect(&world, &limit, false);
    }
    let mut rows = vec![["JOB", "ADDRESS", "MACHINE", "KIND", "STATE", "AGE", "TREE"].map(String::from).to_vec()];
    let mut json_rows = Vec::new();
    let (mut shown, mut shown_jobs) = (HashSet::new(), HashSet::new());
    for t in &world.terminals {
        let Some(task) = t["address"].as_str().and_then(|a| view.at(a)) else { continue };
        let job = pool::label(t, JOB).unwrap_or_default();
        let machine = world.machine_of(t["address"].as_str().unwrap_or_default()).map(|m| m.name.as_str()).unwrap_or("?");
        let lease = held.iter().find(|(i, _, _, l)| world.machines[*i].name == machine && l.job == job
            && l.operation.as_deref().is_none_or(|op| Some(op) == task.operation_id.as_deref())).map(|h| &h.3);
        if !pool::is_live(t) && lease.is_none() && !a.flag("all") {
            continue;
        }
        if !shown.insert(task.address.clone()) {
            continue;
        }
        shown_jobs.insert((machine.to_string(), job.to_string()));
        let (row, json) = terminal_row(task, t, lease);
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
        let state = match l.terminal {
            _ if limit.remaining().is_zero() => "unknown",
            None if now_ms().saturating_sub(l.since) < 3_600_000 => "starting",
            _ => "gone",
        };
        let tree = describe_tree(Some(&format!("{key}/{slot}")), Some(&l.base), Some(l));
        let job = activity::name(&l.job);
        let kind = match l.kind.as_str() { k @ ("agent" | "shard" | "cmd") => k, _ => "?" };
        json_rows.push(json!({"job": job, "address": null, "machine": m.name, "kind": kind, "state": state, "tree": tree,
            "parent_id": l.parent.as_deref().filter(|s| crate::context::is_id(s)),
            "operation_id": l.operation.as_deref().filter(|s| crate::context::is_id(s)), "activity": []}));
        rows.push(vec![job.into(), "-".into(), m.name.clone(), kind.into(), state.into(), out::ago(l.since), tree]);
    }
    if a.flag("json") {
        println!("{}", Value::Array(json_rows));
    } else if ui::pretty() {
        ls_pretty(&json_rows, &rows, a.flag("all"), &view);
    } else if rows.len() == 1 {
        println!("no pool jobs{}", if a.flag("all") { "" } else { " running (--all for finished ones)" });
    } else {
        if json_rows.iter().any(|j| j["agent"].is_string() && j["parent_id"].is_string()) {
            rows[0].push("AGENT".into());
            for (row, task) in rows.iter_mut().skip(1).zip(&json_rows) {
                row.push(task["agent"].as_str().unwrap_or("-").into());
            }
        }
        print!("{}", out::table(&rows));
        for task in json_rows.iter().filter_map(|row| row["address"].as_str().and_then(|a| view.at(a))) {
            task.details(2, a.flag("all"));
        }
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

fn ls_pretty(json_rows: &[Value], rows: &[Vec<String>], all: bool, view: &activity::View) {
    if json_rows.is_empty() {
        let more = if all { String::new() } else { ui::dim(" (--all shows finished ones)") };
        println!("{} No pool jobs running{more}", ui::dim(ui::g().ring));
        println!("  {} {}", ui::accent(ui::g().arrow), ui::dim("hp run claude \"<task>\""));
        return;
    }
    let mut t = ui::Table { flex: Some(6), ..ui::Table::default() };
    t.rows.push(["", "JOB", "KIND", "MACHINE", "STATE", "AGE", "TREE", "ADDRESS"].map(ui::dim).to_vec());
    for (j, row) in json_rows.iter().zip(rows.iter().skip(1)) {
        let (glyph, word) = if j["stale"] == true {
            (ui::warn(ui::g().ring), ui::warn(&row[4]))
        } else {
            state_mark(&row[4])
        };
        let kind = j["kind"].as_str().unwrap_or_default();
        let job = match kind {
            "agent" => ui::bold(j["job"].as_str().unwrap_or_default()),
            _ => j["job"].as_str().unwrap_or_default().to_string(),
        };
        let tree = j["tree"].as_str().unwrap_or("-");
        let work = j["agent"].as_str().unwrap_or(kind);
        t.rows.push(vec![glyph, job, work.into(), row[2].clone(), word, ui::dim(&row[5]), ui::dim(tree), ui::dim(&row[1])]);
    }
    if view.tasks.iter().all(|task| task.activity.is_empty() && task.activity_known != Some(false)) {
        t.print();
    } else {
        let width = ui::columns().saturating_sub(1);
        for (i, line) in t.render(width).into_iter().enumerate() {
            println!("{}", ui::fit(&line, width));
            if i > 0 {
                if let Some(task) = json_rows[i-1]["address"].as_str().and_then(|a| view.at(a)) {
                    task.details(4, all);
                }
            }
        }
    }
    let live = json_rows.iter().filter(|j| j["live"] == true && j["stale"] != true).count();
    let sep = ui::g().sep;
    let hint = format!("{} live {sep} hc attach <address> {sep} hp pull <job>", out::plural(live, "job"));
    for line in ui::wrap(&hint, ui::columns().saturating_sub(3)) {
        println!("  {}", ui::dim(line));
    }
}

fn terminal_row(task: &activity::Task, t: &Value, lease: Option<&Lease>) -> (Vec<String>, Value) {
    // A finished job without a lease gave its tree back: it isn't its tree now.
    let tree = match lease.is_none() && !pool::is_live(t) {
        true => "-".into(),
        false => describe_tree(pool::label(t, TREE), pool::label(t, BASE), lease),
    };
    let mut json = json!(task);
    json["tree"] = tree.clone().into();
    let age = out::ago(t["created_ms"].as_u64().unwrap_or(0));
    (vec![task.job.clone(), task.address.clone(), task.machine.clone(), task.kind.clone(), task.state_label(), age, tree], json)
}

fn describe_tree(tree: Option<&str>, base: Option<&str>, lease: Option<&Lease>) -> String {
    let Some(tree) = tree else { return "-".into() };
    let Some((key, slot)) = tree.rsplit_once('/').filter(|(k, s)| activity::safe_name(k) && s.parse::<u32>().is_ok()) else { return "-".into() };
    let mut s = format!("{key}#{slot}");
    if let Some(base) = base.filter(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_hexdigit())) {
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
            "hp wait [job...] [--any] [--timeout S] [--tail N] [--json]\n\nWait for agents to finish a turn or commands to exit. With no names, wait\nfor live pool jobs, excluding test shards and checks under a parent job.\nInside an hc terminal, use `hc wait --children any` for your own children."
        );
        return Ok(0);
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let mut targets: Vec<(String, String)> = Vec::new();
    if a.rest.is_empty() {
        for t in world.terminals.iter().filter(|t| pool::is_live(t) && pool::label(t, JOB).is_some()) {
            if pool::label(t, KIND) != Some("shard") && pool::label(t, PROBE_LABEL).is_none() && !activity::child(t) {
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
        if r["reason"] == "exit" && world.terminals.iter().any(|t| t["address"] == address && pool::label(t, pool::HOST).is_some()) {
            if let Some(m) = world.machine_of(&address) {
                let _ = capacity::refresh(&mut hc, m);
                capacity::clear_marks(&mut hc, &world);
            }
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
            "hp pull <job> [--apply] [--branch NAME] [--force]\n\nBrings the job's work (commits and uncommitted changes) back as branch\npool/<job>. --apply also applies it to your work tree. --force moves an\nexisting branch that has diverged."
        );
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let repo = Repo::find(&std::env::current_dir()?).ok_or("run pull inside the job's repository")?;
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let j = find(&mut hc, &world, &a.rest[0])?;
    let tree = j.tree()?;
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
    // What the agent learned comes back with its work, whatever the work is.
    if let Some(line) = memory::collect(&mut hc, m, &env, &j.job) {
        tell(&format!("{}: {line}", m.name));
    }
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
    let _ = sync::update(&mut hc, m, &tree.key, tree.slot, &j.job, |l| l.pulled = Some(res.clone()));
    let summary = repo.summary(&base, &res);
    if !ui::pretty() {
        println!("{branch}  {summary}  (from {}, base {})", m.name, out::short(&base));
        match a.flag("apply") {
            true => println!("{}", repo.apply(&base, &res)?),
            false => println!("next: git diff {}..{branch}  ·  hp pull {} --apply", out::short(&base), j.job),
        }
        return Ok(0);
    }
    let g = ui::g();
    println!("{} {} {} {}  {}", ui::good(g.ok), ui::bold(&j.job), ui::dim(g.arrow), ui::bold(&branch), ui::dim(format!("from {}, base {}", m.name, out::short(&base))));
    println!("  {}", summary);
    if a.flag("apply") {
        let applied = repo.apply(&base, &res)?;
        println!("{} {applied}", ui::good(g.ok));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent("git diff"), ui::dim(format!("then hp rm {}", j.job)));
    } else {
        println!("  {} {}", ui::accent(g.arrow), ui::accent(format!("git diff {}..{branch}", out::short(&base))));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent(format!("hp pull {} --apply", j.job)), ui::dim("into your work tree"));
    }
    Ok(0)
}

/// Brings an ended `hp go` job's work into your work tree as if it had
/// worked here (see Repo::land), and gives its tree back; what it learned
/// joins your project memory on the way (see remove). Whatever can't land as
/// it is stays on branch pool/<job>.
pub(crate) fn land(name: &str) -> Result<()> {
    let repo = Repo::find(&std::env::current_dir()?).ok_or("this folder isn't in the job's repository any more")?;
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let j = find(&mut hc, &world, name)?;
    let tree = j.tree()?;
    let base = repo.pinned(&j.job).unwrap_or_else(|| tree.base.clone());
    let m = &world.machines[j.machine];
    let branch = format!("pool/{}", j.job);
    let env = pool::env_for(&mut hc, m);
    let dst = format!("refs/heads/{branch}");
    let outcome = sync::bring_back(&mut hc, m, Some(&repo), &tree.key, tree.slot, &j.job, &base, &dst, false, &env)
        .map_err(|e| e.context(&format!("bringing its work back (try again: hp pull {} --apply)", j.job)))?;
    let landed = match outcome {
        Outcome::Same | Outcome::Changed(_) => Landed::Nothing,
        Outcome::Fetched(res) => {
            let _ = sync::update(&mut hc, m, &tree.key, tree.slot, &j.job, |l| l.pulled = Some(res.clone()));
            repo.land(&base, &res)?
        }
    };
    let g = ui::g();
    let commits = |n: usize| if n == 1 { "1 commit".to_string() } else { format!("{n} commits") };
    let (good, line) = match &landed {
        Landed::Nothing => (true, "no changes".to_string()),
        Landed::All { commits: 0, .. } => (true, "its changes are in your work tree".to_string()),
        Landed::All { commits: n, changes: false } => (true, format!("{} on your branch", commits(*n))),
        Landed::All { commits: n, changes: true } => (true, format!("{} on your branch, its uncommitted changes in your work tree", commits(*n))),
        Landed::Commits(n) => (false, format!("{} on your branch; its uncommitted changes meet yours: git diff HEAD {branch}", commits(*n))),
        Landed::Kept(why) => (false, format!("its work is on branch {branch}: {why}. git merge {branch}")),
    };
    match (ui::pretty(), good) {
        (true, true) => println!("{} {}  {}", ui::good(g.ok), line, ui::dim(format!("from {}", m.name))),
        (true, false) => println!("{} {}  {}", ui::accent(g.arrow), line, ui::dim(format!("from {}", m.name))),
        (false, _) => println!("{}: {line} (from {})", j.job, m.name),
    }
    // The branch only matters while something is on it alone.
    if good {
        let _ = crate::git::git(&repo.root, &["branch", "-q", "-D", &branch]);
    }
    remove(&mut hc, &world, Some(&repo), &j.job, false, false)?;
    Ok(())
}

pub fn diff(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["stat"], &["lines"], false)?;
    if a.flag("help") || a.rest.len() != 1 {
        println!("hp diff <job> [--stat] [--lines N]\n\nShow committed and uncommitted changes in the job's work tree.");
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
            println!("[the diff goes on past 8 MB; hp pull {} brings all of it]", j.job);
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
        println!("hp cat <job> <path>\n\nRead a file from the job's work tree. Collect ignored build products\nbefore rm, since pull only collects Git changes.");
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
            "hp rm <job...> [--force] [--purge]\n\nEnd the job and return its tree for reuse. --purge deletes the tree.\nUnpulled changes are protected unless you discard them with --force."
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

pub(crate) fn remove(hc: &mut Hc, world: &World, here: Option<&Repo>, name: &str, force: bool, purge: bool) -> Result<String> {
    let j = find(hc, world, name)?;
    let m = &world.machines[j.machine];
    // Before the tree (and with --purge the repository) goes.
    let env = pool::env_for(hc, m);
    if let Some(line) = memory::collect(hc, m, &env, &j.job) {
        tell(&format!("{}: {line}", m.name));
    }
    let msg = remove_found(hc, world, here, &j, force, purge)?;
    memory::unfollow(&j.job, &m.id);
    Ok(msg)
}

/// A side note on stderr, so that scripts reading stdout see the same lines.
pub(crate) fn tell(line: &str) {
    match ui::live() {
        true => ui::done(line),
        false => eprintln!("herdr-pool: {line}"),
    }
}

fn remove_found(hc: &mut Hc, world: &World, here: Option<&Repo>, j: &JobRef, force: bool, purge: bool) -> Result<String> {
    let m = &world.machines[j.machine];
    // All of them: a test run leaves a terminal per failed shard, anywhere.
    let mut terminals: Vec<Value> = world.terminals.iter()
        .filter(|t| pool::label(t, JOB) == Some(j.job.as_str()) && !activity::child(t)).cloned().collect();
    if let Some(t) = j.terminal.as_ref().filter(|t| !terminals.iter().any(|x| x["address"] == t["address"])) {
        terminals.push(t.clone());
    }
    if let Some(op) = j.terminal.as_ref().filter(|t| pool::label(t, KIND) != Some("shard")).and_then(|t| pool::label(t, pool::OPERATION)) {
        terminals.retain(|t| pool::label(t, pool::OPERATION) == Some(op));
    }
    let Some(tree) = &j.tree else {
        end(hc, world, &terminals)?;
        return Ok(format!("removed {} ({})", j.job, m.name));
    };
    if let Some(op) = tree.lease.operation.as_deref() {
        let owns_terminal = terminals.iter().any(|t| pool::label(t, pool::OPERATION) == Some(op));
        if !owns_terminal && protected(hc, m, &tree.lease)? {
            fail!("{} may still be starting or installing dependencies. Check hp ls before removing it", j.job);
        }
    }
    let env = pool::env_for(hc, m);
    if !force {
        let state = sync::bring_back(hc, m, None, &tree.key, tree.slot, &j.job, &tree.base, "", false, &env)?;
        if let Outcome::Changed(res) = state {
            if tree.lease.pulled.as_deref() != Some(res.as_str()) {
                fail!("{} has work you haven't pulled: hp pull {} (or rm --force to drop it)", j.job, j.job);
            }
        }
    }
    // The tree is ours alone from here: no other rm or gc cleans it, and no
    // new job checks out into it until it is given back.
    let me = sync::cleaner(&tree.lease, &world.me.id);
    if !sync::swap(hc, m, &tree.key, tree.slot, Some(&j.job), Then::Held(&me))? {
        fail!("{}'s tree changed hands just now (another rm or gc?): hp ls", j.job);
    }
    if let Err(e) = end(hc, world, &terminals) {
        let _ = sync::swap(hc, m, &tree.key, tree.slot, Some(&me.job), Then::Held(&tree.lease));
        return Err(e);
    }
    let dropped = sync::drop_tree(hc, m, &tree.key, tree.slot, &j.job, purge, &env);
    let then = if purge && dropped.is_ok() { Then::Gone } else { Then::Free };
    sync::swap(hc, m, &tree.key, tree.slot, Some(&me.job), then)?;
    dropped?;
    if let Some(op) = &tree.lease.operation {
        let _ = JobContext::forget(hc, m, op);
    }
    if let Some(repo) = here.filter(|r| r.key == tree.key) {
        repo.unpin(&j.job);
    }
    Ok(format!("removed {} ({})", j.job, m.name))
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Ends a job's terminals, then removes them.
fn end(hc: &mut Hc, world: &World, terminals: &[Value]) -> Result<()> {
    for t in terminals.iter().filter(|t| pool::is_live(t)) {
        match hc.call("terminal.kill", json!({"terminal": t["address"]})) {
            Ok(_) => {}
            Err(e) if e.kind == "not_found" => {}
            Err(e) => return Err(Error::from(e).context(&format!("ending {}", t["address"].as_str().unwrap_or("its terminal")))),
        }
    }
    for t in terminals {
        if let Some(op) = pool::label(t, pool::OPERATION) {
            if !capacity::exited(t) {
                match hc.call("terminal.get", json!({"terminal": t["address"]})) {
                    Ok(row) if pool::label(&row, pool::OPERATION) == Some(op) && capacity::exited(&row) => {}
                    Err(e) if e.kind == "not_found" => {}
                    _ => fail!("cannot confirm that {} stopped. Try rm again after it exits", t["address"]),
                }
            }
            if pool::label(t, pool::HOST).is_some() {
                let m = world.machine_of(t["address"].as_str().unwrap_or_default()).ok_or("unknown terminal host")?;
                capacity::refresh(hc, m)?;
                capacity::clear_marks(hc, world);
                if pool::label(t, KIND) != Some("shard") {
                    let _ = JobContext::forget(hc, m, op);
                }
            }
        }
        let _ = hc.call("terminal.rm", json!({"terminal": t["address"]}));
    }
    Ok(())
}

pub fn gc(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["force", "purge"], &[], false)?;
    if a.flag("help") {
        println!(
            "hp gc [--force] [--purge]\n\nGives back trees of jobs that ended and whose work is pulled or empty, and\nremoves finished pool terminals. --force also drops unpulled work; --purge\nalso deletes free trees (their dependencies with them) to free disk. The\nrepositories' mirrors stay. Use hp repos rm to delete those.\nPending check results stay protected even with --force."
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
    let mut pending = Vec::new();
    let (mut kept, mut unsure, mut keep) = (Vec::new(), Vec::new(), HashSet::new());
    for m in world.machines.iter().filter(|m| m.reachable()) {
        let Ok((doc, _)) = sync::leases(&mut hc, m) else { continue };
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
                match give_back(&mut hc, &world, m, key, slot, l, force, purge, &env, here.as_ref()) {
                    GaveBack::Freed(_) => freed += 1,
                    GaveBack::Busy(job) if l.check.is_some() => {
                        // The caller can still need this terminal to confirm
                        // exit even after capacity has been reconciled.
                        keep.insert(job);
                    }
                    GaveBack::Busy(_) => {}
                    GaveBack::Pending(job) => {
                        pending.push(format!("{job} ({})", m.name));
                        keep.insert(job);
                    }
                    GaveBack::Kept(job) => {
                        kept.push(format!("{job} ({})", m.name));
                        keep.insert(job);
                    }
                    GaveBack::Unsure(job, why) => {
                        unsure.push(format!("{job} ({}): {why}", m.name));
                        keep.insert(job);
                    }
                }
            }
        }
    }
    let mut removed = 0;
    for t in world.terminals.iter().filter(|t| !pool::is_live(t)) {
        let probe = pool::label(t, PROBE_LABEL).is_some();
        if !probe && pool::label(t, JOB).is_none_or(|j| keep.contains(j)) {
            continue;
        }
        if let Some(op) = pool::label(t, pool::OPERATION).filter(|_| pool::label(t, pool::PARENT).is_some()) {
            let Some(m) = world.machine_of(t["address"].as_str().unwrap_or_default()) else { continue };
            if !capacity::exited(t) || capacity::protects(&mut hc, m, op, None).unwrap_or(true) {
                continue;
            }
            let _ = JobContext::forget(&mut hc, m, op);
        }
        if hc.call("terminal.rm", json!({"terminal": t["address"]})).is_ok() {
            removed += 1;
        }
    }
    let mut msg = format!("gave back {freed} tree(s), removed {removed} finished terminal(s)");
    if purged > 0 {
        msg += &format!(", deleted {purged} free tree(s)");
    }
    if !ui::pretty() {
        s.clear();
        println!("{msg}");
        if !pending.is_empty() {
            println!("kept pending check results for {}. Recover with hp results", pending.join(", "));
        }
        if !kept.is_empty() {
            println!("kept, with unpulled work: {} (hp pull <job>, or gc --force)", kept.join(", "));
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
    if !pending.is_empty() {
        println!("{} Kept pending check results for {}. Recover with hp results", ui::warn(g.warn), pending.join(", "));
    }
    if !kept.is_empty() {
        println!("{} Kept, with work you haven't pulled: {}", ui::warn(g.warn), kept.join(", "));
        println!("  {} {}  {}", ui::accent(g.arrow), ui::accent("hp pull <job>"), ui::dim("or gc --force to drop it"));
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

fn protected(hc: &mut Hc, m: &pool::Machine, l: &Lease) -> Result<bool> {
    let Some(op) = &l.operation else { return Ok(false) };
    // Only agents can have a separate install operation. Sibling lanes
    // have a common parent but each holds a different tree.
    let parent = if l.kind == "agent" { l.parent.as_deref() } else { None };
    capacity::protects(hc, m, op, parent)
}

/// Whether the job holding a lease may still be at work: its terminal runs
/// (or can't be asked about), or it has none yet and is being set up.
fn active(hc: &mut Hc, world: &World, m: &pool::Machine, l: &Lease) -> bool {
    if protected(hc, m, l).unwrap_or(true) {
        return true;
    }
    // A check releases compute on exit, before its caller finishes
    // draining streams and collecting results. Keep that caller's tree.
    if let Some(check) = l.check.as_ref().filter(|_| l.kind == "check") {
        let owner = world.machines.iter().find(|peer| peer.id == l.by && peer.reachable());
        if check.root != m.root() || check.pid == 0
            || !owner.is_some_and(|peer| capacity::Monitor::process_gone(hc, peer, check.pid))
        {
            return true;
        }
        // A checkout sent just before a disconnect can run for 300s.
        if l.terminal.is_none() {
            return check.checkout_until.is_some_and(|until| now_ms() < until);
        }
    }
    match &l.terminal {
        Some(t) => match hc.call("terminal.get", json!({"terminal": pool::address_on(m, t)})) {
            Ok(t) => pool::is_live(&t) && pool::belongs(&t, &l.job),
            Err(e) => e.kind != "not_found",
        },
        // A preparation always reserves before taking a tree. Once
        // reconciled, a lost worker cannot be starting in this tree.
        None if l.kind == "preparation" && l.operation.is_some() => false,
        None => {
            now_ms().saturating_sub(l.since) < 3_600_000
                || world.terminals.iter().any(|t| pool::is_live(t) && pool::belongs(t, &l.job))
        }
    }
}

/// What became of a tree a job held (gc, repos rm), and that job's name.
pub enum GaveBack {
    /// The job ended and none of its work is lost (or --force): the tree
    /// is free again, or deleted with `purge`.
    Freed(String),
    /// The job still runs, or someone else is cleaning its tree up.
    Busy(String),
    /// The job ended with work you haven't pulled.
    Kept(String),
    /// A check still needs collection, even under --force.
    Pending(String),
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
    if active(hc, world, m, l) {
        return GaveBack::Busy(job);
    }
    if let Some(check) = l.check.as_ref().filter(|_| l.kind == "check") {
        #[cfg(unix)]
        if let Some(op) = &l.operation {
            let _ = crate::exec::clean_spool(hc, m, op, env);
        }
        let pending = check.pending || check.outputs
            || !matches!(sync::bring_back(hc, m, None, key, slot, &job, &l.base, "", false, env), Ok(Outcome::Same));
        #[cfg(unix)]
        crate::exec::reconcile(hc, world, m, l, pending);
        if pending {
            // A client may have disappeared after the terminal exited but
            // before it could advertise the operation for manual recovery.
            if !check.pending {
                let _ = sync::update(hc, m, key, slot, &job, |l| {
                    if let Some(check) = &mut l.check {
                        check.pending = true;
                    }
                });
            }
            return GaveBack::Pending(job);
        }
    } else if !matches!(l.kind.as_str(), "shard" | "preparation" | "cleanup") && !force {
        match sync::bring_back(hc, m, None, key, slot, &job, &l.base, "", false, env) {
            Ok(Outcome::Same) => {}
            Ok(Outcome::Changed(res)) if l.pulled.as_deref() == Some(res.as_str()) => {}
            Ok(_) => return GaveBack::Kept(job),
            Err(e) => return GaveBack::Unsure(job, e.msg),
        }
    }
    let me = sync::cleaner(l, &world.me.id);
    if !matches!(sync::swap(hc, m, key, slot, Some(&l.job), Then::Held(&me)), Ok(true)) {
        return GaveBack::Busy(job); // someone else is at it
    }
    let dropped = sync::drop_tree(hc, m, key, slot, &job, purge, env);
    let then = if purge && dropped.is_ok() { Then::Gone } else { Then::Free };
    let _ = sync::swap(hc, m, key, slot, Some(&me.job), then);
    if let Some(op) = &l.operation {
        let _ = JobContext::forget(hc, m, op);
    }
    if let Some(repo) = here.filter(|r| r.key == key) {
        repo.unpin(&job);
    }
    GaveBack::Freed(job)
}

/// Deletes a free tree, holding its slot meanwhile so nobody checks out
/// into a tree on its way out.
fn purge_free(hc: &mut Hc, world: &World, m: &pool::Machine, key: &str, slot: u32, env: &hc::Env) -> bool {
    let free = Lease {
        job: String::new(),
        kind: String::new(),
        terminal: None,
        operation: None,
        parent: None,
        base: String::new(),
        since: 0,
        by: String::new(),
        pulled: None,
        check: None,
    };
    let me = sync::cleaner(&free, &world.me.id); // job `-`: no job's refs to drop
    if !matches!(sync::swap(hc, m, key, slot, None, Then::Held(&me)), Ok(true)) {
        return false;
    }
    let dropped = sync::drop_tree(hc, m, key, slot, "", true, env).is_ok();
    let then = if dropped { Then::Gone } else { Then::Free };
    let _ = sync::swap(hc, m, key, slot, Some(&me.job), then);
    dropped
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
        assert_eq!(task_at(&s(&["agp", "codex"])), None);
        assert_eq!(task_at(&s(&["agp", "codex", "--dock", "hidden", "exec"])), None);
        assert_eq!(task_at(&s(&["agp", "codex", "exec", "Fix it"])), Some(3));
        assert_eq!(task_at(&s(&["agp", "--on-limit", "wait", "-p", "Fix it"])), Some(4));
        assert_eq!(task_at(&s(&["claude", "Fix it", "--verbose"])), Some(1));
        assert_eq!(task_at(&s(&["claude", "--model", "opus", "Fix it"])), Some(3));
        assert_eq!(task_at(&s(&["claude"])), None);
        assert_eq!(task_at(&s(&["claude", "--continue"])), None);
        assert_eq!(task_at(&s(&["claude", "--permission-mode", "default"])), None);
        assert_eq!(task_at(&s(&["claude", "-p", "Fix it", "--model", "opus"])), Some(2));
        assert_eq!(task_at(&s(&["codex", "--no-daemon", "--sandbox", "read-only", "-a", "on-request"])), None);
        assert_eq!(task_at(&s(&["codex", "-p", "settings", "Fix it"])), Some(3));
    }

    #[test]
    fn codex_options_follow_agps_own() {
        for (argv, at) in [
            (&["codex"][..], 1),
            (&["codex", "--no-daemon", "Fix it"], 2),
            (&["/opt/bin/agp", "codex"], 2),
            (&["agp", "codex", "Fix it"], 2),
            (&["agp", "codex", "exec", "Fix it"], 2),
            (&["agp", "codex", "--as", "work", "--on-limit=wait", "-m", "gpt", "Fix it"], 5),
            (&["agp", "codex", "--as", "work", "--", "Fix it"], 5),
        ] {
            let mut argv = s(argv);
            assert_eq!(codex_options(&argv), at, "{argv:?}");
            // The task stays the task with the option in.
            let task = task_at(&argv).map(|i| argv[i].clone());
            argv.splice(at..at, crate::trust::codex("/trees/a/1"));
            assert_eq!(task_at(&argv).map(|i| argv[i].clone()), task);
        }
    }

    #[test]
    fn the_footer_says_where_and_how_to_report() {
        let snap = Snap { sha: "1234567890".into(), dirty: true };
        let f = footer("fix", "studio", Some(&snap), Some("laptop/t5"));
        assert!(f.contains("job fix on studio"));
        assert!(f.contains("uncommitted changes (1234567)"));
        assert!(f.contains("hc send laptop/t5"));
        assert!(footer("fix", "local", None, None).ends_with("end with a short summary."));
    }
}
