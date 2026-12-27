//! A warm tree is a cache, never a promise. Only a fresh lease lets a
//! check reset it. The lease outlasts compute while results are in flight.
use super::admit::Snapshot;
use super::{reconnect, result, streams, Call, Project};
use crate::activity::Reason;
use crate::error::Result;
use crate::hc::{Deadline, Env, Hc};
use crate::pool::{self, Machine};
use crate::state::now_ms;
use crate::sync::{self, CheckLease, Install, Lease};

pub(super) struct Tree<'a> {
    pub m: &'a Machine,
    pub key: &'a str,
    pub op: &'a str,
    pub sha: &'a str,
    pub name: String,
    pub slot: u32,
    pub env: Env,
    pub outputs: result::Files,
    staged: bool,
    checkout_uncertain: bool,
}

impl<'a> Tree<'a> {
    pub fn new(m: &'a Machine, key: &'a str, op: &'a str, sha: &'a str) -> Self {
        Self {
            m,
            key,
            op,
            sha,
            name: format!("check-{op}"),
            slot: 0,
            env: Env::new(),
            outputs: result::Files::new(),
            staged: false,
            checkout_uncertain: false,
        }
    }

    fn owns(&self, l: &Lease, call: &Call) -> bool {
        l.job == self.name
            && l.kind == "check"
            && l.operation.as_deref() == Some(self.op)
            && l.parent.as_ref() == Some(&call.job.parent_id)
            && l.base == self.sha
            && l.by == call.job.host_id
            && l.check.as_ref().is_some_and(|c| {
                c.pid == std::process::id() && c.root == self.m.root() && !c.pending && c.artifacts == self.outputs
            })
    }

    pub(super) fn verify(&self, hc: &mut Hc, call: &Call) -> Result<()> {
        let (doc, _) = sync::leases(hc, self.m)?;
        if !doc.held(self.key, self.slot).is_some_and(|l| self.owns(l, call)) {
            fail!("lost check tree");
        }
        Ok(())
    }

    pub fn checkout(
        &mut self,
        hc: &mut Hc,
        call: &Call,
        project: &Project,
        snap: &Snapshot,
    ) -> std::result::Result<(), Reason> {
        let m = self.m;
        let failure = Reason::TransferFailed;
        let lease = Lease {
            job: self.name.clone(),
            kind: "check".into(),
            terminal: None,
            operation: Some(self.op.into()),
            parent: Some(call.job.parent_id.clone()),
            base: self.sha.into(),
            since: now_ms(),
            by: call.job.host_id.clone(),
            pulled: None,
            check: Some(CheckLease {
                pid: std::process::id(),
                root: m.root().into(),
                outputs: false,
                artifacts: result::Files::new(),
                recovering: None,
                pending: false,
                checkout_until: None,
            }),
        };
        call.parent.check()?;
        self.env = pool::env_for(hc, m);
        if !self.env.get("PATH").is_some_and(|path| crate::transfer::valid_path(path)) {
            return Err(Reason::MissingTool);
        }
        self.slot = match sync::take(hc, m, self.key, &lease) {
            Ok(slot) => slot,
            Err(_) => {
                // A lost CAS response is inconclusive. Only look up this
                // exact operation for release. Never take a second tree.
                if let Ok((doc, _)) = Hc::connect_until(&call.budget.cleanup()).and_then(|mut hc| sync::leases(&mut hc, m)) {
                    self.slot = doc
                        .trees
                        .get(self.key)
                        .and_then(|slots| {
                            slots.iter().find_map(|(id, l)| {
                                l.as_ref().filter(|l| self.owns(l, call)).and_then(|_| id.parse().ok())
                            })
                        })
                        .unwrap_or(0);
                }
                return Err(failure);
            }
        };
        // Pin the bare mirror, even if an agent exit removes the working
        // directory during a bundle transfer.
        let repo = crate::git::Repo { root: project.mirror.clone(), key: self.key.into(), names: vec![], origin: None };
        repo.pin(&self.name, self.sha).map_err(|_| failure)?;
        let sent = sync::ship_while(hc, m, &repo, &self.name, self.sha, &self.env, &|| call.parent.check().is_ok());
        repo.unpin(&self.name);
        call.parent.check()?;
        sent.map_err(|_| failure)?;
        let guard = |hc: &mut Hc, until: Option<u64>| {
            sync::update(hc, m, self.key, self.slot, &self.name, |l| {
                if let Some(check) = &mut l.check {
                    check.checkout_until = until;
                }
            })
            .map_err(|_| failure)
        };
        guard(hc, Some(now_ms() + 360_000))?;
        self.verify(hc, call).map_err(|_| Reason::Denied)?;
        // A dropped checkout RPC can still be writing. Let gc recover
        // after its timeout instead of offering that slot to a second job.
        self.checkout_uncertain = true;
        sync::checkout(hc, m, self.key, self.slot, self.sha, None, false, &self.name, &self.env)
            .map_err(|_| failure)?;
        self.checkout_uncertain = false;
        guard(hc, None)?;
        if let Some((cmd, files)) = &snap.plan.setup {
            let install = Install { key: self.key, slot: self.slot, cmd, files, env: &self.env };
            if !install.warm(hc, m).map_err(|_| failure)? {
                return Err(Reason::Cold);
            }
        }
        self.staged = true;
        self.stage(hc, &project.relative, &call.argv[0])?;
        if !snap.outputs.is_empty() {
            self.outputs = self.before(hc, &snap.outputs).map_err(|_| failure)?;
            sync::update(hc, m, self.key, self.slot, &self.name, |l| {
                if let Some(check) = &mut l.check {
                    check.outputs = true;
                    check.artifacts = self.outputs.clone();
                }
            })
            .map_err(|_| failure)?;
        }
        call.revalidate(project)?;
        if call.snapshot(project)? != *snap {
            return Err(Reason::SnapshotChanged);
        }
        self.verify(hc, call).map_err(|_| Reason::Denied)?;
        Ok(())
    }

    pub fn started(&self, hc: &mut Hc, local: &str) -> Result<()> {
        sync::update(hc, self.m, self.key, self.slot, &self.name, |l| l.terminal = Some(local.into()))
    }

    pub fn cleanup(&self, pending: bool) {
        self.cleanup_with(pending, reconnect);
    }

    pub fn cleanup_before_start(&self, limit: &Deadline) {
        self.cleanup_with(false, || Hc::connect_until(limit));
    }

    fn cleanup_with(&self, pending: bool, reconnect: impl Fn() -> Result<Hc>) {
        if self.slot == 0 || self.checkout_uncertain {
            return;
        }
        let m = self.m;
        if self.staged {
            let clean = || reconnect().and_then(|mut hc| streams::clean(&mut hc, m, self.op, &self.env));
            let _ = clean().or_else(|_| clean());
        }
        if !pending {
            let release = || reconnect().and_then(|mut hc| sync::release(&mut hc, m, self.key, self.slot, &self.name));
            if release().or_else(|_| release()).is_err() {
                // Keep the refs usable until the lease release is known.
                return;
            }
            let finish =
                || reconnect().and_then(|mut hc| sync::finish_transfer(&mut hc, m, self.key, &self.name, &self.env));
            let _ = finish().or_else(|_| finish());
        }
    }
}
