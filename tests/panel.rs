//! Drive the real terminal loop with a private three-core hc fixture.
#[test]
fn live_panel() {
    let result = std::process::Command::new("python3").args(["-I", "-S", "tests/panel.py", env!("CARGO_BIN_EXE_herdr-pool")]).status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("panel fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}
