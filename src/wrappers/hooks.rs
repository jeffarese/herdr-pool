//! The agent host installs shell startup files privately. Only two
//! capability bits return to the caller. The shell reads its own profiles.
use super::{files, forms, operation};
use crate::error::{Error, Result};
use crate::hc::{self, Env};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const BASH: &str = ".bash_env";
pub(super) const NAMES: &[&str] = &[BASH, ".zshenv", ".zprofile", ".zshrc", ".zlogin"];
const MARK: &str = "HERDR_POOL_SHELL_DIR";

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Startup {
    bash: Setting,
    zsh: Setting,
}

#[derive(Default, Deserialize, Serialize)]
enum Setting {
    #[default]
    Skip,
    Unset,
    Path(String),
}

// Bash expands BASH_ENV as shell text. Do not evaluate user expressions,
// or put a path with shell expansions in the startup environment.
fn literal(p: &str) -> bool {
    crate::transfer::valid_path(p) && !p.contains([':', '\'', '$', '`', '\\'])
}

impl Setting {
    fn capture(name: &str, tree: &Path) -> Self {
        match env::var(name) {
            Err(env::VarError::NotPresent) => Self::Unset,
            Ok(s) if literal(&s) && Path::new(&s).canonicalize().is_ok_and(|p| {
                !p.starts_with(tree) && if name == "BASH_ENV" { p.is_file() } else { p.is_dir() }
            }) => Self::Path(s),
            _ => Self::Skip,
        }
    }

    fn restore(&self, name: &str) {
        match self {
            Self::Skip => {}
            Self::Unset => env::remove_var(name),
            Self::Path(path) if literal(path) => env::set_var(name, path),
            Self::Path(_) => env::remove_var(name),
        }
    }

    fn script(&self, name: &str) -> String {
        match self {
            Self::Path(s) => format!("export {name}='{s}'\n"),
            Self::Unset => format!("unset {name}\n"),
            Self::Skip => String::new(),
        }
    }
}

impl Startup {
    pub fn capture(dir: &Path, tree: &Path) -> Self {
        if !dir.to_str().is_some_and(literal) {
            return Self::default();
        }
        Self { bash: Setting::capture("BASH_ENV", tree), zsh: Setting::capture("ZDOTDIR", tree) }
    }

    pub fn flags(&self) -> [bool; 2] {
        [!matches!(self.bash, Setting::Skip), !matches!(self.zsh, Setting::Skip)]
    }

    pub fn install(&self, dir: &Path) -> Result<()> {
        let path = dir.to_str().ok_or("invalid job path")?;
        let write = |name: &str, text: &str| -> Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(name))?;
            f.write_all(text.as_bytes())?;
            Ok(())
        };
        // Reorder only a retained directory. The shell still resolves its
        // aliases and functions before looking up an executable.
        let finish = format!(r#"export {MARK}='{path}'
case ":${{PATH-}}:" in
  ':{path}:'*) ;;
  *':{path}:'*':') export PATH='{path}':"${{PATH%%':{path}:'*}}":"${{PATH#*':{path}:'}}" ;;
  *':{path}:') export PATH='{path}':"${{PATH%':{path}'}}" ;;
esac
"#);
        let bash = self.bash.script("BASH_ENV");
        let zsh = self.zsh.script("ZDOTDIR");
        if !bash.is_empty() {
            let mut text = bash.clone();
            if !zsh.is_empty() {
                text += &format!("if [[ ${{ZDOTDIR-}} == '{path}' ]]; then\n{zsh}fi\n");
            }
            if let Setting::Path(file) = &self.bash {
                text += &format!("if [[ -f '{file}' && -r '{file}' ]]; then builtin source '{file}'; fi\n");
            }
            write(BASH, &(text + &finish))?;
        }
        if zsh.is_empty() {
            return Ok(());
        }
        // Let zsh choose the startup stages and run system files itself.
        // Each user file sees the original ZDOTDIR. If it changes that
        // setting or disables later startup, leave the shell in control.
        let unchanged = match &self.zsh {
            Setting::Path(p) => format!("${{ZDOTDIR-}} == '{p}'"),
            _ => "-z ${ZDOTDIR+x}".into(),
        };
        for (name, more) in [
            (".zshenv", "(-o login || -o interactive)"),
            (".zprofile", "-o login"),
            (".zshrc", "-o login"),
            (".zlogin", ""),
        ] {
            let mut text = zsh.clone();
            if name == ".zshenv" && !bash.is_empty() {
                text += &format!("if [[ ${{BASH_ENV-}} == '{path}/{BASH}' ]]; then\n{bash}fi\n");
            }
            let file = format!("\"${{ZDOTDIR-$HOME}}/{name}\"");
            text += &format!("if [[ -f {file} && -r {file} ]]; then builtin source {file}; fi\n");
            if !more.is_empty() {
                text += &format!("if [[ -o rcs && {unchanged} && {more} ]]; then\n  export ZDOTDIR='{path}'\n  return 0\nfi\n");
            }
            text += &format!("if [[ {unchanged} ]]; then\n{finish}fi\n");
            write(name, &text)?;
        }
        Ok(())
    }

    pub fn preserved(&self) -> bool {
        let matches = |setting: &Setting, name: &str| match setting {
            Setting::Skip => false,
            Setting::Unset => env::var_os(name).is_none(),
            Setting::Path(s) => env::var_os(name).as_deref() == Some(s.as_ref()),
        };
        matches(&self.bash, "BASH_ENV") && matches(&self.zsh, "ZDOTDIR")
    }
}

pub(super) fn export(env: &mut Env, dir: &str, [bash, zsh]: [bool; 2]) {
    if bash {
        env.insert("BASH_ENV".into(), format!("{dir}/{BASH}"));
    }
    if zsh {
        env.insert("ZDOTDIR".into(), dir.into());
    }
}

/// Direct launches and nested pool calls need the host's original values
/// even if neither startup file ran. Leave unrelated settings alone.
pub(super) fn restore() -> Option<PathBuf> {
    let sourced = env::var_os(MARK).map(PathBuf::from).filter(|p| operation(p).is_some());
    if sourced.is_some() {
        env::remove_var(MARK);
    }
    let bash = env::var_os("BASH_ENV").map(PathBuf::from);
    let zsh = env::var_os("ZDOTDIR").map(PathBuf::from);
    let hooks = bash.as_ref().and_then(|p| p.parent()).into_iter().chain(zsh.as_deref());
    for dir in hooks.filter(|dir| operation(dir).is_some()) {
        let Some(scope) = files::read(dir) else { continue };
        if bash.as_deref() == Some(&dir.join(BASH)) {
            scope.startup.bash.restore("BASH_ENV");
        }
        if zsh.as_deref() == Some(dir) {
            scope.startup.zsh.restore("ZDOTDIR");
        }
    }
    sourced
}

pub(super) fn diagnose(dir: Option<&Path>) -> Result<i32> {
    let Some((dir, scope)) = dir.and_then(|d| files::read(d).map(|s| (d, s))) else {
        return Err(Error::new("No active job wrappers in this shell. Ordinary commands stay local."));
    };
    println!("Job PATH. Aliases, functions and explicit paths can still run locally.");
    let path = env::var_os("PATH").unwrap_or_default();
    let retained = env::split_paths(&path).any(|p| p == dir);
    let preserved = scope.startup.preserved();
    for name in scope.tools.keys().filter(|n| forms::NAMES.contains(&n.as_str())) {
        let why = match hc::on_path(name) {
            _ if !retained => "local. The shell removed the job directory from PATH",
            Some(p) if p == dir.join(name) && !preserved => "local. Custom shell startup settings",
            Some(p) if p == dir.join(name) => "job wrapper first",
            Some(_) => "local. The shell finds another executable first",
            None => "unavailable on this PATH",
        };
        println!("  {name:<6} {why}");
    }
    Ok(0)
}
