//! Check just the requested program, with the environment its terminal gets.
//! No login output, identity or credential comes back through hc.

use super::{Machine, World};
use crate::error::Result;
use crate::hc::{Env, Hc};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// A coarse hint for the panel. Never infer a subscription from success alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Subscription,
    Provider,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Readiness {
    Ready(Method),
    SignedOut,
    Missing,
    /// No supported login check (a wrapper, for instance). Still usable.
    #[default]
    Unknown,
    /// hc answered but the login command overran its budget. Last resort.
    TimedOut,
    /// The connection or probe failed. We don't know if we can launch here.
    Unavailable,
    /// hc timed out while asking a cold login shell for its PATH.
    SlowPath,
    /// hc resolves the template on the destination. Its copy is absent or different.
    Refresh,
}

impl Readiness {
    pub fn verified(self) -> bool {
        matches!(self, Self::Ready(_))
    }

    pub fn usable(self) -> bool {
        matches!(self, Self::Ready(_) | Self::Unknown | Self::TimedOut)
    }

    pub(super) fn rank(self) -> u8 {
        match self {
            Self::Ready(Method::Subscription) => 0,
            Self::Ready(Method::Unknown) => 1,
            Self::Ready(Method::Provider) => 2,
            Self::Unknown => 3,
            Self::TimedOut => 4,
            _ => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::SignedOut => "signed out",
            Self::Missing => "missing",
            Self::Unknown => "login unknown",
            Self::TimedOut => "login unverified (check timed out)",
            Self::Unavailable => "check unavailable",
            Self::SlowPath => "login shell is slow",
            Self::Refresh => "template missing or different",
        }
    }
}

/// A program and only the literal settings needed to check it. In particular,
/// never send task text, template arguments, or a token to candidates.
pub struct Agent {
    program: String,
    settings: Env,
    /// A flag or environment setting can affect auth without changing
    /// which executable runs or where Claude stores folder trust.
    opaque_login: bool,
    template: Option<(String, String)>,
    cwd: Option<String>,
}

impl Agent {
    pub fn direct(program: &str) -> Self {
        Self { program: program.into(), settings: Env::new(), opaque_login: false, template: None, cwd: None }
    }

    /// hc runs template commands with sh -c. Only recognize a single literal
    /// invocation. Anything more involved belongs to hc at launch, never here.
    pub fn template(name: &str, command: &str) -> Option<Self> {
        let words = words(command)?;
        let mut words = words.iter().map(String::as_str).peekable();
        let mut settings = Env::new();
        let mut opaque_login = false;
        let mut env = false;
        let mut exec = false;
        let program = loop {
            let word = words.next()?;
            if !exec && !env && word == "exec" {
                exec = true;
            } else if !env && matches!(word, "env" | "/usr/bin/env" | "/bin/env") {
                env = true;
                words.next_if_eq(&"--");
            } else if let Some((key, value)) = word.split_once('=').filter(|(k, _)| !k.contains('/')) {
                if exec && !env {
                    return None;
                }
                match key {
                    "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "HOME" | "XDG_CONFIG_HOME" if Path::new(value).is_absolute() => {}
                    "PATH" if value.split(':').all(|p| Path::new(p).is_absolute()) => {}
                    "LANG" | "LC_ALL" | "LC_CTYPE" | "NO_COLOR" | "FORCE_COLOR" | "TERM" | "CI" => {}
                    // Model choices don't select a login. Leave the values
                    // in the template, never send them to a candidate.
                    "ANTHROPIC_MODEL" | "ANTHROPIC_SMALL_FAST_MODEL" | "ANTHROPIC_DEFAULT_OPUS_MODEL"
                    | "ANTHROPIC_DEFAULT_SONNET_MODEL" | "ANTHROPIC_DEFAULT_HAIKU_MODEL" => continue,
                    "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "HOME" | "XDG_CONFIG_HOME" | "PATH" | "ENV" | "BASH_ENV" => return None,
                    _ if variable(key) => {
                        // This might be a key. Don't copy it or check the
                        // account that happens to be active without it.
                        opaque_login = true;
                        continue;
                    }
                    _ => return None,
                }
                settings.insert(key.into(), value.into());
            } else {
                break word;
            }
        };
        let mut agent = Self::direct(program);
        if !agent.has_login() || name.contains('/') {
            return None;
        }
        agent.settings = settings;
        agent.opaque_login = opaque_login;
        agent.template = Some((name.into(), command_sum(command)?));
        agent.arguments(words)
    }

    pub fn in_dir(mut self, cwd: Option<&str>) -> Option<Self> {
        self.cwd = cwd.map(String::from);
        // A checkout-relative program doesn't exist yet. Never try the
        // similarly named program in the core's own working directory.
        if self.program.is_empty() || self.program.starts_with('-')
            || (self.program.contains('/') && !self.program.starts_with('/') && cwd.is_none())
        {
            return None;
        }
        Some(self)
    }

    pub fn name(&self) -> &str {
        self.program.rsplit('/').next().unwrap_or(&self.program)
    }

    pub fn has_login(&self) -> bool {
        matches!(self.name(), "claude" | "codex")
    }

    /// An opaque template or a different user config can change both
    /// the exec binary and the hc links. Keep normal setup in that case.
    pub fn uses_launch_path(&self) -> bool {
        self.template.is_none()
            || (!self.opaque_login
                && !["PATH", "HOME", "XDG_CONFIG_HOME"].iter().any(|k| self.settings.contains_key(*k)))
    }

    /// An explicit local profile can have its own restrictions. A saved
    /// preference for the ordinary launcher doesn't cover that profile.
    pub fn prefers_worker_setup(m: &Machine, tool: &str) -> bool {
        let custom = m.on.is_none() && Self::profile_key(tool).and_then(std::env::var_os).is_some_and(|p| !p.is_empty());
        !custom && m.conf.worker_setup(tool)
    }

    fn profile_key(tool: &str) -> Option<&'static str> {
        match tool {
            "codex" => Some("CODEX_HOME"),
            "claude" => Some("CLAUDE_CONFIG_DIR"),
            _ => None,
        }
    }

    pub fn arguments<'a>(mut self, words: impl Iterator<Item = &'a str>) -> Option<Self> {
        for word in words {
            let flag = word.split('=').next().unwrap_or_default();
            match (self.name(), flag) {
                ("codex", "--profile" | "-p" | "--config" | "-c" | "--oss" | "--provider")
                | ("claude", "--profile") => return None,
                ("claude", "--settings" | "--setting-sources") => self.opaque_login = true,
                _ => {}
            }
        }
        Some(self)
    }

    pub fn remedy(&self, status: Readiness) -> String {
        let name = self.name();
        let profile = if self.settings.is_empty() { "" } else { " with the template's settings" };
        match status {
            Readiness::SignedOut => {
                let cmd = if name == "claude" { "claude auth login" } else { "codex login" };
                format!("run {cmd}{profile}")
            }
            Readiness::Missing => format!("install {name} or check its path"),
            Readiness::Refresh if self.template.is_none() => "use the program's absolute path".into(),
            Readiness::Refresh | Readiness::SlowPath => "run herdr-pool refresh".into(),
            Readiness::Unavailable => "check the connection and retry".into(),
            Readiness::TimedOut => "retry the login check on this machine".into(),
            Readiness::Unknown => format!("check {name} on this machine"),
            Readiness::Ready(_) => String::new(),
        }
    }

    /// The profile override only applies to the agent and its trust file.
    /// Setup, shipping, and the shell hc uses for the template keep their PATH.
    pub fn trust_env(&self, env: &Env) -> Option<Env> {
        let mut trust = env.clone();
        if let Some(dir) = self.settings.get("CLAUDE_CONFIG_DIR") {
            trust.insert("CLAUDE_CONFIG_DIR".into(), dir.clone());
        } else if self.settings.contains_key("HOME") || self.settings.contains_key("XDG_CONFIG_HOME") {
            return None;
        }
        Some(trust)
    }

    /// A local hc core can predate the current shell's choice of profile.
    /// Never send that choice to a different machine. An explicit setting in
    /// the template still wins, both here and in the terminal.
    pub fn launch_env(&self, m: &Machine, mut env: Env) -> Env {
        let Some(key) = Self::profile_key(self.name()) else { return env };
        if m.on.is_none() && !self.settings.contains_key(key) {
            if let Ok(value) = std::env::var(key) {
                if !value.is_empty() {
                    if let Ok(path) = std::path::absolute(value) {
                        env.insert(key.into(), path.to_string_lossy().into_owned());
                    }
                }
            }
        }
        env
    }

    pub fn check(&self, hc: &mut Hc, m: &Machine, env: &Env) -> Readiness {
        let mut argv = vec!["/bin/sh".into(), "-c".into(), CHECK.into(), "herdr-pool".into()];
        let template = self.template.as_ref();
        argv.push(template.map_or("", |(name, _)| name).into());
        let direct = if m.on.is_some() && !self.program.contains('/') { "direct" } else { "" };
        argv.push(template.map_or(direct, |(_, sum)| sum).into());
        argv.push(self.program.clone());
        argv.push(if self.opaque_login { "presence" } else { "login" }.into());
        argv.extend(self.settings.iter().map(|(key, value)| format!("{key}={value}")));
        match hc.exec(m.on.as_deref(), &argv, self.cwd.as_deref(), env, None, 2.0) {
            Ok(out) if out.timed_out => Readiness::TimedOut,
            Ok(out) => match out.code {
                Some(0) => Readiness::Ready(Method::Unknown),
                Some(20) => Readiness::Ready(Method::Subscription),
                Some(21) => Readiness::Ready(Method::Provider),
                Some(10) => Readiness::SignedOut,
                Some(11) => Readiness::Missing,
                Some(12) => Readiness::Unknown,
                Some(13) => Readiness::Refresh,
                Some(14) => Readiness::TimedOut,
                _ => Readiness::Unavailable,
            },
            Err(_) => Readiness::Unavailable,
        }
    }
}

/// Keep stdout and stderr on the target, even on a failed status command.
/// The only data returned is the shell's exit code. The template is read as
/// data, before applying its PATH, and never sourced or evaluated.
const CHECK: &str = r#"exec </dev/null >/dev/null 2>&1
dir="${XDG_CONFIG_HOME:-$HOME/.config}/herdr-core/templates"
if [ -n "$1" ]; then
  file="$dir/$1.md"
  [ -f "$file" ] || exit 13
  sum=$(/usr/bin/awk 'NR>1 && /^---/ {exit} /^[[:space:]]*command:/ {
    sub(/^[[:space:]]*command:[[:space:]]*/, ""); sub(/[[:space:]]*$/, ""); printf "%s", $0
  }' "$file" | /usr/bin/cksum)
  [ "$sum" = "$2" ] || exit 13
elif [ "$2" = direct ] && [ -f "$dir/$3.md" ]; then
  # A template on this core alone would shadow a direct command at launch.
  exit 13
fi
program=$3 check=$4
shift 4
for setting do export "$setting"; done
path=$(command -v "$program") || exit 11
[ -f "$path" ] && [ -x "$path" ] || exit 11
[ "$check" = login ] || exit 12
case ${program##*/} in
  codex) set -- login status ;;
  claude) set -- auth status ;;
  *) exit 12 ;;
esac
# Append the real exit status as the last line. No output is stored, logged
# or returned. Recognize only known methods, never an email, key or plan name.
{
  "$program" "$@" 2>&1
  printf '\n%d\n' "$?"
} | /usr/bin/awk -v cmd="$1" '
  /^(error: )?([Uu]nrecognized subcommand|[Uu]nknown (command|subcommand))[ :]/ { unsupported=1 }
  cmd == "login" && /^Not logged in[[:space:]]*$/ { signed_out=1 }
  cmd == "auth" && /(^|[{,])[[:space:]]*"loggedIn"[[:space:]]*:[[:space:]]*false[[:space:]]*([,}]|$)/ { signed_out=1 }
  cmd == "login" && /^Logged in using ChatGPT$/ { subscription++ }
  cmd == "login" && /^(API key configured - |Logged in using (an API key|Amazon Bedrock ))/ { provider++ }
  cmd == "auth" && /^[[:space:]]*[{]/ { opened++ }
  cmd == "auth" && /[}][[:space:]]*$/ { closed++ }
  cmd == "auth" && /(^|[{,])[[:space:]]*"authMethod"[[:space:]]*:[[:space:]]*"claude\.ai"[[:space:]]*([,}]|$)/ { subscription++ }
  cmd == "auth" && /(^|[{,])[[:space:]]*"authMethod"[[:space:]]*:[[:space:]]*"(api_key|api_key_helper|third_party)"[[:space:]]*([,}]|$)/ { provider++ }
  END {
    if ($0 == "124") exit 14
    if ($0+0 >= 128) exit 15
    if ($0 == "126" || $0 == "127") exit 11
    if (unsupported) exit 12
    if ($0 == "1" && signed_out) exit 10
    if ($0 != "0" || signed_out) exit 12
    if (cmd == "auth" && (opened != 1 || closed != 1)) exit 0
    if (provider == 1 && !subscription) exit 21
    if (subscription == 1 && !provider) exit 20
    exit 0
  }
'
"#;

/// templates.list always describes this core, even with an `on` parameter.
/// Compare only the command, so the template body never travels in a probe.
fn command_sum(command: &str) -> Option<String> {
    let mut child = Command::new("/usr/bin/cksum").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
    let wrote = child.stdin.take()?.write_all(command.as_bytes());
    let out = child.wait_with_output().ok()?;
    wrote.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn variable(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A small literal subset of shell words, including quoted paths with spaces.
/// Decline expansions, substitutions, redirections and compound commands.
fn words(command: &str) -> Option<Vec<String>> {
    if command.contains(['\n', '\r', '\0']) {
        return None;
    }
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for ch in command.chars() {
        match (quote, ch) {
            (None, '#') if word.is_empty() => break,
            (Some(q), c) if q == c => quote = None,
            (Some('"'), '$' | '`' | '\\') => return None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => quote = Some(ch),
            (None, ' ' | '\t') => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (None, c) if c.is_alphanumeric() || "_./:=+-@,%".contains(c) => word.push(c),
            _ => return None,
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    quote.is_none().then_some(words)
}

impl Machine {
    /// Give an uncached shell time to report its PATH once, even when a
    /// faster peer is ready. A shell that finishes without a PATH leaves the
    /// core's environment intact for both the login check and the terminal.
    fn agent_path(&self, pinned: bool, slow: &HashSet<String>) -> std::result::Result<Env, Readiness> {
        if let Some(env) = super::known_env(self) {
            return Ok(env);
        }
        if slow.contains(&self.name) {
            return Err(Readiness::SlowPath);
        }
        let seconds = if pinned { 30 } else { 10 };
        let out = Hc::probe(Duration::from_secs(seconds + 2), |hc| super::login_path(hc, self, seconds))
            .flatten().ok_or(Readiness::Unavailable)?;
        if out.timed_out {
            return Err(Readiness::SlowPath);
        }
        Ok(super::cache_path(self, out).map(super::path_env).unwrap_or_default())
    }

    pub fn slow_path_notice(&self) -> String {
        format!("{} skipped: its login shell is slow. Run herdr-pool refresh --on {}", self.name, self.name)
    }
}

impl World {
    /// The shorter login and load budgets start only once PATH is resolved.
    pub fn probe_agent(&mut self, agent: &Agent, needs: &[String], pin: Option<usize>, slow: &HashSet<String>) -> Result<()> {
        let candidate = |i, m: &Machine| m.reachable() && pin.map_or_else(|| m.eligible(needs), |p| i == p);
        let baseline = pin.is_none() && agent.has_login() && self.machines.iter().any(|m| m.on.is_some() && m.eligible(needs));
        std::thread::scope(|s| {
            for (i, m) in self.machines.iter_mut().enumerate() {
                // The caller's own native login determines whether an
                // automatic provider switch would change billing class.
                if !(candidate(i, m) || baseline && m.on.is_none()) {
                    continue;
                }
                s.spawn(move || {
                    m.readiness = Readiness::Unavailable;
                    m.launch_env = None;
                    m.load = None;
                    let env = match m.agent_path(pin.is_some(), slow) {
                        Ok(env) => agent.launch_env(m, env),
                        Err(status) => {
                            m.readiness = status;
                            return;
                        }
                    };
                    Hc::probe(Duration::from_secs(4), |hc| {
                        m.readiness = agent.check(hc, m, &env);
                        m.launch_env = Some(env);
                        // Load is optional. Even if this line hangs, retain
                        // the login result that has already come back.
                        if pin.is_none() && m.readiness.usable() && m.eligible(needs) {
                            m.load = super::load(hc, m.on.as_deref(), 1.0);
                        }
                    });
                });
            }
        });
        let mut why = Vec::new();
        for (_, m) in self.machines.iter().enumerate().filter(|(i, m)| candidate(*i, m)) {
            if m.readiness.usable() {
                return Ok(());
            }
            if m.readiness == Readiness::SlowPath && pin.is_none() {
                why.push(m.slow_path_notice());
                continue;
            }
            let remedy = match m.readiness {
                Readiness::Refresh if agent.template.is_none() => agent.remedy(m.readiness),
                Readiness::Refresh | Readiness::SlowPath if m.on.is_some() => format!("run herdr-pool refresh --on {}", m.name),
                Readiness::Refresh => "check the template and retry".into(),
                status => agent.remedy(status),
            };
            if pin.is_some() {
                fail!("{} cannot start on {}\n{} {} · {remedy}", agent.name(), m.name, m.name, m.readiness.label());
            }
            why.push(format!("{} {} · {remedy}", m.name, m.readiness.label()));
        }
        if why.is_empty() {
            fail!("no eligible machine for {}. Check --needs, disabled machines and connections", agent.name());
        }
        fail!("no machine can run {}\n{}", agent.name(), why.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn literal_template_keeps_its_executable_and_profile() {
        let a = Agent::template("review", "exec env CLAUDE_CONFIG_DIR='/opt/work profile' '/Applications/CLI Tools/claude' --model opus").unwrap();
        assert_eq!(a.program, "/Applications/CLI Tools/claude");
        let env = Env::from([("PATH".into(), "/bin".into())]);
        assert_eq!(a.trust_env(&env).unwrap()["CLAUDE_CONFIG_DIR"], "/opt/work profile");
        assert!(!env.contains_key("CLAUDE_CONFIG_DIR"));
        let a = Agent::template("build", "PATH=/usr/bin:/bin CODEX_HOME=/opt/work exec /opt/bin/codex --model fast").unwrap();
        assert_eq!(a.name(), "codex");
        assert_eq!(a.settings["PATH"], "/usr/bin:/bin");
        assert_eq!(a.settings["CODEX_HOME"], "/opt/work");
        assert!(!a.remedy(Readiness::SignedOut).contains("/opt/work"));
        assert!(Agent::direct("./codex").in_dir(None).is_none());
        assert!(Agent::direct("./codex").in_dir(Some("/work")).is_some());
    }

    #[test]
    fn compound_and_ambiguous_commands_are_opaque() {
        for command in [
            "", "sh -c 'codex'", "cd /tmp && claude", "claude; echo hacked", "codex || other", "claude | cat",
            "codex $(touch surprise)", "claude `date`", "claude > file", "claude\nother", "CLAUDE_CONFIG_DIR=$HOME/alt claude",
            "CODEX_HOME=../local codex", "env -i claude", "BASH_ENV=/tmp/file claude",
            "codex --profile other", "claude --profile other", "wrapper claude", "sh /tmp/x=y/fake.sh",
            "claude # comment\nother", "CLAUDE_CONFIG_DIR=../other claude", "PATH=.:/bin claude",
        ] {
            assert!(Agent::template("review", command).is_none(), "{command}");
        }
        let changed_home = Agent::template("review", "HOME=/other claude -c").unwrap();
        assert!(changed_home.trust_env(&Env::new()).is_none());
        assert!(Agent::template("review", "codex -p another").is_none());
    }

    #[test]
    fn login_and_trust_have_different_requirements() {
        let model = Agent::template("review", "ANTHROPIC_MODEL=opus /path/claude # nightly").unwrap();
        assert!(!model.opaque_login && model.settings.is_empty());
        assert!(model.trust_env(&Env::new()).is_some());
        for command in ["FOO=1 BAR=x exec /path/claude", "claude --settings x.json", "ANTHROPIC_API_KEY=secret claude"] {
            let a = Agent::template("review", command).unwrap();
            assert!(a.opaque_login && a.settings.is_empty(), "{command}");
            assert!(a.trust_env(&Env::new()).is_some());
        }
        let a = Agent::template("review", "XDG_CONFIG_HOME=/other claude --settings x.json").unwrap();
        assert!(a.opaque_login && a.trust_env(&Env::new()).is_none());
        let a = Agent::template("build", "OPENAI_API_KEY=secret codex").unwrap();
        assert!(a.opaque_login && a.settings.is_empty());
    }

    #[test]
    fn a_success_can_signal_billing_without_disclosing_the_account() {
        let dir = std::env::temp_dir().join(format!("hp-method-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for name in ["claude", "codex"] {
            let file = dir.join(name);
            std::fs::write(&file, "#!/bin/sh\necho \"$ANSWER\" >&2\nexit \"$STATUS\"\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let check = |tool: &str, answer: &str, status: &str| {
            let out = Command::new("/bin/sh").env_clear().env("PATH", &dir)
                .env("ANSWER", answer).env("STATUS", status)
                .args(["-c", CHECK, "sh", "", "", tool, "login"]).output().unwrap();
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
            out.status.code().unwrap()
        };
        assert_eq!(check("codex", "Logged in using ChatGPT", "0"), 20);
        assert_eq!(check("codex", "API key configured - PRIVATE_CANARY", "0"), 21);
        assert_eq!(check("codex", "Logged in using another provider", "0"), 0);
        assert_eq!(check("codex", "Not logged in", "1"), 10);
        assert_eq!(check("codex", "Error loading configuration", "1"), 12);
        assert_eq!(check("codex", "Logged in using ChatGPT", "1"), 12);
        assert_eq!(check("claude", r#"{"loggedIn": false}"#, "1"), 10);
        assert_eq!(check("claude", "Error loading settings", "1"), 12);
        assert_eq!(check("codex", "error: unrecognized subcommand status", "1"), 12);
        assert_eq!(check("claude", "{\n  \"authMethod\": \"claude.ai\",\n  \"email\": \"canary@example.test\"\n}", "0"), 20);
        for method in ["api_key", "api_key_helper", "third_party"] {
            assert_eq!(check("claude", &format!(r#"{{"loggedIn":true,"authMethod":"{method}"}}"#), "0"), 21);
        }
        assert_eq!(check("claude", r#"{"authMethod":"unknown","email":"canary@example.test"}"#, "0"), 0);
        assert_eq!(check("claude", "Logged in using ChatGPT", "0"), 0);
        assert_eq!(check("claude", r#""authMethod":"claude.ai""#, "0"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn status_stays_on_target_and_checks_only_the_requested_executable() {
        let dir = std::env::temp_dir().join(format!("hp-agent-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let executable = dir.join("codex");
        std::fs::write(&executable, r#"#!/bin/sh
echo private-canary
echo private-canary >&2
[ "$STATUS" != 1 ] || echo 'Not logged in' >&2
[ "$*" = "login status" ] && [ "$CODEX_HOME" = "/work profile" ] || exit 99
exit "$STATUS"
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let check = |program: &str, status: &str| {
            let out = Command::new("/bin/sh").env_clear().env("PATH", &dir).env("STATUS", status)
                .args(["-c", CHECK, "sh", "", "", program, "login", "CODEX_HOME=/work profile"]).output().unwrap();
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
            out.status.code().unwrap()
        };
        assert_eq!(check("codex", "0"), 0);
        assert_eq!(check("codex", "1"), 10);
        assert_eq!(check("codex", "2"), 12);
        assert_eq!(check("codex", "124"), 14);
        assert_eq!(check("/does/not/exist/codex", "0"), 11, "never substitute a PATH match");
        assert_eq!(check("claude", "0"), 11);
        assert_eq!(check("/bin/sh", "0"), 12, "unknown programs get no login arguments");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
