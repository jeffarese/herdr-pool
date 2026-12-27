use super::*;
use crate::config::{Defaults, MachineConf};
use base64::Engine;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn nested_container_limits_use_actual_headroom() {
    let dir = Fixture::new();
    let child = dir.0.join("child");
    fs::create_dir(&child).unwrap();
    fs::write(dir.0.join("cpu.max"), "600000 100000\n").unwrap();
    fs::write(child.join("cpu.max"), "max 100000\n").unwrap();
    fs::write(dir.0.join("memory.max"), "8589934592\n").unwrap();
    fs::write(dir.0.join("memory.current"), "6442450944\n").unwrap();
    let check = || {
        let script = format!(
            "{}\ncpus=18; bytes=68719476736; available=60000000000; hp_limits \"$1\" \"$1/child\"; echo \"$cpus $bytes $free\"",
            HOST.split_once("# Run on the candidate").unwrap().0
        );
        Command::new("sh").args(["-c", &script, "sh"]).arg(&dir.0).output().unwrap().stdout
    };
    assert_eq!(check(), b"6 8589934592 25\n");
    fs::write(child.join("cpu.max"), "50000 100000\n").unwrap();
    fs::write(child.join("memory.max"), "4294967296\n").unwrap();
    fs::write(child.join("memory.current"), "4300000000\n").unwrap();
    assert_eq!(check(), b"1 4294967296 0\n");
}

#[test]
fn invalid_load_is_not_idle() {
    for input in ["0 1 50", "2 NaN 50", "2 inf 50", "2 -1 50", "2 1 101", "1 - 50"] {
        assert!(pool::parse_load(input).is_none());
    }
}

fn machine(name: &str) -> Machine {
    Machine {
        name: name.into(),
        on: Some(name.into()),
        id: format!("id-{name}"),
        host: "fixture".into(),
        ssh: None,
        state: "connected".into(),
        why: None,
        version: String::new(),
        conf: MachineConf::default(),
        load: None,
        agents: 0,
        jobs: 0,
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hp ready {}-{}-{id}", std::process::id(), state::now_ms()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir)
    }

    fn program(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn host() -> Self {
        let dir = Self::new();
        dir.program(
            "login",
            r#"echo ACCOUNT_MARKER
echo ACCOUNT_MARKER >&2
printf '__HERDR_POOL_PATH__%s:/bin:/usr/bin__\n' "$HOME""#,
        );
        dir.program("uname", r#"case $1 in -s) echo Darwin ;; -m) echo arm64 ;; esac"#);
        // Linux has none: without it /usr/bin/python3 looks like Apple's stub.
        dir.program("xcode-select", "exit 0");
        dir.program(
            "sysctl",
            r#"case $2 in
hw.ncpu) echo 8 ;;
vm.loadavg) echo '{ 2.50 1.0 0.9 }' ;;
kern.memorystatus_level) echo 40 ;;
hw.memsize) echo 17179869184 ;;
machdep.cpu.brand_string) echo 'Test CPU' ;;
esac"#,
        );
        for agent in Defaults::default().agents.iter().chain(["custom", "git"].map(String::from).iter()) {
            dir.program(
                agent,
                r#"name=$(basename "$0")
printf '%s %s\n' "$name" "$*" >> "$HOME/calls"
if read -r input; then echo "unexpected input" >> "$HOME/calls"; exit 2; fi
case "$name $*" in
  'codex login status') ;;
  'claude auth status --json') echo ACCOUNT_MARKER >&2 ;;
  *) echo 'Interactive prompt ACCOUNT_MARKER'; exit 2 ;;
esac
case "$name $MODE" in
  'codex ok') echo 'Logged in using an API key - ACCOUNT_MARKER' >&2 ;;
  'codex chat') echo 'Logged in using ChatGPT' >&2 ;;
  'codex out') echo 'Not logged in' >&2; exit 1 ;;
  'codex expired') echo 'Token expired ACCOUNT_MARKER' >&2; exit 1 ;;
  'claude ok'|'claude chat') printf '{\n  "loggedIn": true,\n  "email":"ACCOUNT_MARKER"}\n' ;;
  'claude out') echo '{"loggedIn":false,"email":"ACCOUNT_MARKER"}'; exit 1 ;;
  'claude expired') echo '{"loggedIn":false,"error":"session expired ACCOUNT_MARKER"}'; exit 1 ;;
  'claude nested') echo '{"account":{"loggedIn":true}}' ;;
  'claude string') echo '{"loggedIn":"true"}' ;;
  *' unknown') echo 'Interactive prompt ACCOUNT_MARKER'; exit 2 ;;
  *) echo '1.2.3' ;;
esac"#,
            );
        }
        dir
    }

    fn execute(&self, m: &Machine, checks: &[Check], mode: &str) -> Result<String, Failure> {
        let (script, env) = script_for(m, None, checks);
        assert!(env.is_empty(), "the cold peer must find its own login PATH");
        let args = checks.iter().flat_map(Check::args).collect::<Vec<_>>();
        assert!(!format!("{args:?}{script}").contains("ACCOUNT_MARKER"));
        let out = Command::new("/bin/sh")
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .env("SHELL", self.0.join("login"))
            .env("PATH", "/bin:/usr/bin")
            .env("MODE", mode)
            .env("TOKEN", "ACCOUNT_MARKER")
            .args(["-c", &script, "probe"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let reply = String::from_utf8(out.stdout).unwrap();
        assert!(!reply.contains("ACCOUNT_MARKER") && !reply.contains("prompt"));
        assert!(!reply.contains(self.0.to_str().unwrap()));
        Ok(reply)
    }

    fn run(&self, cache: &mut Cache, m: &Machine, request: &Request, mode: &str) -> Report {
        let mut result = None;
        // This runs actual programs, slow to start on a busy computer. Tests
        // of the time limit use a stand-in for them.
        let limit = Deadline::new(Instant::now() + Duration::from_secs(30));
        cache.probe_with(&[m], request, &limit, |_, report| result = Some(report), |m, checks| self.execute(m, checks, mode));
        let result = result.unwrap();
        assert_eq!(result.failure, None);
        assert!(!format!("{result:?}{:?}", cache.logins).contains("ACCOUNT_MARKER"));
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn candidate_reduces_status_locally_and_never_asks_an_unknown_agent_to_log_in() {
    let dir = Fixture::host();
    let mut request = Request { agents: Defaults::default().agents.into_iter().collect(), ..Request::default() };
    request.agents.extend(["custom".into(), "absent-agent".into()]);
    request.tools.extend(["git".into(), "true".into(), "./git".into(), "missing-tool".into()]);
    let mut policy = Policy::default();
    let report = dir.run(&mut Cache::default(), &machine("desk"), &request, "ok");
    assert_eq!(report.os, Os::MacOs);
    assert_eq!(report.arch, Arch::Arm64);
    let load = report.load.as_ref().unwrap();
    assert_eq!((load.ncpu, load.load1, load.mem_free, load.mem_gb), (8, 2.5, 40, 16.0));
    assert!(report.tools["git"] && report.tools["true"]);
    assert!(!report.tools["missing-tool"] && !report.tools["./git"]);
    assert_eq!(report.agent("absent-agent"), AgentState::Missing);
    assert_eq!(report.agent("absent-agent").installed(), Some(false));
    for agent in request.agents.iter().filter(|name| *name != "absent-agent") {
        assert_eq!(report.agent(agent).installed(), Some(true));
        assert!(!report.can_host(agent, &policy));
        match agent.as_str() {
            "codex" | "claude" => assert_eq!(report.agent(agent), AgentState::SignedIn),
            _ => assert_eq!(report.agent(agent).label(), "unverified"),
        }
        policy.agents.insert(agent.clone());
        assert!(report.can_host(agent, &policy));
    }
    policy.paused = true;
    assert!(!report.can_host("custom", &policy));
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap(), "claude auth status --json\ncodex login status\n");
}

#[test]
fn a_version_an_error_or_a_malformed_status_never_proves_login() {
    let dir = Fixture::host();
    let agents = BTreeSet::from(["codex".to_owned(), "claude".to_owned()]);
    let policy = Policy { agents: agents.clone(), ..Policy::default() };
    let request = Request { agents, ..Request::default() };
    for (mode, expected) in [
        ("chat", AgentState::SignedIn),
        ("out", AgentState::SignedOut),
        ("expired", AgentState::Expired),
        ("unknown", AgentState::Unverified),
        ("nested", AgentState::Unverified),
        ("string", AgentState::Unverified),
        ("version", AgentState::Unverified),
    ] {
        let result = dir.run(&mut Cache::default(), &machine("desk"), &request, mode);
        for name in &request.agents {
            assert_eq!(result.connection, Connection::Connected);
            assert_eq!(result.agent(name), expected, "{name} {mode}");
            assert_eq!(result.can_host(name, &policy), expected == AgentState::SignedIn);
        }
    }
}

#[test]
fn template_probes_the_exact_absolute_executable_and_keeps_settings_local() {
    let dir = Fixture::host();
    let path = dir.0.join("claude").display().to_string();
    let templates = json!({"templates":[{"name":"review", "command":format!("env KEY='ACCOUNT_MARKER more' exec '{path}' --model opus")}]});
    let target = Program::resolve("review", &templates, &Defaults::default());
    let request = Request::for_program(&target);
    let report = dir.run(&mut Cache::default(), &machine("desk"), &request, "ok");
    assert_eq!(target.name(), "claude");
    assert_eq!(report.agent(&path), AgentState::SignedIn);
    assert!(report.can_host(&path, &Policy { agents: ["claude".into()].into(), ..Policy::default() }));
    let missing = Program::resolve("/not-installed/claude", &Value::Null, &Defaults::default());
    let report = dir.run(&mut Cache::default(), &machine("desk"), &Request::for_program(&missing), "ok");
    assert_eq!(report.agent(&missing.executable), AgentState::Missing);
}

#[test]
fn cache_is_per_core_and_agent_with_no_stale_success_after_refresh_or_failure() {
    let dir = Fixture::host();
    let mut cache = Cache::default();
    let mut request = Request { agents: ["codex".into()].into(), ..Request::default() };
    let mut alias = machine("other-name");
    let host = machine("host");
    alias.id.clone_from(&host.id);
    let first = dir.run(&mut cache, &host, &request, "ok");
    let hit = dir.run(&mut cache, &alias, &request, "ok");
    assert_eq!(hit.agents["codex"].checked_at, first.agents["codex"].checked_at);
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap().lines().count(), 1);
    let different = dir.run(&mut cache, &machine("other"), &request, "out");
    assert_eq!(different.agent("codex"), AgentState::SignedOut);
    request.agents.insert("claude".into());
    let separate = dir.run(&mut cache, &host, &request, "out");
    assert_eq!(separate.agent("claude"), AgentState::SignedOut);
    request.refresh = true;
    let out = dir.run(&mut cache, &alias, &request, "out");
    assert_eq!(out.agent("codex"), AgentState::SignedOut);
    request.refresh = false;
    assert_eq!(dir.run(&mut cache, &host, &request, "out").agent("codex"), AgentState::SignedOut);
    dir.run(&mut cache, &host, &request, "ok");
    cache.logins.get_mut(&host.id).unwrap().get_mut("codex").unwrap().checked_at -= TTL;
    assert_eq!(dir.run(&mut cache, &host, &request, "expired").agent("codex"), AgentState::Expired);
    dir.run(&mut cache, &host, &request, "ok");
    cache.probe_with(
        &[&alias],
        &request,
        &deadline(),
        |_, r| assert_eq!(r.failure, Some(Failure::Transport)),
        |_, _| Err(Failure::Transport),
    );
    assert_eq!(dir.run(&mut cache, &host, &request, "out").agent("codex"), AgentState::SignedOut);
    dir.run(&mut cache, &host, &request, "ok");
    fs::remove_file(dir.0.join("codex")).unwrap();
    assert_eq!(dir.run(&mut cache, &host, &request, "ok").agent("codex"), AgentState::Missing);
    assert!(!fs::read_to_string(dir.0.join("calls")).unwrap().contains("--version"));
}

#[test]
fn disconnected_routes_are_distinct_from_agent_sign_out() {
    let mut machines = [machine("a"), machine("b"), machine("c")];
    let expected = [Connection::Unreachable, Connection::NeedsLogin, Connection::Connecting];
    for (m, state) in machines.iter_mut().zip(["unreachable", "needs_login", "connecting"]) {
        m.state = state.into();
        m.why = Some("ACCOUNT_MARKER".into());
    }
    let mut received = vec![];
    Cache::default().probe_with(
        &machines.iter().collect::<Vec<_>>(),
        &Request::default(),
        &deadline(),
        |_, r| {
            assert_eq!(r.failure, Some(Failure::Disconnected));
            assert_eq!(r.agent("codex"), AgentState::Unavailable);
            assert_eq!(r.agent("codex").installed(), None);
            assert!(!format!("{r:?}").contains("ACCOUNT_MARKER"));
            received.push(r.connection);
        },
        |_, _| panic!("should not call a disconnected peer"),
    );
    assert_eq!(received, expected);
}

#[test]
fn platform_load_and_tool_failures_are_independent() {
    let host = machine("host");
    let tools = Request { tools: ["git".into()].into(), ..Request::default() };
    let checks = checks(&tools, None);
    let win = parse(&host, &checks, "Windows x86_64\n32 1.5 68 34277765120 Windows\ninstalled\n").unwrap();
    assert_eq!((win.os, win.arch), (Os::Windows, Arch::X86_64));
    let r = parse(&host, &checks, "WSL x86_64\n0 - 20 0\ninstalled\n").unwrap();
    assert_eq!((r.os, r.arch), (Os::Wsl, Arch::X86_64));
    assert!(r.load.is_none() && r.tools["git"]);
    let r = parse(&host, &checks, "Linux aarch64\n2 0.5 87 0\nmissing\n").unwrap();
    assert_eq!((r.os, r.arch), (Os::Linux, Arch::Arm64));
    assert!(r.load.is_some() && !r.tools["git"]);
    let r = parse(&host, &checks, "weird weird\n- - - 0\nmissing\n").unwrap();
    assert_eq!((r.os, r.arch), (Os::Unknown, Arch::Unknown));
    for bad in ["", "Darwin arm64\n", "Linux x86_64\n8 1 77\nACCOUNT_MARKER\n", "WSL x86_64\n2 1 55\ninstalled\nextra\n"] {
        assert_eq!(parse(&host, &checks, bad).unwrap_err(), Failure::InvalidResponse);
    }
}

fn fake_hc(dir: &Fixture) -> PathBuf {
    let data = base64::engine::general_purpose::STANDARD.encode("Linux x86_64\n8 1 50 0\nsigned_in\n");
    let result = json!({"id":1, "result":{"code":0, "stdout":data}});
    let broken = json!({"id":1, "error":{"message":"ACCOUNT_MARKER","data":{"kind":"error"}}});
    // Real pipes and child lifetime. Leave the first reply half-written, then
    // block on input. A timeout passed only to machine.exec cannot stop this.
    dir.program(
        "fake-hc",
        &format!(
            r#"
test "$1" = connect || exit 2
IFS= read -r line
case "$line" in
  *--version*) exit 3 ;;
  *'"on":"a-stuck"'*) printf '{{"id":1,'; IFS= read -r more ;;
  *'"on":"broken"'*) echo ACCOUNT_MARKER >&2; echo '{broken}' ;;
  *'"method":"machine.exec"'*) echo '{result}' ;;
  *) exit 4 ;;
esac"#
        ),
    )
}

#[test]
fn three_core_transport_deadline_and_progress() {
    let dir = Fixture::new();
    let bin = fake_hc(&dir);
    let request = Request { agents: ["codex".into()].into(), ..Request::default() };
    let (a, b, c) = (machine("a-stuck"), machine("b"), machine("c"));
    let mut cache = Cache::default();
    let mut responses = vec![];
    let start = Instant::now();
    let budget = deadline();
    cache.probe_with(
        &[&a, &b, &c],
        &request,
        &budget,
        |m, report| responses.push((m.name.clone(), start.elapsed(), report)),
        |m, checks| {
            let mut hc = Hc::open(&bin, Some(budget.clone())).unwrap();
            fetch(&mut hc, m, checks, None, &budget)
        },
    );
    let elapsed = start.elapsed();
    assert_eq!(responses.len(), 3);
    for (_, latency, report) in &responses[..2] {
        assert!(*latency < BUDGET, "should publish before the stall ends");
        assert_eq!(report.agent("codex"), AgentState::SignedIn);
    }
    let (name, _, stalled) = &responses[2];
    assert_eq!(name, "a-stuck");
    assert_eq!(stalled.connection, Connection::Connected);
    assert_eq!(stalled.failure, Some(Failure::TimedOut));
    assert!(stalled.load.is_none() && !cache.logins.contains_key(&a.id));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    eprintln!("first peer {:?}, three peers including stall {elapsed:?}", responses[0].1);
}

#[test]
fn caller_cancellation_stops_transport_and_sanitizes_errors() {
    let dir = Fixture::new();
    let bin = fake_hc(&dir);
    let budget = deadline();
    let start = Instant::now();
    let mut received = vec![];
    Cache::default().probe_with(
        &[&machine("a-stuck"), &machine("broken")],
        &Request::default(),
        &budget,
        |_, report| {
            assert!(!format!("{report:?}").contains("ACCOUNT_MARKER"));
            received.push(report.failure.unwrap());
            budget.cancel();
        },
        |m, checks| {
            let Ok(mut hc) = Hc::open(&bin, Some(budget.clone())) else { return Err(Failure::Cancelled) };
            fetch(&mut hc, m, checks, None, &budget)
        },
    );
    assert_eq!(received, [Failure::Transport, Failure::Cancelled]);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_full_transport_input_pipe_is_also_bounded() {
    let dir = Fixture::new();
    let bin = dir.program("no-reader", "exec /usr/bin/head -c 10000000 /dev/zero");
    let start = Instant::now();
    let budget = Deadline::new(start + Duration::from_millis(200));
    let mut hc = Hc::open(&bin, Some(budget.clone())).unwrap();
    assert!(hc.call("machine.exec", json!({"data":"a".repeat(1024 * 1024)})).is_err());
    drop(hc);
    assert!(budget.remaining().is_zero());
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn fresh_sign_out_beats_a_cached_bare_name_and_aliases_probe_once() {
    let dir = Fixture::host();
    let mut cache = Cache::default();
    let host = machine("one");
    let mut alias = machine("two");
    alias.id.clone_from(&host.id);
    let mut request = Request { agents: ["codex".into()].into(), ..Request::default() };
    let mut seen = Vec::new();
    cache.probe_with(
        &[&host, &alias],
        &request,
        &deadline(),
        |m, r| {
            seen.push(m.name.clone());
            assert_eq!(r.agent("codex"), AgentState::SignedIn);
        },
        |m, checks| dir.execute(m, checks, "ok"),
    );
    assert_eq!(seen, ["one", "two"]);
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap().lines().count(), 1);
    let absolute = dir.0.join("codex").display().to_string();
    request.agents.insert(absolute.clone());
    let report = dir.run(&mut cache, &alias, &request, "out");
    let policy = Policy { agents: ["codex".into()].into(), ..Policy::default() };
    assert_eq!(report.agent(&absolute), AgentState::SignedOut);
    assert!(!report.can_host("codex", &policy));
    assert!(!cache.logins[&host.id].contains_key("codex"));
    request.agents.remove(&absolute);
    assert_eq!(dir.run(&mut cache, &host, &request, "out").agent("codex"), AgentState::SignedOut);
}

#[test]
fn stale_observations_and_unresolved_templates_cannot_admit_an_agent() {
    let m = machine("host");
    let policy = Policy { agents: ["codex".into()].into(), ..Policy::default() };
    let request = Request { agents: policy.agents.clone(), ..Request::default() };
    let mut report = parse(&m, &checks(&request, None), "Darwin arm64\n8 2 80\nsigned_in").unwrap();
    assert!(report.can_host("codex", &policy));
    report.agents.get_mut("codex").unwrap().checked_at -= TTL;
    assert!(!report.can_host("codex", &policy));
    assert_eq!(report.agent("codex"), AgentState::Unavailable);
    let templates = json!({"templates":[{"name":"codex","command":"exec $DYNAMIC_AGENT"}]});
    let target = Program::resolve("codex", &templates, &Defaults::default());
    let request = Request::for_program(&target);
    assert!(request.agents.is_empty() && request.tools.is_empty());
}

#[test]
fn cancellation_before_a_batch_opens_no_transports() {
    let m = machine("host");
    let budget = deadline();
    budget.cancel();
    let mut failures = vec![];
    Cache::default().probe_with(&[&m], &Request::default(), &budget, |_, r| failures.push(r.failure), |_, _| panic!("cancelled"));
    assert_eq!(failures, [Some(Failure::Cancelled)]);
}

#[test]
fn claude_without_python_can_report_the_supported_status_shape() {
    let dir = Fixture::new();
    std::os::unix::fs::symlink("/usr/bin/awk", dir.0.join("awk")).unwrap();
    let claude = dir.program("claude", r#"printf '%s\n' "$REPLY"; exit "$CODE""#);
    for (reply, code, expected) in [
        (r#"{"loggedIn":true,"email":"ACCOUNT_MARKER"}"#, "0", "signed_in"),
        ("{\n \"loggedIn\": true,\n \"authMethod\": \"oauth\",\n \"email\": null\n}", "0", "signed_in"),
        (r#"{"loggedIn":false}"#, "1", "signed_out"),
        (r#"{"loggedIn":true}"#, "1", "unverified"),
        (r#"{"loggedIn":true,"expired":true}"#, "0", "expired"),
        (r#"{"loggedIn":true,"loggedIn":false}"#, "0", "unverified"),
        (r#"{"loggedIn":true,garbage}"#, "0", "unverified"),
        (r#"{"loggedIn":true,"error":"failed"}"#, "0", "unverified"),
        (r#"{"account":{"loggedIn":true}}"#, "0", "unverified"),
        ("version 2.3.4", "0", "unverified"),
        ("session expired ACCOUNT_MARKER", "1", "expired"),
    ] {
        let out = Command::new("/bin/sh")
            .env_clear()
            .env("PATH", &dir.0)
            .env("CODE", code)
            .env("REPLY", reply)
            .args(["-c", &format!("{PYTHON}\n{AUTH}\nclaude_status \"$1\""), "probe"])
            .arg(&claude)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty());
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn cached_remote_paths_must_be_safe_and_load_only_probes_skip_login() {
    let host = machine("studio");
    let request = Request { agents: ["codex".into()].into(), ..Request::default() };
    let checks = checks(&request, None);
    let path = "/opt/tools:/usr/bin";
    let (script, env) = script_for(&host, Some(path), &checks);
    assert!(!script.contains(pool::LOGIN_PATH));
    assert_eq!(env, Env::from([("PATH".into(), path.into())]));
    let (script, env) = script_for(&host, Some("/opt/SECRET_MARKER"), &checks);
    assert!(script.contains(pool::LOGIN_PATH) && !script.contains("SECRET_MARKER"));
    assert!(env.is_empty());
    let (script, env) = script_for(&host, Some(path), &[]);
    assert!(!script.contains(pool::LOGIN_PATH) && !script.contains("auth status") && !script.contains("login status"));
    assert!(env.is_empty());
}

#[test]
fn agp_requires_a_usable_pick_for_the_exact_provider() {
    let dir = Fixture::host();
    dir.program("agp", r#"test "$*" = "status --json" || exit 1
expire=4102444800
case "$MODE" in
 stale) MODE=true; expire=1 ;;
 bad) echo 'not JSON ACCOUNT_MARKER'; exit 0 ;;
 none) echo '{"views":[]}'; exit 0 ;;
esac
cat <<EOF
{"picks":{"claude":{"chosen":"a"},"codex":{"chosen":"b"}},"views":[
 {"profile_id":"a","identity":{"email":"ACCOUNT_MARKER","tool":"claude"},"in_pool":true,"usable":$MODE,
  "limited":null,"token":{"Valid":{"expires_at":$expire}}},
 {"profile_id":"b","identity":{"tool":"codex"},"in_pool":true,"usable":$MODE,
  "limited":null,"token":{"Expired":{"since":123}}}]}
EOF"#);
    let agent = machine("studio");
    let policy = Policy { agents: ["agp".into(), "agp-codex".into()].into(), ..Default::default() };
    let request = Request { agents: policy.agents.clone(), ..Default::default() };
    let report = dir.run(&mut Cache::default(), &agent, &request, "true");
    assert!(report.can_host("agp", &policy));
    // Idle: its access token ran out, and its next run renews it.
    assert!(report.can_host("agp-codex", &policy));
    let report = dir.run(&mut Cache::default(), &agent, &request, "false");
    assert_eq!(report.agent("agp-codex"), AgentState::Expired);
    for mode in ["false", "bad", "none", "stale"] {
        let report = dir.run(&mut Cache::default(), &agent, &request, mode);
        assert!(!report.can_host("agp", &policy));
    }
}

#[test]
fn launcher_and_provider_are_distinct_permissions() {
    let defaults = Defaults::default();
    let launch = |words: &str| Program::launch(&words.split(' ').map(String::from).collect::<Vec<_>>(), &Value::Null, &defaults);
    let p = launch("agp codex exec fix").unwrap();
    assert_eq!(p.kind, Kind::Agent);
    assert_eq!(p.name(), "agp-codex");
    assert_eq!(launch("agp -p test").unwrap().name(), "agp");
    assert!(launch("agp --as private").is_err());
    assert!(launch("agp codex --accounts=a,b").is_err());
    assert!(launch("agp settings").is_err());
    assert!(launch("agp status --json").is_err());
    let templates = json!({"templates":[{"name":"agent","command":"agp codex"}]});
    let template = Program::launch(&["agent".into()], &templates, &defaults).unwrap();
    assert!(template.template);
    assert_eq!(template.name(), "agp-codex");
    for bad in ["agp-codex", "/bin/agp-codex task", "agp --as unknown"] {
        let templates = json!({"templates":[{"name":"agent","command":bad}]});
        assert!(Program::launch(&["agent".into()], &templates, &defaults).is_err());
    }
}
