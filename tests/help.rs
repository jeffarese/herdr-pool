//! The first-run instructions must work before hc or a profile exists.
use std::process::Command;
use unicode_width::UnicodeWidthStr;

fn help(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-pool"))
        .env_clear()
        .env("HOME", "/dev/null")
        .env("HERDR_POOL_HC", "/dev/null/hc")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{args:?}: {output:?}"
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains('\x1b'));
    for line in text.lines() {
        assert!(line.width() < 80, "{args:?} wraps at 80 columns: {line}");
    }
    text
}

#[test]
fn sharing_walkthrough_works_offline_in_a_small_terminal() {
    assert!(help(&["--help"]).contains("help sharing"));
    let guide = help(&["help", "sharing"]);
    assert!(guide.lines().count() < 24);
    assert!(guide.contains("herdr-pool doctor --checks"));
    assert!(help(&["doctor", "--help"]).contains("doctor --checks"));
    assert!(help(&["init", "--help"]).contains("--require python3"));
    for command in [
        "init", "doctor", "run", "panel", "ls", "wait", "diff", "pull", "rm", "results",
    ] {
        let call = format!("herdr-pool {command}");
        assert!(guide.contains(&call), "missing {call}");
        assert!(help(&[command, "--help"]).starts_with(&call));
    }
    let compare = help(&["capabilities", "--help"]);
    assert!(compare.contains("--tui") && compare.contains("--details"));
    assert!(help(&["help", "config"]).contains("local_commands"));
}
