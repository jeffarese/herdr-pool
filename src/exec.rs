//! A foreground build or test. The agent stays on its signed-in host. A
//! worker needs only hc, Git and the project's tools. No agent environment
//! or credentials travel with the snapshot.

use crate::args;
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::git::{self, Repo};
use crate::hc::{self, Env, Hc};
use crate::pool::reservation::Slot;
use crate::pool::{self, Kind, Machine, World, BASE, JOB, KIND, TREE};
use crate::sync::{self, Lease, Outcome};
use crate::{out, signal, ui};
use serde_json::json;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::time::{Duration, Instant};

mod access;
pub mod route;

const HELP: &str = "herdr-pool exec [--needs TAG] [--no-setup] -- <program> [args...]
herdr-pool exec --check [--for-agent] [--needs TAG]

Run a build or test in the foreground on a compatible worker with room.
Use this computer when no worker fits and local jobs are allowed.

  --needs TAG    require a machine tag (repeatable)
  --no-setup     skip the repository's dependency install
  --check        check hc, Git and local state, then print a suitable worker
  --for-agent    preview the host route only, without an agent checkout

The worker sees this Git checkout, including uncommitted and untracked
files, from the same relative directory. Ignored caches stay there.
Output and exit status come back here. Changed files return unstaged.
If you edited the same file, your version stays and a branch holds the
worker's version. Use non-interactive commands that need no login or stdin.

  herdr-pool exec -- cargo test --locked
  herdr-pool exec --needs big -- npm run build";

const ACTIVE: &str = "HERDR_POOL_EXEC_ACTIVE";
const AGENT_SETUP: &str = "HERDR_POOL_AGENT_SETUP";

/// `dir` is checkout's canonical path *there*. The receiving agent
/// checks it again: the agent might have moved into a different repository.
pub fn agent_env(env: &mut Env, repo: &Repo, dir: &str) {
    // A Git URL's query or fragment is not a project name. It can contain
    // private settings even when its host and user have been stripped.
    let names: Vec<_> = repo.names.iter().filter(|n| !n.contains(['?', '#']) && !n.contains("://")).collect();
    env.insert("HERDR_POOL_REPO".into(), json!([dir, repo.key, names]).to_string());
}

/// Launch-side companion to agent_env. True defers setup to the first
/// exec, false carries an explicit run --no-setup. Absence is standalone.
pub fn agent_setup(env: &mut Env, job: &str, enabled: bool) {
    env.insert(AGENT_SETUP.into(), json!([job, enabled]).to_string());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Setup {
    Normal,
    Deferred,
    Skip,
}

/// Hints alone cannot opt a local directory into an install. Require a live
/// agent in this checkout, on this core, holding this exact lease. A child
/// repo or a different terminal that inherited the hints is independent.
fn bound_setup(hc: &mut Hc, world: &World, repo: &mut Repo) -> Option<Setup> {
    let hint = std::env::var("HERDR_POOL_REPO").ok()?;
    let caller = hc::caller()?;
    let (_, slot) = repo.pool_slot()?;
    let t = world.terminals.iter().find(|t| t["address"] == caller && pool::is_live(t))?;
    let job = pool::label(t, JOB)?;
    if pool::label(t, KIND)? != "agent" || pool::label(t, TREE)? != format!("{}/{slot}", repo.key) {
        return None;
    }
    let m = &world.machines[world.find(pool::LOCAL).ok()?];
    let (doc, _) = sync::leases(hc, m).ok()?;
    let lease = doc.held(&repo.key, slot)?;
    if lease.job != job
        || lease.kind != "agent"
        || pool::label(t, BASE)? != lease.base
        || lease.terminal.as_ref().is_some_and(|id| id != &caller)
        || !repo.inherit(&hint)
    {
        return None;
    }
    let (owner, install) = serde_json::from_str::<(String, bool)>(&std::env::var(AGENT_SETUP).ok()?).ok()?;
    (owner == job).then_some(if install { Setup::Deferred } else { Setup::Skip })
}

pub fn exec(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["check", "for-agent", "no-setup"], &["needs"], true)?;
    let check = a.flag("check");
    let preview = a.flag("for-agent");
    if a.flag("help") || a.rest.is_empty() != check || (preview && !check) {
        println!("{HELP}");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    // A build script may itself use exec. It already has a slot and tree.
    if std::env::var(ACTIVE).as_deref() == Ok("1") {
        if check {
            fail!("already running inside an exec command");
        }
        return local(&a.rest);
    }
    let needs = a.list("needs");
    if check {
        // This is on the launch path of an agent. Bound discovery too, not
        // just the individual machine.exec probes. No job or lease exists
        // here; exiting closes the hc lines and cancels outstanding probes.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(choose(&needs, true, preview).map(|p| p.world.machines[p.i].name.clone()));
        });
        let name = rx.recv_timeout(Duration::from_secs(5)).map_err(|_| Error::new("worker check timed out"))??;
        println!("{name}");
        return Ok(0);
    }
    signal::install();
    let Choice { cfg, world, i, fallback, slot } = choose(&needs, false, false)?;
    let claim = slot.ok_or("no reserved slot")?;
    claim.check()?;
    let cwd = std::env::current_dir()?;
    let mut repo = Repo::find(&cwd);
    let mut setup = if std::env::var_os("HERDR_POOL_REPO").is_some() {
        claim.metadata(|line| Ok(repo.as_mut().and_then(|r| bound_setup(line, &world, r)).unwrap_or(Setup::Normal)))?
    } else {
        Setup::Normal
    };
    if a.flag("no-setup") {
        setup = Setup::Skip;
    }
    let m = &world.machines[i];
    if m.on.is_none() {
        return run_here(&a.rest, &cfg, repo.as_ref(), setup, claim);
    }
    access::checkout(&cwd).map_err(|e| access::refused(e, Some(setup)))?;
    let mut repo = repo.ok_or("a worker needs a Git checkout")?;
    let relative = cwd.strip_prefix(&repo.root).ok().and_then(|p| p.to_str()).ok_or("cannot map this directory to a worker")?;
    // A pool mirror may point to a local path. Even a normal origin may
    // carry credentials. Send only a Git bundle, never the origin URL.
    repo.origin = None;
    let started = Instant::now();
    let snap = repo.snapshot(false).map_err(|e| {
        if access::denied(&e) {
            access::refused(Error::new(format!("Cannot snapshot the checkout at {:?}", repo.root)), Some(setup))
        } else {
            e
        }
    })?;
    let job = job_id()?;
    let mut env = claim.prepare(|line| Ok(pool::env_for(line, m)))?;
    env.insert(ACTIVE.into(), "1".into());
    let mut run = Run {
        m,
        repo: &repo,
        env,
        lease: Lease {
            job,
            kind: "exec".into(),
            terminal: None,
            base: snap.sha.clone(),
            since: crate::state::now_ms(),
            by: world.me.id.clone(),
            claim: Some(claim.id().into()),
            collector: None,
            pulled: None,
        },
        slot: 0,
    };
    claim.check()?;
    // Protect the result before pinning or shipping anything. Failure to
    // open the caller's lock is still a pre-dispatch preparation failure.
    let protection = sync::Collector::hold(claim.id());
    let blocked = protection.as_ref().is_err_and(access::forbidden);
    let refusal = |error| if blocked { access::refused(error, Some(setup)) } else { error };
    let prepare = protection.map_err(lock_error).and_then(|(collector, lock)| {
        run.lease.collector = Some(collector);
        let paths = run.begin((setup != Setup::Skip).then_some(&cfg), &claim)?;
        Ok((paths, lock))
    });
    let (paths, _lock) = match prepare {
        Ok(prepared) => prepared,
        Err(_) if signal::stopped() => return Ok(130),
        Err(e) if fallback => {
            drop(claim);
            // Preparation may have taken minutes. Compete for an actual
            // local slot now, never use the old availability snapshot.
            let mut here = World::for_placement(&cfg)?;
            let local = here.find(pool::LOCAL)?;
            let Some(local_slot) = here.machines[local].reserve(Kind::Job, &cfg.defaults) else {
                return Err(refusal(e.context("worker preparation failed and local has no free slot")));
            };
            eprintln!("herdr-pool: {} could not prepare the checkout ({e}). Running locally.", m.name);
            return run_here(&a.rest, &cfg, Some(&repo), setup, local_slot);
        }
        Err(e) => return Err(refusal(e.context(&format!("preparing {}", m.name)))),
    };
    if ui::live() {
        let dirty = if snap.dirty { " with current edits" } else { "" };
        ui::step(
            ui::Tone::Accent,
            &format!("Running on {}  {}", ui::bold(&m.name), ui::dim(format!("{}{}", out::short(&snap.sha), dirty))),
            &[],
        );
    }
    let result = run.start(paths, relative, &a.rest, claim);
    if signal::stopped() {
        if let Err(e) = result {
            notice(&format!("herdr-pool: {e}"));
        }
        notice(&format!("herdr-pool: interrupted on {}", m.name));
        return Ok(130);
    }
    let (code, returned) = result?;
    if ui::live() && returned {
        let elapsed = out::span(started.elapsed().as_millis() as u64);
        let status = if code == 0 { ui::good("Finished") } else { ui::bad(format!("Exit {code}")) };
        notice(&format!("{status} on {}  {}", ui::bold(&m.name), ui::dim(elapsed)));
    }
    Ok(code)
}

fn run_here(argv: &[String], cfg: &Config, repo: Option<&Repo>, setup: Setup, claim: Slot) -> Result<i32> {
    if ui::live() {
        ui::step(ui::Tone::Accent, "Running locally", &[]);
    }
    if let Some(repo) = repo.filter(|_| setup == Setup::Deferred) {
        let (root, slot) = repo.pool_slot().ok_or("the deferred checkout changed")?;
        let root = root.to_str().ok_or("invalid checkout path")?;
        // Two builds in the agent's own tree share its warm marker. Serialize
        // the check and install only, never the builds that follow.
        let lock = std::fs::File::open(&repo.root)?;
        // SAFETY: lock owns this descriptor until the end of the block.
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error.into());
            }
            claim.check()?;
            std::thread::sleep(Duration::from_millis(50));
        }
        let snap = repo.snapshot(false)?;
        if let Some(script) = sync::exec_setup(root, repo, slot, &snap.sha, cfg) {
            let mut install = Command::new("sh");
            install.args(["-c", &script, "herdr-pool"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
            if supervise(install, &claim)? != 0 {
                fail!("local setup failed");
            }
        }
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    supervise(command, &claim)
}

/// Keep the slot (and an installer's directory lock) until the child
/// exits. A nested exec already has both a supervisor and a reserved slot.
fn supervise(mut command: Command, claim: &Slot) -> Result<i32> {
    claim.confirm()?;
    command.env_remove(AGENT_SETUP).env_remove("HERDR_POOL_REPO");
    let mut child = command.env(ACTIVE, "1").process_group(0).spawn().map_err(|e| Error {
        code: if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 },
        msg: format!("{}: {e}", command.get_program().to_string_lossy()),
    })?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(1)));
        }
        if let Err(e) = claim.check() {
            // SAFETY: this unreaped child leads its own process group.
            unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
            child.wait()?;
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn local(argv: &[String]) -> Result<i32> {
    // Keep cwd, stdio, the caller's environment and ordinary signal handling.
    let e = Command::new(&argv[0]).args(&argv[1..]).env(ACTIVE, "1").exec();
    Err(Error { code: if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }, msg: format!("{}: {e}", argv[0]) })
}

struct Choice {
    cfg: Config,
    world: World,
    i: usize,
    fallback: bool,
    slot: Option<Slot>,
}

fn lock_error(e: io::Error) -> Error {
    Error::new(format!("cannot protect the worker result at {:?} on this computer: {e}", sync::Collector::path()))
}

fn choose(needs: &[String], check: bool, preview: bool) -> Result<Choice> {
    let cfg = config::load()?;
    if check {
        sync::Collector::check().map_err(|e| {
            if access::forbidden(&e) { access::refused(lock_error(e), None) } else { lock_error(e) }
        })?;
    }
    let cwd = std::env::current_dir()?;
    let git = if preview {
        git::git(&cwd, &["--version"])
    } else {
        git::git(&cwd, &["rev-parse", "--show-toplevel", "--verify", "HEAD^{commit}"])
    };
    let mut world = World::for_placement(&cfg).map_err(access::hc)?;
    let here = world.find(pool::LOCAL)?;
    // Local usage can change in either direction during a worker copy.
    // Recount it at fallback, even if it is full now.
    let m = &world.machines[here];
    let fallback = m.eligible(needs) && m.cap(Kind::Job, &cfg.defaults) > 0;
    let (i, slot) = place(&mut world, &cfg, needs, git.is_ok(), check).map_err(|e| {
        if e.code != 130 && git.as_ref().is_err_and(access::denied) {
            access::refused(Error::new(format!("Cannot access Git at {cwd:?}")), None)
        } else {
            e
        }
    })?;
    if check && !preview {
        access::checkout(&cwd).map_err(|e| access::refused(e, None))?;
    }
    Ok(Choice { cfg, world, i, fallback, slot })
}

pub(crate) fn room(m: &Machine, cfg: &Config, needs: &[String]) -> bool {
    m.eligible(needs) && m.used(Kind::Job) < m.cap(Kind::Job, &cfg.defaults)
}

/// Keep the scheduler's ranking within the workers. Reserve local as a
/// fallback, subject to the same tags, exclusions and job limit.
fn place(world: &mut World, cfg: &Config, needs: &[String], git: bool, check: bool) -> Result<(usize, Option<Slot>)> {
    let platform = Command::new("uname").arg("-sm").output().ok().filter(|o| o.status.success()).map(|o| o.stdout);
    let worker = |m: &Machine| git && m.on.is_some() && room(m, cfg, needs) && platform.is_some();
    let checks = std::thread::scope(|s| {
        let handles: Vec<_> = world
            .machines
            .iter()
            .enumerate()
            .filter(|(_, m)| worker(m))
            .map(|(i, m)| {
                let target = m.clone();
                (
                    i,
                    s.spawn(move || {
                        Hc::probe(Duration::from_secs(2), |hc| {
                            let env = route::path(hc, &target).ok()?;
                            Some(route::tools(hc, &target, &env))
                        })
                        .flatten()
                    }),
                )
            })
            .collect();
        world.probe(worker);
        handles.into_iter().map(|(i, h)| (i, h.join().ok().flatten())).collect::<Vec<_>>()
    });
    let mut compatible = vec![false; world.machines.len()];
    for (i, found) in checks {
        if let Some(tools) = found {
            compatible[i] = tools.platform.is_some() && tools.platform == platform;
            if tools.git == Some(false) {
                world.machines[i].issue = Some("Git unavailable on login PATH".into());
            }
        }
    }
    let decision = loop {
        if signal::stopped() {
            return Err(Error::cancelled());
        }
        let decision = world.worker_decision(needs, &cfg.defaults, &compatible);
        let Some(i) = decision.pick else { break decision };
        if check {
            return Ok((i, None));
        }
        if let Some(slot) = world.machines[i].reserve(Kind::Job, &cfg.defaults) {
            return Ok((i, Some(slot)));
        }
    };
    let local = world.find(pool::LOCAL)?;
    if !check && room(&world.machines[local], cfg, needs) {
        if let Some(slot) = world.machines[local].reserve(Kind::Job, &cfg.defaults) {
            let silent = |m: &Machine| {
                m.on.is_some() && m.state == "unresponsive" && m.enabled_for(needs) && m.cap(Kind::Job, &cfg.defaults) > 0
            };
            if git && platform.is_some() && world.machines.iter().any(silent) {
                if ui::live() {
                    ui::step(ui::Tone::Warn, "A worker did not answer. Check herdr-pool status.", &[]);
                } else {
                    notice("herdr-pool: a worker did not answer. Running locally.");
                }
            }
            return Ok((local, Some(slot)));
        }
    }
    let mut reasons = decision.reasons;
    if !git {
        reasons.push("a worker needs a Git checkout with at least one commit".into());
    } else if platform.is_none() {
        reasons.push("could not identify the local OS and architecture".into());
    }
    let m = &world.machines[local];
    if !check && m.eligible(needs) {
        reasons[local] = m.issue.clone().unwrap_or_else(|| format!("jobs {}/{}", m.jobs, m.cap(Kind::Job, &cfg.defaults)));
    }
    let detail = reasons
        .into_iter()
        .enumerate()
        .map(|(i, why)| match world.machines.get(i) {
            Some(m) => format!("{} {why}", m.name),
            None => why,
        })
        .collect::<Vec<_>>()
        .join(", ");
    fail!("no compatible worker has room ({detail})");
}

/// Cross-core job names must also be safe Git ref and file components.
fn job_id() -> Result<String> {
    let mut bytes = [0; 10];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("exec-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

struct Run<'a> {
    m: &'a Machine,
    repo: &'a Repo,
    env: Env,
    lease: Lease,
    slot: u32,
}

enum Completion {
    Exited(i32, Result<()>),
    Cancelled(i32),
    Unconfirmed(i32, Error),
}

enum Missing {
    Status,
    Output(i32),
    Changes(i32),
}

// Keep setup under the same supervisor. Redirect before it starts so a
// failed setup is also visible. The final exec preserves signals and argv.
const LAUNCH: &str = r#"set -e
logs=$1 dir=$2
shift 2
exec </dev/null >"$logs/out" 2>"$logs/err"
setup=${HERDR_POOL_EXEC_SETUP:-}
unset HERDR_POOL_EXEC_SETUP
if [ -n "$setup" ]; then
  (unset HERDR_POOL_REPO HERDR_POOL_AGENT_SETUP; exec sh -c "$setup" herdr-pool) >"$logs/setup" || {
    echo 'herdr-pool: setup failed' >&2; exit 1
  }
fi
# Git omits empty directories and directories containing only ignored files.
[ -d "$dir" ] || mkdir -p "$dir"
cd "$dir"
exec "$@"
"#;

impl Run<'_> {
    /// Only this phase may fall back to local: neither setup nor the user's
    /// command has been submitted to the worker yet.
    fn begin(&mut self, setup: Option<&Config>, claim: &Slot) -> Result<(String, String)> {
        let job = &self.lease.job;
        claim.name(job)?;
        self.repo.pin(job, &self.lease.base)?;
        self.slot = sync::take(claim, self.m, &self.repo.key, &self.lease).inspect_err(|_| self.repo.unpin(job, &self.lease.base))?;
        claim.prepare(|line| self.prepare(line, setup)).inspect_err(|_| {
            if let Err(e) = self.release() {
                self.repo.unpin(&self.lease.job, &self.lease.base);
                eprintln!("herdr-pool: couldn't release {} on {} ({e}). Check herdr-pool ls --all", self.lease.job, self.m.name);
            }
        })
    }

    /// Return the command's status separately from delivery. A successful
    /// command with a failed transfer must not get a green "Finished" line.
    fn start(&mut self, (dir, logs): (String, String), relative: &str, argv: &[String], mut claim: Slot) -> Result<(i32, bool)> {
        if signal::stopped() {
            self.release()?;
            return Ok((130, false));
        }
        let mut command =
            vec!["/bin/sh".into(), "-c".into(), LAUNCH.into(), "herdr-pool".into(), logs.clone(), format!("{dir}/{relative}")];
        command.extend_from_slice(argv);
        let mut params = json!({
            "on": self.m.on, "argv": command, "env": self.env, "cwd": dir,
            "name": self.lease.job, "no_notify": true,
            "labels": {JOB: self.lease.job, KIND: self.lease.terminal_kind(), TREE: format!("{}/{}", self.repo.key, self.slot), BASE: self.lease.base},
        });
        self.env.remove("HERDR_POOL_EXEC_SETUP");
        if let Some(caller) = hc::caller() {
            params["caller"] = caller.into();
        }
        let launched = match claim.launch(self.m, params) {
            Ok(t) => t,
            Err(e) if claim.is_uncertain() => return Err(self.recover(&logs, Missing::Status, e)),
            Err(e) => {
                self.release()?;
                return Err(e);
            }
        };
        drop(claim); // the labelled live terminal counts from here
        let terminal = pool::split_address(&launched.address).1.to_string();
        self.lease.terminal = Some(terminal.clone());
        if let Err(e) = sync::bounded(|line| {
            sync::update(line, self.m, &self.repo.key, self.slot, &self.lease, |l| l.terminal = Some(terminal.clone()))
        }) {
            notice(&format!("herdr-pool: {} started but could not record its terminal: {e}", self.lease.job));
        }
        // hc can reuse a terminal id after removal. Address this job by
        // its unique name for the rest of its lifetime.
        let address = pool::address_on(self.m, &self.lease.job);
        let end = match self.follow(&address, &logs) {
            Ok(end) => end,
            Err(e) => {
                // A failed wait may have raced a recorded exit. Only
                // accept a status from this exact launch and checkout.
                let confirmed = sync::bounded(|line| {
                    self.check_tree(line)?;
                    let t = self.terminal(line)?.filter(|t| t["state"] == "finished").ok_or("exit unconfirmed")?;
                    exit_code(&t)
                });
                match confirmed {
                    Ok(code) => Completion::Exited(code, Err(e)),
                    Err(_) => return Err(self.recover(&logs, Missing::Status, e)),
                }
            }
        };
        let (code, apply) = match end {
            Completion::Exited(code, Ok(())) => (code, true),
            Completion::Exited(code, Err(e)) => {
                notice(&format!("herdr-pool: {}", self.recover(&logs, Missing::Output(code), e)));
                return Ok((code, false));
            }
            Completion::Cancelled(code) => (code, false),
            Completion::Unconfirmed(code, e) => {
                notice(&format!(
                    "herdr-pool: Could not confirm cancellation of {address} ({e}).\nExit status unknown. The command may still be running. It was not retried.\nWhen connected, check\n  herdr-pool ls --all"
                ));
                return Ok((code, false));
            }
        };
        // Once the exit status is known, a retryable transfer or cleanup
        // problem must never change it and trigger another build.
        let (report, returned) = match self.collect(apply) {
            Ok(report) => {
                if let Err(e) = self.release() {
                    notice(&format!("herdr-pool: could not finish cleaning up {} ({e}). Check herdr-pool ls --all", self.lease.job));
                }
                (report, true)
            }
            Err(e) => {
                let missing = if apply { Missing::Changes(code) } else { Missing::Status };
                (Some(format!("herdr-pool: {}", self.recover(&logs, missing, e))), false)
            }
        };
        if let Some(message) = report {
            // After a normal exit, allow a slow reader to receive the
            // entire recovery advice without holding the worker open.
            let _ = forward(&[], format!("{message}\n").as_bytes(), !apply || signal::stopped());
        }
        Ok((code, returned))
    }

    fn prepare(&mut self, hc: &mut Hc, setup: Option<&Config>) -> Result<(String, String)> {
        let (job, base) = (&self.lease.job, &self.lease.base);
        if signal::stopped() {
            return Err(Error::cancelled());
        }
        sync::ship(hc, self.m, self.repo, job, base, &self.env)?;
        if signal::stopped() {
            return Err(Error::cancelled());
        }
        let dir = sync::checkout(hc, self.m, &self.repo.key, self.slot, base, None, false, job, &self.env)?;
        let logs = sync::exec_logs(hc, self.m, job, &self.env)?;
        agent_env(&mut self.env, self.repo, &dir);
        if let Some(script) = setup.and_then(|cfg| sync::exec_setup(self.m.root(), self.repo, self.slot, base, cfg)) {
            self.env.insert("HERDR_POOL_EXEC_SETUP".into(), script);
        }
        Ok((dir, logs))
    }

    fn check_tree(&self, hc: &mut Hc) -> Result<()> {
        let (doc, _) = sync::leases(hc, self.m)?;
        let held = doc.held(&self.repo.key, self.slot);
        if held.is_some_and(|l| l.missing_proof_from(&self.lease)) {
            fail!("The checkout ownership record is incomplete.");
        }
        if !held.is_some_and(|l| l.owned_by(&self.lease)) {
            fail!("{} no longer owns its work tree", self.lease.job);
        }
        Ok(())
    }

    fn terminal(&self, hc: &mut Hc) -> Result<Option<serde_json::Value>> {
        let address = pool::address_on(self.m, &self.lease.job);
        let t = match hc.call("terminal.get", json!({"terminal": address})) {
            Ok(t) => t,
            Err(e) if e.kind == "not_found" => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let tree = format!("{}/{}", self.repo.key, self.slot);
        if !self.lease.matches(&t) || pool::label(&t, TREE) != Some(&tree)
            || self.lease.terminal.as_ref().is_some_and(|id| pool::address_on(self.m, id) != t["address"])
        {
            fail!("{address} now belongs to another job");
        }
        Ok(Some(t))
    }

    fn recover(&self, logs: &str, missing: Missing, cause: Error) -> Error {
        let job = &self.lease.job;
        let status = match missing {
            Missing::Status => "Exit status unknown. Output and changes may be incomplete.".into(),
            Missing::Output(code) => format!("Command exited {code}. Output incomplete. Changes were not returned."),
            Missing::Changes(code) => format!("Command exited {code}. Could not return the changes."),
        };
        let mut msg = format!("{status}\n{cause}\n{job} on {} was not retried.", self.m.name);
        // A dropped reply doesn't tell us whether the worker still has
        // anything. Verify on a fresh line before suggesting any named
        // commands, especially a destructive one like rm.
        let verified = sync::bounded(|hc| {
            let (doc, _) = sync::leases(hc, self.m)?;
            let held = doc.held(&self.repo.key, self.slot).ok_or("missing work tree")?;
            let read_only = held.missing_proof_from(&self.lease);
            if !read_only && !held.owned_by(&self.lease) {
                fail!("work tree changed hands");
            }
            self.terminal(hc)?.ok_or("missing terminal")?;
            let files = sync::recovery_files(hc, self.m, &self.repo.key, self.slot, &self.lease, &self.env)?;
            Ok((read_only, files))
        });
        let Ok((read_only, files)) = verified else {
            return Error::new(format!("{msg}\nCould not verify the worker result. When connected, check\n  herdr-pool ls --all"));
        };
        if matches!(missing, Missing::Status) {
            msg.push_str(&format!("\nCheck the command before taking its result\n  herdr-pool wait {job}"));
        }
        if !matches!(missing, Missing::Changes(_)) {
            if !files.is_empty() {
                msg.push_str("\nRead the available logs");
            }
            for f in ["out", "err"] {
                if files.lines().any(|line| line == f) {
                    let path = out::quote(&format!("{logs}/{f}"));
                    msg.push_str(&format!("\n  herdr-pool cat {job} {path}"));
                } else {
                    msg.push_str(&format!("\nThe worker's std{f} log is missing."));
                }
            }
        }
        if read_only {
            return Error::new(format!(
                "{msg}\nInspect the protected checkout from here\n  herdr-pool diff {job} --stat\nRead a file with herdr-pool cat {job} PATH\nReplace PATH with its name from the diff."
            ));
        }
        Error::new(format!("{msg}\nRecover changes here, then remove the job\n  herdr-pool pull {job}\n  herdr-pool rm {job}"))
    }

    fn follow(&self, address: &str, logs: &str) -> Result<Completion> {
        // A sleeping worker can stall even a short terminal.wait. Interrupt
        // the reader only. The supervisor still has a separate connection
        // to check the exact owner before stopping anything.
        let observed = Hc::interruptible(
            || if signal::stopped() { Err(Error::cancelled()) } else { Ok(()) },
            |line| self.read_output(line, address, logs),
        );
        let code = match observed {
            Err(_) if signal::stopped() => 130,
            Ok(Completion::Cancelled(code)) => code,
            other => return other,
        };
        // Do not wait on a stalled ownership read or kill acknowledgement.
        // A second interrupt cuts this check short. Leave the lease and
        // files alone unless we can confirm the exact job was stopped.
        let stop = || signal::times() > 1;
        let result = Hc::probe_until(Duration::from_secs(2), Some(&stop), |line| -> Result<()> {
            self.check_tree(line)?;
            let t = self.terminal(line)?.ok_or("missing command terminal")?;
            if pool::is_live(&t) {
                line.call("terminal.kill", json!({"terminal": address}))?;
            }
            Ok(())
        });
        Ok(match result {
            Some(Ok(())) => Completion::Cancelled(code),
            Some(Err(e)) => Completion::Unconfirmed(code, e),
            None => Completion::Unconfirmed(code, "worker check interrupted or timed out".into()),
        })
    }

    fn read_output(&self, hc: &mut Hc, address: &str, logs: &str) -> Result<Completion> {
        let mut output = Output::default();
        let mut timeout = 0.15;
        loop {
            if signal::stopped() {
                return Err(Error::cancelled());
            }
            let r = hc.call("terminal.wait", json!({"terminal": address, "timeout": timeout}))?;
            let end = match r["reason"].as_str() {
                Some("timeout") => None,
                Some("exit") => Some(exit_code(&r)?),
                _ => fail!("lost contact with {address}: {}", r["reason"]),
            };
            let delivery = output.drain(hc, self.m, logs, end.is_none());
            if let Some(code) = end {
                let delivered = delivery.and_then(|d| match d {
                    Delivery::Failed(e) => Err(e.into()),
                    _ => Ok(()),
                });
                return Ok(Completion::Exited(code, delivered));
            }
            timeout = match delivery? {
                Delivery::Idle => (timeout * 2.0_f64).min(1.0),
                Delivery::Wrote => 0.15,
                Delivery::Failed(e) => {
                    notice(&format!("herdr-pool: cannot deliver command output ({e}), stopping {}", self.lease.job));
                    let code = if e.kind() == io::ErrorKind::BrokenPipe { 128 + libc::SIGPIPE } else { 1 };
                    return Ok(Completion::Cancelled(code));
                }
            };
        }
    }

    fn collect(&self, apply: bool) -> Result<Option<String>> {
        let (job, base) = (&self.lease.job, &self.lease.base);
        let branch = format!("pool/{job}");
        let dst = format!("refs/heads/{branch}");
        // The worker has stopped. A stalled transfer can be cancelled on
        // its own line, leaving the tree and logs available for recovery.
        // After cancelling a running command, still save its partial edits
        // on a branch unless the caller interrupts a second time.
        let stops = if apply { 0 } else { signal::times() };
        let outcome = Hc::interruptible(
            || if signal::times() > stops { Err(Error::new("file transfer interrupted")) } else { Ok(()) },
            |line| {
                self.check_tree(line)?;
                sync::bring_back(line, self.m, Some(self.repo), &self.repo.key, self.slot, job, base, &dst, false, &self.env)
            },
        )?;
        let Outcome::Fetched(result) = outcome else { return Ok(None) };
        let mut report = String::new();
        if apply && !signal::stopped() {
            match self.repo.return_files(base, &result) {
                Ok(files) => {
                    if files.applied > 0 && ui::live() {
                        ui::done(&format!("Returned {} to this checkout, unstaged", out::plural(files.applied, "file")));
                    }
                    if files.conflicts.is_empty() {
                        git::git(&self.repo.root, &["update-ref", "-d", &dst, &result])?;
                        return Ok(None);
                    }
                    report.push_str("herdr-pool: kept your concurrent edits to\n");
                    for p in files.conflicts {
                        report.push_str(&format!("  {p:?}\n"));
                    }
                }
                Err(e) => report.push_str(&format!("herdr-pool: couldn't safely apply the worker's changes: {e}\n")),
            }
        }
        report.push_str(&format!(
            "herdr-pool: worker changes saved on {branch}. Review with\n  git diff {base}..{branch}\nTo take a worker file after review, run\n  git restore --source={branch} --worktree -- <path>"
        ));
        Ok(Some(report))
    }

    fn release(&self) -> Result<()> {
        let (key, job) = (&self.repo.key, &self.lease.job);
        let cleaner = sync::cleaner(&self.lease, &self.lease.by);
        // The terminal check and removal, two CASes and a guarded drop
        // take nine round trips. Give them a single bounded window on
        // slower links, still interruptible even after cancellation.
        let stops = signal::times();
        let stop = || signal::times() > stops;
        Hc::probe_until(Duration::from_secs(5), Some(&stop), |hc| {
            let remove = self.lease.terminal.is_some() && self.terminal(hc)?.is_some();
            if !sync::finish_owned(hc, self.m, key, self.slot, &self.lease, &cleaner)? {
                fail!("tree lease changed hands");
            }
            // From here the result has been delivered (or never started)
            // and only the cleaner remains. A lost DROP reply must not
            // leave a permanent pin in the caller's repository.
            self.repo.unpin(job, &self.lease.base);
            if remove {
                let address = pool::address_on(self.m, job);
                if let Err(e) = hc.call("terminal.rm", json!({"terminal": address})) {
                    if e.kind != "not_found" {
                        notice(&format!("herdr-pool: could not remove {address}: {}", e.message));
                    }
                }
            }
            sync::drop_tree(hc, self.m, key, self.slot, &cleaner, false, &self.env)
        }).ok_or("worker cleanup interrupted or timed out")?
    }
}

fn exit_code(r: &serde_json::Value) -> Result<i32> {
    r["exit_code"]
        .as_i64()
        .or_else(|| r["signal"].as_i64().map(|s| 128 + s))
        .map(|code| code as i32)
        .ok_or_else(|| Error::new("hc did not report an exit status"))
}

// terminal.read is a screen (wrapping, escapes and bounded scrollback).
// Use the terminal for supervision and small machine.exec calls for the
// bytes. Return *both* streams over its 8 MB stdout; stderr only keeps 1 MB.
// Count first so output appended mid-read belongs to the next chunk.
const READ: &str = r#"set -e
cd "$1"
count() {
  size=$(wc -c < "$1")
  n=$((size - $2))
  [ "$n" -ge 0 ] || exit 1
  if [ "$n" -gt "$3" ]; then n=$3; fi
  echo "$n"
}
o=$(count out "$2" "$4")
e=$(count err "$3" "$4")
echo "$o $e"
if [ "$o" -gt 0 ]; then tail -c "+$(($2+1))" out | head -c "$o"; fi
if [ "$e" -gt 0 ]; then tail -c "+$(($3+1))" err | head -c "$e"; fi
"#;

const CHUNK: usize = 3 << 20;

fn writable(fds: [RawFd; 2], timeout: i32) -> io::Result<[bool; 2]> {
    let mut pipes = fds.map(|fd| libc::pollfd { fd, events: libc::POLLOUT, revents: 0 });
    // SAFETY: pipes holds two writable pollfd structs. Negative fds
    // disable streams with nothing pending.
    if unsafe { libc::poll(pipes.as_mut_ptr(), 2, timeout) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok([false; 2]);
        }
        return Err(err);
    }
    if pipes.iter().any(|p| p.revents & (libc::POLLHUP | libc::POLLERR) != 0) {
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    // Darwin can report POLLNVAL even on a valid /dev/null. Let write
    // report any actual error on such descriptors.
    Ok(pipes.map(|p| p.revents != 0))
}

/// Forward whichever stream can make progress. Check again after each
/// pipe-sized write, even for 2>&1 where both share a pipe. Never set
/// O_NONBLOCK on an open file description shared with the calling shell.
fn forward(out: &[u8], err: &[u8], diagnostic: bool) -> io::Result<()> {
    let mut pending = [(libc::STDOUT_FILENO, out), (libc::STDERR_FILENO, err)];
    while pending.iter().any(|(_, bytes)| !bytes.is_empty()) {
        if !diagnostic && signal::stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let fds = pending.map(|(fd, b)| if b.is_empty() { -1 } else { fd });
        let ready = writable(fds, if signal::stopped() { 0 } else { 100 })?;
        let Some(i) = ready.iter().position(|&ok| ok) else {
            if diagnostic {
                return Ok(());
            }
            continue;
        };
        let (fd, bytes) = pending[i];
        let len = bytes.len().min(libc::PIPE_BUF);
        // SAFETY: len is within the live byte slice.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), len) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if diagnostic || !matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                return Err(err);
            }
        } else if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        } else {
            pending[i].1 = &bytes[n as usize..];
            pending.swap(0, 1);
        }
    }
    Ok(())
}

// Cleanup must finish even when stderr itself is full, closed or merged
// with the broken stdout pipe.
fn notice(message: &str) {
    let _ = forward(&[], format!("{message}\n").as_bytes(), true);
}

enum Delivery {
    Idle,
    Wrote,
    Failed(io::Error),
}

#[derive(Default)]
struct Output {
    stdout: u64,
    stderr: u64,
}

impl Output {
    fn drain(&mut self, hc: &mut Hc, m: &Machine, logs: &str, live: bool) -> Result<Delivery> {
        // The reader can close after its first line and the job can then
        // run silently for hours. Don't rely on another write to find out.
        if live {
            let out = if self.stdout > 0 { libc::STDOUT_FILENO } else { -1 };
            let err = if self.stderr > 0 { libc::STDERR_FILENO } else { -1 };
            if let Err(e) = writable([out, err], 0) {
                return Ok(Delivery::Failed(e));
            }
        }
        let mut result = Delivery::Idle;
        loop {
            let args = [logs, &self.stdout.to_string(), &self.stderr.to_string(), &CHUNK.to_string()];
            let r = hc.sh(m.on.as_deref(), READ, &args, &Env::new(), 15.0)?;
            if !r.ok() || r.truncated {
                fail!("reading output from {}: {}", m.name, r.why());
            }
            let (out, err) = split_output(&r.stdout).ok_or("short or malformed command output from hc")?;
            if let Err(e) = forward(out, err, false) {
                return Ok(Delivery::Failed(e));
            }
            self.stdout += out.len() as u64;
            self.stderr += err.len() as u64;
            if !out.is_empty() || !err.is_empty() {
                result = Delivery::Wrote;
            }
            if signal::stopped() || (out.len() < CHUNK && err.len() < CHUNK) {
                return Ok(result);
            }
        }
    }
}

fn split_output(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let newline = bytes.iter().position(|b| *b == b'\n')?;
    let (a, b) = std::str::from_utf8(&bytes[..newline]).ok()?.split_once(' ')?;
    let (a, b) = (a.parse::<usize>().ok()?, b.parse::<usize>().ok()?);
    let payload = &bytes[newline + 1..];
    if a > CHUNK || b > CHUNK || payload.len() != a + b {
        return None;
    }
    Some(payload.split_at(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_streams_have_exact_checked_lengths() {
        assert_eq!(split_output(b"3 2\n\x00\n\xff\r\n"), Some((&b"\x00\n\xff"[..], &b"\r\n"[..])));
        assert_eq!(split_output(b"0 0\n"), Some((&[][..], &[][..])));
        for malformed in ["no header", "0 1\n", "1 0\nxx", "1 -1\nx", "18446744073709551615 1\n"] {
            assert!(split_output(malformed.as_bytes()).is_none());
        }
    }

    #[test]
    fn exit_status_includes_signals_and_never_guesses_success() {
        assert_eq!(exit_code(&json!({"exit_code": 37})).unwrap(), 37);
        assert_eq!(exit_code(&json!({"signal": 15})).unwrap(), 143);
        assert!(exit_code(&json!({})).is_err());
    }

    #[test]
    fn agent_handoff_contains_only_the_checkout_and_setup_choice() {
        let repo = Repo {
            root: "/laptop/shop".into(),
            key: "team-shop".into(),
            names: vec!["Team/shop".into(), "shop".into()],
            origin: Some("https://example.invalid/Team/shop".into()),
        };
        let mut env = Env::new();
        agent_env(&mut env, &repo, "/host/trees/team-shop/1");
        agent_setup(&mut env, "checkout", true);
        assert_eq!(env.len(), 2);
        assert_eq!(env["HERDR_POOL_REPO"], r#"["/host/trees/team-shop/1","team-shop",["Team/shop","shop"]]"#);
        assert_eq!(env[AGENT_SETUP], r#"["checkout",true]"#);
        agent_setup(&mut env, "checkout", false);
        assert_eq!(env[AGENT_SETUP], r#"["checkout",false]"#);
    }
}
