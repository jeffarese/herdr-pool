//! Each fixture starts a complete three-core cluster and real check
//! processes. Cap concurrent clusters so a busy CI runner doesn't turn
//! the short agent deadlines into a test of process startup throughput.
use std::sync::Mutex;

static CLUSTERS: [Mutex<()>; 2] = [Mutex::new(()), Mutex::new(())];
/// These measure deadlines of a few seconds or less. Nothing runs beside them.
const TIMED: &[&str] = &["deadline", "late", "local_cleanup", "reporting"];

fn exercise(index: usize, scenario: &str) {
    // Two clusters at once need four cores.
    let index = if std::thread::available_parallelism().is_ok_and(|n| n.get() < 4) { 0 } else { index };
    let needed = if TIMED.contains(&scenario) { 0..=1 } else { index..=index };
    let _clusters: Vec<_> = needed.map(|i| CLUSTERS[i].lock().unwrap_or_else(|e| e.into_inner())).collect();
    let (script, scenario) = match scenario.strip_prefix("results/") {
        Some(test) => ("tests/results.py", test),
        None => ("tests/exec.py", scenario),
    };
    let result = std::process::Command::new("python3")
        .args(["-I", "-S", script, env!("CARGO_BIN_EXE_herdr-pool"), scenario])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("exec fixture needs Python 3"),
        other => assert!(other.unwrap().success(), "{scenario}"),
    }
}

#[test]
fn dirty_tree_nested_directory_and_exact_argv() {
    exercise(0, "fidelity");
}

#[test]
fn binary_streams_exit_status_and_signals() {
    exercise(1, "streams");
}

#[test]
fn concurrent_checks_do_not_share_trees() {
    exercise(0, "concurrent");
}

#[test]
fn saturation_deadline_and_release() {
    exercise(1, "deadline");
}

#[test]
fn local_nonstart_cleanup_shares_the_command_deadline() {
    exercise(0, "local_cleanup");
}

#[test]
fn failed_final_activity_does_not_leave_a_queue() {
    exercise(0, "reporting");
}

#[test]
fn killed_local_client_holds_slot_through_cleanup() {
    exercise(1, "local_owner");
}

#[test]
fn interrupt_and_parent_exit() {
    exercise(0, "cancel");
}

#[test]
fn sandbox_command_denial_and_lost_replies() {
    exercise(1, "faults");
}

#[test]
fn host_can_work_during_helper_install() {
    exercise(0, "installer");
}

#[test]
fn reclaim_and_reassign_after_idle_hour() {
    exercise(1, "aged");
}

#[test]
fn native_stdin_and_cold_fallback() {
    exercise(0, "native");
}

#[test]
fn output_while_running_beyond_machine_exec_limit() {
    exercise(1, "long_run");
}

#[test]
fn killed_client_expires_without_touching_sibling() {
    exercise(0, "watchdog");
}

#[test]
fn disconnected_client_expires_without_touching_sibling() {
    exercise(1, "disconnect");
}

#[test]
fn exit_releases_compute_before_collection() {
    exercise(0, "collection");
}

#[test]
fn slow_staging_preserves_one_fallback_and_records_late_denial() {
    exercise(0, "late");
}

#[test]
fn edit_during_transfer_and_ownership_loss() {
    exercise(1, "revalidation");
}

#[test]
fn return_changes_and_pull_from_laptop() {
    exercise(0, "results/roundtrip");
}

#[test]
fn ignored_caches_and_unused_outputs() {
    exercise(1, "results/optional");
}

#[test]
fn recover_interrupted_artifact_transfer() {
    exercise(0, "results/partial");
}

#[test]
fn preserve_newer_output_and_agent_edits() {
    exercise(1, "results/conflict");
}

#[test]
fn reject_unsafe_results_and_undeclared_builds() {
    exercise(0, "results/unsafe");
}
