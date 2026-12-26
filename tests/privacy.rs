//! Exercise the real CLI and remote scripts without starting a core or
//! consulting user profiles. The Python fixture supplies only hc's RPCs.

#[test]
fn private_data_stays_at_its_source() {
    let result = std::process::Command::new("python3")
        .args(["-I", "-S", "tests/privacy.py", env!("CARGO_BIN_EXE_herdr-pool")])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("privacy fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}
