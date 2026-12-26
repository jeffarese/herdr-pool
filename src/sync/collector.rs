//! Foreground exec returns the scheduling slot at launch, but owns its
//! result until delivery. A sleeping client can outlive any slot timeout.
//! Keep one byte locked per launch on the caller. The kernel drops the lock
//! even on SIGKILL, independently of clocks, connectivity and PID reuse.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Collector {
    device: u64,
    inode: u64,
    byte: i64,
}

impl Collector {
    /// Cleanup on this core must find the same file from any directory,
    /// even if another computer chose a custom root for this checkout.
    pub fn path() -> PathBuf {
        let mut name = crate::state::path().into_os_string();
        name.push(".collectors");
        PathBuf::from(name)
    }

    /// Advisory only. Never create or unlink the shared lock file for a
    /// probe: an exec could already be relying on its inode. If it doesn't
    /// exist, test creation in the nearest existing parent and unlink the
    /// private probe immediately, before testing the filesystem's locks.
    pub fn check() -> io::Result<()> {
        let file = match open(false) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut dir = std::path::absolute(Self::path())?;
                while dir.pop() && !dir.try_exists()? {}
                let probe = dir.join(format!(".herdr-pool.collector-{}", std::process::id()));
                let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&probe)?;
                std::fs::remove_file(probe)?;
                file
            }
            Err(e) => return Err(e),
        };
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // The real locks only use the low 60 bits.
        Self::acquire(&file, (1 << 60) + i64::from(std::process::id()))
    }

    /// Keep the returned descriptor open for the entire exec invocation.
    /// POSIX record locks belong to the process. Only the cleanup commands
    /// (separate processes) ever open the file again to check a lock.
    pub fn hold(claim: &str) -> io::Result<(Self, File)> {
        let file = open(true)?;
        let lock = Self::identity(&file, claim)?;
        Self::acquire(&file, lock.byte)?;
        Ok((lock, file))
    }

    fn identity(file: &File, claim: &str) -> io::Result<Self> {
        let meta = file.metadata()?;
        // The claim is random. A collision refuses a launch before dispatch.
        if !meta.is_file() || claim.len() != 32 || !claim.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let byte = i64::from_str_radix(&claim[..15], 16).map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(Self { device: meta.dev(), inode: meta.ino(), byte })
    }

    fn acquire(file: &File, byte: i64) -> io::Result<()> {
        // SAFETY: flock consists of integer fields. F_SETLK reads this
        // initialized record, never blocks, and does not retain the pointer.
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = libc::F_WRLCK as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = byte;
        range.l_len = 1;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &range) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Never recreate a missing file as evidence that the caller died.
    /// Once the original lock is gone that unique launch cannot resume.
    pub(super) fn abandoned(&self, claim: &str) -> Option<bool> {
        let file = open(false).ok()?;
        if &Self::identity(&file, claim).ok()? != self {
            return None;
        }
        match Self::acquire(&file, self.byte) {
            Ok(()) => Some(true),
            // F_SETLK reports a conflicting lock with EACCES or EAGAIN.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) => Some(false),
            Err(_) => None,
        }
    }
}

fn open(create: bool) -> io::Result<File> {
    let path = Collector::path();
    if let Some(dir) = path.parent().filter(|_| create) {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}
