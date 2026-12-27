//! When hc is unavailable to a sandbox, the job may still be allowed to
//! write in its leased tree. Reserve a fresh directory there at launch.
//! Nothing in this report is evidence for admission or cleanup of work.
#[cfg(unix)]
use super::merge;
use super::{is_id, unavailable, Entry, Kind, Outcome, Reason, State, MAX_ENTRIES};
use crate::context::JobContext;
use crate::error::Result;
use crate::hc::{Env, Hc};
use crate::pool::{self, Machine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[cfg(unix)]
use std::fs::{self, DirBuilder, File, OpenOptions};
#[cfg(unix)]
use std::io::{Read, Seek, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 32768;
#[cfg(unix)]
const IGNORE: &str = "/.gitignore\n/report.json\n";
#[cfg(unix)]
const REPORT: &std::ffi::CStr = c"report.json";
#[cfg(unix)]
const RULES: &std::ffi::CStr = c".gitignore";

/// The host document keeps only an identity and slot, never a home path.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Token {
    slot: u32,
    device: u64,
    directory: u64,
    report: u64,
    rules: u64,
}

#[cfg(unix)]
impl Token {
    // Let the sandbox writer recognize the original files without hc.
    // The host independently verifies its own token from the document.
    fn rules(self, parent: &str) -> String {
        format!("{IGNORE}# herdr-pool {parent} {} {} {} {}\n", self.device, self.directory, self.report, self.rules)
    }
}

/// Exact job-owned location, independent of TMPDIR and the process cwd.
/// A caller must use the leased agent tree, never the laptop checkout.
pub fn report_path(tree: &Path, parent: &str) -> Result<PathBuf> {
    if !tree.is_absolute() || !is_id(parent) {
        return Err(unavailable());
    }
    Ok(tree.join(format!(".herdr-pool-activity-{parent}")).join("report.json"))
}

/// Do not accept a kind, reason, machine, text, address or job name from
/// the tree. A flag distinguishes the two kinds of native execution.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Local {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    environment: bool,
    operation_id: String,
    created_ms: u64,
    started_ms: Option<u64>,
    updated_ms: u64,
    outcome: Option<Outcome>,
}

impl Local {
    #[cfg(unix)]
    fn from(entry: Entry) -> Self {
        Self {
            environment: entry.reason == Some(Reason::Environment),
            operation_id: entry.operation_id,
            created_ms: entry.created_ms,
            started_ms: entry.started_ms,
            updated_ms: entry.updated_ms,
            outcome: entry.outcome,
        }
    }

    fn entry(self, parent: &str, host: &str) -> Result<Entry> {
        let finished = self.outcome.is_some();
        let entry = Entry {
            parent_id: parent.into(),
            operation_id: self.operation_id,
            host_id: host.into(),
            execution_id: Some(host.into()),
            kind: Kind::Fallback,
            state: if finished { State::Finished } else { State::Running },
            reason: Some(if self.environment { Reason::Environment } else { Reason::SandboxBlocked }),
            created_ms: self.created_ms,
            started_ms: self.started_ms,
            updated_ms: self.updated_ms,
            finished_ms: finished.then_some(self.updated_ms),
            waiting_until_ms: None,
            outcome: self.outcome,
        };
        if !entry.valid() || (!finished && entry.started_ms.is_none()) {
            return Err(unavailable());
        }
        Ok(entry)
    }
}

#[cfg(unix)]
fn file(dir: &File, name: &std::ffi::CStr, create: bool, write: bool) -> Result<File> {
    let mut flags = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    flags |= if write { libc::O_RDWR } else { libc::O_RDONLY };
    if create {
        flags |= libc::O_CREAT | libc::O_EXCL;
    }
    // SAFETY: dir stays open and name is one of two fixed NUL-terminated
    // basenames. Anchor the lookup to the verified directory descriptor.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(unavailable());
    }
    // SAFETY: a successful openat returns an owned descriptor.
    let f = unsafe { File::from_raw_fd(fd) };
    let meta = f.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 || meta.uid() != dir.metadata()?.uid() || meta.len() > MAX_BYTES {
        return Err(unavailable());
    }
    Ok(f)
}

#[cfg(unix)]
struct Files {
    dir: File,
    report: File,
    token: Token,
}

#[cfg(unix)]
impl Files {
    fn open(tree: &Path, parent: &str, slot: u32, create: bool, write: bool) -> Result<Self> {
        let path = report_path(tree, parent)?;
        let folder = path.parent().ok_or_else(unavailable)?;
        if create {
            DirBuilder::new().mode(0o700).create(folder)?;
        }
        let dir = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(folder)?;
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no arguments or preconditions.
        if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(unavailable());
        }
        let mut rules = file(&dir, RULES, create, create)?;
        let mut report = file(&dir, REPORT, create, write || create)?;
        // An untrusted lock must not hang a command or the panel.
        let lock = if write || create { libc::LOCK_EX } else { libc::LOCK_SH };
        // SAFETY: report owns a live fd until after the read or write.
        if unsafe { libc::flock(report.as_raw_fd(), lock | libc::LOCK_NB) } != 0 {
            return Err(unavailable());
        }
        let token =
            Token { slot, device: meta.dev(), directory: meta.ino(), report: report.metadata()?.ino(), rules: rules.metadata()?.ino() };
        let expected = token.rules(parent);
        if create {
            rules.write_all(expected.as_bytes())?;
            report.write_all(b"[]")?;
        } else {
            let mut data = Vec::new();
            (&rules).take(expected.len() as u64 + 1).read_to_end(&mut data)?;
            if data != expected.as_bytes() {
                return Err(unavailable());
            }
        }
        Ok(Self { dir, report, token })
    }

    fn rows(&self) -> Result<Vec<Local>> {
        let mut data = Vec::new();
        (&self.report).take(MAX_BYTES + 1).read_to_end(&mut data)?;
        if data.len() > MAX_BYTES as usize {
            return Err(unavailable());
        }
        let rows: Vec<Local> = serde_json::from_slice(&data).map_err(|_| unavailable())?;
        let mut ids = std::collections::BTreeSet::new();
        let latest = crate::state::now_ms().saturating_add(1000);
        if rows.len() > MAX_ENTRIES || rows.iter().any(|r| r.updated_ms > latest || !ids.insert(&r.operation_id)) {
            return Err(unavailable());
        }
        Ok(rows)
    }

    fn clear(&self, tree: &Path, parent: &str) -> Result<()> {
        for name in [REPORT, RULES] {
            // SAFETY: unlink only the two known entries in the open directory.
            if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(unavailable());
            }
        }
        let path = report_path(tree, parent)?;
        fs::remove_dir(path.parent().ok_or_else(unavailable)?)?;
        Ok(())
    }
}

#[cfg(unix)]
impl Entry {
    /// Sandbox-only fallback, no hc calls. Ignore reporting errors and
    /// preserve the original command's stdout, stderr, status and signal.
    pub fn record_fallback(&self, tree: &Path) -> Result<()> {
        if self.kind != Kind::Fallback
            || !matches!(self.reason, Some(Reason::SandboxBlocked | Reason::Environment))
            || !matches!(self.state, State::Running | State::Finished)
            || (self.state == State::Finished) != self.outcome.is_some()
        {
            return Err(unavailable());
        }
        let mut files = Files::open(tree, &self.parent_id, 0, false, true).map_err(|_| unavailable())?;
        let mut entries = Vec::new();
        for row in files.rows()? {
            merge(&mut entries, row.entry(&self.parent_id, &self.host_id)?)?;
        }
        merge(&mut entries, self.clone())?;
        let bytes = serde_json::to_vec(&entries.into_iter().map(Local::from).collect::<Vec<_>>()).map_err(|_| unavailable())?;
        if bytes.len() > MAX_BYTES as usize {
            return Err(unavailable());
        }
        files.report.rewind()?;
        files.report.write_all(&bytes)?;
        files.report.set_len(bytes.len() as u64)?;
        Ok(())
    }
}

// Read and validate the side file on its host. No raw bytes from a
// worktree or a shell diagnostic are sent to the laptop.
const RELAY: &str = r#"exec 2>/dev/null
out=$(herdr-pool __activity "$@" </dev/null) || exit 1
case "$out" in hp-activity-1:*) printf '%s' "${out#hp-activity-1:}" ;; *) exit 1 ;; esac"#;

fn remote<T: DeserializeOwned>(hc: &mut Hc, host: &Machine, args: &[&str], env: &Env) -> Result<T> {
    let out = hc.sh(host.on.as_deref(), RELAY, args, env, 2.0).map_err(|_| unavailable())?;
    if !out.ok() || out.truncated || out.stdout.len() > MAX_BYTES as usize {
        return Err(unavailable());
    }
    serde_json::from_slice(&out.stdout).map_err(|_| unavailable())
}

pub(super) fn reserve(hc: &mut Hc, host: &Machine, job: &JobContext, slot: u32, dir: &str, env: &Env) -> Result<Token> {
    if host.on.is_none() {
        return create(Path::new(dir), &job.parent_id, slot);
    }
    remote(hc, host, &["reserve", &job.parent_id, &slot.to_string(), dir], env)
}

#[cfg(unix)]
pub(super) fn create(dir: &Path, parent: &str, slot: u32) -> Result<Token> {
    Ok(Files::open(dir, parent, slot, true, true)?.token)
}

#[cfg(all(test, unix))]
pub(super) fn inspect(job: &JobContext, token: Token, clear: bool) -> Result<Vec<Entry>> {
    access(job, token, clear)?.into_iter().map(|r| r.entry(&job.parent_id, &job.host_id)).collect()
}

#[cfg(unix)]
fn tree(job: &JobContext, slot: u32) -> Result<PathBuf> {
    let root = job.targets.get(&job.host_id).ok_or_else(unavailable)?.local_root();
    Ok(root.join("trees").join(&job.repo.as_ref().ok_or_else(unavailable)?.key).join(slot.to_string()))
}

#[cfg(unix)]
fn access(job: &JobContext, token: Token, clear: bool) -> Result<Vec<Local>> {
    let dir = tree(job, token.slot)?;
    let files = Files::open(&dir, &job.parent_id, token.slot, false, clear)?;
    if files.token != token {
        return Err(unavailable());
    }
    if clear {
        files.clear(&dir, &job.parent_id)?;
        return Ok(Vec::new());
    }
    let rows = files.rows()?;
    // Round-trip only validated categories, ids and numbers.
    rows.into_iter().map(|r| r.entry(&job.parent_id, &job.host_id).map(Local::from)).collect()
}

fn run(hc: &mut Hc, host: &Machine, operation: &str, parent: &str, token: Token, clear: bool) -> Result<Vec<Local>> {
    if host.on.is_none() {
        let job = JobContext::read(hc, host, operation)?.ok_or_else(unavailable)?;
        if job.parent_id != parent {
            return Err(unavailable());
        }
        return access(&job, token, clear);
    }
    let env = pool::env_for(hc, host);
    let encoded = serde_json::to_string(&token).map_err(|_| unavailable())?;
    remote(hc, host, &[if clear { "clear" } else { "read" }, parent, operation, &host.id, &encoded], &env)
}

pub(super) fn remove(hc: &mut Hc, host: &Machine, job: &JobContext, token: Token) -> Result<()> {
    run(hc, host, &job.operation_id, &job.parent_id, token, true).map(|_| ())
}

pub(super) fn read(hc: &mut Hc, host: &Machine, operation: &str, parent: &str, token: Token) -> Result<Vec<Entry>> {
    let rows = run(hc, host, operation, parent, token, false)?;
    if rows.len() > MAX_ENTRIES {
        return Err(unavailable());
    }
    rows.into_iter().map(|r| r.entry(parent, &host.id)).collect()
}

pub(crate) fn command(args: &[String]) -> Result<i32> {
    let data = match args {
        [cmd, parent, slot, dir] if cmd == "reserve" => {
            let slot = slot.parse().map_err(|_| unavailable())?;
            let token = create(Path::new(dir), parent, slot).map_err(|_| unavailable())?;
            serde_json::to_string(&token)
        }
        [cmd, parent, operation, host, encoded] if matches!(cmd.as_str(), "read" | "clear") => {
            let token: Token = serde_json::from_str(encoded).map_err(|_| unavailable())?;
            let mut hc = Hc::connect_until(&crate::readiness::deadline())?;
            let world = pool::World::discover(&mut hc, &crate::config::Config::default())?;
            if world.me.id != *host {
                return Err(unavailable());
            }
            let job = JobContext::read(&mut hc, &world.machines[0], operation)?.ok_or_else(unavailable)?;
            if job.parent_id != *parent {
                return Err(unavailable());
            }
            let rows = access(&job, token, cmd == "clear").map_err(|_| unavailable())?;
            serde_json::to_string(&rows)
        }
        _ => return Ok(2),
    }
    .map_err(|_| unavailable())?;
    println!("hp-activity-1:{data}");
    Ok(0)
}


// Sandbox reports rely on Unix file identities, ownership and openat.
// Never accept an unverified local report. Remote Unix reports still work.
#[cfg(windows)]
fn create(_: &Path, _: &str, _: u32) -> Result<Token> {
    Err(unavailable())
}

#[cfg(windows)]
fn access(_: &JobContext, _: Token, _: bool) -> Result<Vec<Local>> {
    Err(unavailable())
}
