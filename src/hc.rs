//! A line to herdr-core. `hc connect` carries its JSON-RPC over stdin/stdout,
//! finds the core's socket and starts a core when none runs, so this never
//! needs to know socket paths. Plain mode answers one call at a time, so work
//! that runs side by side opens one line per thread.

use crate::error::{Error, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Env = BTreeMap<String, String>;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

pub const INSTALL_HINT: &str = "install herdr-core: curl -fsSL https://releases.herdr.dev/core/install.sh | sh";

/// Only a local permission error before writing the first request can
/// permit a wrapper to fall back within the original sandbox.
#[derive(Debug, PartialEq, Eq)]
#[cfg(unix)]
pub(crate) enum CheckConnect {
    Blocked,
    Unavailable,
}

pub struct Hc {
    child: Child,
    stdin: Option<Pipe<ChildStdin>>,
    stdout: BufReader<Pipe<ChildStdout>>,
    next: u64,
    per_call: Option<Duration>,
}

/// One budget for a batch of calls, including the transport, with a way for
/// the panel to stop every worker without waiting for a stalled connection.
#[derive(Clone)]
pub struct Deadline {
    until: Instant,
    cancelled: Arc<AtomicBool>,
}

impl Deadline {
    pub fn new(until: Instant) -> Self {
        Self { until, cancelled: Arc::new(AtomicBool::new(false)) }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn remaining(&self) -> Duration {
        if self.cancelled() {
            Duration::ZERO
        } else {
            self.until.saturating_duration_since(Instant::now())
        }
    }

    /// A new time limit for a further step that `cancel` still stops.
    pub fn renewed(&self, limit: Duration) -> Self {
        Self { until: Instant::now() + limit, cancelled: self.cancelled.clone() }
    }

    pub fn capped(&self, limit: Duration) -> Self {
        Self { until: self.until.min(Instant::now() + limit), cancelled: self.cancelled.clone() }
    }
}

// machine.exec's own timeout cannot bound a stuck connect, a full request
// pipe or a partial JSON reply. Check the same deadline on every read/write,
// including while a peer keeps sending fragments without a newline.
struct Pipe<T> {
    inner: T,
    deadline: Option<Deadline>,
}

#[cfg(unix)]
impl<T: AsRawFd> Pipe<T> {
    fn nonblocking(&self) -> io::Result<()> {
        let fd = self.inner.as_raw_fd();
        // SAFETY: this pipe owns the descriptor for the whole call.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn transfer(&mut self, events: libc::c_short, mut op: impl FnMut(&mut T) -> io::Result<usize>) -> io::Result<usize> {
        let Some(deadline) = &self.deadline else { return op(&mut self.inner) };
        loop {
            let left = deadline.remaining();
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match op(&mut self.inner) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                other => return other,
            }
            let mut fd = libc::pollfd { fd: self.inner.as_raw_fd(), events, revents: 0 };
            // SAFETY: one live pollfd. A short maximum also bounds cancellation latency.
            if unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, 50) as i32) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(unix)]
impl Read for Pipe<ChildStdout> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.transfer(libc::POLLIN, |pipe| pipe.read(buf))
    }
}

#[cfg(unix)]
impl Write for Pipe<ChildStdin> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(libc::POLLOUT, |pipe| pipe.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(windows)]
impl Read for Pipe<ChildStdout> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(windows)]
impl Write for Pipe<ChildStdin> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// hc's own error: a stable kind (`not_found`, `conflict`, `unreachable`, ...)
/// with a message and a hint.
#[derive(Debug, Clone)]
pub struct HcError {
    pub kind: String,
    pub message: String,
    pub hint: String,
}

impl HcError {
    /// These are request validation failures, before terminal creation.
    /// A transport error, conflict or missing peer proves no such thing.
    pub(crate) fn rejected(&self) -> bool {
        matches!(self.kind.as_str(), "invalid_params" | "invalid_request" | "usage")
    }
}

impl From<HcError> for Error {
    fn from(e: HcError) -> Error {
        let message = if e.hint.is_empty() { e.message } else { format!("{} ({})", e.message, e.hint) };
        Error::new(crate::transfer::diagnostic(&message))
    }
}

/// The hc program: `HERDR_POOL_HC`, else `herdr-core` (the installer always
/// puts it there; `hc` may be another tool's), else `hc`.
pub fn binary() -> PathBuf {
    if let Some(p) = std::env::var_os("HERDR_POOL_HC").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = on_path("herdr-core") {
        return p;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = Path::new(&home).join(".local/bin/herdr-core");
        if p.is_file() {
            return p;
        }
    }
    on_path("hc").unwrap_or_else(|| PathBuf::from("hc"))
}

pub fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).filter(|d| !cfg!(windows) || d.is_absolute()).map(|d| {
        let p = d.join(name);
        #[cfg(windows)]
        if p.extension().is_none() {
            return p.with_extension("exe");
        }
        p
    }).find(|p| is_executable(p))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// What `machine.exec` saw: exit code and exactly what the program wrote.
pub struct ExecOut {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    /// It wrote more than hc keeps (8 MB): stdout is only the start.
    pub truncated: bool,
}

impl ExecOut {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Why it failed, in a line or a few: the end of stderr, else of stdout.
    pub fn why(&self) -> String {
        if self.timed_out {
            return "timed out".into();
        }
        let err = String::from_utf8_lossy(&self.stderr);
        let text = if err.trim().is_empty() { String::from_utf8_lossy(&self.stdout) } else { err };
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let tail = lines[lines.len().saturating_sub(6)..].join("\n");
        match (tail.is_empty(), self.code) {
            (true, Some(c)) => format!("exit {c}"),
            (true, None) => "killed by a signal".into(),
            (false, _) => crate::transfer::diagnostic(&tail),
        }
    }
}

impl Hc {
    pub fn connect() -> Result<Hc> {
        Self::open(&binary(), None)
    }

    pub fn connect_until(deadline: &Deadline) -> Result<Hc> {
        Self::open(&binary(), Some(deadline.clone()))
    }

    /// For a long-running supervisor, each RPC needs its own bound. A
    /// stalled peer must not hide a parent exit for the install's lifetime.
    pub(crate) fn with_timeout(timeout: Duration) -> Result<Hc> {
        let mut hc = Self::connect_until(&Deadline::new(Instant::now() + timeout))?;
        hc.per_call = Some(timeout);
        Ok(hc)
    }

    pub(crate) fn open(bin: &Path, deadline: Option<Deadline>) -> Result<Hc> {
        Self::open_io(bin, deadline).map_err(|e| Error::new(format!("cannot run {} connect: {e}; {INSTALL_HINT}", bin.display())))
    }

    #[cfg(unix)]
    pub(crate) fn for_check(limit: &Deadline) -> std::result::Result<Hc, CheckConnect> {
        Self::open_io(&binary(), Some(limit.clone())).map_err(|e| match e.raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => CheckConnect::Blocked,
            _ => CheckConnect::Unavailable,
        })
    }

    /// The caller finished admission. Subsequent reads watch an active
    /// command and have individual transport limits.
    #[cfg(unix)]
    pub(crate) fn supervise(&mut self) {
        debug_assert!(self.stdout.get_ref().deadline.is_some());
        self.per_call = Some(Duration::from_secs(3));
    }

    fn open_io(bin: &Path, deadline: Option<Deadline>) -> io::Result<Hc> {
        #[cfg(unix)]
        use std::os::unix::process::CommandExt;
        if deadline.as_ref().is_some_and(|d| d.remaining().is_zero()) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "hc deadline reached"));
        }
        let mut cmd = Command::new(bin);
        // The terminal's Ctrl-C is ours to handle (see signal.rs).
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
        }
        let mut child = cmd.arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // A timed probe never forwards raw diagnostics. Draining stderr
            // after a timeout could itself block on the failed transport.
            .stderr(if deadline.is_some() { Stdio::null() } else { Stdio::piped() })
            .spawn()?;
        let stdin = child.stdin.take().map(|inner| Pipe { inner, deadline: deadline.clone() });
        let stdout = BufReader::new(Pipe { inner: child.stdout.take().expect("piped"), deadline });
        let hc = Hc { child, stdin, stdout, next: 0, per_call: None };
        #[cfg(unix)]
        if hc.stdout.get_ref().deadline.is_some() {
            hc.stdin.as_ref().expect("piped").nonblocking()?;
            hc.stdout.get_ref().nonblocking()?;
        }
        Ok(hc)
    }

    pub fn call(&mut self, method: &str, mut params: Value) -> std::result::Result<Value, HcError> {
        use crate::windows_peer as win;
        if matches!(method, "machine.exec" | "terminal.run" | "file.write") {
            let on = params.get("on").and_then(Value::as_str);
            if win::known(on) {
                win::native(&mut params);
            } else if method == "machine.exec" && params["argv"][0] == "sh" {
                // Older cores do not advertise the OS. Only a definitive
                // pre-spawn error can select Git for Windows. Never replay a
                // terminal launch, timeout, nonzero exit or lost response.
                match self.request(method, &params) {
                    Err(e) if win::missing_shell(&e) && on.is_some() => {
                        win::native(&mut params);
                        let reply = self.request(method, &params)?;
                        win::remember(params["on"].as_str().expect("remote"));
                        return Ok(reply);
                    }
                    result => return result,
                }
            }
        }
        self.request(method, &params)
    }

    fn request(&mut self, method: &str, params: &Value) -> std::result::Result<Value, HcError> {
        if let Some(timeout) = self.per_call {
            let limit = Deadline::new(Instant::now() + timeout);
            if let Some(stdin) = &mut self.stdin {
                stdin.deadline = Some(limit.clone());
            }
            self.stdout.get_mut().deadline = Some(limit);
        }
        #[cfg(windows)]
        let _watch = self.stdout.get_ref().deadline.clone()
            .map(|limit| crate::windows::watch(&self.child, limit)).transpose()
            .map_err(|_| HcError { kind: "unavailable".into(), message: "cannot bound hc connection".into(), hint: String::new() })?;
        self.next += 1;
        let id = self.next;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let sent = match self.stdin.as_mut() {
            Some(stdin) => writeln!(stdin, "{message}").and_then(|()| stdin.flush()),
            None => Err(std::io::Error::other("closed")),
        };
        if sent.is_err() {
            return Err(self.gone());
        }
        let mut line = String::new();
        loop {
            line.clear();
            match self.stdout.read_line(&mut line) {
                Ok(0) | Err(_) => return Err(self.gone()),
                Ok(_) => {}
            }
            let Ok(reply) = serde_json::from_str::<Value>(&line) else { continue };
            if reply["id"].as_u64() != Some(id) {
                continue; // a notification
            }
            if let Some(e) = reply.get("error") {
                return Err(HcError {
                    kind: e["data"]["kind"].as_str().unwrap_or("error").into(),
                    message: e["message"].as_str().unwrap_or("hc failed").into(),
                    hint: e["data"]["hint"].as_str().unwrap_or_default().into(),
                });
            }
            return Ok(reply["result"].clone());
        }
    }

    pub(crate) fn disconnected(&self) -> bool {
        self.stdin.is_none()
    }

    /// A remote error can leave our local connect process healthy. Keep
    /// that session for reconciliation unless the transport itself closed.
    pub(crate) fn reconnect_if_closed(&mut self) -> Result<()> {
        if self.disconnected() {
            *self = match self.per_call {
                Some(timeout) => Self::with_timeout(timeout)?,
                None => Self::connect()?,
            };
        }
        Ok(())
    }

    /// The line closed: say what hc said on its way out.
    fn gone(&mut self) -> HcError {
        self.stdin = None;
        let mut err = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        let err = err.trim();
        HcError {
            kind: "disconnected".into(),
            message: match err.is_empty() {
                true => "hc connect closed the line".into(),
                false => format!("hc: {err}"),
            },
            hint: String::new(),
        }
    }

    /// `machine.exec`: argv as given (no shell), on `on` or here.
    pub fn exec(
        &mut self,
        on: Option<&str>,
        argv: &[String],
        cwd: Option<&str>,
        env: &Env,
        input: Option<&[u8]>,
        timeout: f64,
    ) -> std::result::Result<ExecOut, HcError> {
        let safe = on.map(|_| crate::transfer::remote_env(env));
        let mut p = json!({"argv": argv, "env": safe.as_ref().unwrap_or(env), "timeout": timeout.min(600.0)});
        if let Some(on) = on {
            p["on"] = on.into();
        }
        if let Some(cwd) = cwd {
            p["cwd"] = cwd.into();
        }
        if let Some(input) = input {
            p["input"] = B64.encode(input).into();
        }
        let r = self.call("machine.exec", p)?;
        let decode = |v: &Value| B64.decode(v.as_str().unwrap_or_default()).unwrap_or_default();
        Ok(ExecOut {
            code: r["code"].as_i64().map(|c| c as i32),
            stdout: decode(&r["stdout"]),
            stderr: decode(&r["stderr"]),
            timed_out: r["timed_out"].as_bool().unwrap_or(false),
            truncated: r["truncated"].as_bool().unwrap_or(false),
        })
    }

    /// A POSIX sh script with positional arguments: no quoting to get wrong.
    pub fn sh(
        &mut self,
        on: Option<&str>,
        script: &str,
        args: &[&str],
        env: &Env,
        timeout: f64,
    ) -> std::result::Result<ExecOut, HcError> {
        let mut argv = vec!["sh".to_string(), "-c".into(), script.into(), "herdr-pool".into()];
        argv.extend(args.iter().map(|a| a.to_string()));
        self.exec(on, &argv, None, env, None, timeout)
    }

    pub fn write_file(&mut self, on: Option<&str>, path: &str, data: &[u8]) -> std::result::Result<(), HcError> {
        let mut p = json!({"path": path, "data": B64.encode(data)});
        if let Some(on) = on {
            p["on"] = on.into();
        }
        self.call("file.write", p).map(|_| ())
    }

    pub fn doc_get(&mut self, on: Option<&str>, name: &str) -> std::result::Result<(Value, u64), HcError> {
        let mut p = json!({"name": name});
        if let Some(on) = on {
            p["on"] = on.into();
        }
        let r = self.call("doc.get", p)?;
        // Only a confirmed version zero can describe an absent policy.
        let version = r["version"].as_u64().ok_or_else(|| HcError {
            kind: "invalid_response".into(),
            message: "hc did not return a document version".into(),
            hint: "retry or update herdr-core".into(),
        })?;
        Ok((r["value"].clone(), version))
    }

    pub fn doc_set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> std::result::Result<u64, HcError> {
        let mut p = json!({"name": name, "value": value, "version": version});
        if let Some(on) = on {
            p["on"] = on.into();
        }
        Ok(self.call("doc.set", p)?["version"].as_u64().unwrap_or(0))
    }
}

impl Drop for Hc {
    fn drop(&mut self) {
        self.stdin = None; // EOF ends `hc connect`; the core keeps running
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// This terminal's address on this core, when we run inside an hc terminal of
/// this session (as `hc` itself decides it).
pub fn caller() -> Option<String> {
    std::env::var("HC_TERMINAL_ID").ok().filter(|t| !t.is_empty())
}
