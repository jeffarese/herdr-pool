//! Windows host primitives. The pool runs locally under the signed-in user.
use crate::error::Result;
use crate::hc::Deadline;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::process::Child;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME},
    Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG},
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{GetSystemTimes, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

pub fn random(bytes: &mut [u8]) -> io::Result<()> {
    // SAFETY: the OS RNG fills this writable slice without retaining it.
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status < 0 {
        return Err(io::Error::other("system random source unavailable"));
    }
    Ok(())
}

pub fn process_gone(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: request only limited query rights and close our own handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_INVALID_PARAMETER;
        }
        CloseHandle(handle);
        false
    }
}

// Anonymous Windows pipes are synchronous. Killing our own dedicated hc
// client breaks a blocked read or write, without relying on PID reuse.
// Dropping the sender disarms the watchdog when the request completes.
pub fn watch(child: &Child, limit: Deadline) -> io::Result<Sender<()>> {
    let process = child.as_handle().try_clone_to_owned()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().spawn(move || loop {
        let left = limit.remaining();
        if left.is_zero() {
            // SAFETY: a duplicate of the hc connect handle, owned until return.
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
            }
            return;
        }
        if !matches!(rx.recv_timeout(left.min(Duration::from_millis(50))), Err(RecvTimeoutError::Timeout)) {
            return;
        }
    })?;
    Ok(tx)
}

fn cpu() -> io::Result<(u64, u64)> {
    let ticks = |v: FILETIME| ((v.dwHighDateTime as u64) << 32) | v.dwLowDateTime as u64;
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: each output points at its own FILETIME.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((ticks(idle), ticks(kernel) + ticks(user)))
}

pub fn host() -> Result<i32> {
    let mut memory = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: initialized structure has the required size field.
    if unsafe { GlobalMemoryStatusEx(&mut memory) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let cpus = std::thread::available_parallelism()?.get();
    let (idle, total) = cpu()?;
    std::thread::sleep(Duration::from_millis(150));
    let (next_idle, next_total) = cpu()?;
    let delta = next_total.saturating_sub(total);
    if delta == 0 {
        fail!("CPU utilization is unavailable");
    }
    let load = cpus as f64 * delta.saturating_sub(next_idle.saturating_sub(idle)) as f64 / delta as f64;
    let free = memory.ullAvailPhys.saturating_mul(100) / memory.ullTotalPhys.max(1);
    println!("{cpus} {load:.2} {free} {} Windows", memory.ullTotalPhys);
    Ok(0)
}
