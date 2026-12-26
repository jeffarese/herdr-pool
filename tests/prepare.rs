//! The supervisor runs on a separate simulated core after run has exited.
fn exercise(scenario: &str) {
    let result = std::process::Command::new("python3")
        .args(["-I", "-S", "tests/prepare.py", env!("CARGO_BIN_EXE_herdr-pool"), scenario])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("preparation fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}

#[test]
fn one_helper_for_two_idle_agents() {
    exercise("lifecycle");
}

#[test]
fn original_repo_settings_and_cache() {
    exercise("cache");
}

#[test]
fn worker_cancellation() {
    exercise("cancel");
}

#[test]
fn parent_exit() {
    exercise("parent");
}

#[test]
fn transfer_and_installer_failures() {
    exercise("failures");
}

#[test]
fn incompatible_helpers_and_explicit_matrix() {
    exercise("incompatible");
}

#[test]
fn local_prerequisites() {
    exercise("prerequisites");
}

#[test]
fn signed_in_laptop_and_stalled_cleanup() {
    exercise("local");
}

#[test]
fn lost_reservation_and_lease_writes() {
    exercise("writes");
}

#[test]
fn parent_exit_while_queued() {
    exercise("waiting");
}

#[test]
fn parent_exit_during_transfer() {
    exercise("transfer");
}

#[test]
fn unconfirmed_installer_protected_until_reconciliation() {
    exercise("uncertain");
}

#[test]
fn lost_installer_completion() {
    exercise("finish");
}
