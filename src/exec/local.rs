//! An admitted fallback runs directly inside the invoking sandbox. Do not
//! ask hc to reopen the program with a different environment or permissions.
use super::{describe, machine_name, reconnect, Call, Failure, Project};
use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::capacity::Permit;
use crate::error::Error;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

impl Call<'_> {
    pub(super) fn local(&self, mut permit: Permit, why: Reason, project: &Project) -> Result<Outcome, Failure> {
        let cancel = |permit: &mut Permit| {
            let mut release = || reconnect().and_then(|mut hc| permit.cancel(&mut hc, self.host));
            let _ = release().or_else(|_| release());
        };
        if let Err(reason) = self.revalidate(project) {
            cancel(&mut permit);
            return Err(self.stopped(reason));
        }
        if self.budget.admission.remaining().is_zero() {
            cancel(&mut permit);
            return Err(self.stopped(Reason::TimedOut));
        }
        self.parent.supervise();
        let launch = Command::new(&self.argv[0]).args(&self.argv[1..]).process_group(0).spawn();
        let mut child = match launch {
            Ok(child) => child,
            Err(error) => {
                cancel(&mut permit);
                let missing = error.kind() == std::io::ErrorKind::NotFound;
                let reason = if missing { Reason::MissingTool } else { Reason::Denied };
                let _ = self.entry(State::NeverStarted).because(reason).record();
                return Err(Error {
                    code: if missing { 127 } else { 126 },
                    msg: format!("check never ran on {}. {}", machine_name(self.host), reason.label()),
                }
                .into());
            }
        };
        let activity = |state| Entry::new(&self.job, Kind::Fallback, state).on(&self.job.host_id);
        let _ = activity(State::Running).because(why).record();
        let (outcome, reason) = loop {
            let stop = match child.try_wait() {
                Ok(Some(status)) => {
                    let result = status
                        .signal()
                        .map(Outcome::Signal)
                        .unwrap_or_else(|| Outcome::Exit(status.code().unwrap_or(1)));
                    break (result, why);
                }
                Ok(None) => self.parent.check().and_then(|_| self.parent.wait(0.15)),
                Err(_) => Err(Reason::Disconnected),
            };
            if let Err(reason) = stop {
                // SAFETY: this child is our process group leader. Keep it
                // unreaped until after the group signal so its ID cannot be reused.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                if child.wait().is_err() {
                    return Err(self.unknown(self.host));
                }
                break (Outcome::Cancelled, reason);
            }
        };
        cancel(&mut permit);
        let _ = activity(State::Finished).because(reason).outcome(outcome).record();
        describe(self.host, outcome);
        Ok(outcome)
    }
}
