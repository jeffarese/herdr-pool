use super::*;
use crate::capacity;

use crate::pool::{Machine, Me, World, AGENT, HOST, JOB, KIND, OPERATION, PARENT};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const P: &str = "11111111111111111111111111111111";
const A: &str = "22222222222222222222222222222222";
const CHECK: &str = "33333333333333333333333333333333";
const PREP: &str = "44444444444444444444444444444444";

fn entry(op: &str, state: State) -> Entry {
    Entry::for_ids(P, op, "studio-id", Kind::Check, state)
}

fn job() -> JobContext {
    let world = world();
    let mut job = JobContext::new("laptop-id", &world.machines[1], &Default::default(), None).unwrap();
    job.operation_id = A.into();
    job.parent_id = P.into();
    job
}

struct Store {
    doc: Value,
    version: u64,
    conflict: bool,
}

impl Store {
    fn new() -> Store {
        Self { doc: Book::new(&job()).encode().unwrap(), version: 1, conflict: false }
    }
}

impl Documents for Store {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)> {
        assert!(on.is_none());
        assert_eq!(name, document(P));
        Ok((self.doc.clone(), self.version))
    }

    fn set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> Result<bool> {
        assert!(on.is_none());
        assert_eq!(name, document(P));
        assert_eq!(version, self.version);
        self.version += 1;
        if std::mem::take(&mut self.conflict) {
            let other = Entry::for_ids(P, PREP, "studio-id", Kind::Preparation, State::Running).on("mini-id");
            self.doc["entries"] = json!([other]);
            return Ok(false);
        }
        self.doc = value.clone();
        Ok(true)
    }
}

#[test]
fn retries_merge_without_regressing_or_duplicating_results() {
    let mut store = Store::new();
    store.conflict = true;
    let waiting = entry(CHECK, State::Waiting).because(Reason::NoCapacity);
    waiting.record_with(&mut store).unwrap();
    waiting.record_with(&mut store).unwrap();
    entry(CHECK, State::Dispatching).record_with(&mut store).unwrap();
    entry(CHECK, State::Unknown).because(Reason::LostReply).record_with(&mut store).unwrap();
    let live = entry(CHECK, State::Running).on("mini-id");
    live.record_with(&mut store).unwrap();
    assert!(entry(CHECK, State::Running).on("other-id").record_with(&mut store).is_err());
    let finished = entry(CHECK, State::Finished).outcome(Outcome::Exit(7));
    finished.record_with(&mut store).unwrap();
    let version = store.version;
    for late in [waiting, live, finished] {
        late.record_with(&mut store).unwrap();
    }
    assert_eq!(version, store.version);
    let (book, _) = Book::read(&mut store, None, "studio-id", P).unwrap();
    assert_eq!(book.entries.len(), 2);
    let last = &book.entries[1];
    assert_eq!(last.operation_id, CHECK);
    assert_eq!(last.state, State::Finished);
    assert_eq!(last.reason, None);
    assert_eq!(last.outcome, Some(Outcome::Exit(7)));
    assert_eq!(last.execution_id.as_deref(), Some("mini-id"));
    assert!(last.started_ms.is_some() && last.finished_ms.is_some());
    assert_eq!(book.entries[0].kind, Kind::Preparation);
}

#[test]
fn bounded_history_preserves_live_work_and_definite_nonstarts() {
    let mut entries = vec![entry(CHECK, State::Running).on("mini-id")];
    for n in 1..=MAX_ENTRIES * 2 {
        merge(&mut entries, entry(&format!("{n:032x}"), State::NeverStarted).because(Reason::TimedOut)).unwrap();
    }
    assert_eq!(entries.len(), MAX_ENTRIES);
    assert_eq!(entries[0].operation_id, CHECK);
    assert_eq!(entries[1].state, State::NeverStarted);
    assert!(entries[1].execution_id.is_none());
    assert!(entries[1].finished_ms.is_some());
    assert!(!merge(&mut entries, entry(&format!("{:032x}", MAX_ENTRIES * 2), State::Running).on("mini-id")).unwrap());
}

#[test]
fn reject_tainted_records_or_a_late_writer_after_cleanup() {
    let mut store = Store::new();
    for invalid in [
        entry("bad", State::Waiting),
        entry(A, State::Waiting),
        entry(P, State::Waiting),
        entry(CHECK, State::Waiting).on("mini"),
        entry(CHECK, State::NeverStarted).on("mini"),
        entry(CHECK, State::Running).on("me@example.invalid"),
        entry(CHECK, State::Running),
    ] {
        assert!(invalid.record_with(&mut store).is_err());
    }
    let valid = entry(CHECK, State::Waiting);
    for invalid in [json!({"argv":"opaque-marker"}), Value::Null, json!({"schema": 99})] {
        store.doc = invalid;
        let err = valid.record_with(&mut store).unwrap_err();
        assert!(!err.msg.contains("opaque-marker"));
    }
    assert_eq!(store.version, 1);
}

fn world() -> World {
    let rows = [("local", "laptop-id"), ("studio", "studio-id"), ("mini", "mini-id")];
    let machines = rows.map(|(name, id)| Machine {
        name: name.into(),
        id: id.into(),
        host: name.into(),
        on: (name != "local").then(|| name.into()),
        ssh: None,
        state: "connected".into(),
        why: None,
        version: "1".into(),
        conf: Default::default(),
        load: None,
        agents: 0,
        jobs: 0,
    });
    let parent = json!({"address":"studio/t1","state":"live","labels":{
        JOB:"parser",KIND:"agent",AGENT:"codex",OPERATION:A,PARENT:P,HOST:"studio-id"
    }, "status":{"state":"working","detail":"opaque-marker"},"argv":["opaque-marker"]});
    World {
        me: Me { id: "laptop-id".into(), name: "laptop".into(), version: "1".into() },
        machines: machines.into(),
        terminals: vec![parent],
    }
}

#[test]
fn failed_final_writes_expire_only_waiting_checks() {
    let mut legacy = entry(CHECK, State::Waiting).because(Reason::NoCapacity);
    let start = legacy.created_ms;
    let mut short = legacy.clone();
    short.waiting_until_ms = Some(start + 300);
    short.expire_admission(start + 299);
    assert_eq!(short.state, State::Waiting);
    short.expire_admission(start + 300);
    assert_eq!(short.state, State::Unknown);
    assert_eq!(short.reason, Some(Reason::LostReply));
    assert!(short.valid() && short.execution_id.is_none());
    legacy.expire_admission(start + 10_000);
    assert_eq!(legacy.state, State::Unknown);
    let mut prep = Entry::for_ids(P, PREP, "studio-id", Kind::Preparation, State::Waiting);
    prep.expire_admission(start + 10_000);
    assert_eq!(prep.state, State::Waiting);
}

#[test]
fn retained_terminals_cannot_restore_an_unbounded_history() {
    let mut world = world();
    for n in 1..=3 * MAX_ENTRIES {
        let state = if n == 1 { "live" } else { "exited" };
        world.terminals.push(json!({"address":format!("mini/t{n}"), "created_ms":n, "state":state, "labels":{
            JOB:"parser", KIND:"check", OPERATION:format!("{n:032x}"), PARENT:P, HOST:"studio-id"
        }}));
    }
    let view = View::from_readings(&world, BTreeMap::new());
    let entries = &view.at("studio/t1").unwrap().activity;
    assert_eq!(entries.len(), 1 + 2 * MAX_ENTRIES);
    assert_eq!(entries[0].entry.state, State::Running);
    assert_eq!(entries[0].address.as_deref(), Some("mini/t1"));
    assert_eq!(entries[1].entry.created_ms as usize, 3 * MAX_ENTRIES);
}

#[test]
fn newest_step_and_observer_alias_win_without_private_fields() {
    let mut world = world();
    let mut child = json!({"address":"mini/t5","state":"live","labels":{
        JOB:"parser",KIND:"check",OPERATION:CHECK,PARENT:P,HOST:"studio-id",capacity::STEP:"2"
    }, "reason":"opaque-marker","env":{"KEY":"opaque-marker"}});
    world.terminals.push(child.clone());
    child["state"] = "exited".into();
    child["exit_code"] = 7.into();
    child["labels"][KIND] = "install".into();
    child["labels"][capacity::STEP] = "1".into();
    child["address"] = "mini/t4".into();
    world.terminals.push(child);
    for (n, state) in [(2, "live"), (1, "exited")] {
        world.terminals.push(json!({"address":format!("mini/t{n}"),"state":state,"labels":{
            JOB:"suite",KIND:"shard",OPERATION:PREP,PARENT:"55555555555555555555555555555555",HOST:"mini-id",
            capacity::STEP:n.to_string()
        }}));
    }
    let view = View::from_readings(&world, BTreeMap::new());
    assert_eq!(view.tasks.len(), 2);
    let task = view.at("studio/t1").unwrap();
    assert_eq!(task.agent.as_deref(), Some("codex"));
    assert_eq!(task.activity.len(), 1);
    let check = &task.activity[0];
    assert_eq!(check.entry.kind, Kind::Check);
    assert_eq!(check.entry.execution_id.as_deref(), Some("mini-id"));
    assert_eq!(check.machine.as_deref(), Some("mini"));
    assert_eq!(check.address.as_deref(), Some("mini/t5"));
    assert_eq!(check.entry.state, State::Running);
    assert_eq!(view.at("mini/t2").unwrap().step, 2);
    assert!(!serde_json::to_string(&view.tasks).unwrap().contains("opaque-marker"));
    world.terminals[1]["state"] = "exited".into();
    world.terminals[1]["exit_code"] = 0.into();
    world.terminals[1]["created_ms"] = 1000.into();
    world.terminals[1]["finished_ms"] = 1200.into();
    let refreshed = View::from_readings(&world, BTreeMap::new());
    let result = &refreshed.tasks[0].activity[0].entry;
    assert_eq!(result.state, State::Finished);
    assert_eq!(result.outcome, Some(Outcome::Exit(0)));
    assert_eq!(result.finished_ms, Some(1200));
    world.terminals.remove(0);
    let disconnected = View::from_readings(&world, BTreeMap::new());
    assert_eq!(disconnected.tasks.len(), 2);
    let check = disconnected.at("mini/t5").unwrap();
    assert_eq!(check.host_id.as_deref(), Some("studio-id"));
    assert_eq!(check.parent_id.as_deref(), Some(P));
    assert_eq!(check.operation_id.as_deref(), Some(CHECK));
    assert_eq!(check.kind, "check");
}

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
struct Scratch(PathBuf);

#[cfg(unix)]
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(unix)]
fn tree() -> (Scratch, JobContext, PathBuf) {
    let dir = std::env::temp_dir().join(format!("pool-report-{}", crate::context::new_id().unwrap()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let mut job = job();
    job.targets.get_mut("studio-id").unwrap().root = dir.to_str().unwrap().into();
    job.repo =
        Some(crate::context::Repository { key: "orchard".into(), fresh: false, setup: None, setup_when: None, rules: Default::default() });
    let tree = dir.join("trees/orchard/1");
    fs::create_dir_all(&tree).unwrap();
    (Scratch(dir), job, tree)
}

#[cfg(unix)]
fn native(state: State) -> Entry {
    Entry::for_ids(P, CHECK, "studio-id", Kind::Fallback, state).on("studio-id").because(Reason::SandboxBlocked)
}

#[cfg(unix)]
#[test]
fn separate_sandbox_and_host_writers_keep_both_outcomes() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    // Run the writer in a different process to avoid mutating the test
    // runner's environment. A pipe brackets a simultaneous helper update.
    if std::env::var_os("HP_T8_NATIVE_WRITER").is_some() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(std::env::temp_dir().file_name().unwrap(), "sandbox-tmp");
        assert!(!PathBuf::from(std::env::var_os("HP_HOST_TMP").unwrap()).is_dir());
        native(State::Running).record_fallback(&cwd).unwrap();
        println!("native-started");
        std::io::stdout().flush().unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        let done = native(State::Finished).outcome(Outcome::Exit(13));
        done.record_fallback(&cwd).unwrap();
        done.record_fallback(&cwd).unwrap();
        return;
    }
    let (scratch, job, tree) = tree();
    let token = fallback::create(&tree, P, 1).unwrap();
    let temp = scratch.0.join("sandbox-tmp");
    fs::create_dir(&temp).unwrap();
    let blocked = scratch.0.join("unavailable");
    fs::write(&blocked, b"not a directory").unwrap();
    let mut store = Store::new();
    entry(CHECK, State::Waiting).record_with(&mut store).unwrap();
    let mut process = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "activity::tests::separate_sandbox_and_host_writers_keep_both_outcomes", "--nocapture"])
        .env_clear()
        .env("HP_T8_NATIVE_WRITER", "1")
        .env("TMPDIR", &temp)
        .env("HOME", &scratch.0)
        .env("HP_HOST_TMP", blocked.join("tmp"))
        .env("HERDR_POOL_HC", blocked.join("hc"))
        .current_dir(&tree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let started = (&mut output).lines().any(|line| line.unwrap().contains("native-started"));
    if started {
        let mut prep = job.next_operation().unwrap();
        prep.operation_id = PREP.into();
        Entry::new(&prep, Kind::Preparation, State::Running).on("mini-id").record_with(&mut store).unwrap();
        Entry::new(&prep, Kind::Preparation, State::Finished).outcome(Outcome::Success).record_with(&mut store).unwrap();
        process.stdin.take().unwrap().write_all(b"+").unwrap();
    }
    let result = process.wait().unwrap();
    assert!(started && result.success());
    let (book, _) = Book::read(&mut store, None, "studio-id", P).unwrap();
    let mut entries = book.entries;
    for _ in 0..2 {
        view::add_fallbacks(&mut entries, A, fallback::inspect(&job, token, false).unwrap());
    }
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].kind, Kind::Fallback);
    assert_eq!(entries[0].operation_id, CHECK);
    assert_eq!(entries[0].outcome, Some(Outcome::Exit(13)));
    assert_eq!(entries[0].reason, Some(Reason::SandboxBlocked));
    assert_eq!(entries[1].execution_id.as_deref(), Some("mini-id"));
    assert_eq!(entries[1].outcome, Some(Outcome::Success));
}

#[cfg(unix)]
#[test]
fn no_links_overwrites_excess_or_untrusted_fields() {
    use std::os::unix::fs::symlink;
    let (scratch, job, tree) = tree();
    let token = fallback::create(&tree, P, 1).unwrap();
    let path = report_path(&tree, P).unwrap();
    let folder = path.parent().unwrap();
    assert!(fallback::create(&tree, P, 1).is_err());
    let other = scratch.0.join("user");
    fs::write(&other, b"private-marker").unwrap();
    let original = folder.join("original");
    fs::rename(&path, &original).unwrap();
    symlink(&other, &path).unwrap();
    assert!(native(State::Running).record_fallback(&tree).is_err());
    assert!(fallback::inspect(&job, token, true).is_err());
    fs::remove_file(&path).unwrap();
    fs::hard_link(&other, &path).unwrap();
    assert!(native(State::Running).record_fallback(&tree).is_err());
    assert!(fallback::inspect(&job, token, false).is_err());
    fs::remove_file(&path).unwrap();
    assert_eq!(fs::read(&other).unwrap(), b"private-marker");
    // A replacement with valid content and private permissions still
    // isn't the file that the host reserved for this job.
    use std::os::unix::fs::PermissionsExt;
    fs::write(&path, b"[]").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(native(State::Running).record_fallback(&tree).is_err());
    assert!(fallback::inspect(&job, token, true).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"[]");
    fs::remove_file(&path).unwrap();
    fs::rename(&original, &path).unwrap();
    for data in [
        vec![b'x'; 32769],
        br#"[{"operation_id":"bad","created_ms":1,"updated_ms":1,"outcome":"success","argv":["private-marker"]}]"#.to_vec(),
    ] {
        fs::write(&path, data).unwrap();
        assert!(fallback::inspect(&job, token, false).is_err());
        assert!(native(State::Running).record_fallback(&tree).is_err());
    }
    fs::write(&path, b"[]").unwrap();
    let swapped = scratch.0.join("swapped");
    fs::rename(folder, &swapped).unwrap();
    symlink(&swapped, folder).unwrap();
    assert!(native(State::Running).record_fallback(&tree).is_err());
    assert!(fallback::inspect(&job, token, true).is_err());
    fs::remove_file(folder).unwrap();
    fs::rename(&swapped, folder).unwrap();
    let user = folder.join("notes");
    fs::write(&user, b"keep").unwrap();
    assert!(fallback::inspect(&job, token, true).is_err()); // nonempty
    assert_eq!(fs::read(user).unwrap(), b"keep");
    assert!(!path.exists() && !folder.join(".gitignore").exists());
}

#[cfg(unix)]
#[test]
fn shipping_excludes_only_this_report() {
    use crate::git::{git, Repo};
    let (_scratch, job, tree) = tree();
    let run = |args: &[&str]| git(&tree, args).unwrap();
    run(&["init", "-q", "-b", "main"]);
    fs::write(tree.join("source"), "input").unwrap();
    run(&["add", "-A"]);
    run(&["-c", "user.name=Fixture", "-c", "user.email=test@example.invalid", "commit", "-qm", "start"]);
    let repo = Repo::find(&tree).unwrap();
    let token = fallback::create(&tree, P, 1).unwrap();
    native(State::Running).record_fallback(&tree).unwrap();
    assert!(!repo.snapshot(false).unwrap().dirty);
    let sibling = format!(".herdr-pool-activity-{P}-extra");
    fs::write(tree.join(&sibling), "user data").unwrap();
    let changes = repo.snapshot(false).unwrap();
    assert!(changes.dirty);
    assert_eq!(run(&["diff", "--name-only", "HEAD", &changes.sha]), sibling);
    assert!(run(&["diff", "--cached", "--name-only"]).is_empty());
    fallback::inspect(&job, token, true).unwrap();
    assert_eq!(fs::read(tree.join(sibling)).unwrap(), b"user data");
}
