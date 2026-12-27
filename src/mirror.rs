//! Your own agent files on every agent host: `mirror` in the config lists
//! files and folders under your home folder (instructions, skills), and the
//! same paths on a host follow them before an agent starts there. This
//! computer's copy wins. What it replaces there is kept in
//! `~/.local/state/herdr-pool/mirror-saved`, except the pool's own last copy.
//! A host that links one of them elsewhere (its own dotfiles) keeps its link.
//!
//! With AGP nothing else is needed: it links these files into its accounts.

use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::Machine;
use crate::{out, transfer};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const APPLY: &str = concat!(include_str!("readiness/python.sh"), r#"
hp_find_python || exit 127
exec "$hp_python" -I -S -c "$1" 2>/dev/null"#);
const SCRIPT: &str = include_str!("mirror.py");
const MAX: usize = 4 << 20;

struct File {
    path: String,
    data: Vec<u8>,
    exec: bool,
}

/// Logins stay on the computer they were made on, whatever the list says.
fn login(path: &str) -> bool {
    path.split('/').any(|part| {
        matches!(
            part,
            ".claude.json" | ".credentials.json" | "auth.json" | ".netrc" | ".ssh" | ".gnupg" | ".aws" | ".npmrc" | ".pypirc"
        ) || part == ".env" || part.starts_with(".env.")
    })
}

/// The listed files, folders read through, by path under `home`.
fn collect(home: &Path, list: &[String]) -> Result<Vec<File>> {
    let mut files: Vec<File> = Vec::new();
    let mut size = 0;
    for entry in list {
        let bad = || Error::new(format!("mirror: {entry:?} must be a path like ~/.claude/CLAUDE.md"));
        let rel = entry.strip_prefix("~/").map(|r| r.trim_end_matches('/')).ok_or_else(bad)?;
        if rel.split('/').any(|p| matches!(p, "" | "." | "..")) {
            return Err(bad());
        }
        let mut todo: Vec<(String, PathBuf, usize)> = vec![(rel.into(), home.join(rel), 0)];
        while let Some((rel, path, depth)) = todo.pop() {
            if login(&rel) {
                fail!("mirror: {rel} holds a login, which stays on its computer");
            }
            let meta = std::fs::metadata(&path).map_err(|e| Error::new(format!("mirror: ~/{rel}: {e}")))?;
            if meta.is_dir() {
                if depth > 16 {
                    fail!("mirror: ~/{rel} is too deep");
                }
                for e in std::fs::read_dir(&path)?.flatten() {
                    let name = e.file_name().into_string().map_err(|_| Error::new(format!("mirror: a name in ~/{rel} isn't UTF-8")))?;
                    // A link to nothing inside a folder is not worth a failed launch.
                    if !matches!(name.as_str(), ".git" | ".DS_Store" | "__pycache__" | "node_modules") && e.path().exists() {
                        todo.push((format!("{rel}/{name}"), e.path(), depth + 1));
                    }
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            size += meta.len() as usize;
            if size > MAX {
                fail!("mirror: more than {} in total", out::bytes(MAX as u64));
            }
            let data = std::fs::read(&path).map_err(|e| Error::new(format!("mirror: ~/{rel}: {e}")))?;
            if transfer::holds_key(&String::from_utf8_lossy(&data)) {
                fail!("mirror: ~/{rel} seems to hold a key or token");
            }
            files.push(File { path: rel, data, exec: executable(&meta) });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    Ok(files)
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Brings `m` up to date. None when there is nothing to do there: this
/// computer, a Windows host (not yet), or no list now nor the last time.
/// Otherwise what changed.
pub fn sync(hc: &mut Hc, m: &Machine, cfg: &Config, me: &str, env: &Env) -> Result<Option<String>> {
    let list = &cfg.defaults.mirror;
    let before = crate::state::load().machines.get(&m.id).is_some_and(|k| k.mirrored);
    if m.on.is_none() || (list.is_empty() && !before) || crate::windows_peer::known(m.on.as_deref()) {
        return Ok(None);
    }
    let files: Vec<Value> = collect(&config::home(), list)?
        .iter()
        .map(|f| json!({"path": f.path, "data": B64.encode(&f.data), "exec": f.exec}))
        .collect();
    let request = json!({"who": me, "files": files}).to_string();
    let argv = ["sh", "-c", APPLY, "herdr-pool", SCRIPT].map(String::from);
    let out = hc
        .exec(m.on.as_deref(), &argv, None, env, Some(request.as_bytes()), 60.0)
        .map_err(|_| Error::new("mirror: couldn't reach the host"))?;
    if out.code == Some(127) {
        fail!("mirror: the host needs Python 3");
    }
    let count: Value = serde_json::from_slice(&out.stdout).ok().filter(|_| out.ok() && !out.truncated)
        .ok_or("mirror: couldn't update the files on the host")?;
    let (id, any) = (m.id.clone(), !list.is_empty());
    if before != any {
        crate::state::update(|st| st.machines.entry(id).or_default().mirrored = any);
    }
    Ok(Some(summary(&count)))
}

fn summary(count: &Value) -> String {
    let words = [("wrote", "updated"), ("removed", "removed"), ("saved", "older kept aside"), ("linked", "linked there, left alone")];
    let parts: Vec<_> = words
        .iter()
        .filter_map(|(key, word)| count[key].as_u64().filter(|n| *n > 0).map(|n| format!("{n} {word}")))
        .collect();
    match parts.is_empty() {
        true => "your agent files are current".into(),
        false => format!("your agent files: {}", parts.join(", ")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::process::{Command, Stdio};

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("herdr-mirror-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(fs::canonicalize(dir).unwrap())
        }
        fn put(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn get(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.0.join(path)).ok()
        }
        fn saved(&self) -> usize {
            let count = |d: PathBuf| fs::read_dir(d).map(|d| d.count()).unwrap_or(0);
            let base = self.0.join(".local/state/herdr-pool/mirror-saved");
            fs::read_dir(&base).map(|d| d.flatten().map(|e| count(e.path())).sum()).unwrap_or(0)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// None on a computer without Python 3.
    fn apply(host: &Dir, who: &str, files: &[(&str, &str)]) -> Option<Value> {
        let files: Vec<_> = files.iter().map(|(p, t)| json!({"path": p, "data": B64.encode(t), "exec": false})).collect();
        let mut child = Command::new("sh")
            .args(["-c", APPLY, "herdr-pool", SCRIPT])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &host.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(json!({"who": who, "files": files}).to_string().as_bytes());
        let out = child.wait_with_output().unwrap();
        assert!(out.stderr.is_empty());
        if out.status.code() == Some(127) {
            return None;
        }
        Some(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    }

    fn counts(wrote: u64, saved: u64, linked: u64, removed: u64) -> Option<Value> {
        Some(json!({"wrote": wrote, "saved": saved, "linked": linked, "removed": removed}))
    }

    const RULES: &str = ".claude/CLAUDE.md";

    #[test]
    fn a_host_follows_the_source_and_loses_nothing() {
        let host = Dir::new("follow");
        // A link to a path of another computer, as a copied setup leaves it.
        fs::create_dir(host.0.join(".claude")).unwrap();
        symlink("/Users/nobody/dotfiles/CLAUDE.md", host.0.join(RULES)).unwrap();
        if apply(&host, "a", &[(RULES, "one")]).is_none() {
            return;
        }
        assert_eq!(host.get(RULES).as_deref(), Some("one"), "a dead link gives way");
        assert_eq!(host.saved(), 1);
        assert_eq!(apply(&host, "a", &[(RULES, "one")]), counts(0, 0, 0, 0));
        assert_eq!(apply(&host, "a", &[(RULES, "two")]), counts(1, 0, 0, 0), "our own last copy isn't kept");
        host.put(RULES, "edited there");
        assert_eq!(apply(&host, "a", &[(RULES, "two")]), counts(1, 1, 0, 0));
        assert_eq!(host.get(RULES).as_deref(), Some("two"));
    }

    #[test]
    fn a_host_with_its_own_dotfiles_keeps_them() {
        let host = Dir::new("links");
        host.put("dotfiles/CLAUDE.md", "its own");
        host.put("dotfiles/skills/x/SKILL.md", "its own");
        fs::create_dir(host.0.join(".claude")).unwrap();
        symlink(host.0.join("dotfiles/CLAUDE.md"), host.0.join(RULES)).unwrap();
        symlink(host.0.join("dotfiles/skills"), host.0.join(".claude/skills")).unwrap();
        let Some(done) = apply(&host, "a", &[(RULES, "new"), (".claude/skills/x/SKILL.md", "new")]) else { return };
        assert_eq!(Some(done), counts(0, 0, 2, 0));
        assert_eq!(host.get("dotfiles/CLAUDE.md").as_deref(), Some("its own"));
        assert_eq!(host.get("dotfiles/skills/x/SKILL.md").as_deref(), Some("its own"));
    }

    #[test]
    fn what_leaves_the_list_leaves_the_host() {
        let host = Dir::new("remove");
        host.put(".claude/skills/own/SKILL.md", "not from here");
        let (skill, extra) = (".claude/skills/x/SKILL.md", ".claude/skills/x/lib/run.sh");
        if apply(&host, "a", &[(RULES, "r"), (skill, "s"), (extra, "e")]).is_none() {
            return;
        }
        assert_eq!(apply(&host, "b", &[(RULES, "r")]), counts(0, 0, 0, 0));
        assert_eq!(apply(&host, "a", &[(skill, "s")]), counts(0, 0, 0, 1), "the other computer still lists the rules");
        assert!(host.get(RULES).is_some() && !host.0.join(".claude/skills/x/lib").exists());
        host.put(RULES, "edited there");
        assert_eq!(apply(&host, "a", &[]), counts(0, 0, 0, 1));
        assert_eq!(apply(&host, "b", &[]), counts(0, 0, 0, 0), "an edited file stays");
        assert!(!host.0.join(".claude/skills/x").exists() && host.get(".claude/skills/own/SKILL.md").is_some());
        assert_eq!(apply(&host, "a", &[("../out", "x")]), Some(Value::Null));
    }

    #[test]
    fn a_host_keeps_what_was_the_same_before_the_list() {
        let host = Dir::new("same");
        host.put(RULES, "r");
        if apply(&host, "a", &[(RULES, "r")]).is_none() {
            return;
        }
        assert_eq!(apply(&host, "a", &[]), counts(0, 0, 0, 0));
        assert_eq!(host.get(RULES).as_deref(), Some("r"));
    }

    #[test]
    fn files_and_folders_can_trade_places() {
        use std::os::unix::fs::PermissionsExt;
        let host = Dir::new("trade");
        let (file, inside) = (".claude/skills/x/lib", ".claude/skills/x/lib/__init__.py");
        if apply(&host, "a", &[(file, "one")]).is_none() {
            return;
        }
        assert_eq!(apply(&host, "a", &[(inside, "")]), counts(1, 1, 0, 0));
        assert_eq!(fs::metadata(host.0.join(inside)).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(apply(&host, "a", &[(file, "two")]), counts(1, 1, 0, 0));
        assert_eq!(apply(&host, "a", &[(inside, "")]), counts(1, 1, 0, 0));
        fs::remove_file(host.0.join(inside)).unwrap();
        assert_eq!(apply(&host, "a", &[]), counts(0, 0, 0, 0), "gone already");
    }

    #[test]
    fn a_list_reads_through_links_and_leaves_logins_out() {
        let home = Dir::new("collect");
        home.put("dotfiles/rules.md", "Keep secrets, tokens and every credential in the keychain.");
        home.put(".agents/skills/x/SKILL.md", "s");
        home.put(".agents/skills/x/.git/config", "g");
        home.put(".codex/auth.json", "{}");
        home.put("key.md", "use ghp_0123456789abcdefghijABCDEFGHIJ");
        home.put("aws.md", concat!("AKIA", "0123456789ABCDEF"));
        fs::create_dir_all(home.0.join(".claude/skills")).unwrap();
        symlink(home.0.join("dotfiles/rules.md"), home.0.join(RULES)).unwrap();
        symlink(home.0.join(".agents/skills/x"), home.0.join(".claude/skills/x")).unwrap();
        symlink("/nowhere", home.0.join(".claude/skills/gone")).unwrap();
        let list = |paths: &[&str]| collect(&home.0, &paths.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        let files = list(&["~/.claude/CLAUDE.md", "~/.claude/skills/", "~/.claude/skills/x"]).unwrap();
        let names: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, [RULES, ".claude/skills/x/SKILL.md"]);
        for bad in ["/etc/hosts", "~/../x", "~/", "~/missing", "~/.codex", "~/key.md", "~/aws.md"] {
            assert!(list(&[bad]).is_err(), "{bad}");
        }
    }
}
