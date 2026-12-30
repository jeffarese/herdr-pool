//! Run real CLI processes against one versioned, isolated hc fixture.
fn exercise(scenario: &str) {
    let result = std::process::Command::new("python3")
        .args(["-I", "-S", "tests/placement.py", env!("CARGO_BIN_EXE_herdr-pool"), scenario])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("placement fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}

#[test]
fn routes_and_pins() {
    exercise("routing");
}

#[test]
fn reservations_and_tree_ownership() {
    exercise("sharing");
}

#[test]
fn shard_results_and_recovery() {
    exercise("lanes");
}

#[test]
fn competing_processes_and_cancellation() {
    exercise("races");
}

#[test]
fn agents_and_stalled_peer() {
    exercise("compatibility");
}

#[test]
fn verified_device_placement_and_rechecks() {
    exercise("capabilities");
}

#[test]
fn phones_before_emulators_and_one_claim_per_phone() {
    exercise("android");
}

#[cfg(unix)]
#[test]
fn a_phone_for_a_command_that_already_runs() {
    exercise("phone");
}

#[test]
fn separate_agp_providers() {
    exercise("providers");
}

#[test]
fn exact_shard_artifacts() {
    exercise("artifacts");
}

#[test]
fn reuse_breaks_ties_after_load_and_policy() {
    exercise("affinity");
}
