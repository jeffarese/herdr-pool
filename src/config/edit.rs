//! Edit only pool keys in the original document. Neither opening a draft nor
//! changing it creates a directory, follows a broken link or writes a file.

use super::{Config, STARTER};
use crate::error::{Error, Result};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use toml_edit::{value, Array, DocumentMut, Item, Table, TableLike, Value};

#[derive(PartialEq)]
struct Source {
    target: PathBuf,
    // Also detect a replacement that happens to have the same contents.
    identity: Option<(u64, u64, u32)>,
    access: Access,
    text: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Pool,            // The pool's own configuration keeps its usual save policy.
    Plain(u32, u32), // Third-party settings need the same owner and group.
    Restricted,      // Reading can confirm existing trust, but never rewrite.
}

// Do not try to translate access lists to mode bits. A denied reader could
// regain access, or the new file could inherit grants from the directory.
#[cfg(target_os = "macos")]
fn plain_access(file: &File) -> bool {
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }
    // SAFETY: the live descriptor belongs to file. A non-null ACL belongs
    // to the caller and is freed exactly once. Only ENOENT means no ACL.
    let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
    if acl.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
    }
    unsafe { acl_free(acl) };
    false
}

#[cfg(target_os = "linux")]
fn plain_access(file: &File) -> bool {
    // POSIX ACLs and security labels are extended attributes. Decline an
    // unfamiliar attribute too, since the replacement wouldn't carry it.
    // SAFETY: a zero-length query does not dereference the buffer.
    unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) == 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn plain_access(_: &File) -> bool {
    false
}

fn settings_access(file: &File, meta: &fs::Metadata) -> Access {
    if plain_access(file) {
        Access::Plain(meta.uid(), meta.gid())
    } else {
        Access::Restricted
    }
}

/// Resolve existing links even in the middle of a path. A dangling link
/// means something went wrong, never "replace this link with a new file".
fn resolve(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(path.canonicalize()?),
        Err(e) if e.kind() == ErrorKind::NotFound && path.file_name().is_some() => {
            Ok(resolve(path.parent().unwrap())?.join(path.file_name().unwrap()))
        }
        Err(e) => Err(e.into()),
    }
}

impl Source {
    fn read(path: &Path) -> Result<Self> {
        Self::read_target(resolve(path)?, false)
    }

    fn read_target(target: PathBuf, preserve_access: bool) -> Result<Self> {
        let mut text = String::new();
        let mut access = Access::Pool;
        let identity = match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
            Ok(m) if !m.is_file() => fail!("config must point to a regular file"),
            Ok(_) => {
                let mut file =
                    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&target)?;
                let m = file.metadata()?;
                if !m.is_file() {
                    fail!("config must point to a regular file");
                }
                if preserve_access {
                    access = settings_access(&file, &m);
                }
                file.read_to_string(&mut text)?;
                Some((m.dev(), m.ino(), m.mode()))
            }
        };
        Ok(Self { target, identity, access, text })
    }

    fn replace(&self, path: &Path, text: String) -> Result<Self> {
        if self.access == Access::Restricted {
            fail!("cannot preserve settings access");
        }
        let settings = self.access != Access::Pool;
        let dir = self.target.parent().ok_or("config needs a file name")?;
        if self.identity.is_none() {
            fs::create_dir_all(dir)?;
        }
        let _lock = SaveLock::take(dir)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(".herdr-pool-{}-{id}.tmp", std::process::id()));
        let mut out = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        let temp = Temp(temp);
        if settings {
            // Check the empty file. Even a 0600 file can inherit an ACL.
            let m = out.metadata()?;
            if m.mode() & 0o077 != 0 || settings_access(&out, &m) != self.access {
                fail!("cannot preserve settings access");
            }
        }
        out.write_all(text.as_bytes())?;
        let mode = self.identity.map_or(0o600, |(_, _, mode)| mode & 0o7777);
        if !settings {
            out.set_permissions(Permissions::from_mode(mode))?;
        }
        out.sync_all()?;
        if !Self::read_target(self.target.clone(), settings).is_ok_and(|s| s == *self) {
            fail!("config changed on disk, reopen before saving");
        }
        if self.identity.is_some() {
            // Directory write permission alone allows rename over a read-only
            // file. Respect both an explicit read-only mode and the actual
            // user's write access (including ACLs), without truncating it.
            if mode & 0o222 == 0 {
                fail!("The config file is read-only.");
            }
            let current =
                OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.target)?;
            if settings {
                // Keep the new settings private until we've checked again
                // that the original file and its access haven't changed.
                let src = current.metadata()?;
                if self.identity != Some((src.dev(), src.ino(), src.mode()))
                    || settings_access(&current, &src) != self.access
                {
                    fail!("cannot preserve settings access");
                }
                out.set_permissions(Permissions::from_mode(mode))?;
            }
        }
        let m = out.metadata()?;
        if settings {
            let named = fs::symlink_metadata(&temp.0)?;
            if (m.dev(), m.ino()) != (named.dev(), named.ino())
                || m.mode() & 0o7777 != mode
                || settings_access(&out, &m) != self.access
            {
                fail!("cannot preserve settings access");
            }
        }
        if resolve(path).as_ref().ok() != Some(&self.target) {
            fail!("config changed on disk, reopen before saving");
        }
        if self.identity.is_some() {
            fs::rename(&temp.0, &self.target)?;
        } else {
            // Publish a complete new file only if no other writer got there first.
            fs::hard_link(&temp.0, &self.target)?;
        }
        Ok(Self {
            target: self.target.clone(),
            identity: Some((m.dev(), m.ino(), m.mode())),
            access: self.access,
            text,
        })
    }
}

/// Same locked compare-and-rename for existing settings owned by another
/// program. Resolve parent directories only. Never follow a final symlink,
/// create a missing file, or expose the contents in an error.
pub(crate) fn update_regular<T>(path: &Path, edit: impl FnOnce(&str) -> (T, Option<String>)) -> Result<T> {
    let parent = path.parent().ok_or("missing parent")?.canonicalize()?;
    let source = Source::read_target(parent.join(path.file_name().ok_or("missing file name")?), true)?;
    if source.identity.is_none() {
        fail!("missing settings");
    }
    let (result, text) = edit(&source.text);
    if let Some(text) = text {
        source.replace(path, text)?;
    }
    Ok(result)
}

// Lock the directory since the file's inode changes on publication.
struct SaveLock(File);

impl SaveLock {
    fn take(dir: &Path) -> Result<Self> {
        let file = File::open(dir)?;
        loop {
            // SAFETY: file owns the descriptor for the whole call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self(file));
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => fail!("Config directory busy. Try saving again."),
                _ => return Err(e.into()),
            }
        }
    }
}

impl Drop for SaveLock {
    fn drop(&mut self) {
        // A probe spawned concurrently can still hold a copy of the
        // descriptor until exec. Release explicitly before the next save.
        // SAFETY: the descriptor belongs to this guard and is still open.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct Draft {
    path: PathBuf,
    source: Source,
    doc: DocumentMut,
    dirty: bool,
    pub saved: Config,
    pub current: Config,
}

fn document(text: &str) -> Result<DocumentMut> {
    text.parse().map_err(|_| Error::new("could not edit config as TOML"))
}

/// Keep validation specific to edits. Existing read-only commands must
/// remain available for cleanup even with a bad weight in an old file.
fn parse(text: &str) -> Result<Config> {
    let cfg = toml::from_str::<Config>(text).map_err(|error| {
        // Report the location, never TOML excerpts or account data.
        let at = error
            .span()
            .map(|r| {
                let line = 1 + text.as_bytes()[..r.start].iter().filter(|&&b| b == b'\n').count();
                format!(" near line {line}")
            })
            .unwrap_or_default();
        Error::new(format!("Invalid config{at}. Check the TOML, field names and values."))
    })?;
    if cfg.machine.values().any(|m| m.weight.is_some_and(|w| !w.is_finite() || w <= 0.0)) {
        fail!("Machine weight must be a finite number above zero.");
    }
    Ok(cfg)
}

impl Draft {
    pub fn open(path: PathBuf) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let source = Source::read(&path)?;
        let saved = parse(&source.text)?;
        let doc = document(&source.text)?;
        Ok(Self { path, source, doc, dirty: false, current: saved.clone(), saved })
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    fn get<'a>(doc: &'a DocumentMut, name: Option<&str>, key: &str) -> Option<&'a Value> {
        let group = match name {
            Some(m) => doc.get("machine")?.get(m),
            None => doc.get("defaults"),
        }?;
        group.get(key)?.as_value()
    }

    pub fn has(&self, name: Option<&str>, key: &str) -> bool {
        Self::get(&self.doc, name, key).is_some()
    }

    /// Toggling back should restore an inherited setting as well as an
    /// explicit one. Only the affected key changes in the current draft.
    pub fn restore(&mut self, name: Option<&str>, key: &str) -> Result<()> {
        let value = Self::get(&document(&self.source.text)?, name, key).cloned();
        self.set(name, key, value)
    }

    /// Missing values mean "inherit". Check a separate copy before changing
    /// either the preview or the document a subsequent save will use.
    pub fn set(&mut self, name: Option<&str>, key: &str, new: Option<Value>) -> Result<()> {
        if new.is_none() && !self.has(name, key) {
            return Ok(());
        }
        let mut doc = self.doc.clone();
        let group = section(&mut doc, name)?;
        let mut notes = String::new();
        if let Some(array) = group.get(key).and_then(Item::as_array) {
            for item in array.iter() {
                keep_comments(&mut notes, item.decor().prefix());
                keep_comments(&mut notes, item.decor().suffix());
            }
            keep_comments(&mut notes, Some(array.trailing()));
        }
        if let Some(mut new) = new {
            if let Some(old) = group.get_mut(key).and_then(Item::as_value_mut) {
                *new.decor_mut() = old.decor().clone();
                *old = new;
            } else {
                group.insert(key, Item::Value(new));
            }
        } else {
            if let Some(k) = group.key(key) {
                keep_comments(&mut notes, k.leaf_decor().prefix());
            }
            if let Some(Item::Value(old)) = group.remove(key) {
                keep_comments(&mut notes, old.decor().suffix());
            }
            if group.is_empty() {
                // Resetting the last new field also cancels creation of
                // its table. Keep pre-existing empty sections.
                match name {
                    Some(n) if !self.saved.machine.contains_key(n) => {
                        if let Some(ms) = doc.get_mut("machine").and_then(Item::as_table_like_mut) {
                            ms.remove(n);
                        }
                    }
                    None if !document(&self.source.text)?.contains_key("defaults") => {
                        doc.remove("defaults");
                    }
                    _ => {}
                }
            }
        }
        if !notes.is_empty() {
            let tail = doc.trailing().as_str().unwrap_or_default();
            doc.set_trailing(format!("{notes}{tail}"));
        }
        let text = doc.to_string();
        self.current = parse(&text)?;
        self.dirty = text != document(&self.source.text)?.to_string();
        self.doc = doc;
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        if self.dirty() {
            let mut text = self.doc.to_string();
            // toml_edit emits LF even when every input line used CRLF.
            if self.source.text.contains("\r\n") && !self.source.text.replace("\r\n", "").contains('\n') {
                text = text.replace("\r\n", "\n").replace('\n', "\r\n");
            }
            let saved = parse(&text)?;
            self.source = self.source.replace(&self.path, text)?;
            self.dirty = false;
            self.saved = saved;
        }
        Ok(())
    }

    pub(super) fn add(mut self, name: &str, agents: Option<u32>, jobs: Option<u32>, tags: &[String]) -> Result<bool> {
        if self.current.machine.contains_key(name) {
            return Ok(false);
        }
        if self.source.text.is_empty() {
            self.doc = document(STARTER)?;
        }
        let group = section(&mut self.doc, Some(name))?;
        for (key, n) in [("max_agents", agents), ("max_jobs", jobs)] {
            if let Some(n) = n {
                group.insert(key, value(i64::from(n)));
            }
        }
        if !tags.is_empty() {
            group.insert("tags", value(tags.iter().cloned().collect::<Array>()));
        }
        self.dirty = true;
        self.save()?;
        Ok(true)
    }
}

// A removed override can have notes of its own. Preserve those as free
// comments rather than attaching them to a different setting.
fn keep_comments(notes: &mut String, raw: Option<&toml_edit::RawString>) {
    for line in raw.and_then(|s| s.as_str()).unwrap_or_default().lines() {
        if line.trim_start().starts_with('#') {
            notes.push_str(line);
            notes.push('\n');
        }
    }
}

fn section<'a>(doc: &'a mut DocumentMut, name: Option<&str>) -> Result<&'a mut dyn TableLike> {
    fn table<'a>(parent: &'a mut dyn TableLike, key: &str, implicit: bool) -> Result<&'a mut dyn TableLike> {
        if !parent.contains_key(key) {
            let mut child = Table::new();
            child.set_implicit(implicit);
            parent.insert(key, Item::Table(child));
        }
        parent
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| Error::new("expected a configuration table"))
    }
    match name {
        Some(name) => table(table(doc.as_table_mut(), "machine", true)?, name, false),
        None => table(doc.as_table_mut(), "defaults", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let name = format!("pool-edit-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
            let dir = std::env::temp_dir().join(name);
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn regular_updates_never_create_files_follow_links_or_lose_concurrent_changes() {
        let tmp = Scratch::new();
        let path = tmp.0.join("settings");
        let other = tmp.0.join("other");
        let untouched = |_: &str| -> ((), Option<String>) { panic!("must not read this file") };
        assert!(update_regular(&path, untouched).is_err());
        assert!(!path.exists());
        fs::write(&other, "keep").unwrap();
        fs::write(&path, "original").unwrap();
        let edited = update_regular(&path, |s| {
            assert_eq!(s, "original");
            fs::write(&path, "newer").unwrap();
            ((), Some("stale".into()))
        });
        assert!(edited.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "newer");
        let swapped = update_regular(&path, |_| {
            fs::remove_file(&path).unwrap();
            symlink(&other, &path).unwrap();
            ((), Some("stale".into()))
        });
        assert!(swapped.is_err());
        assert!(update_regular(&path, untouched).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(other).unwrap(), "keep");
        assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 2);
    }

    #[test]
    fn regular_updates_refuse_a_switched_profile_directory() {
        let tmp = Scratch::new();
        let selected = tmp.0.join("selected");
        let next = tmp.0.join("next");
        for profile in ["a", "b"] {
            let dir = tmp.0.join(profile);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("settings"), profile).unwrap();
        }
        symlink("a", &selected).unwrap();
        symlink("b", &next).unwrap();
        let result = update_regular(&selected.join("settings"), |text| {
            assert_eq!(text, "a");
            fs::rename(&next, &selected).unwrap();
            ((), Some("stale".into()))
        });
        assert!(result.is_err());
        assert_eq!(fs::read_link(selected).unwrap(), Path::new("b"));
        for profile in ["a", "b"] {
            let dir = tmp.0.join(profile);
            assert_eq!(fs::read_to_string(dir.join("settings")).unwrap(), profile);
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        }
    }

    #[test]
    fn only_the_edited_values_change_even_through_a_relative_link() {
        let tmp = Scratch::new();
        let target = tmp.0.join("original");
        let path = tmp.0.join("config.toml");
        let before = "# welcome\n[defaults]\ntrust = false\nmax_jobs  =  2 # per computer\n\n[machine.'mac.mini']\nroot = 'some folder'\ntags = ['swift']\n\n[repo.'org/repo']\nsetup = 'npm ci'  # keep\n";
        fs::write(&target, before).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o640)).unwrap();
        symlink("original", &path).unwrap();
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(None, "max_jobs", Some(5i64.into())).unwrap();
        assert_eq!(d.current.defaults.max_jobs, 5);
        assert_eq!(d.saved.defaults.max_jobs, 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        d.save().unwrap();
        assert!(!d.dirty());
        assert_eq!(fs::read_to_string(&target).unwrap(), before.replace("=  2", "=  5"));
        assert_eq!(fs::read_link(path).unwrap(), Path::new("original"));
        assert_eq!(fs::metadata(target).unwrap().mode() & 0o777, 0o640);
        d.set(None, "max_jobs", None).unwrap();
        d.save().unwrap();
        assert!(d.source.text.contains("# per computer"));
        assert_eq!(d.current.defaults.max_jobs, 2);
    }

    #[test]
    fn read_only_target_is_preserved_through_a_link_in_a_writable_folder() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        let target = tmp.0.join("policy");
        let before = "# managed\n[defaults]\nmax_jobs = 3\n";
        fs::write(&target, before).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o400)).unwrap();
        symlink("policy", &path).unwrap();
        let inode = fs::metadata(&target).unwrap().ino();
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(None, "max_jobs", Some(1i64.into())).unwrap();
        assert!(d.save().unwrap_err().msg.contains("read-only"));
        assert!(d.dirty());
        assert_eq!(d.current.defaults.max_jobs, 1);
        assert_eq!(d.saved.defaults.max_jobs, 3);
        assert!(Draft::open(path.clone()).unwrap().add("worker", None, None, &[]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(fs::read_link(path).unwrap(), Path::new("policy"));
        assert_eq!(fs::metadata(target).unwrap().ino(), inode);
        assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 2);
    }

    #[test]
    fn crlf_survives_repeated_saves_and_adding_a_machine() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        let before = "# config\r\n[defaults]\r\nmax_jobs = 3  # slots\r\n\r\n[repo.'team/web']\r\nsetup = 'npm ci'\r\n";
        fs::write(&path, before).unwrap();
        let mut d = Draft::open(path.clone()).unwrap();
        for n in [2i64, 4] {
            d.set(None, "max_jobs", Some(n.into())).unwrap();
            d.save().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), before.replace("= 3", &format!("= {n}")));
        }
        assert!(d.add("mini", Some(2), None, &[]).unwrap());
        let after = fs::read_to_string(path).unwrap();
        assert!(after.contains("[machine.mini]\r\nmax_agents = 2\r\n"));
        assert!(!after.replace("\r\n", "").contains(['\r', '\n']));
    }

    #[test]
    fn cancelling_never_creates_anything_and_add_uses_the_same_private_writer() {
        let tmp = Scratch::new();
        let path = tmp.0.join("new/config.toml");
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(Some("mac.mini"), "max_agents", Some(0i64.into())).unwrap();
        drop(d);
        assert!(!path.parent().unwrap().exists());
        let add =
            || Draft::open(path.clone()).unwrap().add("mac.mini", Some(0), None, &["O'Brien".into(), "café".into()]);
        assert!(add().unwrap());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let before = fs::read_to_string(&path).unwrap();
        assert!(before.contains("# herdr-pool"));
        assert_eq!(parse(&before).unwrap().machine("mac.mini").tags, ["O'Brien", "café"]);
        assert!(!add().unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(Draft::open(path.clone()).unwrap().add("empty", None, None, &[]).unwrap());
        assert!(Draft::open(path).unwrap().current.machine.contains_key("empty"));
    }

    #[test]
    fn invalid_or_future_files_and_bad_numbers_are_never_rewritten() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        for bad in [
            "[",
            "future = true",
            "[machine.x]\nweight = inf",
            "[machine.x]\nweight = nan",
            "[machine.x]\nweight = -0.5",
            "[machine.x]\nweight = 0.0",
            "[defaults]\nmax_jobs = -1",
            "[defaults]\nmax_agents = 4294967296",
            "[defaults]\nmax_agents = 2.5",
        ] {
            fs::write(&path, bad).unwrap();
            assert!(Draft::open(path.clone()).is_err(), "{bad}");
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        fs::write(&path, "# no changes\n").unwrap();
        let mut d = Draft::open(path).unwrap();
        assert!(d.set(Some("local"), "weight", Some(f64::NAN.into())).is_err());
        assert!(d.set(None, "max_jobs", Some((-1i64).into())).is_err());
        assert!(!d.dirty());
    }

    #[test]
    fn resetting_overrides_preserves_comments_and_cancels_new_sections() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        let mut d = Draft::open(path.clone()).unwrap();
        for name in [Some("local"), None] {
            d.set(name, "max_jobs", Some(0i64.into())).unwrap();
            d.set(name, "max_jobs", None).unwrap();
            assert!(!d.dirty());
        }
        d.save().unwrap();
        assert!(!path.exists());
        let text = "[machine.worker]\n# tools\ntags = [\n  'rust', # rustc\n  'web',\n  # more\n] # list\nroot = '/tmp/work'\n";
        fs::write(&path, text).unwrap();
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(Some("worker"), "tags", None).unwrap();
        d.save().unwrap();
        let after = fs::read_to_string(path).unwrap();
        for note in ["# tools", "# rustc", "# more", "# list", "root = '/tmp/work'"] {
            assert!(after.contains(note), "{after}");
        }
        assert!(parse(&after).unwrap().machine("worker").tags.is_empty());
    }

    #[test]
    fn successive_saves_do_not_depend_on_closing_the_last_descriptor_copy() {
        let tmp = Scratch::new();
        let lock = SaveLock::take(&tmp.0).unwrap();
        let inherited = lock.0.try_clone().unwrap();
        assert!(SaveLock::take(&tmp.0).is_err());
        drop(lock);
        let _next = SaveLock::take(&tmp.0).unwrap();
        drop(inherited);
    }

    #[test]
    fn simultaneous_saves_never_publish_two_winners() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        fs::write(&path, "# preserve\n").unwrap();
        let gate = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            let handles: Vec<_> = (1..=4i64)
                .map(|limit| {
                    let mut d = Draft::open(path.clone()).unwrap();
                    let gate = &gate;
                    s.spawn(move || {
                        d.set(None, "max_agents", Some(limit.into())).unwrap();
                        gate.wait();
                        d.save().is_ok()
                    })
                })
                .collect();
            let winners = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
            assert_eq!(winners, 1);
        });
        let d = Draft::open(path).unwrap();
        assert!(d.source.text.contains("# preserve"));
        assert!((1..=4).contains(&d.current.defaults.max_agents));
        assert_eq!(fs::read_dir(tmp.0.clone()).unwrap().count(), 1);
    }

    #[test]
    fn another_writer_or_retargeted_link_wins() {
        let tmp = Scratch::new();
        let file = tmp.0.join("a");
        let other = tmp.0.join("b");
        let path = tmp.0.join("config.toml");
        fs::write(&file, "").unwrap();
        fs::write(&other, "").unwrap();
        symlink("a", &path).unwrap();
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(None, "local", Some(false.into())).unwrap();
        fs::remove_file(&path).unwrap();
        symlink("b", &path).unwrap();
        assert!(d.save().is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "");
        fs::remove_file(&other).unwrap();
        assert!(Draft::open(path.clone()).is_err());
        assert!(d.save().is_err());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        let mut stale = Draft::open(path.clone()).unwrap();
        fs::write(&path, "# another writer\n").unwrap();
        stale.set(None, "max_agents", Some(3i64.into())).unwrap();
        assert!(stale.save().is_err());
        let mut d = Draft::open(path.clone()).unwrap();
        d.set(None, "max_agents", Some(3i64.into())).unwrap();
        fs::write(&path, "# changed\n").unwrap();
        assert!(d.save().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# changed\n");
        assert_eq!(fs::read_dir(tmp.0.clone()).unwrap().count(), 2);
    }

    #[test]
    fn dotted_inline_and_quoted_tables_keep_unrelated_keys() {
        let tmp = Scratch::new();
        let path = tmp.0.join("config.toml");
        for text in ["machine.'a.b'.max_jobs = 3\n", "machine = {'a.b' = {max_jobs = 3}} # inline\n"] {
            fs::write(&path, text).unwrap();
            let mut d = Draft::open(path.clone()).unwrap();
            d.set(Some("a.b"), "weight", Some(1.25.into())).unwrap();
            d.set(Some("a.b"), "max_jobs", Some(0i64.into())).unwrap();
            d.set(Some("spare"), "disabled", Some(true.into())).unwrap();
            d.save().unwrap();
            let c = Draft::open(path.clone()).unwrap().current;
            assert_eq!(c.machine("a.b").weight, Some(1.25));
            assert_eq!(c.machine("a.b").max_jobs, Some(0));
            assert!(c.machine("spare").disabled);
        }
    }
}
