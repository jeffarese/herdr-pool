//! Synchronous checks from a shared agent. Only a proven local permission
//! failure opening the first hc connection may select the sandbox fallback.
mod admit;
mod local;
mod remote;
mod result;
mod streams;
mod tree;

pub(crate) use remote::reconcile;
pub(crate) use local::supervise_local;
pub(crate) use result::build;
pub(crate) use result::command as results;
pub(crate) use streams::clean as clean_spool;

use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::config::{self, Config};
use crate::context::{self, JobContext};
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::hc::{self, CheckConnect, Hc};
use crate::pool::{self, Machine, World};
use crate::prepare::Parent;
use crate::{readiness, signal};
use admit::Budget;
use serde_json::json;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

pub(crate) use crate::activity::MAX_ADMISSION_MS;

const HELP: &str = "herdr-pool exec -- <command> [args...]

Run an approved check from a shared agent's pool tree with its latest edits
and current working directory. Ordinary checks such as pytest -q can route
automatically. Only checks with /dev/null as input can use a helper.
The pool tries a compatible helper with Python 3 and the project tools,
then the agent host if it has compute capacity. See herdr-pool ls --all.

Source changes return to the agent tree even on failure. To keep a command
on the host or return an ignored build file, see herdr-pool help config.
If edits conflict, use herdr-pool results to recover the held changes.
For an unknown outcome, check the terminal before considering a retry.";

#[derive(Debug)]
pub(crate) enum Failure {
    /// No request was sent. A wrapper can run the approved original once in the
    /// same sandbox. Never infer this from an error message or exit code.
    SandboxBlocked,
    /// Only read-only discovery was attempted. hc's stderr and exit
    /// status cannot prove that the sandbox rejected its connection.
    Discovery,
    Other(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

/// A wrapper uses this same operation through routing and native reporting.
pub(crate) struct Invocation {
    pub operation: String,
    budget: Budget,
}

impl Invocation {
    pub(crate) fn configured(start: Instant) -> Result<Self> {
        let timeout = std::env::var("HERDR_POOL_COMMAND_TIMEOUT_MS")
            .ok()
            .map(|s| {
                s.parse::<u64>()
                    .map(Duration::from_millis)
                    .map_err(|_| Error::usage("expected a command timeout in milliseconds"))
            })
            .transpose()?;
        Ok(Self { operation: context::new_id()?, budget: Budget::new(start, timeout) })
    }

    pub(crate) fn run(self, argv: &[String], expected: Option<&str>) -> std::result::Result<Outcome, Failure> {
        if argv.first().is_none_or(|s| s.is_empty()) {
            return Err(Error::usage(HELP).into());
        }
        let local = hc::caller()
            .filter(|s| crate::policy::valid_name(s))
            .ok_or_else(|| Error::new("check never ran. Use exec inside a shared agent terminal"))?;
        let limit = &self.budget.admission;
        if limit.remaining().is_zero() {
            return Err(never(Reason::TimedOut).into());
        }
        let mut hc = Hc::for_check(limit).map_err(|why| match why {
            CheckConnect::Blocked => Failure::SandboxBlocked,
            CheckConnect::Unavailable => {
                Failure::Other(Error::new("check never ran. Could not start hc. Check its installation and PATH."))
            }
        })?;
        let cfg = config::load().map_err(|_| never(Reason::Denied))?;
        let world = World::discover(&mut hc, &cfg).map_err(|_| {
            if limit.remaining().is_zero() {
                Failure::Other(Error::new(
                    "check never ran. The deadline expired while contacting hc, before slot selection. Check hc server status in the agent shell and its sandbox permissions.",
                ))
            } else {
                Failure::Discovery
            }
        })?;
        let host = &world.machines[0];
        let terminal = hc.call("terminal.get", json!({"terminal":local})).map_err(|_| never(Reason::Disconnected))?;
        let op = pool::label(&terminal, pool::OPERATION).ok_or_else(|| never(Reason::Denied))?;
        if expected.is_some_and(|id| id != op) {
            return Err(never(Reason::Denied).into());
        }
        let agent = JobContext::read(&mut hc, host, op)
            .map_err(|_| never(Reason::Disconnected))?
            .ok_or_else(|| never(Reason::Denied))?;
        let parent = Parent::new(&local, &agent, hc);
        let current = parent.terminal().map_err(never)?;
        let mut job = agent.clone();
        job.operation_id = self.operation;
        job.validate().map_err(|_| never(Reason::Denied))?;
        let call = Call { parent, job, host, argv, budget: self.budget, cfg: &cfg };
        call.during_admission(call.entry(State::Waiting));
        let project = call.project(&current).map_err(|reason| call.stopped(reason))?;
        call.place(&project)
    }
}

struct Call<'a> {
    parent: Parent<'a>,
    job: JobContext,
    host: &'a Machine,
    argv: &'a [String],
    budget: Budget,
    cfg: &'a Config,
}

struct Project {
    repo: Repo,
    mirror: std::path::PathBuf,
    relative: String,
}

impl Call<'_> {
    fn project(&self, terminal: &serde_json::Value) -> std::result::Result<Project, Reason> {
        let (repo, _, mirror) = self.parent.source(self.host, terminal).map_err(|_| Reason::Denied)?;
        let cwd = std::env::current_dir().and_then(|p| p.canonicalize()).map_err(|_| Reason::MissingInput)?;
        let relative = cwd.strip_prefix(&repo.root).ok().and_then(|p| p.to_str()).ok_or(Reason::MissingInput)?;
        if !relative.is_empty() && !context::relative_file(relative) {
            return Err(Reason::MissingInput);
        }
        Ok(Project { repo, mirror, relative: relative.into() })
    }

    fn revalidate(&self, project: &Project) -> std::result::Result<(), Reason> {
        let current = self.project(&self.parent.terminal()?)?;
        if current.repo.root != project.repo.root
            || current.mirror != project.mirror
            || current.relative != project.relative
        {
            return Err(Reason::Denied);
        }
        Ok(())
    }

    fn entry(&self, state: State) -> Entry {
        let mut entry = Entry::new(&self.job, Kind::Check, state);
        if state == State::Waiting {
            let left = self.budget.admission.remaining().as_millis() as u64;
            entry.waiting_until_ms = Some(entry.created_ms.saturating_add(left));
        }
        entry
    }

    fn during_admission(&self, entry: Entry) {
        if let Ok(mut hc) = Hc::connect_until(&self.budget.admission.capped(Duration::from_millis(400))) {
            let _ = entry.record_with(&mut hc);
        }
    }

    fn stopped(&self, reason: Reason) -> Failure {
        let reason = if self.budget.admission.remaining().is_zero()
            && matches!(reason, Reason::NoCapacity | Reason::Disconnected | Reason::HelperBusy)
        {
            Reason::TimedOut
        } else {
            reason
        };
        let entry = self.entry(State::NeverStarted).because(reason);
        // Both bookkeeping attempts share one short window, including after a slow checkout.
        let limit = &self.budget.reporting();
        for _ in 0..2 {
            if limit.remaining().is_zero()
                || Hc::connect_until(limit).and_then(|mut hc| entry.record_with(&mut hc)).is_ok()
            {
                break;
            }
        }
        Failure::Other(never(reason))
    }

    fn unknown(&self, machine: &Machine) -> Failure {
        let _ = self.entry(State::Unknown).because(Reason::LostReply).record();
        Error::new(format!(
            "check outcome unknown on {}. Check herdr-pool ls before retrying. The pool did not repeat the command",
            crate::activity::name(&machine.name)
        ))
        .into()
    }
}

fn never(reason: Reason) -> Error {
    let hint = match reason {
        Reason::TimedOut => "no slot became available before the admission deadline",
        Reason::NoCapacity | Reason::HelperBusy => "no eligible compute slot is free. Check herdr-pool status",
        Reason::Denied => "permission denied or this terminal no longer owns its shared tree",
        Reason::Disconnected => "the pool could not confirm the connection",
        other => other.label(),
    };
    Error::new(format!("check never ran. {hint}"))
}

pub(crate) fn discovery_error() -> Error {
    Error::new("check never ran. Could not read the pool.\nYour sandbox may be blocking hc.")
}

pub(crate) fn command(args: &[String]) -> Result<i32> {
    if matches!(args, [help] if help == "--help" || help == "-h") {
        println!("{HELP}");
        return Ok(0);
    }
    let [sep, prog, rest @ ..] = args else { return Err(Error::usage(HELP)) };
    if sep != "--" || prog.is_empty() {
        return Err(Error::usage(HELP));
    }
    if native_input() {
        let err = Command::new(prog).args(rest).exec();
        return Err(Error {
            code: if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 },
            msg: err.to_string(),
        });
    }
    signal::install();
    let result = Invocation::configured(Instant::now())?.run(&args[1..], None);
    match result {
        Ok(outcome) => Ok(exit_code(outcome)),
        Err(Failure::SandboxBlocked) => Err(never(Reason::SandboxBlocked)),
        Err(Failure::Discovery) => Err(discovery_error()),
        Err(Failure::Other(error)) => Err(error),
    }
}

/// Never consume a byte to determine if the agent redirected stdin.
pub(crate) fn native_input() -> bool {
    if std::io::stdin().is_terminal() {
        return true;
    }
    use std::os::fd::AsFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Ok(input) = std::io::stdin().as_fd().try_clone_to_owned().and_then(|fd| std::fs::File::from(fd).metadata())
    else {
        return true;
    };
    !input.file_type().is_char_device() || std::fs::metadata("/dev/null").map_or(true, |dev| dev.rdev() != input.rdev())
}

pub(crate) fn exit_code(outcome: Outcome) -> i32 {
    match outcome {
        Outcome::Exit(code) => code,
        Outcome::Signal(n)
            if (1..=64).contains(&n) && !matches!(n, libc::SIGSTOP | libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU) =>
        {
            // SAFETY: only re-raise a terminating child signal, in this
            // process, after the reservation and files have been settled.
            unsafe {
                libc::signal(n, libc::SIG_DFL);
                libc::raise(n);
            }
            128 + n
        }
        Outcome::Cancelled => 130,
        Outcome::Success => 0,
        _ => 1,
    }
}

fn machine_name(m: &Machine) -> &str {
    crate::activity::name(if m.on.is_none() && !m.host.is_empty() { &m.host } else { &m.name })
}

fn describe(m: &Machine, outcome: Outcome) {
    let name = machine_name(m);
    match outcome {
        Outcome::Exit(0) => {}
        Outcome::Exit(code) => eprintln!("herdr-pool: check on {} exited with code {code}", name),
        Outcome::Signal(sig) => eprintln!("herdr-pool: check on {} ended by signal {sig}", name),
        Outcome::Cancelled => eprintln!("herdr-pool: check on {} was cancelled", name),
        _ => {}
    }
}

fn reconnect() -> Result<Hc> {
    Hc::connect_until(&readiness::deadline())
}
