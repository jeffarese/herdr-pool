//! Foreground exec returns the scheduling slot at launch, but owns its
//! result until delivery. A sleeping client can outlive any slot timeout.
//! Keep one byte locked per launch on the caller. The kernel drops the lock
//! even on SIGKILL, independently of clocks, connectivity and PID reuse.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Collector {
    device: u64,
    inode: u64,
    byte: i64,
}

impl Collector {
    /// Keep the returned descriptor open for the entire exec invocation.
    /// POSIX record locks belong to the process. Only the cleanup commands
    /// (separate processes) ever open the file again to check a lock.
    pub fn hold(claim: &str) -> io::Result<(Self, File)> {
        let file = open(true)?;
        let lock = Self::identity(&file, claim)?;
        lock.acquire(&file)?;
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

    fn acquire(&self, file: &File) -> io::Result<()> {
        // SAFETY: flock consists of integer fields. F_SETLK reads this
        // initialized record, never blocks, and does not retain the pointer.
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = libc::F_WRLCK as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = self.byte;
        range.l_len = 1;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &range) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Never recreate a missing file as evidence that the caller died.
    /// Once the original lock is gone that unique launch cannot resume.
    pub(super) fn abandoned(&self, claim: &str) -> bool {
        let Ok(file) = open(false) else { return false };
        Self::identity(&file, claim).as_ref().ok() == Some(self) && self.acquire(&file).is_ok()
    }
}

fn open(create: bool) -> io::Result<File> {
    let mut name = crate::state::path().into_os_string();
    name.push(".collectors");
    let path = std::path::Path::new(&name);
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
