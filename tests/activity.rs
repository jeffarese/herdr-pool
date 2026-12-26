//! Exercise the real CLI and remote report reader against independent cores.
#[test]
fn three_core_activity() {
    let result = std::process::Command::new("python3").args(["-I", "-S", "tests/activity.py", env!("CARGO_BIN_EXE_herdr-pool")]).status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("activity fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}
