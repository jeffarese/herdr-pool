//! Validate a complete binary patch against a disposable index first.
//! No git apply, three-way merge, reset or checkout on the agent's index.
//! Open paths relative to directory handles, including during rollback.
use super::{oid, Files, Project, Return, Scratch, Snapshot, CHANGED, INSTALL, OUTPUT, OWNER, UNSAFE};
use crate::context;
use crate::error::Result;
use crate::git::{git, git_env};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

fn c_name(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn check(code: i32) -> io::Result<()> {
    if code == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct Slot {
    dir: File,
    name: CString,
}

impl Slot {
    fn open(&self, flags: i32) -> io::Result<File> {
        // SAFETY: dir and the NUL-terminated single component live for
        // this call. No creation flags are accepted from the remote side.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                self.name.as_ptr(),
                flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        check(fd)?;
        // SAFETY: openat returned a new descriptor, transferred once.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn file(&self) -> io::Result<Option<File>> {
        let f = match self.open(0) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(f))
    }

    fn backup(&self, to: &File, name: &CStr) -> io::Result<()> {
        // SAFETY: both directories and names are live. The destination
        // is unique in our private scratch directory.
        check(unsafe { libc::renameat(self.dir.as_raw_fd(), self.name.as_ptr(), to.as_raw_fd(), name.as_ptr()) })
    }

    fn insert(&self, from: &File, name: &CStr) -> io::Result<()> {
        // SAFETY: neither path follows a link. linkat fails on EEXIST,
        // so a file that appeared after validation cannot be replaced.
        check(unsafe { libc::linkat(from.as_raw_fd(), name.as_ptr(), self.dir.as_raw_fd(), self.name.as_ptr(), 0) })
    }

    fn remove(&self, directory: bool) -> io::Result<()> {
        let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: operates on exactly this component of an open parent.
        check(unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), flags) })
    }
}

/// Return None only on a missing parent. A symlink, including a dangling
/// one, is an error. Create parents only after validating every change.
fn locate(root: &File, path: &str, mut create: Option<&mut Vec<Slot>>) -> io::Result<Option<Slot>> {
    if !context::relative_file(path) || path.split('/').any(|p| p.eq_ignore_ascii_case(".herdr-pool")) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut parts = path.split('/');
    let name = c_name(parts.next_back().ok_or(io::ErrorKind::InvalidInput)?)?;
    let mut dir = root.try_clone()?;
    for part in parts {
        let item = Slot { dir, name: c_name(part)? };
        dir = match item.open(libc::O_DIRECTORY) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(created) = &mut create else { return Ok(None) };
                // SAFETY: create one directory, never follow a path supplied
                // by another process between two components.
                check(unsafe { libc::mkdirat(item.dir.as_raw_fd(), item.name.as_ptr(), 0o755) })?;
                let child = item.open(libc::O_DIRECTORY)?;
                created.push(item);
                child
            }
            Err(e) => return Err(e),
        };
    }
    Ok(Some(Slot { dir, name }))
}

fn fingerprint(root: &Path, file: Option<File>) -> Result<String> {
    let Some(file) = file else { return Ok(String::new()) };
    let mode = if file.metadata()?.mode() & 0o100 != 0 { "100755" } else { "100644" };
    let out = Command::new("git").arg("-C").arg(root).args(["hash-object", "--stdin"]).stdin(file).output()?;
    let hash = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !oid(hash.trim()) {
        fail!("cannot identify worktree file");
    }
    Ok(format!("{mode}:{}", hash.trim()))
}

fn current(root: &File, name: &str) -> io::Result<Option<File>> {
    match locate(root, name, None)? {
        Some(place) => place.file(),
        None => Ok(None),
    }
}

pub(in crate::exec) fn baseline(root: &Path, outputs: &BTreeSet<String>) -> Result<Files> {
    let dir = File::open(root)?;
    outputs.iter().map(|name| Ok((name.clone(), fingerprint(root, current(&dir, name)?)?))).collect()
}

struct Change {
    name: String,
    old: String,
    new: String,
    conflict: &'static str,
}

fn stamp(mode: &str, hash: &str) -> Return<String> {
    match mode {
        "000000" => Ok(String::new()),
        "100644" | "100755" if oid(hash) => Ok(format!("{mode}:{hash}")),
        _ => Err(UNSAFE),
    }
}

fn ignored(root: &Path, path: &str) -> Return<bool> {
    let result = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "--no-index", "-q", "--", path])
        .stdin(Stdio::null())
        .output()
        .map_err(|_| INSTALL)?;
    match result.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(UNSAFE),
    }
}

fn changes(repo: &Path, scratch: &Path, snap: &Snapshot, tree: &str) -> Return<Vec<Change>> {
    let index = scratch.join("index");
    let patch = scratch.join("changes.patch");
    let env = [("GIT_INDEX_FILE", index.to_str().ok_or(INSTALL)?)];
    let run = |args: &[&str]| git_env(repo, args, &env, None).map_err(|_| INSTALL);
    run(&["read-tree", &snap.sha])?;
    run(&["apply", "--cached", "--binary", "--whitespace=nowarn", patch.to_str().ok_or(INSTALL)?])?;
    if run(&["write-tree"])? != tree {
        return Err(INSTALL);
    }
    let raw = git(repo, &["diff", "--no-ext-diff", "--no-renames", "--no-abbrev", "--raw", "-z", &snap.sha, tree])
        .map_err(|_| INSTALL)?;
    let mut items = raw.split_terminator('\0');
    let mut changes = Vec::new();
    while let Some(row) = items.next() {
        let name = items.next().ok_or(UNSAFE)?;
        if !context::relative_file(name) || name.contains('\u{fffd}') {
            return Err(UNSAFE);
        }
        let fields: Vec<_> = row.strip_prefix(':').ok_or(UNSAFE)?.split_ascii_whitespace().collect();
        let [before, after, a, b, "M" | "A" | "D"] = fields.as_slice() else { return Err(UNSAFE) };
        let mut old = stamp(before, a)?;
        let new = stamp(after, b)?;
        let mut conflict = CHANGED;
        if let Some(previous) = snap.outputs.get(name) {
            if old.is_empty() {
                old = previous.clone();
            }
            conflict = OUTPUT;
        } else if old.is_empty() && ignored(repo, name)? {
            return Err(UNSAFE);
        }
        changes.push(Change { name: name.into(), old, new, conflict });
    }
    if changes.is_empty() {
        return Err(INSTALL);
    }
    Ok(changes)
}

fn materialize(repo: &Path, path: &Path, change: &Change, existing: Option<&File>) -> Result<()> {
    if change.new.is_empty() {
        return Ok(());
    }
    let (mode, hash) = change.new.split_once(':').ok_or(UNSAFE)?;
    let file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(path)?;
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "blob", hash])
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(Stdio::null())
        .status()?;
    if !out.success() {
        fail!("{INSTALL}");
    }
    let mut bits = match existing {
        Some(old) => old.metadata()?.mode() & 0o666,
        None => 0o600,
    };
    if mode == "100755" {
        bits |= (bits & 0o444) >> 2;
    }
    file.set_permissions(fs::Permissions::from_mode(bits))?;
    file.sync_all()?;
    Ok(())
}

struct Applied<'a> {
    place: Slot,
    backup: Option<CString>,
    written: Option<&'a str>,
}

impl Applied<'_> {
    fn undo(&self, repo: &Path, storage: &File, index: usize) -> Result<()> {
        let restore = |name: &CStr| -> Result<()> {
            self.place.insert(storage, name)?;
            Slot { dir: storage.try_clone()?, name: name.into() }.remove(false)?;
            Ok(())
        };
        if let Some(expected) = self.written {
            // Validate the actual file moved aside. A check followed by
            // unlink could discard a concurrent save between the two.
            let name = c_name(&format!("undo-{index}"))?;
            self.place.backup(storage, &name)?;
            let moved = Slot { dir: storage.try_clone()?, name: name.clone() };
            let actual = moved.file().map_err(Into::into).and_then(|f| fingerprint(repo, f));
            if actual.as_deref().ok() != Some(expected) {
                restore(&name)?;
                fail!("{CHANGED}");
            }
        }
        if let Some(name) = &self.backup {
            restore(name)?;
        }
        Ok(())
    }
}

fn install(repo: &Path, root: &File, scratch: &mut Scratch, changes: &[Change]) -> Return<()> {
    let store = File::open(&scratch.path).map_err(|_| INSTALL)?;
    let mut created = Vec::new();
    let mut undo = Vec::new();
    let result = (|| {
        for (i, c) in changes.iter().enumerate() {
            let place = locate(root, &c.name, Some(&mut created)).map_err(|_| UNSAFE)?.ok_or(UNSAFE)?;
            let backup = if c.old.is_empty() {
                None
            } else {
                let name = c_name(&format!("old-{i}")).map_err(|_| INSTALL)?;
                place.backup(&store, &name).map_err(|_| c.conflict)?;
                Some(name)
            };
            undo.push(Applied { place, backup, written: None });
            let item = undo.last_mut().expect("recorded before installing");
            if let Some(name) = &item.backup {
                // Check the actual file moved aside, closing the window
                // between validation and a concurrent save by the agent.
                let saved = Slot { dir: store.try_clone().map_err(|_| INSTALL)?, name: name.clone() };
                if fingerprint(repo, saved.file().map_err(|_| UNSAFE)?).map_err(|_| INSTALL)? != c.old {
                    return Err(c.conflict);
                }
            }
            if !c.new.is_empty() {
                let name = format!("new-{i}");
                let source = c_name(&name).map_err(|_| INSTALL)?;
                item.place.insert(&store, &source).map_err(|_| c.conflict)?;
                item.written = Some(&c.new);
                fs::remove_file(scratch.path.join(name)).map_err(|_| INSTALL)?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let mut complete = true;
        for (i, item) in undo.into_iter().enumerate().rev() {
            complete &= item.undo(repo, &store, i).is_ok();
        }
        for directory in created.into_iter().rev() {
            let _ = directory.remove(true);
        }
        if !complete {
            // Preserve a second writer's original file even when a third
            // writer occupied its destination during rollback.
            scratch.retain = true;
            eprintln!(
                "herdr-pool: a concurrent edit interrupted rollback. Backups retained in {}",
                scratch.path.display()
            );
        }
    }
    result
}

pub(super) fn apply(
    project: &Project,
    snap: &Snapshot,
    scratch: &mut Scratch,
    tree: &str,
    mut owns: impl FnMut() -> Return<()>,
) -> Return<()> {
    let repo = &project.repo;
    let changes = changes(&repo.root, &scratch.path, snap, tree)?;
    let root = File::open(&repo.root).map_err(|_| OWNER)?;
    for (i, c) in changes.iter().enumerate() {
        let file = current(&root, &c.name).map_err(|_| UNSAFE)?;
        materialize(&repo.root, &scratch.path.join(format!("new-{i}")), c, file.as_ref()).map_err(|_| INSTALL)?;
    }
    // Serialize the short compare-and-install step for checks against
    // this same tree. No lock is held during work or transport.
    // SAFETY: root stays open (and thus locked) through installation.
    check(unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX) }).map_err(|_| INSTALL)?;
    owns()?;
    if repo.snapshot(false).map_err(|_| CHANGED)?.sha != snap.sha {
        return Err(CHANGED);
    }
    for c in &changes {
        let file = current(&root, &c.name).map_err(|_| UNSAFE)?;
        if fingerprint(&repo.root, file).map_err(|_| INSTALL)? != c.old {
            return Err(c.conflict);
        }
    }
    owns()?;
    let held = root.metadata().map_err(|_| OWNER)?;
    let current = repo.root.symlink_metadata().map_err(|_| OWNER)?;
    if held.dev() != current.dev() || held.ino() != current.ino() {
        return Err(OWNER);
    }
    install(&repo.root, &root, scratch, &changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn late_collision_rolls_back_replacement_deletion_and_creation() {
        let parent = Scratch::new(&std::env::temp_dir()).unwrap();
        let repo = &parent.path;
        let dir = File::open(repo).unwrap();
        let mut stage = Scratch::new(repo).unwrap();
        let mut changes = Vec::new();
        for (i, (name, old, new)) in [
            ("modified", "original", "updated"),
            ("deleted", "also original", ""),
            ("subdir/created", "", "created"),
            ("last", "", "late addition"),
        ]
        .into_iter()
        .enumerate()
        {
            let stamp = |path, text: &str| {
                if text.is_empty() {
                    return String::new();
                }
                fs::write(&path, text).unwrap();
                fingerprint(repo, Some(File::open(path).unwrap())).unwrap()
            };
            changes.push(Change {
                name: name.into(),
                old: stamp(repo.join(name), old),
                new: stamp(stage.path.join(format!("new-{i}")), new),
                conflict: OUTPUT,
            });
        }
        fs::write(repo.join("last"), "saved by agent during return").unwrap();
        assert_eq!(install(repo, &dir, &mut stage, &changes), Err(OUTPUT));
        assert_eq!(fs::read_to_string(repo.join("last")).unwrap(), "saved by agent during return");
        assert_eq!(fs::read_to_string(repo.join("modified")).unwrap(), "original");
        assert_eq!(fs::read_to_string(repo.join("deleted")).unwrap(), "also original");
        assert!(!repo.join("subdir").exists());
    }

    #[test]
    fn rollback_preserves_an_edit_to_a_just_installed_file() {
        let parent = Scratch::new(&std::env::temp_dir()).unwrap();
        let stage = Scratch::new(&parent.path).unwrap();
        let repo = &parent.path;
        let dir = File::open(repo).unwrap();
        let store = File::open(&stage.path).unwrap();
        let place = locate(&dir, "src", None).unwrap().unwrap();
        let backup = c_name("old-0").unwrap();
        fs::write(stage.path.join("old-0"), "dispatch").unwrap();
        fs::write(repo.join("src"), "applied").unwrap();
        let written = fingerprint(repo, place.file().unwrap()).unwrap();
        let record = Applied { place, backup: Some(backup), written: Some(&written) };
        fs::write(repo.join("src"), "agent saved again").unwrap();
        assert!(record.undo(repo, &store, 0).is_err());
        assert_eq!(fs::read_to_string(repo.join("src")).unwrap(), "agent saved again");
        assert_eq!(fs::metadata(repo.join("src")).unwrap().nlink(), 1);
        assert_eq!(fs::read_to_string(stage.path.join("old-0")).unwrap(), "dispatch");
    }

    #[test]
    fn reject_links_in_every_component_and_a_writer_after_validation() {
        let parent = Scratch::new(&std::env::temp_dir()).unwrap();
        let mut stage = Scratch::new(&parent.path).unwrap();
        let repo = &parent.path;
        let dir = File::open(repo).unwrap();
        fs::write(stage.path.join("other"), "untouched").unwrap();
        symlink(&stage.path, repo.join("parent")).unwrap();
        symlink(stage.path.join("other"), repo.join("leaf")).unwrap();
        fs::hard_link(stage.path.join("other"), repo.join("hard")).unwrap();
        for path in ["parent/other", "leaf", "hard", "../escape", "/absolute", ".Git/config"] {
            assert!(current(&dir, path).is_err(), "{path}");
        }
        let target = repo.join("newer");
        fs::write(&target, "at dispatch").unwrap();
        let old = fingerprint(repo, Some(File::open(&target).unwrap())).unwrap();
        fs::write(&target, "later").unwrap();
        let change = Change { name: "newer".into(), old, new: String::new(), conflict: CHANGED };
        assert_eq!(install(repo, &dir, &mut stage, &[change]), Err(CHANGED));
        assert_eq!(fs::read_to_string(target).unwrap(), "later");
        assert_eq!(fs::read_to_string(stage.path.join("other")).unwrap(), "untouched");
    }
}
