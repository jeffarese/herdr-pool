//! `hp go PROGRAM ...`: the agent you start at your terminal runs where the
//! pool has room, as if it ran here. It works in a tree holding your work tree
//! as it is, shows in this terminal (in Herdr, the agent's own terminal in
//! this very pane), knows what your sessions learned about the project, and
//! when it ends its work lands in your work tree and what it learned comes
//! back. Exit code 3, quickly and silently, means: start it here, natively.

use crate::args;
use crate::config;
use crate::error::Result;
use crate::git::Repo;
use crate::hc::{self, Hc};
use crate::jobs;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Start it here instead: your shell runs the program itself.
pub const HERE: i32 = 3;

pub const HELP: &str = "hp go [--on M] [--why] -- PROGRAM [ARGS...]

For your shell: an interactive claude, agp or codex starts where the pool
has room. It works in a tree holding your work tree as it is now and shows
in this terminal through hc attach (ctrl+\\ detaches; it keeps running);
in Herdr, the pane also shows the agent's own terminal. With Claude Code it
knows what your sessions learned about the project. When it
ends, its commits and changes land in your work tree as if it had worked
here, or stay on branch pool/<job> where yours changed in the way, and
what it learned joins the project's memory.

It exits 3 at once, saying nothing, when the program should start here:
not at a terminal, inside an agent, outside a Git repository, a print,
resume, continue, help, version or other subcommand run, local files named
in its options, go = false in the config, or this machine has most room.

  --on M   on this machine (local: start here)
  --why    say why it starts here

  # ~/.zshrc: claude starts in the pool when that's better (same for codex, agp)
  claude() { hp go -- claude \"$@\"; local s=$?; [ $s = 3 ] || return $s; command claude \"$@\"; }";

pub fn go(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["why"], &["on"], true)?;
    if a.rest.is_empty() {
        println!("{HELP}");
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let here = |why: &str| {
        if a.flag("why") {
            eprintln!("hp go: here: {why}");
        }
        Ok(HERE)
    };
    // SAFETY: isatty only reads the descriptor's state.
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if let Some(why) = stays(&a.rest, |k| std::env::var(k).ok().filter(|v| !v.is_empty()), tty) {
        return here(why);
    }
    // Never a reason your agent doesn't start.
    let Ok(cfg) = config::load() else { return here("the config doesn't load") };
    let Some(repo) = std::env::current_dir().ok().and_then(|d| Repo::find(&d)) else {
        return here("outside a Git repository");
    };
    if !cfg.repo(&repo.names, &repo.root).go.unwrap_or(cfg.defaults.go) {
        return here("go = false in the config");
    }
    if a.value("on").is_some_and(|m| m == crate::pool::LOCAL) {
        return here("--on local");
    }
    let mut run = vec!["--raw".to_string()];
    if let Some(on) = a.value("on") {
        run.extend(["--on".into(), on.into()]);
    }
    run.push("--".into());
    run.extend(a.rest.iter().cloned());
    let parsed = args::parse(&run, &jobs::RUN_FLAGS, &jobs::RUN_OPTIONS, true)?;
    let started = match jobs::start(&parsed, true) {
        Ok(Some(mut s)) if !s.is_empty() => s.remove(0),
        Ok(_) => return here("this machine has the most room"),
        Err(e) => {
            eprintln!("hp go: {}; starting it here", e.msg.lines().next().unwrap_or("the pool didn't answer"));
            return Ok(HERE);
        }
    };
    println!(
        "{} runs on {}. Back here when it ends; ctrl+\\ leaves it running.",
        started.job, started.machine
    );
    // hc attach brings it here at once, in Herdr too, where the pane also shows the
    // agent's own terminal once the window knows it. Whichever of the two Herdr gives
    // the keys to, they reach the agent, and Ctrl+C is only a key for it.
    let viewer = in_herdr().then(|| Viewer::start(started.address.clone()));
    let _ = Command::new(hc::binary()).args(["attach", &started.address]).status();
    // What is left of the agent's last screen below the cursor would mix with
    // the lines that follow.
    print!("\x1b[J");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    swallow_replies(|| {
        if let Some(v) = viewer {
            v.stop();
        }
    });
    let Some(code) = settled(&started.address) else {
        println!(
            "{} keeps running on {}: hc attach {} to go back, hp pull {} --apply when it's done",
            started.job, started.machine, started.address, started.job
        );
        return Ok(0);
    };
    if let Err(e) = jobs::land(&started.job) {
        eprintln!("hp go: {}", e.msg);
    }
    // 3 is ours, and only its low byte reaches the shell.
    Ok(if code & 0xff == HERE { 1 } else { code })
}

/// Why this program, with these words, starts here; None: try the pool.
pub fn stays(program: &[String], env: impl Fn(&str) -> Option<String>, tty: bool) -> Option<&'static str> {
    if !tty {
        return Some("not at a terminal");
    }
    if env("HERDR_POOL_GO").is_some_and(|v| matches!(v.as_str(), "0" | "off" | "no" | "false")) {
        return Some("HERDR_POOL_GO is off");
    }
    if ["CLAUDECODE", "CODEX_SANDBOX", "CODEX_THREAD_ID", "HERDR_POOL_SHELL_DIR"].iter().any(|k| env(k).is_some()) {
        return Some("inside an agent");
    }
    let tool = crate::readiness::basename(&program[0]);
    let words = &program[1..];
    match tool {
        "claude" => claude(words, &[]),
        "agp" => match first_word(words, AGP_VALUES) {
            Some(i) if words[i] == "codex" => codex(&words[i + 1..]),
            Some(i) if AGP_COMMANDS.contains(&words[i].as_str()) => Some("a subcommand"),
            _ => claude(words, AGP_VALUES),
        },
        "codex" => codex(words),
        _ => Some("not claude, agp or codex"),
    }
}

const CLAUDE_HERE: &[&str] = &[
    "-p", "--print", "-c", "--continue", "-r", "--resume", "-v", "--version", "-h", "--help", "--from-pr", "--teleport",
    "--remote", "--output-format", "--input-format", "--fork-session",
];
const CLAUDE_VALUES: &[&str] = &[
    "--model", "--permission-mode", "--append-system-prompt", "--system-prompt", "--allowedTools", "--allowed-tools",
    "--disallowedTools", "--disallowed-tools", "--agent", "--agents", "--session-id", "--fallback-model", "--betas",
    "--max-turns", "--tools", "--effort", "--setting-sources", "--name", "-n",
];
/// Options naming a file or folder of this computer.
const CLAUDE_FILES: &[&str] = &["--add-dir", "--mcp-config", "--settings", "--plugin-dir", "--debug-file", "--system-prompt-file", "--append-system-prompt-file"];
const CLAUDE_COMMANDS: &[&str] = &[
    "mcp", "config", "auth", "doctor", "update", "upgrade", "install", "setup-token", "plugin", "plugins",
    "migrate-installer", "agents", "login", "logout", "remote-control", "ide", "api-key",
];
const AGP_VALUES: &[&str] = &["--as", "--policy", "--dock"];
const AGP_COMMANDS: &[&str] = &[
    "status", "resets", "reset", "pick", "learn", "settings", "dashboard", "herdr", "dock", "skill", "setup", "add",
    "exec", "login", "accounts", "rm", "remove", "help", "version",
];
const CODEX_HERE: &[&str] = &["-V", "--version", "-h", "--help"];
const CODEX_VALUES: &[&str] = &["-c", "--config", "-m", "--model", "-p", "--profile", "-s", "--sandbox", "-a", "--ask-for-approval", "--local-provider", "--enable", "--disable"];
const CODEX_FILES: &[&str] = &["-i", "--image", "-C", "--cd", "--add-dir"];
const CODEX_COMMANDS: &[&str] = &[
    "agents", "exec", "e", "review", "login", "logout", "mcp", "mcp-server", "plugin", "app-server", "remote-control",
    "completion", "update", "doctor", "sandbox", "debug", "resume", "queue", "archive", "delete", "migrate-rollouts",
    "migrate-nfs-db", "unarchive", "fork", "exec-server", "features", "help", "apply", "a", "cloud", "proto",
];

fn named(word: &str, list: &[&str]) -> bool {
    list.iter().any(|o| word == *o || (o.starts_with("--") && word.strip_prefix(o).is_some_and(|r| r.starts_with('='))))
}

/// The first word that isn't an option or an option's value.
fn first_word(words: &[String], values: &[&str]) -> Option<usize> {
    let mut skip = false;
    for (i, w) in words.iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        if w == "--" {
            return (i + 1 < words.len()).then_some(i + 1);
        }
        if w.starts_with('-') {
            skip = values.contains(&w.as_str());
            continue;
        }
        return Some(i);
    }
    None
}

fn claude(words: &[String], more: &[&str]) -> Option<&'static str> {
    if words.iter().any(|w| named(w, CLAUDE_HERE)) {
        return Some("a print, resume, continue, help or version run");
    }
    if words.iter().any(|w| named(w, CLAUDE_FILES)) {
        return Some("its options name files of this computer");
    }
    let values: Vec<&str> = CLAUDE_VALUES.iter().chain(more).copied().collect();
    match first_word(words, &values) {
        Some(i) if CLAUDE_COMMANDS.contains(&words[i].as_str()) => Some("a subcommand"),
        _ => None,
    }
}

fn codex(words: &[String]) -> Option<&'static str> {
    if words.iter().any(|w| named(w, CODEX_HERE)) {
        return Some("a help or version run");
    }
    if words.iter().any(|w| named(w, CODEX_FILES)) {
        return Some("its options name files of this computer");
    }
    match first_word(words, CODEX_VALUES) {
        Some(i) if CODEX_COMMANDS.contains(&words[i].as_str()) => Some("a subcommand"),
        _ => None,
    }
}

/// f's answer, unless it takes more than secs: a stuck window doesn't hold us.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> Option<T> + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || drop(tx.send(f())));
    rx.recv_timeout(Duration::from_secs(secs)).ok().flatten()
}

/// What the Herdr app's window holds, when it runs.
fn herdr_ls() -> Option<Value> {
    let app = hc::on_path("herdr-app")?;
    within(5, move || {
        let out = Command::new(app).arg("ls").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    })
}

/// Whether this terminal may be in a Herdr pane.
fn in_herdr() -> bool {
    std::env::var("HC_TERMINAL_ID").is_ok_and(|t| !t.is_empty()) && hc::on_path("herdr-app").is_some()
}

/// The Herdr pane this terminal is in, when the Herdr app shows it.
fn herdr_pane() -> Option<String> {
    let me = std::env::var("HC_TERMINAL_ID").ok().filter(|t| !t.is_empty())?;
    pane_of(&herdr_ls()?, &me)
}

/// The terminals of this computer's spaces.
fn here(ls: &Value) -> impl Iterator<Item = &Value> + '_ {
    ls["spaces"].as_array().into_iter().flatten().filter(|s| s["machine"].is_null()).flat_map(|s| s["tabs"].as_array().into_iter().flatten()).flat_map(|t| t["terminals"].as_array().into_iter().flatten())
}

fn pane_of(ls: &Value, terminal: &str) -> Option<String> {
    here(ls).find(|x| x["terminal"] == terminal)?["pane"].as_str().map(String::from)
}

/// Whether the window lists the terminal at address: one of its own, or a sub-agent.
fn knows(ls: &Value, address: &str) -> bool {
    here(ls).any(|x| x["terminal"] == address || x["sub_agents"].as_array().is_some_and(|a| a.iter().any(|s| s == address)))
}

/// Shows the agent's terminal in this Herdr pane, beside hc attach. Herdr answers ok
/// to terminal.show for a terminal its window doesn't know, and shows nothing; it
/// learns of a remote one a moment after it starts. So it waits for that, up to 15 s.
struct Viewer {
    done: Arc<AtomicBool>,
    shown: Arc<Mutex<Option<String>>>,
}

impl Viewer {
    fn start(address: String) -> Viewer {
        let done = Arc::new(AtomicBool::new(false));
        let shown = Arc::new(Mutex::new(None));
        let (d, s) = (done.clone(), shown.clone());
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(15);
            let Some(pane) = herdr_pane() else { return };
            while Instant::now() < end && !d.load(Ordering::SeqCst) {
                if herdr_ls().is_some_and(|ls| knows(&ls, &address)) {
                    // Under the lock, so stop() sees it; noted first, so that a show
                    // that took too long is undone all the same.
                    let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
                    if !d.load(Ordering::SeqCst) {
                        *s = Some(pane.clone());
                        show(&pane, Some(&address));
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        Viewer { done, shown }
    }

    /// The pane shows its own terminal again.
    fn stop(self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(pane) = self.shown.lock().unwrap_or_else(|e| e.into_inner()).take() {
            show(&pane, None);
        }
    }
}

/// Shows a terminal in the pane in place of its own; None: its own again.
fn show(pane: &str, terminal: Option<&str>) -> bool {
    let Some(app) = hc::on_path("herdr-app") else { return false };
    let mut args = json!({"pane": pane});
    if let Some(t) = terminal {
        args["terminal"] = t.into();
    }
    let Ok(mut child) = Command::new(app)
        .args(["do", "terminal.show", &args.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // A stuck window: stop asking rather than have it act later.
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// When hc attach lets go of the terminal, replies to what the agent asked it
/// (colours, device attributes) can still come in: they would show at the prompt,
/// or reach the next program as if typed. Swallow them, doing meanwhile what
/// has to happen: with ISIG off, a Ctrl+C held a bit long is swallowed too.
#[cfg(unix)]
fn swallow_replies(meanwhile: impl FnOnce()) {
    let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills term when it returns 0; the rest only reads it.
    let saved = unsafe {
        if libc::tcgetattr(0, term.as_mut_ptr()) != 0 {
            return meanwhile();
        }
        term.assume_init()
    };
    let mut quiet = saved;
    quiet.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
    // SAFETY: plain termios calls on stdin with values tcgetattr gave.
    unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
    let start = Instant::now();
    meanwhile();
    std::thread::sleep(Duration::from_millis(200).saturating_sub(start.elapsed()));
    unsafe {
        libc::tcflush(0, libc::TCIFLUSH);
        libc::tcsetattr(0, libc::TCSANOW, &saved);
    }
}

#[cfg(not(unix))]
fn swallow_replies(meanwhile: impl FnOnce()) {
    meanwhile();
}

fn state(address: &str) -> Option<Value> {
    let mut hc = Hc::connect().ok()?;
    let r = hc.call("terminal.get", json!({"terminal": address})).ok()?;
    Some(r.get("terminal").cloned().unwrap_or(r))
}

/// After hc attach: the program's exit code once it has ended. None while it runs
/// on (a detach, or attach lost its line), and when hc can't say within a minute:
/// nothing waits blind for an agent that waits for you.
fn settled(address: &str) -> Option<i32> {
    let mut live = 0;
    for _ in 0..240 {
        match state(address) {
            // An exit can take a moment to show.
            Some(t) if t["state"] == "live" => {
                live += 1;
                if live == 8 {
                    return None;
                }
            }
            Some(t) => return Some(t["exit_code"].as_i64().map(|c| c as i32).unwrap_or(1)),
            // hc restarting, or the network.
            None => live = 0,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

#[cfg(test)]
mod tests;
