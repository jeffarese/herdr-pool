//! Git for Windows provides the POSIX utilities used by the snapshot
//! protocol. hc itself takes Windows argv, cwd and environment values.
use crate::hc::HcError;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

pub const LOCAL_SHELL: &str = if cfg!(windows) { "C:/Program Files/Git/bin/sh.exe" } else { "sh" };
const BASH: &str = "C:/Program Files/Git/bin/bash.exe";

// Passing an arbitrary POSIX script through a Windows command line can
// change quotes, backslashes, newlines and empty arguments. Transport a
// NUL-delimited vector as a single word, with stdin still free for Git
// bundles. No interpolation of data into shell source.
const BRIDGE: &str = r###"set -e
mapfile -d '' -t args < <(printf %s "$1" | /usr/bin/base64 -d)
[ "${#args[@]}" -eq "$2" ] || exit 125
exec /usr/bin/sh "${args[@]}""###;

fn shell(args: &[Value]) -> Value {
    let mut bytes = Vec::new();
    for arg in args {
        bytes.extend_from_slice(arg.as_str().expect("shell argument").as_bytes());
        bytes.push(0);
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    json!([BASH, "--noprofile", "--norc", "-c", BRIDGE, "hp", encoded, args.len().to_string()])
}

fn peers() -> &'static Mutex<BTreeSet<String>> {
    static KNOWN: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

// This cache lasts one CLI invocation. A core may have different names
// on two coordinators, so never write the decision to a shared document.
pub fn remember(name: &str) {
    peers().lock().expect("windows peers").insert(name.into());
}

pub fn known(name: Option<&str>) -> bool {
    name.map_or(cfg!(windows), |name| peers().lock().expect("windows peers").contains(name))
}

pub fn missing_shell(error: &HcError) -> bool {
    error.kind == "spawn_failed" && error.message == "cannot start sh: program not found"
}

pub(crate) fn path(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'/' || !bytes[1].is_ascii_alphabetic() || bytes[2] != b'/' {
        return None;
    }
    Some(format!("{}:{}", bytes[1].to_ascii_uppercase() as char, &s[2..]))
}

pub fn native(params: &mut Value) {
    if let Some(line) = params.as_object_mut().and_then(|p| p.remove("line")) {
        params["argv"] = shell(&["-c".into(), line]);
    } else if let Some(argv) = params.get("argv").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        match argv[0].as_str() {
            Some("sh" | "/bin/sh" | "/usr/bin/sh") => params["argv"] = shell(&argv[1..]),
            Some("/bin/bash" | "/usr/bin/bash") => params["argv"][0] = BASH.into(),
            Some(p) => {
                if let Some(p) = path(p) {
                    params["argv"][0] = p.into();
                }
            }
            None => {}
        }
    }
    for key in ["cwd", "path"] {
        if let Some(p) = params.get(key).and_then(Value::as_str).and_then(path) {
            params[key] = p.into();
        }
    }
    if let Some(env) = params.get_mut("env").and_then(Value::as_object_mut) {
        // A colon-separated Git Bash login path would replace the native
        // semicolon-separated search path in the hc process. Inherit it.
        env.remove("PATH");
        for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT", "JAVA_HOME", "HERDR_POOL_ARTIFACTS"] {
            if let Some(p) = env.get(key).and_then(Value::as_str).and_then(path) {
                env.insert(key.into(), p.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapt_metadata_only() {
        let mut p = json!({"argv":["sh","-c","echo \"$1\"","hp","/x/abc & 1"],"cwd":"/d/My Project",
            "env":{"PATH":"/usr/bin:/c/bin","JAVA_HOME":"/c/Jdk","FOO":"/e/dir"}});
        native(&mut p);
        assert_eq!(p["argv"][0], BASH);
        let wire = p["argv"][6].as_str().unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(wire).unwrap(),
            b"-c\0echo \"$1\"\0hp\0/x/abc & 1\0"
        );
        assert_eq!(p["cwd"], "D:/My Project");
        assert_eq!(p["env"], json!({"JAVA_HOME":"C:/Jdk","FOO":"/e/dir"}));
        assert_eq!(path("/home/user"), None);
        assert_eq!(path("/../a"), None);
    }

    #[test]
    fn native_aliases_do_not_skip_agent_policy() {
        for alias in ["agp.exe", "Codex.EXE", "CLAUDE", r"C:\tools\agp.exe"] {
            assert!(crate::readiness::Program::launch(&[alias.into()], &json!({}), &Default::default()).is_err());
        }
    }

    #[test]
    fn native_commands_do_not_get_reinterpreted_by_a_shell() {
        let args = json!(["agp", "codex", "exec", "keep 'this' $HOME & spaces"]);
        let mut p = json!({"argv":args,"cwd":"/c/tree","env":{}});
        native(&mut p);
        assert_eq!(p["argv"], args);
        assert_eq!(p["cwd"], "C:/tree");
        let mut line = json!({"line":"echo $HOME && git status","env":{}});
        native(&mut line);
        assert!(line.get("line").is_none());
        assert_eq!(line["argv"][0], BASH);
    }

    #[cfg(windows)]
    #[test]
    fn native_probe_and_data_streams_survive_git_bash() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let args = ["-c", r#"printf '%s\n' "$@"; cat"#, "test", "", r#"a "quote" and \ backslash"#, "two\nlines"];
        let call = shell(&args.iter().copied().map(Value::from).collect::<Vec<_>>());
        let mut cmd = Command::new(BASH);
        for arg in &call.as_array().unwrap()[1..] {
            cmd.arg(arg.as_str().unwrap());
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"bundle\0data").unwrap();
        let reply = child.wait_with_output().unwrap();
        assert!(reply.status.success());
        assert_eq!(reply.stdout, b"\na \"quote\" and \\ backslash\ntwo\nlines\nbundle\0data");
        assert!(!crate::windows::process_gone(std::process::id()));
        assert_ne!(crate::context::new_id().unwrap(), crate::context::new_id().unwrap());
    }

    #[test]
    fn transport_failure_never_permits_another_attempt() {
        let mut e = HcError {
            kind: "disconnected".into(),
            message: "cannot start sh: program not found".into(),
            hint: String::new(),
        };
        assert!(!missing_shell(&e));
        e.kind = "spawn_failed".into();
        assert!(missing_shell(&e));
        e.message = "other error".into();
        assert!(!missing_shell(&e));
    }
}
