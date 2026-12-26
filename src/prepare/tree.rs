//! The tree and the compute permit have separate lifetimes. Freeing a
//! preparation leaves the checkout and its setup checksum in place.
use super::{Destination, Parent, Plan};
use crate::activity::{Entry, Kind, Reason, State};
use crate::capacity::{Request, SetupFailure};
use crate::context::JobContext;
use crate::git::Repo;
use crate::hc::{Env, Hc};
use crate::policy::Work;
use crate::pool;
use crate::readiness;
use crate::state::now_ms;
use crate::sync::{self, Install, Lease, Setup};
use std::time::Duration;

impl Destination {
    pub(super) fn warm(
        &mut self,
        parent: &Parent<'_>,
        job: &JobContext,
        repo: &Repo,
        sha: &str,
        plan: &Plan,
    ) -> Result<Setup, Reason> {
        let name = format!("prep-{}", job.operation_id);
        let mut env = Env::new();
        let mut taken = None;
        let mut requested = false;
        let mut unsent = false;
        let m = &self.machine;
        let transfer = Reason::TransferFailed;
        let result = (|| {
            parent.check()?;
            let mut hc = Hc::with_timeout(Duration::from_secs(30)).map_err(|_| Reason::Disconnected)?;
            env = pool::env_for(&mut hc, m);
            let lease = Lease {
                job: name.clone(),
                kind: "preparation".into(),
                terminal: None,
                operation: Some(job.operation_id.clone()),
                parent: Some(job.parent_id.clone()),
                base: sha.into(),
                since: now_ms(),
                by: job.host_id.clone(),
                pulled: None,
                check: None,
            };
            requested = true;
            let slot = sync::take(&mut hc, m, &repo.key, &lease).map_err(|_| transfer)?;
            taken = Some(slot);
            let _ = Entry::new(job, Kind::Preparation, State::Running).on(&m.id).record();
            parent.check()?;
            repo.pin(&name, sha).map_err(|_| transfer)?;
            let sent = sync::ship_while(&mut hc, m, repo, &name, sha, &env, &|| parent.check().is_ok());
            repo.unpin(&name);
            parent.check()?;
            sent.map_err(|_| transfer)?;
            let fresh = job.repo.as_ref().ok_or(Reason::MissingInput)?.fresh;
            sync::checkout(&mut hc, m, &repo.key, slot, sha, None, fresh, &name, &env).map_err(|_| transfer)?;
            parent.check()?;
            let Some((cmd, files)) = &plan.setup else { return Ok(Setup::Ran) };
            let install = Install { key: &repo.key, slot, cmd, files, env: &env };
            let request =
                Request { work: Work::Compute, report: &self.report, caller: self.caller, pinned: false, needs: &[] };
            let mut hc = Hc::with_timeout(Duration::from_secs(5)).map_err(|_| Reason::Disconnected)?;
            let setup = self.permit.setup_watched(&mut hc, m, job, request, &install, Some(&|| parent.check().is_ok()));
            // The installer can still own the tree after a lost response.
            match &setup {
                Err(SetupFailure::Uncertain(_)) => return Err(Reason::LostReply),
                Err(SetupFailure::NeverStarted(_)) => unsent = true,
                _ => {}
            }
            parent.check()?;
            setup.map_err(|_| Reason::SetupFailed)
        })();

        if matches!(result, Err(Reason::LostReply)) {
            return result;
        }
        // A dropped lease-write reply cannot justify a second take. Look
        // up only this operation for cleanup, never another owner's slot.
        let connect = || Hc::connect_until(&readiness::deadline());
        if requested && taken.is_none() {
            if let Ok((leases, _)) = connect().and_then(|mut hc| sync::leases(&mut hc, m)) {
                if let Some(slots) = leases.trees.get(&repo.key) {
                    taken = slots.iter().find_map(|(slot, l)| {
                        let held = l.as_ref()?;
                        (held.job == name && held.operation.as_ref() == Some(&job.operation_id))
                            .then(|| slot.parse().ok())
                            .flatten()
                    });
                }
            }
        }
        // Never let a stalled cleanup connection strand a permit. The
        // transfer ref, lease and reservation each have independent CAS
        // or operation ownership checks. Only these releases can retry.
        let mut released = true;
        if let Some(slot) = taken {
            let clean = || connect().and_then(|mut hc| sync::finish_transfer(&mut hc, m, &repo.key, &name, &env));
            let _ = clean().or_else(|_| clean());
            let release = || connect().and_then(|mut hc| sync::release(&mut hc, m, &repo.key, slot, &name));
            released = release().or_else(|_| release()).is_ok();
        }
        if self.permit.held() {
            let mut cancel = || connect().and_then(|mut hc| self.permit.cancel(&mut hc, m));
            if cancel().or_else(|_| cancel()).is_err() {
                if !unsent {
                    return Err(Reason::LostReply);
                }
                connect()
                    .and_then(|mut hc| crate::capacity::abandon_unsent(&mut hc, m, job))
                    .map_err(|_| Reason::LostReply)?;
            }
        }
        if !released {
            return Err(Reason::LostReply);
        }
        result
    }
}
