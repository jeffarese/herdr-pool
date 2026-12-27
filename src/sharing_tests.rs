//! The shared policy and job contract at the boundary between two callers.

use crate::config::{self, Config, Defaults, MachineConf};
use crate::context::{JobContext, RepoRules, Repository, RULES_FILE};
use crate::error::Result;
use crate::git::Repo;
use crate::policy::{Documents, Limits, Policy, Snapshot, Work, DOC};
use crate::pool::{Load, Machine};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn machine(name: &str, id: &str) -> Machine {
    Machine {
        name: name.into(),
        on: (name != "local").then(|| name.into()),
        id: id.into(),
        host: "computer".into(),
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

fn both() -> Policy {
    Policy {
        agents: ["codex".into(), "custom-agent".into()].into(),
        lend_compute: true,
        helpers: ["helper-id".into()].into(),
        ..Policy::default()
    }
}

#[test]
fn roles_are_independent_and_pause_is_reversible() {
    let load = Load { ncpu: 4, load1: 1.0, mem_free: 50, ..Load::default() };
    let allowed = |p: &Policy, work| p.check(work, Limits::default(), 0, Some(&load)).is_ok();
    let mut p = Policy::default();
    let roles = |p: &Policy| (allowed(p, Work::Agent("codex")), allowed(p, Work::Compute));
    assert_eq!(roles(&p), (false, false));
    p.agents.insert("codex".into());
    assert_eq!(roles(&p), (true, false));
    assert!(!allowed(&p, Work::Agent("claude")));
    p.agents.clear();
    p.lend_compute = true;
    assert_eq!(roles(&p), (false, true));
    p = both();
    assert_eq!(roles(&p), (true, true));
    assert!(allowed(&p, Work::Agent("custom-agent")));
    p.paused = true;
    assert_eq!(roles(&p), (false, false));
    p.paused = false;
    assert_eq!(roles(&p), (true, true));
}

#[test]
fn count_memory_and_cpu_boundaries_by_kind() {
    let d = Limits::default();
    assert_eq!((d.max_agents, d.max_jobs, d.min_free_pct, d.max_load_per_core), (8, 2, 10, 1.0));
    let mut p = both();
    let at_limit = Load { ncpu: 4, load1: 4.0, mem_free: 10, ..Load::default() };
    let agent = |p: &Policy, used, load: &Load| p.check(Work::Agent("codex"), d, used, Some(load)).is_ok();
    let compute = |p: &Policy, used, load: &Load| p.check(Work::Compute, d, used, Some(load)).is_ok();
    assert!(agent(&p, 7, &at_limit) && compute(&p, 1, &at_limit));
    assert!(!agent(&p, 8, &at_limit) && !compute(&p, 2, &at_limit));
    for mem_free in [9, 101] {
        let low = Load { mem_free, ..at_limit.clone() };
        assert!(!agent(&p, 0, &low) && !compute(&p, 0, &low));
    }
    for (ncpu, load1) in [(4, 4.01), (0, 0.0), (1, -1.0), (4, f64::NAN), (4, f64::INFINITY)] {
        let busy = Load { ncpu, load1, ..at_limit.clone() };
        assert!(agent(&p, 0, &busy) && !compute(&p, 0, &busy));
    }
    for work in [Work::Compute, Work::Agent("codex")] {
        assert!(p.check(work, d, 0, None).is_err());
    }
    p.limits.max_jobs = 0;
    assert!(agent(&p, 0, &at_limit) && !compute(&p, 0, &at_limit));
    p.limits = Limits { max_agents: 0, ..d };
    assert!(!agent(&p, 0, &at_limit) && compute(&p, 0, &at_limit));
}

#[test]
fn caller_limits_can_only_narrow_and_invalid_thresholds_are_rejected() {
    let cfg = config::parse(
        r#"
        [defaults]
        local = false
        max_agents = 1
        max_jobs = 20
        min_free_pct = 1
        max_load_per_core = 0.75
        [machine.studio]
        max_agents = 20
        max_jobs = 1
        min_free_pct = 30
        max_load_per_core = 3.0
        disabled = true
        tags = ["gpu"]
        root = "~/build"
        weight = 1.75
    "#,
    )
    .unwrap();
    let m = cfg.machine("studio");
    assert!(!cfg.defaults.local && m.disabled);
    assert_eq!(m.root.as_deref(), Some("~/build"));
    assert_eq!(m.tags, ["gpu"]);
    assert_eq!(m.weight, Some(1.75));
    let shared = Limits::default();
    let first = Limits::for_caller(&cfg.defaults, &MachineConf::default());
    let second = Limits::for_caller(&cfg.defaults, &m);
    assert_eq!(shared.narrow(first), Limits { max_agents: 1, max_load_per_core: 0.75, ..shared });
    assert_eq!(shared.narrow(second), Limits { max_jobs: 1, min_free_pct: 30, ..shared });
    assert_eq!(shared.narrow(first).narrow(second), second.narrow(first).narrow(shared));
    for setting in [
        "min_free_pct = 101",
        "min_free_pct = -1",
        "max_load_per_core = 0.0",
        "max_load_per_core = -1.0",
        "max_load_per_core = nan",
        "max_load_per_core = inf",
        "max_jobs = -1",
    ] {
        for section in ["defaults", "machine.studio"] {
            assert!(config::parse(&format!("[{section}]\n{setting}")).is_err(), "{section} {setting}");
        }
    }
}

/// One core as seen from itself and from callers with different aliases.
/// Model hc's compare-and-swap, including absence at version zero.
#[derive(Default)]
struct Core {
    value: Value,
    version: u64,
    writes: usize,
}

impl Documents for Core {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)> {
        assert!(matches!(on, None | Some("studio" | "office")));
        assert_eq!(name, DOC);
        assert_ne!(name, crate::sync::DOC);
        Ok((self.value.clone(), self.version))
    }

    fn set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> Result<bool> {
        self.get(on, name)?;
        self.writes += 1;
        if self.version != version {
            return Ok(false);
        }
        self.value = value.clone();
        self.version += 1;
        Ok(true)
    }
}

#[test]
fn callers_share_policy_and_reservations_without_overwriting_each_other() {
    let mut core = Core::default();
    let a = machine("studio", "host-id");
    let b = machine("office", "host-id");
    let local = machine("local", "host-id");
    let initial = Snapshot::read(&mut core, &a).unwrap();
    assert!(initial.policy().is_none() && initial.reservations().is_empty());
    assert_eq!(core.writes, 0);
    initial.save_policy(&mut core, &a, Some(both())).unwrap();
    assert!(initial.save_policy(&mut core, &b, None).is_err());
    let edit = Snapshot::read(&mut core, &b).unwrap();
    assert_eq!(edit.policy(), Some(&both()));
    let start = Snapshot::read(&mut core, &local).unwrap();
    let held = [("operation".into(), json!({"kind":"cmd", "state":"starting"}))].into();
    assert!(start.save_reservations(&mut core, &local, held).unwrap());
    let paused = Policy { paused: true, ..both() };
    let conflict = edit.save_policy(&mut core, &b, Some(paused.clone())).unwrap_err();
    assert!(conflict.msg.contains("Reload"));
    let current = Snapshot::read(&mut core, &b).unwrap();
    assert_eq!(current.policy(), Some(&both()));
    assert_eq!(current.reservations()["operation"]["state"], "starting");
    current.save_policy(&mut core, &b, Some(paused.clone())).unwrap();
    assert!(!current.save_reservations(&mut core, &a, Default::default()).unwrap());
    let saved = Snapshot::read(&mut core, &a).unwrap();
    assert_eq!(saved.policy(), Some(&paused));
    assert_eq!(saved.reservations(), current.reservations());
    saved.save_policy(&mut core, &local, None).unwrap();
    let off = Snapshot::read(&mut core, &a).unwrap();
    assert!(off.policy().is_none());
    assert_eq!(off.reservations(), saved.reservations());
}

#[test]
fn unknown_or_wrong_core_documents_are_never_replaced() {
    let mut core = Core::default();
    let m = machine("studio", "host-id");
    let empty = Snapshot::read(&mut core, &m).unwrap();
    empty.save_policy(&mut core, &m, Some(both())).unwrap();
    let snapshot = Snapshot::read(&mut core, &m).unwrap();
    let bad = Limits { max_load_per_core: f64::NAN, ..Limits::default() };
    assert!(snapshot.save_policy(&mut core, &m, Some(Policy { limits: bad, ..both() })).is_err());
    let other = machine("studio", "another-id");
    assert!(snapshot.save_policy(&mut core, &other, None).is_err());
    assert!(Snapshot::read(&mut core, &other).is_err());
    let good = core.value.clone();
    for (key, value) in [("schema", json!(2)), ("reservations", Value::Null), ("new_field", json!(true))] {
        core.value = good.clone();
        core.value[key] = value;
        assert!(Snapshot::read(&mut core, &m).is_err());
    }
    core.value = good;
    core.value.as_object_mut().unwrap().remove("policy");
    assert!(Snapshot::read(&mut core, &m).is_err());
    core.value = Value::Null;
    assert!(Snapshot::read(&mut core, &m).is_err());
    assert_eq!(core.writes, 1);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("herdr-pool-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn repo_rules_can_veto_but_cannot_grant_or_replace_legacy_settings() {
    let dir = Scratch::new("rules");
    let file = dir.0.join(RULES_FILE);
    assert_eq!(RepoRules::read(&dir.0).unwrap(), RepoRules::default());
    fs::write(dir.0.join(".herdr-pool.toml"), "setup = 'npm ci'\ntest = 'npm test'\n").unwrap();
    fs::write(
        &file,
        r#"
        local_commands = ["cargo"]
        requires = [".env"]
        outputs = ["dist/index.js"]
    "#,
    )
    .unwrap();
    let rules = RepoRules::read(&dir.0).unwrap();
    assert!(rules.requires_local("cargo"));
    assert!(rules.requires_local("/usr/bin/cargo"));
    assert!(!rules.requires_local("npm"));
    assert!(rules.requires.contains(".env") && rules.outputs.contains("dist/index.js"));
    let legacy = Config::default().repo(&[], &dir.0);
    assert_eq!(legacy.setup.as_deref(), Some("npm ci"));
    assert_eq!(legacy.test.as_deref(), Some("npm test"));
    fs::write(&file, "local_only = true").unwrap();
    assert!(RepoRules::read(&dir.0).unwrap().requires_local("npm"));
    for rule in [
        "helpers = ['unknown']",
        "agents = ['claude']",
        "commands = ['sh']",
        "setup = 'sh'",
        "local_commands = ['../cargo']",
        "requires = ['/etc/config']",
        "outputs = ['../outside']",
        "outputs = ['.git/config']",
        "outputs = ['dist/../x']",
        "outputs = ['.']",
    ] {
        fs::write(&file, rule).unwrap();
        assert!(RepoRules::read(&dir.0).is_err(), "{rule}");
    }
    fs::remove_file(&file).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".herdr-pool.toml", &file).unwrap();
        assert!(RepoRules::read(&dir.0).is_err());
    }
}

#[cfg(unix)]
#[test]
fn shared_setup_refuses_links_and_redacts_parse_errors() {
    let dir = Scratch::new("settings");
    let root = dir.0.join("tree");
    fs::create_dir(&root).unwrap();
    let repo = Repo { root: root.clone(), key: "my-project".into(), names: vec![], origin: None };
    let config = Config::default();
    let outside = dir.0.join("outside");
    fs::write(&outside, "setup = 'ACCOUNT_MARKER'").unwrap();
    let file = root.join(".herdr-pool.toml");
    std::os::unix::fs::symlink(&outside, &file).unwrap();
    assert!(Repository::capture(&repo, &config, false, true).is_err());
    let skip = Repository::capture(&repo, &config, false, false).unwrap();
    assert_eq!(skip.setup.as_deref(), Some(""));
    fs::remove_file(&file).unwrap();
    fs::write(&file, "ACCOUNT_MARKER = 0").unwrap();
    let err = Repository::capture(&repo, &config, false, true).unwrap_err();
    assert!(!err.msg.contains("ACCOUNT_MARKER"));
}

#[test]
fn adding_helpers_respects_disabled_machines_and_defaults_local() {
    let defaults = Defaults { local: false, ..Defaults::default() };
    let mut job = JobContext::new("helper-id", &machine("studio", "host-id"), &defaults, None).unwrap();
    let local = machine("local", "helper-id");
    assert!(job.add_helper(&both(), &local, &defaults).is_err());
    let mut remote = machine("office", "helper-id");
    remote.conf.disabled = true;
    assert!(job.add_helper(&both(), &remote, &defaults).is_err());
    assert_eq!(job.targets.len(), 1);
}

#[test]
fn job_keeps_an_originless_key_settings_and_ids_across_aliases() {
    let dir = Scratch::new("context");
    let root = dir.0.join("original");
    fs::create_dir(&root).unwrap();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-qm", "root", "--allow-empty"]);
    fs::write(root.join(".herdr-pool.toml"), "setup = 'from-file'\nsetup_when = ['lock']\ntest = 'ACCOUNT_MARKER'")
        .unwrap();
    fs::write(root.join(RULES_FILE), "local_commands = ['make']").unwrap();
    let mut repo = Repo::find(&root).unwrap();
    assert!(repo.origin.is_none());
    assert!(repo.key.starts_with("original-"));
    let cfg = config::parse(
        r#"
        [defaults]
        agents = ["ACCOUNT_MARKER"]
        [repo.ORIGINAL]
        setup = "npm ci --prefer-offline"
        [repo.other]
        setup = "ACCOUNT_MARKER"
        [machine.unrelated]
        root = "ACCOUNT_MARKER"
    "#,
    )
    .unwrap();
    let captured = Repository::capture(&repo, &cfg, true, true).unwrap();
    assert_eq!(captured.key, repo.key);
    assert_eq!(captured.setup.as_deref(), Some("npm ci --prefer-offline"));
    assert_eq!(captured.setup_when.as_ref().unwrap(), &["lock"]);
    assert!(captured.fresh && captured.rules.requires_local("make"));
    // Re-discovery inside a slot must never substitute "1" or a mirror origin.
    repo.origin = Some("https://ACCOUNT_MARKER@example.invalid/repo".into());
    let skip = Repository::capture(&repo, &cfg, false, false).unwrap();
    assert_eq!(skip.setup.as_deref(), Some(""));
    assert!(skip.setup_when.is_none() && !skip.fresh);
    assert_eq!(captured, Repository::capture(&repo, &cfg, true, true).unwrap());

    let host = machine("studio", "host-id");
    let mut job = JobContext::new("laptop-id", &host, &cfg.defaults, Some(captured)).unwrap();
    let mut helper = machine("desk", "helper-id");
    helper.conf.root = Some("~/cache".into());
    helper.conf.max_jobs = Some(1);
    assert!(job.add_helper(&Policy::default(), &helper, &cfg.defaults).is_err());
    job.add_helper(&both(), &helper, &cfg.defaults).unwrap();
    let mut alias = machine("office", "helper-id");
    assert!(job.add_helper(&both(), &alias, &cfg.defaults).is_err(), "different root");
    alias.conf.root = helper.conf.root.clone();
    job.add_helper(&both(), &alias, &cfg.defaults).unwrap();
    let bytes = job.encode().unwrap();
    let encoded = std::str::from_utf8(&bytes).unwrap();
    for absent in ["ACCOUNT_MARKER", "origin_url", "studio", "office", "desk", "template", "environment"] {
        assert!(!encoded.contains(absent), "{absent}");
    }
    let there = JobContext::decode(&bytes).unwrap();
    assert_eq!(there, job);
    assert_eq!(there.targets.len(), 2);
    assert_eq!(there.targets[&alias.id].limits.max_jobs, 1);
    assert_eq!(there.targets[&alias.id].root, "~/cache");
    let next = there.next_operation().unwrap();
    assert_eq!(next.parent_id, job.parent_id);
    assert_eq!(next.repo, job.repo);
    assert_ne!(next.operation_id, job.operation_id);
    assert_ne!(job.parent_id, job.operation_id);
    assert_ne!(next.operation_id, there.next_operation().unwrap().operation_id);
    let another = JobContext::new("laptop-id", &host, &cfg.defaults, None).unwrap();
    assert_ne!(another.parent_id, job.parent_id);
    assert_eq!(JobContext::decode(&another.encode().unwrap()).unwrap().repo, None);
}

#[test]
fn malformed_context_cannot_add_fields_or_smuggle_paths() {
    let job = JobContext::new("here", &machine("studio", "host-id"), &Defaults::default(), None).unwrap();
    let valid = serde_json::to_value(job).unwrap();
    for (field, value) in [
        ("schema", json!(2)),
        ("operation_id", json!("../../invalid")),
        ("host_id", json!("unknown")),
        ("parent_id", valid["operation_id"].clone()),
        ("account", json!("ACCOUNT_MARKER")),
    ] {
        let mut bad = valid.clone();
        bad[field] = value;
        assert!(JobContext::decode(&serde_json::to_vec(&bad).unwrap()).is_err());
    }
}
