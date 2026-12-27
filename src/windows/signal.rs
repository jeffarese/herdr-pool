//! Console interrupt handling. Crossterm controls raw mode on Windows.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};

static STOPS: AtomicUsize = AtomicUsize::new(0);
static HIDDEN: AtomicBool = AtomicBool::new(false);
static RAW: AtomicBool = AtomicBool::new(false);
static DRAIN: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn control(event: u32) -> i32 {
    if DRAIN.load(Ordering::SeqCst) && matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        STOPS.fetch_add(1, Ordering::SeqCst);
        return 1;
    }
    if RAW.load(Ordering::SeqCst) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    if HIDDEN.load(Ordering::SeqCst) {
        let _ = crossterm::execute!(std::io::stderr(), crossterm::cursor::Show);
    }
    0
}

pub fn guard() {
    // SAFETY: the callback has static lifetime and the console ABI.
    unsafe {
        SetConsoleCtrlHandler(Some(control), 1);
    }
}
pub fn install() {
    DRAIN.store(true, Ordering::SeqCst);
}
pub fn raw(on: bool) {
    RAW.store(on, Ordering::SeqCst);
}
pub fn cursor_hidden(hidden: bool) {
    HIDDEN.store(hidden, Ordering::SeqCst);
}
pub fn stopped() -> bool {
    times() > 0
}
pub fn times() -> usize {
    STOPS.load(Ordering::SeqCst)
}
