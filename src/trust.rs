//! Claude Code asks once per folder whether you trust it, and an agent
//! started in a new work tree would sit at that question. It keys a work
//! tree's trust by the tree's repository, which for a pool tree is the mirror
//! the pool keeps on that machine (`~/.herdr-pool/repos/<repo>.git`), so one
//! record per repository and machine covers all of its trees. The record is
//! the one Claude Code's own message suggests,
//! `projects[<path>].hasTrustDialogAccepted`, in the config the agent reads.
//! The pool adds it for repositories you send work from, only where Claude
//! Code is set up already, and remembers having done so.
//!
//! Claude Code started by AGP reads the config of the account AGP selects.
//! AGP gives an account the trust its other accounts have before each start,
//! so the record goes to the one it would pick now, by way of AGP itself: the
//! account's name and folder stay on that machine.
//!
//! Codex asks the same question but takes the answer when it starts, so its
//! config stays as it is: see `codex`.

use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::Machine;

/// Keep the entire read/compare/replace sequence on the machine that owns
/// the config. Isolated mode ignores Python startup files and PYTHONPATH.
/// Redirect interpreter errors there too, including a missing interpreter.
const EDIT: &str = concat!(include_str!("readiness/python.sh"), r#"
hp_find_python || exit 127
if [ -n "$4" ]; then
  account=$("$4" pick --json 2>/dev/null </dev/null | "$hp_python" -I -S -c '
import json, sys
name = json.load(sys.stdin)["chosen"]
print(name if isinstance(name, str) and not name.startswith("-") else "")' 2>/dev/null)
  [ -n "$account" ] || { echo account; exit 0; }
  result=$("$4" exec "$account" -- "$hp_python" -I -S -c "$1" "$2" "$3" 2>/dev/null </dev/null) || exit $?
else
  result=$("$hp_python" -I -S -c "$1" "$2" "$3" 2>/dev/null) || exit $?
fi
case "$result" in
  added|already|none|link|changed|missing|unavailable) printf '%s\n' "$result" ;;
  *) echo unavailable ;;
esac"#);
const LOCAL_EDIT: &str = include_str!("trust.py");

/// What tells Codex to trust the work tree at `dir` for this run only. Codex
/// doesn't save it. It splits a dotted key at every dot, also inside quotes,
/// so the path has to be a key in an inline table.
pub fn codex(dir: &str) -> [String; 2] {
    // A JSON string is a TOML basic string too.
    let key = serde_json::Value::from(dir);
    ["-c".into(), format!("projects={{{key}={{trust_level=\"trusted\"}}}}")]
}

/// What lets Codex write the git folder of the pool tree at `dir` (the
/// repository's mirror under the same root), which a workspace-write sandbox
/// would close: commits there would fail. None for a folder that isn't one.
pub fn codex_git(dir: &str, key: &str) -> Option<[String; 2]> {
    let (root, rest) = dir.trim_end_matches('/').rsplit_once(&format!("/trees/{key}/"))?;
    if root.is_empty() || rest.is_empty() || rest.contains('/') || !crate::repos::is_key(key) {
        return None;
    }
    let mirror = serde_json::Value::from(format!("{root}/repos/{key}.git"));
    Some(["-c".into(), format!("sandbox_workspace_write.writable_roots=[{mirror}]")])
}

pub enum Trust {
    /// Recorded before (here or by Claude Code itself).
    Already,
    Added,
    /// No Claude Code config there: its first run asks other things anyway.
    NoClaude,
}

/// Who starts Claude Code, and so whose config it reads.
#[derive(Clone, Copy)]
pub enum Via<'a> {
    Claude,
    /// This AGP. Asked at every launch: it can pick another account, and its
    /// own copying of trust between accounts can be off.
    Agp(&'a str),
}

/// Makes sure Claude Code on `m` trusts repository `key`'s trees.
pub fn ensure(hc: &mut Hc, m: &Machine, key: &str, via: Via, env: &Env) -> Result<Trust> {
    if crate::windows_peer::known(m.on.as_deref()) {
        fail!("approve this checkout in Claude Code on the Windows host");
    }
    let agp = match via {
        Via::Claude => "",
        Via::Agp(program) => program,
    };
    let done = crate::state::load().machines.get(&m.id).is_some_and(|k| k.trusted.contains(&record(m, key)));
    if done && agp.is_empty() {
        return Ok(Trust::Already);
    }
    if !crate::repos::is_key(key) {
        fail!("invalid repository key");
    }
    let out = hc
        .sh(m.on.as_deref(), EDIT, &[LOCAL_EDIT, m.root(), key, agp], env, 30.0)
        .map_err(|_| Error::new("couldn't run the trust check on the agent host"))?;
    if !out.ok() || out.truncated {
        fail!("the agent host needs Python 3 for automatic trust");
    }
    // Never return arbitrary output or stderr, even for an unexpected reply.
    let result = match out.stdout.as_slice() {
        b"none\n" => return Ok(Trust::NoClaude),
        b"already\n" => Trust::Already,
        b"added\n" => Trust::Added,
        b"link\n" => fail!("Claude Code's config is a symlink"),
        b"changed\n" => fail!("Claude Code's config kept changing"),
        b"account\n" => fail!("AGP has no Claude account ready on the agent host"),
        b"missing\n" => fail!("the repository mirror is missing"),
        _ => fail!("couldn't safely update Claude Code's config on the agent host"),
    };
    if agp.is_empty() {
        remember(m, key);
    }
    Ok(result)
}

/// What is remembered: the repository under the pool's root there (another
/// root is another mirror, which Claude Code hasn't been told about).
fn record(m: &Machine, key: &str) -> String {
    format!("{}|{key}", m.root())
}

fn remember(m: &Machine, key: &str) {
    let (id, rec) = (m.id.clone(), record(m, key));
    crate::state::update(|st| {
        let k = st.machines.entry(id).or_default();
        if !k.trusted.contains(&rec) {
            k.trusted.push(rec);
        }
    });
}

/// Looks again next time: Claude Code didn't take its task there, which a
/// config reset since (trust gone) would explain.
pub fn forget(m: &Machine, key: &str) {
    let (id, rec) = (m.id.clone(), record(m, key));
    crate::state::update(|st| {
        if let Some(k) = st.machines.get_mut(&id) {
            k.trusted.retain(|t| *t != rec);
        }
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::{Command, Stdio};

    #[test]
    fn codex_gets_one_exact_folder_for_this_run() {
        for dir in ["/data/pool/trees/a.b/3", "/home/a \"b\"/x\\y=]}/ñ\t/1"] {
            let [flag, value] = codex(dir);
            assert_eq!(flag, "-c");
            let doc: toml::Table = value.parse().unwrap();
            let projects = doc["projects"].as_table().unwrap();
            assert_eq!((doc.len(), projects.len()), (1, 1));
            assert_eq!(projects[dir]["trust_level"].as_str(), Some("trusted"));
        }
    }

    #[test]
    fn agp_trust_goes_to_the_account_it_would_pick() {
        let dir = std::env::temp_dir().join(format!("herdr-trust-agp-{}", std::process::id()));
        let home = dir.join("home");
        let (bin, picked) = (dir.join("bin"), dir.join("picked"));
        for d in [&home, &bin, &picked, &dir.join("root/repos/one.git")] {
            fs::create_dir_all(d).unwrap();
        }
        let native = home.join(".claude.json");
        fs::write(&native, "{}").unwrap();
        fs::write(picked.join(".claude.json"), "{}").unwrap();
        let agp = |chosen: &str| {
            let file = bin.join("agp");
            let script = format!(
                "#!/bin/sh\ncase $1 in pick) echo '{{\"chosen\":{chosen}}}' ;; exec) [ \"$2 $3\" = 'work --' ] || exit 9; shift 3; CLAUDE_CONFIG_DIR='{}' exec \"$@\" ;; esac\n",
                picked.display()
            );
            fs::write(&file, script).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let edit = || {
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            let mut c = Command::new("sh");
            c.args(["-c", EDIT, "sh", LOCAL_EDIT])
                .arg(dir.join("root"))
                .args(["one", "agp"]);
            c.env_clear()
                .env("PATH", path)
                .env("HOME", &home)
                .output()
                .unwrap()
        };
        agp("null");
        let none = edit();
        if none.status.code() == Some(127) {
            fs::remove_dir_all(&dir).unwrap();
            return; // hosts without Python get the manual attach path
        }
        assert_eq!(none.stdout, b"account\n");
        agp("\"work\"");
        assert_eq!(edit().stdout, b"added\n");
        assert_eq!(edit().stdout, b"already\n");
        assert!(!picked.join(".claude.json.lock").exists());
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(picked.join(".claude.json")).unwrap())
                .unwrap();
        let mirror = fs::canonicalize(dir.join("root/repos/one.git")).unwrap();
        assert_eq!(
            saved["projects"][mirror.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(
            fs::read_to_string(&native).unwrap(),
            "{}",
            "the native config is another login's"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn edits_stay_on_the_host_and_preserve_concurrent_changes() {
        let dir = std::env::temp_dir().join(format!("herdr-trust-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let home = fs::canonicalize(&dir).unwrap();
        let config = home.join("config");
        fs::create_dir(&config).unwrap();
        let file = config.join(".claude.json");
        let real = home.join("actual");
        for key in ["one", "two", "three"] {
            fs::create_dir_all(real.join(format!("repos/{key}.git"))).unwrap();
        }
        symlink(&real, home.join("root")).unwrap();
        let edit = |key: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", EDIT, "sh", LOCAL_EDIT, "~/root", key, ""])
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &home)
                .env("CLAUDE_CONFIG_DIR", &config)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            c
        };
        let none = edit("one").output().unwrap();
        if none.status.code() == Some(127) {
            fs::remove_dir_all(&dir).unwrap();
            return; // hosts without Python get the manual attach path
        }
        assert_eq!(none.stdout, b"none\n");
        let first = real.join("repos/one.git").to_string_lossy().into_owned();
        let profile = json!({"numStartups":3, "projects":{&first:{"allowedTools":["x"]}}, "theme":"dark", "profile":"SYNTHETIC_SECRET"});
        fs::write(&file, profile.to_string()).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let children: Vec<_> = ["one", "two", "three"].map(|key| edit(key).spawn().unwrap()).into();
        for child in children {
            let answer = child.wait_with_output().unwrap();
            assert!(answer.status.success() && answer.stderr.is_empty());
            assert_eq!(answer.stdout, b"added\n");
        }
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.find("numStartups").unwrap() < text.find("theme").unwrap());
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        let saved: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["projects"][&first], json!({"allowedTools":["x"], "hasTrustDialogAccepted":true}));
        assert_eq!(saved["projects"].as_object().unwrap().len(), 3);
        assert_eq!(saved["profile"], "SYNTHETIC_SECRET");
        assert_eq!(edit("one").output().unwrap().stdout, b"already\n");
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        fs::write(&file, "SYNTHETIC_SECRET").unwrap();
        let invalid = edit("one").output().unwrap();
        assert_eq!(invalid.stdout, b"unavailable\n");
        assert!(invalid.stderr.is_empty());
        let other = config.join("other");
        fs::rename(&file, &other).unwrap();
        symlink(&other, &file).unwrap();
        assert_eq!(edit("one").output().unwrap().stdout, b"link\n");
        assert_eq!(fs::read_to_string(other).unwrap(), "SYNTHETIC_SECRET");
        assert_eq!(fs::read_dir(&config).unwrap().count(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }
}
