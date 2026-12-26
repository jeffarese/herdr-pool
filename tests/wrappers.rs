//! Exercise actual shell lookup and child execution in isolated hc fixtures.
//! Limit concurrent clusters so a busy CI runner can meet the agent deadline.
use std::sync::Mutex;

static CLUSTERS: [Mutex<()>; 2] = [Mutex::new(()), Mutex::new(())];

fn exercise(index: usize, scenario: &str) {
    let _cluster = CLUSTERS[index].lock().unwrap_or_else(|e| e.into_inner());
    let result = std::process::Command::new("python3")
        .args(["-I", "-S", "tests/wrappers.py", env!("CARGO_BIN_EXE_herdr-pool"), scenario])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("wrapper fixture needs Python 3"),
        other => assert!(other.unwrap().success(), "{scenario}"),
    }
}

#[test]
fn login_precedence_prompt_and_no_task() {
    exercise(0, "ordinary");
}

#[test]
fn environment_cwd_permissions_and_input_stay_native() {
    exercise(1, "native");
}

#[test]
fn blocked_hc_records_one_native_execution_without_requests() {
    exercise(0, "sandbox");
}

#[test]
fn failed_denied_and_unknown_never_replay() {
    exercise(1, "faults");
}

#[test]
fn local_veto_and_declared_build_outputs() {
    exercise(0, "rules");
}

#[test]
fn cold_then_full_respects_the_command_deadline() {
    exercise(1, "saturation");
}

#[test]
fn nested_pool_test_uses_native_tool() {
    exercise(0, "nested");
}

#[test]
fn raw_codex_claude_template_trust_parent_and_custom_agent() {
    exercise(1, "agents");
}

#[test]
fn cleanup_after_exit_gc_and_rejected_start() {
    exercise(0, "lifecycle");
}

#[test]
fn laptop_as_host_and_no_approved_helpers() {
    exercise(1, "laptop");
}
