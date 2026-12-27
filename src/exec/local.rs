//! An admitted fallback stays in the invoking sandbox. A private supervisor
//! owns the slot and watches the CLI's pipe even if that CLI is SIGKILLed.
//! Neither hc nor a terminal starts the program on the user's behalf.
use super::{describe, machine_name, never, Budget, Call, Failure, Project};
use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::capacity::Permit;
use crate::error::{Error, Result};
use crate::hc::{Deadline, Hc};
use crate::pool::{Machine, World};
use crate::{signal, state};
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

fn release(permit: &mut Permit, host: &Machine, limit: &Deadline) {
    // Retries compare the same owner. They share one cleanup deadline
    // even if the first write succeeded and only its reply was lost.
    let mut cancel = |d| Hc::connect_until(d).and_then(|mut hc| permit.cancel(&mut hc, host));
    let first = limit.capped(limit.remaining() / 2);
    let _ = cancel(&first).or_else(|_| cancel(limit));
}

fn outcome(status: ExitStatus) -> Outcome {
    status.signal().map(Outcome::Signal).unwrap_or_else(|| Outcome::Exit(status.code().unwrap_or(1)))
}

impl Call<'_> {
    pub(super) fn local(&self, mut permit: Permit, why: Reason, project: &Project, limit: &Deadline) -> std::result::Result<Outcome, Failure> {
        if let Err(reason) = self.revalidate(project) {
            release(&mut permit, self.host, &self.budget.cleanup());
            return Err(self.stopped(reason));
        }
        let left = limit.remaining();
        if left.is_zero() {
            release(&mut permit, self.host, &self.budget.cleanup());
            return Err(self.stopped(Reason::TimedOut));
        }
        // The child's exit status cannot tell us whether it took the
        // reservation. Both sides of the handoff must share the same end.
        let cleanup = self.budget.cleanup();
        let now = state::now_ms();
        let end = now.saturating_add(left.as_millis() as u64);
        let cleanup_end = now.saturating_add(cleanup.remaining().as_millis() as u64);
        let launch = std::env::current_exe().and_then(|bin| {
            // macOS may return the job's "cargo" symlink here. This
            // process must enter the supervisor, never the tool wrapper.
            Command::new(bin.canonicalize()?)
                .arg0("herdr-pool")
                .args(["__local", &self.job.operation_id, &self.job.parent_id])
                .arg(serde_json::to_string(&why)?)
                .arg(end.to_string())
                .arg(cleanup_end.to_string())
                .args(self.argv)
                .stdin(Stdio::piped())
                .process_group(0)
                .spawn()
        });
        let Ok(mut guard) = launch else {
            release(&mut permit, self.host, &cleanup);
            return Err(self.stopped(Reason::Denied));
        };
        self.parent.supervise();
        let status = loop {
            match guard.try_wait() {
                Ok(Some(status)) => break status,
                Err(_) => return Err(self.unknown(self.host)),
                Ok(None) => {}
            }
            if let Err(why) = self.parent.check().and_then(|_| self.parent.wait(0.10)) {
                let code = match why {
                    Reason::ParentExited => 1,
                    Reason::Disconnected => 2,
                    _ => 0,
                };
                if let Some(mut pipe) = guard.stdin.take() {
                    let _ = pipe.write_all(&[code]);
                }
                break guard.wait().map_err(|_| self.unknown(self.host))?;
            }
        };
        if !status.success() {
            // Cover failure before handoff. The exact owner comparison
            // prevents a stale token from freeing the supervisor's slot.
            release(&mut permit, self.host, &cleanup);
        }
        Ok(outcome(status))
    }
}

/// A byte is an explicit cancellation. EOF includes an uncatchable signal
/// on the caller. The check itself receives only /dev/null as before.
fn cancelled(timeout_ms: i32) -> Option<Reason> {
    let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // SAFETY: fd is a single live descriptor entry for this call.
    let ready = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
    if signal::stopped() || ready < 0 {
        return Some(Reason::Cancelled);
    }
    if ready == 0 {
        return None;
    }
    let mut byte = [0];
    let _ = std::io::stdin().read_exact(&mut byte);
    Some(match byte[0] {
        1 => Reason::ParentExited,
        2 => Reason::Disconnected,
        _ => Reason::Cancelled,
    })
}

pub(crate) fn supervise_local(args: &[String]) -> Result<i32> {
    let [op, parent, reason, end, cleanup_end, program, rest @ ..] = args else { fail!("invalid local check") };
    let why: Reason = serde_json::from_str(reason).map_err(|_| never(Reason::Denied))?;
    let end: u64 = end.parse().map_err(|_| never(Reason::Denied))?;
    let cleanup_end: u64 = cleanup_end.parse().map_err(|_| never(Reason::Denied))?;
    let stamp = state::now_ms();
    let left = Duration::from_millis(end.saturating_sub(stamp).min(super::MAX_ADMISSION_MS));
    let now = Instant::now();
    let limit = Deadline::new(now + left);
    let cleanup = Deadline::new(now + Duration::from_millis(cleanup_end.saturating_sub(stamp).min(Budget::CLEANUP_MS)));
    let budget = Budget::new(now, Some(left));
    signal::install();
    // SAFETY: getppid has no arguments or preconditions.
    let caller = unsafe { libc::getppid() } as u32;
    let mut hc = Hc::connect_until(&limit).map_err(|_| never(Reason::Disconnected))?;
    let world = World::discover(&mut hc, &Default::default()).map_err(|_| never(Reason::Disconnected))?;
    let host = &world.machines[0];
    let mut permit = Permit::supervise_local(&mut hc, host, op, parent, caller).map_err(|_| never(Reason::Denied))?;
    let stopped = |reason| {
        let entry = Entry::for_ids(parent, op, &host.id, Kind::Check, State::NeverStarted).because(reason);
        let _ = Hc::connect_until(&budget.reporting()).and_then(|mut link| entry.record_with(&mut link));
        never(reason)
    };
    if let Some(reason) = cancelled(0).or_else(|| limit.remaining().is_zero().then_some(Reason::TimedOut)) {
        release(&mut permit, host, &cleanup);
        return Err(stopped(reason));
    }
    let launch = Command::new(program).args(rest).stdin(Stdio::null()).process_group(0).spawn();
    let mut child = launch.map_err(|error| {
        release(&mut permit, host, &cleanup);
        let missing = error.kind() == std::io::ErrorKind::NotFound;
        let reason = if missing { Reason::MissingTool } else { Reason::Denied };
        let _ = stopped(reason);
        Error {
            code: if missing { 127 } else { 126 },
            msg: format!("check never ran on {}. {}", machine_name(host), reason.label()),
        }
    })?;
    let activity = |state| Entry::for_ids(parent, op, &host.id, Kind::Fallback, state).on(&host.id);
    hc.supervise();
    let _ = activity(State::Running).because(why).record_with(&mut hc);
    let (result, reason) = loop {
        let reason = match child.try_wait() {
            Ok(Some(status)) => break (outcome(status), why),
            Ok(None) => cancelled(60),
            Err(_) => Some(Reason::Disconnected),
        };
        if let Some(reason) = reason {
            // SAFETY: the unreaped child leads this private process group.
            // Its ID cannot be recycled before we have waited for it.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            child.wait()?;
            break (Outcome::Cancelled, reason);
        }
    };
    release(&mut permit, host, &crate::readiness::deadline());
    let done = activity(State::Finished).because(reason).outcome(result);
    let _ = done.record_with(&mut hc).or_else(|_| done.record());
    drop(hc); // Reap the transport before possibly re-raising a child signal.
    describe(host, result);
    Ok(super::exit_code(result))
}
