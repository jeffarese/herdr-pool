//! Manual recovery exports a private patch. Never apply the patch over
//! a newer edit, and never repeat the command to reproduce its result.
use super::{context, git, oid, reconnect, valid, Scratch, Tree, OWNER};
use crate::capacity::Monitor;
use crate::error::{Error, Result};
use crate::hc::Hc;
use crate::pool::{self, Machine, World};
use crate::sync::{self, CheckLease, Lease};
use crate::{activity, config, state, ui};
use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const HELP: &str = "herdr-pool results
herdr-pool results <operation>
herdr-pool results <operation> --discard

List pending helper checks. Give an operation ID to save its binary Git
patch privately beside the pool state and release the helper tree. Inspect
the patch before applying it. Recovery never modifies your checkout.
Use --discard only when you have already recovered the work another way.";

struct Pending<'a> {
    machine: Machine,
    key: String,
    slot: u32,
    lease: Lease,
    operation: &'a str,
}

fn saved(operation: &str) -> PathBuf {
    state::path().with_file_name("results").join(format!("{operation}.patch"))
}

fn display(path: &Path) -> String {
    let text = match path.strip_prefix(config::home()) {
        Ok(relative) => format!("~/{}", relative.display()),
        Err(_) => path.display().to_string(),
    };
    if ui::pretty() {
        ui::accent(text)
    } else {
        text
    }
}

fn saved_file(file: &Path) -> bool {
    file.symlink_metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0)
}

fn export(hc: &mut Hc, tree: &Tree<'_>) -> Result<()> {
    let path = saved(tree.op);
    let parent = path.parent().ok_or("missing results directory")?;
    // A caller can override the state directory. Never create a result
    // inside its current checkout, even through a relative override.
    let existing = parent.ancestors().find(|p| p.exists()).ok_or("missing state directory")?;
    if !path.is_absolute()
        || git(&std::env::current_dir()?, &["rev-parse", "--show-toplevel"])
            .is_ok_and(|root| existing.canonicalize().is_ok_and(|dir| dir.starts_with(root)))
    {
        fail!("choose an absolute HERDR_POOL_STATE path outside this checkout before saving a patch");
    }
    DirBuilder::new().mode(0o700).recursive(true).create(parent)?;
    let dir = parent.symlink_metadata()?;
    if !dir.is_dir() || dir.mode() & 0o077 != 0 {
        fail!("expected a private results directory beside the pool state");
    }
    let scratch = Scratch::new(parent)?;
    let temp = scratch.path.join("changes.patch");
    match tree.receive(hc, &temp) {
        Ok(Some(_)) => {}
        Ok(None) => {
            println!("No files changed. No patch needed.");
            return Ok(());
        }
        Err(super::UNSAFE) => fail!(
            "{}. Inspect trees/{}/{} under the pool root on {} and remove unsafe links before retrying",
            super::UNSAFE,
            tree.key,
            tree.slot,
            activity::name(&tree.m.name)
        ),
        Err(reason) => fail!("{reason}"),
    }
    match fs::hard_link(&temp, &path) {
        Ok(()) => {
            fs::remove_file(&temp)?;
            File::open(parent)?.sync_all()?;
        }
        // If a reply was lost after saving, confirm the same file. Never
        // overwrite an existing patch, even on an explicit second call.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && saved_file(&path) => {
            let hash =
                |p: &Path| git(parent, &["hash-object", "--no-filters", "--", p.to_str().ok_or("invalid path")?]);
            if hash(&temp)? != hash(&path)? {
                fail!("a different patch already exists. Move it before saving this result");
            }
        }
        Err(_) => fail!("couldn't create a new patch beside the pool state"),
    }
    println!("Saved patch to {}", display(&path));
    println!("Inspect it with git apply --stat, then test it with git apply --check.");
    Ok(())
}

impl Pending<'_> {
    fn claim(&self, hc: &mut Hc, world: &World) -> Result<()> {
        let marker = self.lease.check.as_ref().ok_or(OWNER)?;
        if let Some((id, pid)) = &marker.recovering {
            let peer = world.machines.iter().find(|peer| &peer.id == id && peer.reachable());
            if !peer.is_some_and(|peer| hc.process_gone(peer, *pid)) {
                fail!("another caller may still be saving this result");
            }
        }
        sync::edit(hc, &self.machine, |doc| {
            let lease = doc
                .trees
                .get_mut(&self.key)
                .and_then(|s| s.get_mut(&self.slot.to_string()))
                .and_then(Option::as_mut)
                .filter(|l| {
                    l.kind == "check"
                        && l.job == self.lease.job
                        && l.base == self.lease.base
                        && l.operation == self.lease.operation
                        && l.by == self.lease.by
                        && l.parent == self.lease.parent
                })
                .ok_or(OWNER)?;
            let check = lease
                .check
                .as_mut()
                .filter(|c| {
                    c.pending
                        && c.recovering == marker.recovering
                        && c.root == marker.root
                        && c.artifacts == marker.artifacts
                })
                .ok_or(OWNER)?;
            check.recovering = Some((world.me.id.clone(), std::process::id()));
            Ok(())
        })
    }

    fn recover(&self, hc: &mut Hc, world: &World, discard: bool) -> Result<()> {
        let m = &self.machine;
        let l = &self.lease;
        let check = l.check.as_ref().ok_or(OWNER)?;
        let mut tree = Tree::new(m, &self.key, self.operation, &l.base);
        tree.slot = self.slot;
        tree.outputs = check.artifacts.clone();
        tree.env = pool::env_for(hc, m);
        self.claim(hc, world)?;
        let result = (|| {
            if !discard {
                if check.outputs && check.artifacts.is_empty() {
                    fail!("the original output declarations are unavailable. Inspect the leased helper tree");
                }
                export(hc, &tree)?;
            }
            // Drop the lease only after a complete export. Cleanup only
            // touches this operation's refs, never a new owner's checkout.
            if !sync::swap(hc, m, &self.key, self.slot, Some(&l.job), sync::Then::Free)? {
                fail!("{OWNER}");
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = reconnect().and_then(|mut link| {
                sync::update(&mut link, m, &self.key, self.slot, &l.job, |l| {
                    if let Some(c) =
                        l.check.as_mut().filter(|c| c.recovering == Some((world.me.id.clone(), std::process::id())))
                    {
                        c.recovering = None;
                    }
                })
            });
            return result;
        }
        let _ = sync::finish_transfer(hc, m, &self.key, &l.job, &tree.env);
        if let (Some(parent), Some(host)) = (&l.parent, world.machines.iter().find(|p| p.id == l.by && p.reachable())) {
            let _ = activity::resolved(hc, host, parent, self.operation, &m.id, discard);
        }
        println!("Released the check tree on {}. Your checkout is unchanged.", activity::name(&m.name));
        Ok(())
    }
}

fn valid_check(key: &str, lease: &Lease, op: &str, check: &CheckLease) -> bool {
    crate::repos::is_key(key)
        && context::is_id(op)
        && lease.job == format!("check-{op}")
        && lease.kind == "check"
        && lease.parent.as_deref().is_some_and(context::is_id)
        && oid(&lease.base)
        && check.pending
        && valid(&check.artifacts)
        && (check.root.starts_with('/') || check.root.starts_with("~/") || check.root == "~")
        && !check.root.contains('\0')
        && !check.root.split('/').any(|p| p == "..")
}

pub(crate) fn command(args: &[String]) -> Result<i32> {
    let (wanted, discard) = match args {
        [] => (None, false),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            return Ok(0);
        }
        [id] if context::is_id(id) => (Some(id.as_str()), false),
        [id, flag] if context::is_id(id) && flag == "--discard" => (Some(id.as_str()), true),
        _ => return Err(Error::usage(HELP)),
    };
    let mut hc = Hc::with_timeout(Duration::from_secs(30))?;
    let world = World::discover(&mut hc, &config::load()?)?;
    let mut any = false;
    let mut unavailable = false;
    for m in &world.machines {
        if !m.reachable() {
            unavailable = true;
            continue;
        }
        let Ok((doc, _)) = sync::leases(&mut hc, m) else {
            unavailable = true;
            continue;
        };
        for (key, slots) in doc.trees {
            for (slot, l) in slots {
                let (Ok(slot @ 1..), Some(lease)) = (slot.parse(), l) else { continue };
                let (Some(op), Some(check)) = (lease.operation.as_deref(), lease.check.as_ref()) else { continue };
                if !valid_check(&key, &lease, op, check) {
                    continue;
                }
                if let Some(operation) = wanted {
                    if operation == op {
                        let mut machine = m.clone();
                        machine.conf.root = Some(check.root.clone());
                        let held = Pending { machine, key, slot, lease, operation };
                        held.recover(&mut hc, &world, discard)?;
                        return Ok(0);
                    }
                } else {
                    let label = if ui::pretty() { ui::warn("Pending") } else { "Pending".into() };
                    println!("{label}  {}  {key}  {op}", activity::name(&m.name));
                    any = true;
                }
            }
        }
    }
    if let Some(id) = wanted {
        if !discard && saved_file(&saved(id)) {
            println!("Already saved to {}", display(&saved(id)));
            println!("Your checkout is unchanged.");
            return Ok(0);
        }
        // A receipt in the host's bounded history is sufficient to explain
        // a duplicate request. Only an outstanding lease allows a read.
        if !discard {
            let view = activity::View::collect(&world, &crate::readiness::deadline(), false);
            if view.tasks.iter().flat_map(|t| &t.activity).any(|a| {
                a.entry.operation_id == id
                    && a.entry.kind == activity::Kind::Check
                    && a.entry.state == activity::State::Finished
                    && a.entry.reason == Some(activity::Reason::ResultReturned)
            }) {
                let receipt = "Already returned to the agent tree.";
                println!("{} No changes made.", if ui::pretty() { ui::good(receipt) } else { receipt.into() });
                return Ok(0);
            }
        }
        fail!("no pending result found for {id}. Check the helper connection and herdr-pool results");
    }
    if any {
        println!("Save a patch with herdr-pool results <operation>.");
    } else {
        println!("No pending results on the computers checked.");
    }
    if unavailable {
        eprintln!("Some computers were unavailable. Reconnect and check again.");
    }
    Ok(0)
}
