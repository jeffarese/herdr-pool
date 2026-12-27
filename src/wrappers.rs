//! Job-only multicall entry points. The shell still decides which tool
//! wins after login startup. A command reaching us through one of our
//! symlinks either replaces this process with the native tool or uses exec.
mod files;
mod forms;
mod hooks;

use crate::activity::{Entry, Kind, Outcome, Reason, State};
use crate::error::{Error, Result};
use crate::exec::{self, Failure, Invocation};
use crate::{context, hc, signal, transfer};
pub(crate) use files::{command, for_agent, forget, until_exit};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const PREFIX: &str = ".herdr-pool-checks-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    parent: String,
    host: String,
    home: (u64, u64),
    tree: PathBuf,
    tools: BTreeMap<String, PathBuf>,
    #[serde(default)]
    startup: hooks::Startup,
}

fn operation(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_prefix(PREFIX).filter(|id| context::is_id(id))
}

fn native(name: &str, tree: &Path) -> Option<PathBuf> {
    let path = hc::on_path(name)?;
    let real = path.canonicalize().ok()?;
    if !path.is_absolute() || real.starts_with(tree) || !transfer::valid_path(path.to_str()?) {
        return None;
    }
    let file = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: file is a NUL-terminated path, owned until access returns.
    (unsafe { libc::access(file.as_ptr(), libc::X_OK) } == 0).then_some(path)
}

/// Run once at startup, before threads or children. This also runs for a
/// nested pool command (including test), so even its first hc and git
/// calls are made with the original PATH.
pub(crate) fn enter() -> Option<Result<i32>> {
    let start = Instant::now();
    let path = env::var_os("PATH").unwrap_or_default();
    let (dirs, plain): (Vec<_>, Vec<_>) = env::split_paths(&path).partition(|p| operation(p).is_some());
    let startup = hooks::restore();
    let first = env::args_os().next()?;
    let entry = Path::new(&first);
    let name = entry.file_name()?.to_str()?;
    let wrapper = forms::NAMES.contains(&name);
    if !wrapper && env::args_os().skip(1).eq(["doctor", "--checks"]) {
        return Some(hooks::diagnose(dirs.first().map(PathBuf::as_path).or(startup.as_deref())));
    }
    // A shell may reuse a cached link after removing the job directory
    // or selecting another tool. Honor its current search path.
    let selected = wrapper.then(|| hc::on_path(name)).flatten();
    if !dirs.is_empty() {
        env::set_var("PATH", env::join_paths(plain).ok()?);
    }
    if !wrapper {
        return None;
    }
    let explicit = entry.parent().filter(|p| operation(p).is_some());
    let dir = selected.as_deref().and_then(Path::parent)
        .filter(|dir| operation(dir).is_some() && explicit.is_none_or(|p| p == *dir));
    Some(invoke(dir, name, env::args_os().skip(1).collect(), start, startup.as_deref()))
}

fn eligible(dir: &Path, name: &str, argv: &[String], startup: Option<&Path>) -> Option<Scope> {
    if !forms::approved(argv)
        || exec::native_input()
        || hc::caller().is_none()
        || !transfer::valid_path(&env::var("PATH").ok()?)
    {
        return None;
    }
    let scope = files::read(dir)?;
    let cwd = env::current_dir().ok()?.canonicalize().ok()?;
    let relative = cwd.strip_prefix(&scope.tree).ok()?.to_str()?;
    let tool = native(name, &scope.tree)?;
    if scope.home != files::home()?
        || (!relative.is_empty() && (!context::relative_file(relative) || transfer::sensitive(relative)))
        || cwd
            .ancestors()
            .take_while(|p| *p != scope.tree)
            .any(|p| !matches!(p.join(".git").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
        || (tool != *scope.tools.get(name)? && startup != Some(dir))
        || dir.join(name).canonicalize().ok()? != env::current_exe().ok()?.canonicalize().ok()?
    {
        return None;
    }
    Some(scope)
}

fn invoke(dir: Option<&Path>, name: &str, args: Vec<OsString>, start: Instant, startup: Option<&Path>) -> Result<i32> {
    let mut original = Command::new(name);
    original.args(&args);
    // A shell may cache a previous lookup or call a link via a second
    // spelling of its directory. Never parse tool arguments as pool
    // subcommands or exec a link straight back to this binary.
    if let Some(path) = hc::on_path(name).and_then(|p| p.canonicalize().ok()) {
        if env::current_exe().and_then(|p| p.canonicalize()).is_ok_and(|bin| bin == path) {
            return Err(Error { code: 126, msg: format!("cannot resolve the native {name} executable") });
        }
    }
    let Some(dir) = dir else {
        return Err(native_error(original.exec()));
    };
    let Some(argv) = std::iter::once(name.into()).chain(args).map(|a| a.into_string().ok()).collect::<Option<Vec<_>>>()
    else {
        return Err(native_error(original.exec()));
    };
    let Some(scope) = eligible(dir, name, &argv, startup) else {
        return Err(native_error(original.exec()));
    };
    if !scope.startup.preserved()
        || env::vars_os().any(|(key, _)| key != "BASH_ENV" && forms::override_present(name, &key))
    {
        let Ok(id) = context::new_id() else { return Err(native_error(original.exec())) };
        return scope.fallback(&id, original, Reason::Environment).map(exec::exit_code);
    }
    let call = Invocation::configured(start)?;
    let id = call.operation.clone();
    signal::install();
    let result = match call.run(&argv, operation(dir)) {
        Ok(outcome) => outcome,
        Err(Failure::Other(error)) => return Err(error),
        Err(Failure::Discovery) => {
            // Only here do we know both that no check was requested and
            // that these are approved arguments. Keep the symlink name.
            let mut error = exec::discovery_error();
            if let Some(path) = native(name, &scope.tree) {
                let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"));
                let tool = match env::var_os("HOME").and_then(|home| path.strip_prefix(home).ok()) {
                    Some(file) if !file.to_string_lossy().contains(['"', '$', '`', '\\', '!']) => {
                        format!("\"$HOME/{}\"", file.display())
                    }
                    Some(file) => format!("\"$HOME\"/{}", quote(file)),
                    None => quote(&path),
                };
                let args = crate::out::shell_join(&argv[1..]);
                error.msg += &format!("\nWith normal approval, run directly on this computer\n{tool}");
                if !args.is_empty() {
                    error.msg += &format!(" {args}");
                }
            }
            return Err(error);
        }
        // Only a permission failure creating the first hc process gets
        // here. No shell, hc, new terminal, environment or broader grants.
        Err(Failure::SandboxBlocked) => scope.fallback(&id, original, Reason::SandboxBlocked)?,
    };
    Ok(exec::exit_code(result))
}

fn native_error(error: std::io::Error) -> Error {
    Error { code: if error.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }, msg: error.to_string() }
}

impl Scope {
    fn fallback(&self, id: &str, mut command: Command, reason: Reason) -> Result<Outcome> {
        if signal::stopped() {
            return Ok(Outcome::Cancelled);
        }
        signal::guard();
        let entry = |state| {
            Entry::for_ids(&self.parent, id, &self.host, Kind::Fallback, state)
                .on(&self.host)
                .because(reason)
        };
        let mut child = command.spawn().map_err(native_error)?;
        let _ = entry(State::Running).record_fallback(&self.tree);
        let status = child.wait()?;
        let outcome = status.signal().map(Outcome::Signal).unwrap_or_else(|| Outcome::Exit(status.code().unwrap_or(1)));
        let _ = entry(State::Finished).outcome(outcome).record_fallback(&self.tree);
        Ok(outcome)
    }
}
