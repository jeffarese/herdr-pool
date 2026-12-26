//! Claude Code asks once per folder whether you trust it, and an agent
//! started in a new work tree would sit at that question. It keys a work
//! tree's trust by the tree's repository, which for a pool tree is the mirror
//! the pool keeps on that machine (`~/.herdr-pool/repos/<repo>.git`), so one
//! record per repository and machine covers all of its trees. The record is
//! the one Claude Code's own message suggests,
//! `projects[<path>].hasTrustDialogAccepted`, in the config the agent reads.
//! The pool adds it for repositories you send work from, only where Claude
//! Code is set up already, and remembers having done so.

use crate::error::Result;
use crate::hc::{Env, Hc};
use crate::pool::Machine;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde_json::{json, value::RawValue};
use std::path::Path;

// Keep both streams on the target, including lookup and parser failures.
// The only reply is an exit status. Resolve the real mirror by changing
// directory there, never by printing a path back to the caller.
const UPDATE: &str = r#"exec </dev/null >/dev/null 2>&1
case $1 in "~"|"~/"*) root="$HOME${1#"~"}" ;; *) root=$1 ;; esac
dir=${CLAUDE_CONFIG_DIR:-$HOME}
case $dir in /*) ;; *) exit 35 ;; esac
f="$dir/.claude.json"
[ ! -L "$f" ] || exit 33
[ -e "$f" ] || exit 32
[ -f "$f" ] || exit 35
if [ -z "$CLAUDE_CONFIG_DIR" ] && [ "$3" = cached ]; then exit 21; fi

pool=$(command -v herdr-pool) || pool="$HOME/.local/bin/herdr-pool"
py=$(command -v python3) || py=
CDPATH= cd -P -- "$root/repos/$2.git" || exit 37
[ -f HEAD ] && [ -d objects ] || exit 37
update() {
  case $pool in /*)
    if [ -x "$pool" ]; then
      "$pool" __trust-v1
      # Older herdr-pool versions return the usage code for unknown commands.
      status=$?
      [ "$status" = 2 ] || return "$status"
    fi ;;
  esac
  case $py in /*) ;; *) return 36 ;; esac
  # Avoid the macOS developer tools installation prompt.
  if [ "$py" = /usr/bin/python3 ] && [ -x /usr/bin/xcode-select ]; then
    /usr/bin/xcode-select -p || return 36
  fi
  "$py" -I -S -B -c "$1"
}
for attempt in 1 2 3; do
  update "$4"
  status=$?
  case $status in
    20|21)
      # A profile may come from the target core itself. Its trust must
      # never populate the default login's cache.
      if [ -n "$CLAUDE_CONFIG_DIR" ]; then exit $((status + 10)); fi ;;
    34|36|37) ;;
    35) if [ "$attempt" != 3 ]; then /bin/sleep 0.1; continue; fi ;;
    *) exit 38 ;;
  esac
  exit "$status"
done
"#;

pub enum Trust {
    /// Recorded before (here or by Claude Code itself).
    Already,
    Added,
    /// No Claude Code config there: its first run asks other things anyway.
    NoClaude,
}

/// One machine.exec, with neither settings nor a replacement in its input.
pub fn ensure(hc: &mut Hc, m: &Machine, key: &str, env: &Env) -> Result<Trust> {
    // Future additions to a launch environment do not belong in this RPC.
    let env: Env = ["PATH", "CLAUDE_CONFIG_DIR"]
        .into_iter()
        .filter_map(|k| env.get(k).map(|v| (k.to_string(), v.clone())))
        .collect();
    let cache = !m.id.is_empty() && !env.contains_key("CLAUDE_CONFIG_DIR");
    let cached = cache && crate::state::load().machines.get(&m.id).is_some_and(|k| k.trusted.contains(&record(m, key)));
    let argv = [
        "/bin/sh",
        "-c",
        UPDATE,
        "herdr-pool",
        m.root(),
        key,
        if cached { "cached" } else { "" },
        include_str!("trust.py"),
    ]
    .map(String::from);
    let code = hc
        .exec(m.on.as_deref(), &argv, None, &env, None, 10.0)
        .ok()
        .filter(|o| !o.timed_out && !o.truncated && o.stdout.is_empty() && o.stderr.is_empty())
        .and_then(|o| o.code);
    match code {
        Some(20 | 21 | 30 | 31) => {
            if cache && !cached && matches!(code, Some(20 | 21)) {
                remember(m, key);
            }
            Ok(if matches!(code, Some(20 | 30)) { Trust::Added } else { Trust::Already })
        }
        Some(32) => Ok(Trust::NoClaude),
        Some(33) => Err("The settings file is a symlink.".into()),
        Some(34) => Err("The settings file has invalid or unexpected JSON.".into()),
        Some(35) => Err("The settings file changed or could not be updated safely.".into()),
        Some(36) => Err("No supported JSON editor is available.".into()),
        Some(37) => Err("The repository mirror could not be verified.".into()),
        _ => Err("The settings update could not be confirmed.".into()),
    }
}

/// Private target-side command, started inside the mirror by UPDATE.
/// Never print a path, settings, or even a parser diagnostic.
pub fn on_target() -> i32 {
    let Ok(here) = std::env::current_dir() else { return 37 };
    let Some(real) = here.to_str() else { return 37 };
    if !here.join("HEAD").is_file() || !here.join("objects").is_dir() {
        return 37;
    }
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|p| !p.is_empty()).or_else(|| std::env::var_os("HOME"));
    let Some(dir) = dir.filter(|p| Path::new(p).is_absolute()) else { return 35 };
    let path = Path::new(&dir).join(".claude.json");
    crate::config::edit::update_regular(&path, |text| match trusting(text, real) {
        Ok(Some(edited)) => (20, Some(edited)),
        Ok(None) => (21, None),
        Err(_) => (34, None),
    })
    .unwrap_or(35)
}

/// Borrow just one member, rejecting ambiguity along the trust path.
/// A normal map would silently pick the last of two "projects" keys.
struct Member<'a>(&'a str);

impl<'de> Visitor<'de> for Member<'_> {
    type Value = (bool, Option<&'de RawValue>);

    fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
        out.write_str("a settings object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
        let mut empty = true;
        let mut found = None;
        while let Some((key, raw)) = map.next_entry::<String, &RawValue>()? {
            empty = false;
            if key == self.0 && found.replace(raw).is_some() {
                return Err(de::Error::custom("duplicate setting"));
            }
        }
        Ok((empty, found))
    }
}

/// Parse the three objects on the path to the setting. RawValue borrows
/// exact slices from the original document, so even numbers outside the
/// range of u64 or f64 in unrelated settings survive byte for byte.
fn trusting(text: &str, path: &str) -> Result<Option<String>> {
    let mut node: &RawValue = serde_json::from_str(text).map_err(|_| "invalid settings")?;
    let offset = |raw: &RawValue| raw.get().as_ptr() as usize - text.as_ptr() as usize;
    for (depth, key) in ["projects", path, "hasTrustDialogAccepted"].into_iter().enumerate() {
        let (empty, child) = serde_json::Deserializer::from_str(node.get())
            .deserialize_map(Member(key))
            .map_err(|_| "expected an unambiguous object")?;
        if let Some(child) = child {
            node = child;
            continue;
        }
        // Insert only the missing member just before this object's closing
        // brace. The parser supplied its boundaries and handles escaped keys.
        let project = || {
            json!({
                "allowedTools": [], "mcpContextUris": [], "mcpServers": {}, "enabledMcpjsonServers": [],
                "disabledMcpjsonServers": [], "hasTrustDialogAccepted": true,
                "hasClaudeMdExternalIncludesApproved": false, "hasClaudeMdExternalIncludesWarningShown": false,
            })
        };
        let value = match depth {
            0 => json!({ (path): project() }),
            1 => project(),
            _ => json!(true),
        };
        let member = serde_json::to_string_pretty(&json!({ (key): value })).map_err(|_| "invalid project")?;
        let indent = "  ".repeat(depth);
        let added = member[1..member.len() - 1].replace('\n', &format!("\n{indent}"));
        let end = offset(node) + node.get().len() - 1;
        let at = text[..end].trim_end().len();
        let comma = if empty { "" } else { "," };
        let mut edited = text.to_owned();
        edited.replace_range(at..end, &format!("{comma}{added}"));
        return Ok(Some(edited));
    }
    match node.get() {
        "true" => Ok(None),
        "false" => {
            let at = offset(node);
            let mut edited = text.to_owned();
            edited.replace_range(at..at + node.get().len(), "true");
            Ok(Some(edited))
        }
        _ => Err("expected a trust flag".into()),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn trust_is_added_once_and_the_rest_kept_in_order() {
        let config = r#"{"numStartups":3,"projects":{"/a":{"allowedTools":["x"]}},"theme":"dark"}"#;
        let path = "/r/repos/k.git";
        let out = trusting(config, path).unwrap().unwrap();
        assert!(out.find("numStartups").unwrap() < out.find("theme").unwrap());
        let c: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(c["projects"][path]["hasTrustDialogAccepted"], true);
        assert_eq!(c["projects"][path]["allowedTools"], json!([]));
        assert_eq!(c["projects"]["/a"]["allowedTools"], json!(["x"]));
        assert!(trusting(&out, path).unwrap().is_none());
    }

    #[test]
    fn new_and_existing_projects_preserve_unrelated_values_exactly() {
        let path = "/a \"quoted\"/é.git";
        for input in
            ["{}", "  { \"projects\" : {} }\n", r#"{"projects":{"/a \"quoted\"/é.git":{"allowedTools":["x"]}}}"#]
        {
            let out = trusting(input, path).unwrap().unwrap();
            let c: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(c["projects"][path]["hasTrustDialogAccepted"], true);
            assert!(trusting(&out, path).unwrap().is_none());
        }
        let known = r#"{"id":123456789012345678901234,"amount":1.123456789123456789,"projects":{"/p":{"hasTrustDialogAccepted":false,"other":false}}}"#;
        assert_eq!(trusting(known, "/p").unwrap().unwrap(), known.replacen("false", "true", 1));
    }

    #[test]
    fn unexpected_settings_are_never_replaced() {
        for input in [
            "null",
            "[]",
            "{",
            r#"{"projects":[1]}"#,
            r#"{"projects":{"/p":null}}"#,
            r#"{"projects":{},"projects":{}}"#,
            r#"{"projects":{"/p":{},"/p":{}}}"#,
            r#"{"projects":{"/p":{"hasTrustDialogAccepted":true,"hasTrustDialogAccepted":false}}}"#,
            r#"{"projects":{"/p":{"hasTrustDialogAccepted":"maybe"}}}"#,
        ] {
            assert!(trusting(input, "/p").is_err());
        }
    }
}
