//! Small, explicit inputs for machine setup. Never serialize an ambient
//! environment or include a rejected value in an error.

use crate::error::Result;
use crate::hc::Env;

/// A conservative backstop for text the user intended to share (setup
/// commands and Markdown). They still have to be trusted inputs.
pub fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let joined = lower.replace(['-', '_', ' ', '.', '"', '\''], "");
    [
        "apikey",
        "accesskey",
        "secret",
        "token",
        "authorization:",
        "bearer",
        "password",
        "passwd",
        "privatekey",
        "cookie:",
        "credential",
        "authjson",
        "claudejson",
        "awsaccess",
        "githubpat",
        "sessionid",
    ]
    .iter()
    .any(|key| joined.contains(key))
        || lower.split_whitespace().any(|word| word.contains("://") && word.contains(['@', '?', '#', '%']))
        || key_shaped(&lower, 11)
}

/// A word that looks like a key or token itself, by its well-known start.
fn key_shaped(lower: &str, at_least: usize) -> bool {
    lower.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-')).any(|part| {
        ["sk-", "ghp_", "gho_", "ghs_", "xoxb-", "xoxp-", "glpat-", "akia"]
            .iter()
            .any(|key| part.starts_with(key) && part.len() >= at_least)
    })
}

/// For whole documents, which may well talk about tokens and secrets: only
/// what looks like a real one counts.
pub fn holds_key(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.lines().any(|l| l.contains("-----begin ") && l.contains("private key-----")) || key_shaped(&lower, 20)
}

/// Diagnostics come from completed internal operations. Never apply this to
/// the stdout/stderr of commands the user explicitly asked to run.
pub fn diagnostic(text: &str) -> String {
    if sensitive(text) {
        "private diagnostic withheld. Check the command on its host".into()
    } else {
        text.to_string()
    }
}

pub fn check_setup(command: &str, inputs: &[String]) -> Result<()> {
    if sensitive(command) || inputs.iter().any(|s| sensitive(s) || !crate::context::relative_file(s)) {
        fail!("setup has private settings or unsafe input paths. Keep credentials on the destination and use relative inputs");
    }
    Ok(())
}

/// Only the target's own executable search path is needed for machine.exec.
pub fn remote_env(env: &Env) -> Env {
    let mut safe = Env::new();
    if let Some(path) = env.get("PATH").filter(|p| valid_path(p)) {
        safe.insert("PATH".into(), path.clone());
    }
    safe
}

pub fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 32768
        && !path.chars().any(char::is_control)
        && path.split(':').all(|p| p.starts_with('/') && !p.contains('=') && !sensitive(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::hc::{ExecOut, HcError};

    #[test]
    fn remote_calls_only_take_an_absolute_path() {
        let mut env = Env::from([
            ("PATH".into(), "/opt/Tools Bin:/usr/bin".into()),
            ("OPENAI_API_KEY".into(), "SYNTHETIC_SECRET".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/profile".into()),
            ("OTHER".into(), "SYNTHETIC_SECRET".into()),
        ]);
        assert_eq!(remote_env(&env), Env::from([("PATH".into(), "/opt/Tools Bin:/usr/bin".into())]));
        for path in ["", ".", "/bin:relative", "/bin\nnoise", "/opt/SYNTHETIC_SECRET", "/bin:/key=value"] {
            env.insert("PATH".into(), path.into());
            assert!(remote_env(&env).is_empty());
        }
    }

    #[test]
    fn internal_errors_never_quote_private_settings() {
        let private = "https://example:SYNTHETIC_SECRET@host/repo";
        let rejected = check_setup(&format!("npm ci --registry {private}"), &[]).unwrap_err();
        let transport = Error::from(HcError { kind: "failed".into(), message: "failed".into(), hint: private.into() });
        let failure = ExecOut {
            code: Some(1),
            stdout: vec![],
            stderr: private.as_bytes().into(),
            truncated: false,
            timed_out: false,
        };
        for msg in [rejected.msg, transport.msg, failure.why()] {
            assert!(!msg.contains("SYNTHETIC_SECRET"));
        }
        assert!(check_setup("npm ci --prefer-offline", &["package-lock.json".into()]).is_ok());
        assert!(check_setup("npm ci", &["../outside".into()]).is_err());
        assert_eq!(diagnostic("No such work tree"), "No such work tree");
    }
}
