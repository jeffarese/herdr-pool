//! A host may see its workers while the agent's own commands cannot open
//! hc or write to the checkout's shared Git directory. Check as this caller.

use super::Setup;
use crate::error::{Error, Result};
use crate::git;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

const HELP: &str = "No command started.
If the sandbox blocks access, request one-time approval
for this exact herdr-pool exec command. Approve only if you trust it.
hc can start programs outside the sandbox here and on linked computers.";
const RESET: &str = "Keep your edits. Use herdr-pool run --setup-on-agent next time.
To reset the preference, open herdr-pool config on the launcher.
Select the agent computer and its CLI setup field, then press x and s.";

/// Never add this to a fallback or a lost dispatch reply. Before we can
/// verify a lease we don't know whether setup ran, even with agent hints.
pub(super) fn refused(mut error: Error, setup: Option<Setup>) -> Error {
    error.msg += &format!(". {HELP}\n");
    match setup {
        Some(Setup::Skip) => error.msg += "Automatic setup was skipped. Run here only if dependencies are ready.",
        Some(Setup::Normal) => error.msg += "You can build here if dependencies are ready.",
        Some(Setup::Deferred) => {
            error.msg += "Setup was deferred. Dependencies may be missing here.\n";
            error.msg += RESET;
        }
        None => {
            error.msg += "If setup was deferred, dependencies may be missing here.\n";
            error.msg += RESET;
        }
    }
    error
}

pub(super) fn forbidden(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem)
}

pub(super) fn denied(error: &Error) -> bool {
    let msg = error.msg.to_ascii_lowercase();
    [
        "permission denied",
        "operation not permitted",
        "read-only file system",
        "cannot open core start lock",
    ]
    .iter()
    .any(|cause| msg.contains(cause))
}

pub(super) fn hc(error: Error) -> Error {
    if denied(&error) {
        return refused(Error::new("Cannot access hc"), None);
    }
    error
}

/// Never create a Git object, ref or index. Probe the actual write
/// locations, including a linked worktree's mirror under a custom root.
pub(super) fn checkout(cwd: &Path, setup: Option<Setup>) -> Result<()> {
    let paths = git::git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-path",
            "index",
            "--git-path",
            "objects",
            "--git-common-dir",
        ],
    )
    .map_err(|e| {
        let error = Error::new(format!("git rev-parse could not locate Git storage at {cwd:?}"));
        if denied(&e) {
            refused(error, setup)
        } else {
            error
        }
    })?;
    let paths: Vec<_> = paths.split('\n').map(Path::new).collect();
    let [root, index, objects, common] = paths.as_slice() else {
        fail!("Expected four Git storage paths at {cwd:?}");
    };
    if !paths.iter().all(|p| p.is_absolute()) {
        fail!("Git did not return absolute storage paths at {cwd:?}");
    }
    // Both loose and packed branches can block the result namespace.
    if git::git(cwd, &["show-ref", "--verify", "--quiet", "refs/heads/pool"]).is_ok() {
        fail!("Git branch 'pool' blocks results on pool/<job>. No command started.");
    }
    let failed = |action: &str, path: &Path, e: io::Error| {
        let error = Error::new(format!("Cannot {action} at {path:?} ({e})"));
        if forbidden(&e) {
            refused(error, setup)
        } else {
            error
        }
    };
    // The user's own index needs only to be readable. Git writes a copy
    // under TMPDIR, and a new checkout may not have an index yet.
    match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(index).and_then(|f| f.metadata()) {
        Ok(m) if m.is_file() => {}
        Ok(_) => fail!("The Git index at {index:?} is not a regular file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(failed("read the Git index", index, e)),
    }
    let name = format!(".herdr-pool-{}.lock", super::job_id()?);
    let writable = |dir: &Path, action: &str| probe(dir, &name).map_err(|e| failed(action, dir, e));
    writable(objects, "write Git objects")?;
    // Reftable keeps both refs in the common store. Its refs/heads is
    // a file. Older Git doesn't recognize --show-ref-format and uses files.
    if matches!(git::git(cwd, &["rev-parse", "--show-ref-format"]).as_deref(), Ok("reftable")) {
        writable(&common.join("reftable"), "write Git references")?;
    } else {
        writable(&common.join("refs/herdr-pool"), "save a Git snapshot")?;
        writable(&common.join("refs/heads/pool"), "return Git results")?;
    }
    // Empty directories cannot accidentally become part of a concurrent
    // snapshot of this checkout.
    for dir in [*root, std::env::temp_dir().as_path()] {
        let scratch = dir.join(&name);
        DirBuilder::new()
            .mode(0o700)
            .create(&scratch)
            .and_then(|_| fs::remove_dir(&scratch))
            .map_err(|e| failed("write files", dir, e))?;
    }
    Ok(())
}

fn probe(mut dir: &Path, name: &str) -> io::Result<()> {
    // A ref namespace may not exist yet. Git needs permission to create
    // it under its first existing parent. Never touch an existing lock.
    loop {
        match dir.symlink_metadata() {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => dir = dir.parent().ok_or(io::ErrorKind::NotFound)?,
            Err(e) => return Err(e),
        }
    }
    let path = dir.join(name);
    let _file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    fs::remove_file(path)
}
