use crate::config::Defaults;
use crate::pool::Kind;
use serde_json::Value;
use std::path::Path;

/// Only the executable is needed on a candidate. Never send a template's
/// assignments, options, prompt or shell source as part of a probe.
#[derive(Debug)]
pub struct Program {
    pub executable: String,
    pub template: bool,
    pub kind: Kind,
}

impl Program {
    /// Pass the result of templates.list. hc gives a template priority over
    /// a same-named executable. Keep the original argv for terminal.run.
    pub fn resolve(requested: &str, templates: &Value, defaults: &Defaults) -> Self {
        let template = templates["templates"].as_array().into_iter().flatten().find(|t| t["name"] == requested);
        let executable = match template {
            Some(t) => t["command"].as_str().and_then(program_of).unwrap_or_default(),
            None => requested.to_string(),
        };
        let template = template.is_some();
        let kind =
            if template || defaults.agents.iter().any(|a| a == requested || a == basename(requested)) { Kind::Agent } else { Kind::Job };
        Self { executable, template, kind }
    }

    /// The name used in the destination's participation policy.
    pub fn name(&self) -> &str {
        basename(&self.executable)
    }
}

pub(crate) fn basename(program: &str) -> &str {
    Path::new(program).file_name().and_then(|f| f.to_str()).unwrap_or(program)
}

/// Read just enough literal words to skip env, exec and leading assignments.
/// In particular a space inside a quoted setting cannot turn its value into
/// the next word. Leave dynamic commands unresolved instead of evaluating them.
fn program_of(command: &str) -> Option<String> {
    let mut chars = command.chars().peekable();
    while chars.peek().is_some() {
        let mut word = String::new();
        let mut quote = None;
        while let Some(c) = chars.next() {
            match c {
                c if quote == Some(c) => quote = None,
                '\'' | '"' if quote.is_none() => quote = Some(c),
                '\\' if quote != Some('\'') => word.push(chars.next()?),
                c if quote.is_none() && c.is_whitespace() => break,
                c => word.push(c),
            }
        }
        // A shell expansion can contain spaces. Never mistake part of a
        // dynamic assignment for the executable and send it to a peer.
        if quote.is_some() || word.contains(['`', '|', ';', '&', '<', '>', '(', ')']) || word.contains("${") {
            return None;
        }
        if matches!(word.as_str(), "" | "exec" | "env" | "/usr/bin/env" | "--")
            || word.split_once('=').is_some_and(|(key, _)| !key.contains('/'))
        {
            continue;
        }
        return (!word.contains('$') && !word.starts_with('-')).then_some(word);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn template_arguments_and_environment_are_never_probe_targets() {
        for (command, expected) in [
            ("claude --model opus", "claude"),
            ("FOO=1 BAR=x exec /opt/bin/claude", "/opt/bin/claude"),
            ("env A=b codex", "codex"),
            ("sh /tmp/x=y/fake.sh", "sh"),
            (r#"env KEY='private value here' exec "/Apps/Tool Bin/codex" --arg hidden"#, "/Apps/Tool Bin/codex"),
        ] {
            assert_eq!(program_of(command).as_deref(), Some(expected));
        }
        for command in [
            "",
            "env KEY='private",
            "exec $SHELL",
            "A=b",
            "env -S cmd",
            "env KEY=$(echo private value) codex",
            "A=${key:-a private value} claude",
        ] {
            assert_eq!(program_of(command), None);
        }
        let templates = json!({"templates":[{"name":"codex","command":"env KEY=sensitive /opt/claude --model opus"}]});
        let p = Program::resolve("codex", &templates, &Defaults::default());
        assert!(p.template && p.kind == Kind::Agent);
        assert_eq!((p.name(), p.executable.as_str()), ("claude", "/opt/claude"));
        assert!(!format!("{p:?}").contains("sensitive"));
    }

    #[test]
    fn honor_configured_names_paths_and_template_priority() {
        let defaults = Defaults { agents: vec!["custom".into(), "/opt/bin/second".into()], ..Defaults::default() };
        for requested in ["custom", "/opt/custom", "/opt/bin/second"] {
            let p = Program::resolve(requested, &Value::Null, &defaults);
            assert_eq!(p.kind, Kind::Agent);
            assert_eq!(p.executable, requested);
            assert!(!p.template);
        }
        assert_eq!(Program::resolve("codex", &Value::Null, &defaults).kind, Kind::Job);
        let templates = json!({"templates":[{"name":"reviewer","command":"exec other --read-only"}]});
        let p = Program::resolve("reviewer", &templates, &defaults);
        assert!(p.template && p.kind == Kind::Agent);
        assert_eq!(p.name(), "other");
    }
}
