//! Drive the real terminal loop with a private three-core hc fixture.
fn exercise(script: &str) {
    let result = std::process::Command::new("python3").args(["-I", "-S", script, env!("CARGO_BIN_EXE_herdr-pool")]).status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("panel fixture needs Python 3"),
        other => assert!(other.unwrap().success()),
    }
}

#[test]
fn live_panel() {
    exercise("tests/panel.py");
}

#[test]
fn edit_panel() {
    exercise("tests/panel_edit.py");
}
