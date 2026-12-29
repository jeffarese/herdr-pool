use super::*;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn why(line: &str) -> Option<&'static str> {
    stays(&words(line), |_| None, true)
}

#[test]
fn a_session_goes_and_everything_else_stays() {
    for line in [
        "claude",
        "claude --model claude-opus-5-6",
        "claude --model opus fix-the-bug",
        "/usr/local/bin/claude --permission-mode auto",
        "agp",
        "agp --as pb2 --model claude-opus-5-6",
        "agp codex",
        "agp codex -m gpt-5",
        "codex",
        "codex -m gpt-5 write-tests",
    ] {
        assert_eq!(why(line), None, "{line}");
    }
    for line in [
        "claude -p hi",
        "claude --print hi",
        "claude -c",
        "claude --resume",
        "claude --resume=abc",
        "claude --version",
        "claude mcp list",
        "claude --model opus doctor",
        "claude --add-dir /tmp/x",
        "claude --output-format=json",
        "agp status",
        "agp --as pb2 pick",
        "agp codex exec hi",
        "agp codex resume --last",
        "codex exec hi",
        "codex -m gpt-5 login",
        "codex -i shot.png",
        "codex --version",
        "vim",
    ] {
        assert!(why(line).is_some(), "{line}");
    }
}

#[test]
fn agents_scripts_and_pipes_stay() {
    assert_eq!(stays(&words("claude"), |_| None, false), Some("not at a terminal"));
    let inside = |k: &str| (k == "CLAUDECODE").then(|| "1".to_string());
    assert_eq!(stays(&words("claude"), inside, true), Some("inside an agent"));
    let off = |k: &str| (k == "HERDR_POOL_GO").then(|| "0".to_string());
    assert_eq!(stays(&words("claude"), off, true), Some("HERDR_POOL_GO is off"));
}

#[test]
fn the_pane_is_the_one_holding_this_terminal_here() {
    let ls = serde_json::json!({"spaces": [
        {"machine": "isengard", "tabs": [{"terminals": [{"terminal": "t4x8", "pane": "remote"}]}]},
        {"machine": null, "tabs": [
            {"terminals": [{"terminal": "t1", "pane": "p1"}]},
            {"terminals": [{"terminal": "t4x8", "pane": "p2"}]},
        ]},
    ]});
    assert_eq!(pane_of(&ls, "t4x8").as_deref(), Some("p2"));
    assert_eq!(pane_of(&ls, "t9"), None);
}

#[test]
fn a_stuck_window_does_not_hold_hp_go() {
    assert_eq!(within(5, || Some(7)), Some(7));
    let started = std::time::Instant::now();
    assert_eq!(within(1, || { std::thread::sleep(std::time::Duration::from_secs(3)); Some(7) }), None);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn a_remote_agent_is_shown_once_the_window_lists_it() {
    let ls = serde_json::json!({"spaces": [
        {"machine": null, "tabs": [{"terminals": [
            {"terminal": "t4y7", "pane": "p1", "sub_agents": ["isengard/t1dq"]},
            {"terminal": "t4y8", "pane": "p2", "sub_agents": []},
        ]}]},
    ]});
    assert!(knows(&ls, "isengard/t1dq"));
    assert!(knows(&ls, "t4y8"));
    assert!(!knows(&ls, "isengard/t1ds"));
    assert!(!knows(&serde_json::json!({}), "isengard/t1dq"));
}
