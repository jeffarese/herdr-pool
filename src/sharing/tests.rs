use super::*;
use crate::args;
#[cfg(unix)]
use crate::capacity::{self, Install, Setup, SetupFailure};
use crate::config::MachineConf;
#[cfg(unix)]
use crate::context::{JobContext, Repository};
use crate::policy::DOC;
#[cfg(unix)]
use crate::policy::{Limits, Work};
use crate::pool::Me;
#[cfg(unix)]
use crate::pool::Load;
#[cfg(unix)]
use crate::readiness::{Agent, Arch, Connection, Os, Report};
use serde_json::{json, Value};
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
#[cfg(unix)]
use std::time::Instant;

fn world() -> World {
    let machines = [("local", "caller"), ("studio", "destination"), ("mini", "peer")].map(|(name, id)| Machine {
        name: name.into(),
        on: (name != "local").then(|| name.into()),
        id: id.into(),
        host: "fixture".into(),
        ssh: None,
        state: "connected".into(),
        why: None,
        version: String::new(),
        conf: MachineConf::default(),
        load: None,
        agents: 0,
        jobs: 0,
    });
    World {
        me: Me { id: "caller".into(), name: "laptop".into(), version: String::new() },
        machines: machines.into(),
        terminals: Vec::new(),
    }
}

#[derive(Default)]
struct Store {
    docs: BTreeMap<String, (Value, u64)>,
    fail_on: Option<String>,
    concurrent: bool,
}

impl Documents for Store {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)> {
        assert_eq!(name, DOC);
        Ok(self.docs.get(on.unwrap_or("local")).cloned().unwrap_or_default())
    }

    fn set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> Result<bool> {
        let target = on.unwrap_or("local");
        if self.fail_on.as_deref() == Some(target) {
            let (doc, version) = self.docs.get_mut("mini").unwrap();
            doc["reservations"]["new"] = json!({"retained":true});
            if self.concurrent {
                doc["policy"]["paused"] = true.into();
            }
            *version += 1;
            return Ok(false);
        }
        if self.get(on, name)?.1 != version {
            return Ok(false);
        }
        self.docs.insert(target.into(), (value.clone(), version + 1));
        Ok(true)
    }
}

fn selection(world: &World, argv: &str) -> Result<Selection> {
    let argv: Vec<_> = argv.split_whitespace().map(String::from).collect();
    let a = args::parse(&argv, &["share", "unshare", "yes"], &["host", "helper", "require", "on"], false)?;
    validate_flags(&a)?;
    let templates = json!({"templates":[{"name":"review","command":"exec claude --model opus"}]});
    Selection::from_args(&a, world, &Config::default(), &templates)
}

#[test]
fn explicit_roles_and_approvals_use_core_ids() {
    let w = world();
    let pick = selection(&w, "--share --host studio=codex,review --host laptop=codex --helper mini --yes").unwrap();
    let mut store = Store::default();
    let proposed = pick.changes(&mut store, &w).unwrap();
    assert!(store.docs.is_empty(), "review is read only");
    assert_eq!(plan::save(&mut store, &proposed).unwrap(), 3);
    for name in ["studio", "local"] {
        let policy = &store.docs[name].0["policy"];
        assert_eq!(policy["helpers"], json!(["peer"]));
        assert_eq!(policy["lend_compute"], true);
    }
    assert_eq!(store.docs["studio"].0["policy"]["agents"], json!(["claude", "codex"]));
    assert_eq!(store.docs["mini"].0["policy"]["agents"], json!([]));
    let repeat = pick.changes(&mut store, &w).unwrap();
    assert_eq!(plan::save(&mut store, &repeat).unwrap(), 0);
}

#[test]
fn bad_or_ambiguous_enrollment_never_writes() {
    let mut w = world();
    let mut store = Store::default();
    for invalid in [
        "--yes --share",
        "--yes --share --unshare",
        "--host studio=codex",
        "--unshare --on=",
        "--share --host nowhere=codex",
        "--share --host studio=unknown",
        "--share --host studio=codex,",
        "--share --host studio=codex --helper mini --require ../tool",
        "--share --yes=false --host studio=codex",
    ] {
        assert!(selection(&w, invalid).is_err(), "{invalid}");
    }
    w.machines[2].id = "destination".into();
    let pick = selection(&w, "--share --host studio=codex --helper mini --yes").unwrap();
    assert!(pick.changes(&mut store, &w).is_err());
    assert!(store.docs.is_empty());
}

#[test]
fn conflicting_saves_keep_concurrent_edits_and_reservations() {
    let w = world();
    let pick = selection(&w, "--share --host studio=codex --helper mini --yes").unwrap();
    for concurrent in [false, true] {
        let mut store = Store { fail_on: Some("studio".into()), concurrent, ..Default::default() };
        let proposals = pick.changes(&mut store, &w).unwrap();
        let err = plan::save(&mut store, &proposals).unwrap_err();
        assert!(err.msg.contains("studio"));
        assert!(!store.docs.contains_key("local"));
        let mini = &store.docs["mini"].0;
        assert_eq!(mini["reservations"]["new"]["retained"], true);
        if concurrent {
            assert_eq!(mini["policy"]["paused"], true);
            assert!(err.msg.contains("mini"));
        } else {
            assert!(mini["policy"].is_null());
        }
    }
}

/// Use the T5 hc stand-in and real checksum/installer to exercise a host
/// selected only by --host. No real core, credentials or profile involved.
#[cfg(unix)]
#[test]
fn host_only_cold_install_and_ready_tree() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("install fixture needs Python 3");
        return;
    }
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let dir = std::env::temp_dir().join(format!("pool-host-{}-{}", std::process::id(), crate::state::now_ms()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let tree = dir.join(".herdr-pool/trees/shop/1");
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("lock"), "first\n").unwrap();
    let bin = dir.join("hc");
    let script = std::env::current_dir().unwrap().join("tests/capacity_hc.py");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nexport HOME={}\nexec python3 -I -S {} \"$@\"\n",
            crate::out::quote(dir.to_str().unwrap()),
            crate::out::quote(script.to_str().unwrap())
        ),
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let mut hc = Hc::open(&bin, None).unwrap();
    let w = world();
    let host = &w.machines[1];
    let mut store = Store::default();
    let pick = selection(&w, "--share --host studio=codex --yes").unwrap();
    let changes = pick.changes(&mut store, &w).unwrap();
    plan::save(&mut store, &changes).unwrap();
    let repo = Repository {
        key: "shop".into(),
        fresh: false,
        setup: Some("cat lock >> runs".into()),
        setup_when: None,
        rules: Default::default(),
    };
    let job = JobContext::new("caller", host, &Default::default(), Some(repo)).unwrap();
    let env = Env::from([("PATH".into(), "/usr/bin:/bin".into())]);
    let install = Install { key: "shop", slot: 1, cmd: "cat lock >> runs", files: &["lock".into()], env: &env };
    for (enabled, max_jobs) in [(true, 2), (false, 2), (true, 0)] {
        let policy = &mut store.docs.get_mut("studio").unwrap().0["policy"];
        if enabled && max_jobs == 2 {
            assert_eq!(policy["lend_compute"], true);
        } else {
            policy["lend_compute"] = enabled.into();
            policy["limits"]["max_jobs"] = max_jobs.into();
        }
        let repeat = pick.changes(&mut store, &w).unwrap();
        assert!(repeat.iter().all(|c| !c.changed()));
        let saved = repeat.iter().find(|c| c.index == 1).unwrap().after.clone();
        Snapshot::read(&mut hc, host).unwrap().save_policy(&mut hc, host, saved).unwrap();
        let now = Instant::now();
        let report = Report {
            core_id: host.id.clone(),
            connection: Connection::Connected,
            failure: None,
            observed_at: now,
            os: Os::Linux,
            arch: Arch::X86_64,
            load: Some(Load { ncpu: 4, load1: 1.0, mem_free: 80, ..Load::default() }),
            tools: BTreeMap::new(),
            agents: [("codex".into(), Agent { state: AgentState::SignedIn, checked_at: now })].into(),
        };
        let req = capacity::Request { work: Work::Agent("codex"), caller: Limits::default(), needs: &[], pinned: false, report: &report };
        let mut agent = capacity::reserve(&mut hc, host, &job, req).unwrap();
        fs::write(tree.join("lock"), "first\n").unwrap();
        let result = agent.setup(&mut hc, host, &job, req, &install).unwrap();
        if enabled && max_jobs > 0 {
            assert!(matches!(result, Setup::Ran));
        } else {
            assert!(matches!(result, Setup::Warm));
            fs::write(tree.join("lock"), "changed\n").unwrap();
            let reason = if enabled { "job limit reached" } else { "does not lend compute" };
            let cold = agent.setup(&mut hc, host, &job, req, &install);
            assert!(matches!(cold, Err(SetupFailure::NeverStarted(e)) if e.msg == reason));
        }
        agent.cancel(&mut hc, host).unwrap();
        assert_eq!(fs::read_to_string(tree.join("runs")).unwrap(), "first\n");
    }
}
