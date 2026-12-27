//! The host creates the commands next to its managed trees. No links,
//! scripts, executable paths or routing metadata go into a Git snapshot.
use super::{forms, hooks, Scope, PREFIX};
use crate::context::{self, JobContext};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::{self, Machine};
use crate::{policy, transfer};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const RECORD: &str = ".job";
const MAX: u64 = 65536;
const SCRIPT: &str = r#"exec herdr-pool __wrappers "$@" </dev/null 2>/dev/null"#;

fn directory(root: &Path, operation: &str) -> PathBuf {
    root.join(format!("{PREFIX}{operation}"))
}

fn unavailable() -> Error {
    Error::new("couldn't use automatic checks on the agent host")
}

/// A different HOME can select a different configuration and hc session.
/// Compare directory identity without storing any environment values.
pub(super) fn home() -> Option<(u64, u64)> {
    let path = PathBuf::from(std::env::var_os("HOME")?);
    let meta = path.metadata().ok()?;
    (path.is_absolute() && meta.is_dir()).then_some((meta.dev(), meta.ino()))
}

/// Install only names that the host actually has. Otherwise adding the
/// directory could change whether a command appeared to be installed.
fn install(op: &str, parent: &str, host: &str, tree: &str) -> Result<[bool; 2]> {
    if !context::is_id(op) || !context::is_id(parent) || !policy::valid_name(host) {
        return Err(unavailable());
    }
    let tree = Path::new(tree).canonicalize()?;
    let trees = tree.ancestors().nth(2).ok_or_else(unavailable)?;
    if !trees.ends_with("trees") || !tree.join(".git").is_file() {
        return Err(unavailable());
    }
    let root = trees.parent().ok_or_else(unavailable)?;
    let dir = directory(root, op);
    let pool = std::env::current_exe()?.canonicalize()?;
    let mut tools = BTreeMap::new();
    for &name in forms::NAMES {
        if let Some(tool) = super::native(name, &tree).filter(|p| p.canonicalize().is_ok_and(|t| t != pool)) {
            tools.insert(name.to_string(), tool);
        }
    }
    if tools.is_empty() {
        return Err(unavailable());
    }
    let startup = hooks::Startup::capture(&dir, &tree);
    let scope = Scope { parent: parent.into(), host: host.into(), home: home().ok_or_else(unavailable)?, tree, tools, startup };
    let data = serde_json::to_vec(&scope).map_err(|_| unavailable())?;
    if data.len() as u64 > MAX {
        return Err(unavailable());
    }
    DirBuilder::new().mode(0o700).create(&dir)?;
    let write = || -> Result<()> {
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(RECORD))?.write_all(&data)?;
        for name in scope.tools.keys() {
            symlink(&pool, dir.join(name))?;
        }
        scope.startup.install(&dir)
    };
    write().inspect_err(|_| unlink(&dir))?;
    Ok(scope.startup.flags())
}

pub(super) fn read(dir: &Path) -> Option<Scope> {
    let owned = |m: &fs::Metadata| {
        // SAFETY: geteuid has no preconditions or side effects.
        m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
    };
    let meta = dir.symlink_metadata().ok()?;
    if !meta.is_dir() || !owned(&meta) {
        return None;
    }
    let record =
        OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(dir.join(RECORD)).ok()?;
    let meta = record.metadata().ok()?;
    if !owned(&meta) || !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX {
        return None;
    }
    let mut data = Vec::new();
    record.take(MAX + 1).read_to_end(&mut data).ok()?;
    let scope: Scope = serde_json::from_slice(&data).ok()?;
    (data.len() as u64 <= MAX
        && context::is_id(&scope.parent)
        && policy::valid_name(&scope.host)
        && scope.tree.is_absolute())
    .then_some(scope)
}

fn unlink(dir: &Path) {
    for name in forms::NAMES {
        let path = dir.join(name);
        if path.is_symlink() {
            let _ = fs::remove_file(path);
        }
    }
    for name in hooks::NAMES {
        let _ = fs::remove_file(dir.join(name));
    }
    let _ = fs::remove_file(dir.join(RECORD));
    // A system zshrc can leave its completion cache or history here, as it
    // runs while ZDOTDIR still points at this directory.
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().as_bytes().starts_with(b".z") && entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

fn remove(root: &Path, operation: &str, parent: &str) {
    if context::is_id(operation) {
        let dir = directory(root, operation);
        if read(&dir).is_some_and(|s| s.parent == parent) {
            unlink(&dir);
        }
    }
}

pub(crate) fn command(args: &[String]) -> Result<i32> {
    match args {
        [cmd, op, parent, host, tree] if cmd == "install" => {
            println!("{}", json!(install(op, parent, host, tree)?));
        }
        [cmd, op, parent, root] if cmd == "remove" => remove(&context::expand_root(root), op, parent),
        _ => return Ok(2),
    }
    Ok(0)
}

pub(crate) fn for_agent(
    hc: &mut Hc,
    host: &Machine,
    job: &JobContext,
    agent: &str,
    tree: &str,
    env: &Env,
) -> Option<Env> {
    if job.targets.len() < 2 || job.repo.is_none() || forms::NAMES.contains(&agent) {
        return None;
    }
    let path = env.get("PATH").filter(|p| transfer::valid_path(p))?;
    let root = Path::new(tree).ancestors().nth(3)?;
    let dir = directory(root, &job.operation_id);
    let dir = dir.to_str().filter(|s| !s.contains(':'))?;
    let wrapped = format!("{dir}:{path}");
    if !transfer::valid_path(&wrapped) {
        return None;
    }
    let args = ["install", &job.operation_id, &job.parent_id, &job.host_id, tree];
    let flags = if host.on.is_none() {
        install(&job.operation_id, &job.parent_id, &job.host_id, tree).ok()?
    } else {
        let out = hc.sh(host.on.as_deref(), SCRIPT, &args, env, 2.0).ok()?;
        if !out.ok() || out.truncated {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()?
    };
    let mut env = Env::from([("PATH".into(), wrapped)]);
    hooks::export(&mut env, dir, flags);
    Some(env)
}

/// A rejected launch, rm or gc can also be the first observer of exit
/// after a disconnect. Only the matching parent may remove these files.
pub(crate) fn forget(hc: &mut Hc, host: &Machine, job: &JobContext) {
    if job.targets.len() < 2 || job.repo.is_none() {
        return;
    }
    let target = &job.targets[&job.host_id];
    if host.on.is_none() {
        remove(&target.local_root(), &job.operation_id, &job.parent_id);
    } else {
        let args = ["remove", &job.operation_id, &job.parent_id, &target.root];
        let env = pool::env_for(hc, host);
        let _ = hc.sh(host.on.as_deref(), SCRIPT, &args, &env, 2.0);
    }
}

/// Keep only the existing, uncounted preparation worker. A turn ending
/// (idle, blocked, etc.) is not the end of the terminal. If the connection
/// is lost leave the still-needed commands for the agent and its gc path.
pub(crate) fn until_exit(job: &JobContext, local: &str) {
    let root = job.targets[&job.host_id].local_root();
    let dir = directory(&root, &job.operation_id);
    if !dir.is_dir() {
        return;
    }
    let Ok(mut hc) = Hc::with_timeout(Duration::from_secs(605)) else { return };
    while !crate::signal::stopped() {
        match hc.call("terminal.get", json!({"terminal":local})) {
            Ok(t) if pool::label(&t, pool::OPERATION) != Some(&job.operation_id) || crate::capacity::exited(&t) => {
                break
            }
            // A kept terminal can recover in place. It may immediately
            // report the old program's exit until the new shell starts.
            Ok(t) if !pool::is_live(&t) => {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            Ok(_) => {}
            Err(e) if e.kind == "not_found" => break,
            Err(_) => return,
        }
        match hc.call("terminal.wait", json!({"terminal":local,"timeout":600})) {
            Ok(t) if t["reason"] == "exit" || t["reason"] == "timeout" => {}
            // An idle interactive agent may return immediately on each wait.
            Ok(_) => std::thread::sleep(Duration::from_secs(2)),
            Err(e) if e.kind == "not_found" => break,
            Err(_) => return,
        }
    }
    if !crate::signal::stopped() {
        remove(&root, &job.operation_id, &job.parent_id);
    }
}
