//! Optional warming runs inside an hc terminal on the signed-in host.
//! No laptop process, shell hook, agent login or permanent service is needed.
mod route;
#[cfg(all(test, unix))]
mod tests;
mod tree;

use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::config;
use crate::context::{self, JobContext};
use crate::error::Result;
use crate::git::{git, Repo};
use crate::hc::{Deadline, Env, Hc};
use crate::policy::valid_name;
use crate::pool::{self, label, Machine, World, BASE, HOST, JOB, KIND, OPERATION, PARENT, TREE};
use crate::{readiness, signal, sync};
pub(crate) use route::{reserve, Destination, Plan};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::{Duration, Instant};

/// Warm up independently of the caller. Never repeat an
/// unacknowledged terminal.run. The worker has no pool job label and
/// consumes no slot. Only its admitted work on a helper does.
pub(crate) fn start(host: &Machine, job: &JobContext, local: &str, dir: &str, env: &Env) {
    if job.targets.len() < 2 || !valid_name(local) {
        return;
    }
    let argv = if host.on.is_some() {
        json!(["/bin/sh", "-c", "exec herdr-pool __prepare \"$@\"", "herdr-pool", job.operation_id, local])
    } else {
        let Ok(bin) = std::env::current_exe() else { return };
        json!([bin, "__prepare", job.operation_id, local])
    };
    let mut params = json!({
        "argv": argv, "cwd":dir, "env":crate::transfer::remote_env(env),
        "labels": {"herdr-pool.worker":job.operation_id},
        "no_notify":true, "keep":false, "rm":true, "outlive_parent":true
    });
    if let Some(on) = &host.on {
        params["on"] = on.as_str().into();
    }
    let limit = Deadline::new(Instant::now() + Duration::from_secs(1));
    if let Ok(mut hc) = Hc::connect_until(&limit) {
        let _ = hc.call("terminal.run", params);
    }
}

pub(crate) fn command(args: &[String]) -> Result<i32> {
    let [operation, local] = args else { return Ok(2) };
    if !context::is_id(operation) || !valid_name(local) {
        return Ok(2);
    }
    signal::install();
    let mut hc = Hc::with_timeout(Duration::from_secs(3))?;
    let world = World::discover(&mut hc, &config::Config::default())?;
    let host = &world.machines[0];
    let Some(job) = JobContext::read(&mut hc, host, operation)? else { return Ok(1) };
    let child = job.next_operation()?;
    let parent = Parent::new(local, &job, hc);
    let entry = |state| Entry::new(&child, Kind::Preparation, state);
    let _ = entry(State::Waiting).record();
    let result = parent.run(host, &child);
    // Keep diagnostics, paths, setup commands and shell output private.
    let last = match result {
        Err(why) => entry(State::NeverStarted).because(why),
        Ok(done) => done,
    };
    let _ = last.record();
    drop(parent);
    #[cfg(unix)]
    crate::wrappers::until_exit(&job, local);
    Ok(0)
}

pub(crate) struct Parent<'a> {
    pub(crate) local: &'a str,
    job: &'a JobContext,
    stopped: Cell<Option<Reason>>,
    control: RefCell<Hc>,
}

impl<'a> Parent<'a> {
    pub(crate) fn new(local: &'a str, job: &'a JobContext, control: Hc) -> Self {
        Self { local, job, stopped: Cell::new(None), control: RefCell::new(control) }
    }

    #[cfg(unix)]
    pub(crate) fn supervise(&self) {
        self.control.borrow_mut().supervise();
    }

    pub(crate) fn wait(&self, seconds: f64) -> std::result::Result<(), Reason> {
        self.control.borrow_mut().call("terminal.wait", json!({"terminal":self.local, "timeout":seconds}))
            .map(|_| ()).map_err(|_| Reason::Disconnected)
    }

    pub(crate) fn terminal(&self) -> std::result::Result<Value, Reason> {
        if signal::stopped() {
            return Err(Reason::Cancelled);
        }
        let t = self.control.borrow_mut().call("terminal.get", json!({"terminal": self.local})).map_err(|e| {
            if e.kind == "not_found" {
                Reason::ParentExited
            } else {
                Reason::Disconnected
            }
        })?;
        if !pool::is_live(&t)
            || label(&t, KIND) != Some("agent")
            || label(&t, HOST) != Some(&self.job.host_id)
            || label(&t, PARENT) != Some(&self.job.parent_id)
            || label(&t, OPERATION) != Some(&self.job.operation_id)
        {
            return Err(Reason::ParentExited);
        }
        Ok(t)
    }

    pub(crate) fn check(&self) -> std::result::Result<(), Reason> {
        if let Some(why) = self.stopped.get() {
            return Err(why);
        }
        self.terminal().map(|_| ()).inspect_err(|why| self.stopped.set(Some(*why)))
    }

    /// The immutable base stays valid even when the agent is already
    /// editing. Never derive the repo key or an origin from this checkout.
    pub(crate) fn source(&self, host: &Machine, t: &Value) -> Result<(Repo, String, std::path::PathBuf)> {
        let key = &self.job.repo.as_ref().ok_or("no repository")?.key;
        let (tree, number) = label(t, TREE).and_then(|s| s.split_once('/')).ok_or("missing tree")?;
        let slot: u32 = number.parse().ok().filter(|n| *n > 0).ok_or("invalid slot")?;
        let (leases, _) = sync::leases(&mut self.control.borrow_mut(), host)?;
        let held = leases.held(key, slot).ok_or("tree already released")?;
        if key != tree
            || held.kind != "agent"
            || held.by != self.job.caller_id
            || held.terminal.as_deref() != Some(self.local)
            || held.operation.as_ref() != Some(&self.job.operation_id)
            || held.parent.as_ref() != Some(&self.job.parent_id)
            || label(t, JOB) != Some(&held.job)
            || label(t, BASE) != Some(&held.base)
            || !matches!(held.base.len(), 40 | 64)
            || !held.base.bytes().all(|b| b.is_ascii_hexdigit())
        {
            fail!("unexpected agent tree");
        }
        let root = self.job.targets[&host.id].local_root();
        let dir = root.join("trees").join(key).join(slot.to_string()).canonicalize()?;
        let mirror = root.join("repos").join(format!("{key}.git")).canonicalize()?;
        let actual = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        if !std::env::current_dir()?.canonicalize()?.starts_with(&dir) || Path::new(&actual).canonicalize()? != mirror {
            fail!("unexpected agent mirror");
        }
        let repo = Repo { root: dir, key: key.clone(), names: vec![], origin: None };
        if repo.pinned(&held.job).as_ref() != Some(&held.base) {
            fail!("agent base changed");
        }
        Ok((repo, held.base.clone(), mirror))
    }

    fn choose(&self, child: &JobContext, plan: &Plan) -> std::result::Result<Destination, Reason> {
        let cfg = config::load().map_err(|_| Reason::Denied)?;
        let since = Instant::now();
        let mut interval = 0.25_f64;
        loop {
            self.check()?;
            match reserve(child, plan, &cfg, &readiness::deadline()) {
                Err(Reason::HelperBusy) => {}
                result => return result,
            }
            if since.elapsed().as_secs() >= 600 {
                return Err(Reason::TimedOut);
            }
            if interval == 0.25 {
                let _ = Entry::new(child, Kind::Preparation, State::Waiting).because(Reason::HelperBusy).record();
            }
            // No compute slot or tree held while queueing. Wake immediately
            // on parent exit, with bounded backoff on a full helper.
            self.wait(interval)?;
            interval = (interval * 2.0).min(1.0);
        }
    }

    fn run(&self, host: &Machine, child: &JobContext) -> std::result::Result<Entry, Reason> {
        let terminal = self.terminal()?;
        let (mut repo, sha, mirror) = self.source(host, &terminal).map_err(|_| Reason::MissingInput)?;
        let plan = Plan::new(&repo, &sha, child.repo.as_ref().ok_or(Reason::MissingInput)?, None)?;
        // Pin, bundle and unpin in the bare mirror, even if the agent's
        // working directory is removed or reused during this transfer.
        repo.root = mirror;
        let mut dest = self.choose(child, &plan)?;
        let entry = |state| Entry::new(child, Kind::Preparation, state);
        let _ = entry(State::Dispatching).record();
        let result = dest.warm(self, child, &repo, &sha, &plan);
        let finish = entry(State::Finished).on(&dest.machine.id);
        Ok(match result {
            Ok(sync::Setup::Warm) => finish.outcome(Outcome::Success).because(Reason::Warm),
            Ok(sync::Setup::Ran) => finish.outcome(Outcome::Success),
            Err(Reason::LostReply) => entry(State::Unknown).on(&dest.machine.id).because(Reason::LostReply),
            Err(why @ (Reason::Cancelled | Reason::ParentExited)) => finish.outcome(Outcome::Cancelled).because(why),
            Err(why) => finish.outcome(Outcome::Failed).because(why),
        })
    }
}
