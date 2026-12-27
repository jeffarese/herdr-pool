//! Use the same CLI journey as the release integration test. Only hc is
//! simulated here. Keep clusters sequential so timing has a quiet baseline.

#[test]
fn three_core_laptop_workflow() {
    let result = std::process::Command::new("python3")
        .args([
            "-I",
            "-S",
            "tests/journey/run.py",
            env!("CARGO_BIN_EXE_herdr-pool"),
        ])
        .status();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("three-core fixture needs Python 3")
        }
        other => assert!(other.unwrap().success(), "three-core journey failed"),
    }
}
