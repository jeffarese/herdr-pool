//! One admission clock. An unknown tool deadline allows a single pass.
//! The execution and stream readers have no aggregate 600-second limit.
use super::{result, Call, Failure, Project};
use crate::activity::{Outcome, Reason, State};
use crate::capacity::{self, Permit, Request};
use crate::context::RepoRules;
use crate::error::Result;
use crate::hc::{Deadline, Env, Hc};
use crate::policy::{Limits, Work};
use crate::prepare::{self, Plan};
use crate::{readiness, signal, transfer};
use std::time::{Duration, Instant};

pub(super) struct Budget {
    pub admission: Deadline,
    pub start: Option<Deadline>,
    end: Option<Instant>,
    queue: bool,
}

impl Budget {
    pub(super) const CLEANUP_MS: u64 = 1600;

    pub fn new(now: Instant, timeout: Option<Duration>) -> Self {
        // Leave time for a definitive non-start and final activity write.
        let end = timeout.map(|limit| now + limit.min(Duration::from_secs(86_400)));
        let margin = (timeout.unwrap_or_default() / 4).min(Duration::from_millis(650));
        let admission = end.map_or(Duration::from_millis(2400), |end| {
            (end - now - margin).min(Duration::from_millis(super::MAX_ADMISSION_MS))
        });
        Self {
            admission: Deadline::new(now + admission),
            start: end.map(|limit| Deadline::new(limit - margin / 2)),
            end,
            queue: timeout.is_some(),
        }
    }

    // Staging is outside the queueing window. A confirmed non-start can
    // still require a local launch or a final activity write. Neither may
    // extend the caller's deadline or reopen the helper queue.
    fn remaining_phase(&self, allowance: Duration) -> Deadline {
        match &self.start {
            Some(end) => end.capped(allowance),
            None => Deadline::new(Instant::now() + allowance),
        }
    }

    pub(super) fn reporting(&self) -> Deadline {
        // A late reply may arrive after the launch cutoff, or even after
        // the command deadline. Only bookkeeping can use this window. Keep
        // a usable part of it just before the deadline too, or the final
        // state is lost and the check looks like it is still waiting.
        let now = Instant::now();
        let limit = now + Duration::from_millis(500);
        let least = now + Duration::from_millis(350);
        Deadline::new(self.end.filter(|&end| end > now).map_or(limit, |end| end.max(least).min(limit)))
    }

    pub(super) fn cleanup(&self) -> Deadline {
        // One budget for all ownership-checked cleanup retries. Leave
        // room to publish the final outcome if the helper stalls again.
        // Close to the deadline or after it, still allow for one release,
        // or the slot stays taken by a command that never ran.
        let now = Instant::now();
        let limit = now + Duration::from_millis(Self::CLEANUP_MS);
        let least = now + Duration::from_millis(300);
        let until = self.end.map_or(limit, |end| {
            let left = end.saturating_duration_since(now);
            (now + left - (left / 3).min(Duration::from_millis(180))).max(least)
        });
        Deadline::new(until.min(limit))
    }

    pub fn transport(&self) -> Result<Hc> {
        match &self.start {
            Some(limit) => Hc::connect_until(&limit.capped(Duration::from_secs(30))),
            None => Hc::with_timeout(Duration::from_secs(30)),
        }
    }
}

/// Why a connection closed during a reservation. At our own time limit we
/// close it ourselves. Then no reply was lost.
fn closed(limit: &Deadline) -> Reason {
    if limit.remaining().is_zero() { Reason::TimedOut } else { Reason::LostReply }
}

#[derive(PartialEq, Eq)]
pub(super) struct Snapshot {
    pub sha: String,
    pub plan: Plan,
    pub outputs: result::Files,
}

impl Call<'_> {
    pub(super) fn snapshot(&self, project: &Project) -> std::result::Result<Snapshot, Reason> {
        // Explicit exec is an approved argv, never a request to transport
        // session state, a host profile, another agent or a nested pool.
        let executable = &self.argv[0];
        let name = readiness::basename(executable);
        if matches!(name, "hp" | "herdr-pool" | "hc" | "herdr-core" | "agp" | "adb" | "emulator" | "simctl")
            || (matches!(name, "xcrun" | "xcodebuild" | "gradle" | "gradlew")
                && self.argv.iter().any(|a| matches!(a.as_str(), "simctl" | "-destination" | "test-without-building")
                    || a.starts_with("connected") || a.contains(":connected")))
            || self.cfg.defaults.agents.iter().any(|a| a == name)
            || self.argv.iter().any(|arg| transfer::sensitive(arg))
            || transfer::sensitive(&project.relative)
        {
            return Err(Reason::LocalOnly);
        }
        let mut settings = self.job.repo.clone().ok_or(Reason::MissingInput)?;
        let current = RepoRules::read(&project.repo.root).map_err(|_| Reason::LocalOnly)?;
        settings.rules.local_only |= current.local_only;
        settings.rules.local_commands.extend(current.local_commands);
        settings.rules.requires.extend(current.requires);
        if settings.rules.requires_local(executable) {
            return Err(Reason::LocalOnly);
        }
        // An ignored rules file can be present only in the job context.
        // Freeze what is known now, before the helper receives any files.
        let declared = if project.repo.root.join(crate::context::RULES_FILE).symlink_metadata().is_ok() {
            &current.outputs
        } else {
            &settings.rules.outputs
        };
        if super::build(self.argv) && !result::covers(self.argv, &project.relative, declared) {
            return Err(Reason::LocalOnly);
        }
        let outputs = result::baseline(&project.repo.root, declared).map_err(|_| Reason::UnsafeOutput)?;
        let sha = project.repo.snapshot(false).map_err(|_| Reason::MissingInput)?.sha;
        let plan = Plan::new(&project.repo, &sha, &settings, Some(executable))?;
        Ok(Snapshot { sha, plan, outputs })
    }

    fn local_permit(&self, limit: &Deadline) -> std::result::Result<Permit, Reason> {
        let mut hc = Hc::connect_until(limit).map_err(|_| Reason::TimedOut)?;
        let report = readiness::fresh(&mut hc, self.host, &readiness::Request::default(), &Env::new(), limit)
            .map_err(|_| Reason::Disconnected)?;
        let request = Request {
            work: Work::Compute,
            caller: Limits::for_caller(&self.cfg.defaults, &self.host.conf),
            needs: &[],
            pinned: false,
            report: &report,
        };
        capacity::reserve(&mut hc, self.host, &self.job, request).map_err(|_| {
            if hc.disconnected() {
                if let Ok(mut hc) = Hc::connect_until(&self.budget.cleanup()) {
                    let _ = capacity::abandon_unsent(&mut hc, self.host, &self.job);
                }
                closed(limit)
            } else {
                Reason::NoCapacity
            }
        })
    }

    pub(super) fn place(&self, project: &Project) -> std::result::Result<Outcome, Failure> {
        let mut backoff = 0.06_f64;
        let mut reported = false;
        loop {
            let limit = &self.budget.admission;
            if limit.remaining().is_zero() {
                return Err(self.stopped(Reason::TimedOut));
            }
            self.parent.check().map_err(|r| self.stopped(r))?;
            let mut unsent = false;
            let reason = match self.snapshot(project) {
                Ok(snapshot) => {
                    let mut targets = self.job.clone();
                    let mut why = Reason::NoHelper;
                    while targets.targets.len() > 1 {
                        // Give the host a chance if a helper's link stalls.
                        let remaining = limit.remaining();
                        let probe = limit.capped(remaining - (remaining / 4).min(Duration::from_millis(450)));
                        let dest = match prepare::reserve(&targets, &snapshot.plan, self.cfg, &probe) {
                            Ok(d) => d,
                            Err(Reason::LostReply) => return Err(self.stopped(closed(&probe))),
                            Err(e) => {
                                if why == Reason::NoHelper {
                                    why = e;
                                }
                                break;
                            }
                        };
                        targets.targets.remove(&dest.machine.id);
                        match self.remote(project, &snapshot, dest)? {
                            super::remote::Attempt::Done(outcome) => return Ok(outcome),
                            super::remote::Attempt::Unavailable(r) => {
                                // Only returned after abandon_unsent and before terminal.run.
                                unsent = true;
                                why = r;
                                if limit.remaining().is_zero() {
                                    break;
                                }
                            }
                        }
                    }
                    why
                }
                // Running locally could follow the very link that made an
                // output unsafe. Do not treat it as a cold helper.
                Err(Reason::UnsafeOutput) => return Err(self.stopped(Reason::UnsafeOutput)),
                Err(reason) => reason,
            };
            if signal::stopped() {
                return Err(self.stopped(Reason::Cancelled));
            }
            let fallback;
            let local = if unsent && limit.remaining() < Duration::from_millis(1200) {
                fallback = self.budget.remaining_phase(Duration::from_millis(1200));
                &fallback
            } else {
                limit
            };
            match self.local_permit(local) {
                Ok(permit) => return self.local(permit, reason, project, local),
                Err(Reason::NoCapacity) => {}
                Err(why) => return Err(self.stopped(why)),
            }
            if !self.budget.queue {
                return Err(self.stopped(Reason::NoCapacity));
            }
            if !reported {
                self.during_admission(self.entry(State::Waiting).because(Reason::NoCapacity));
                reported = true;
            }
            if limit.remaining() <= Duration::from_millis(50) {
                return Err(self.stopped(Reason::TimedOut));
            }
            let wait = backoff.min(limit.remaining().as_secs_f64() * 0.75);
            self.parent.wait(wait).map_err(|r| self.stopped(r))?;
            backoff = (2.0 * backoff).min(0.25);
        }
    }
}
