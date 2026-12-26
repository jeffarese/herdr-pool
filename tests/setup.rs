//! Run both the caller and the agent host binaries, without accessing a
//! personal core, SSH configuration, tool installation or agent profile.
#[test]
fn setup_from_laptop() {
    let result = std::process::Command::new("python3").args(["-I", "-S", "tests/setup.py", env!("CARGO_BIN_EXE_herdr-pool")]).status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("setup fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}
