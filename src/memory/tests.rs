use super::*;

#[test]
fn sha256_matches_the_standard_vectors() {
    assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(hex(&sha256(long)), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    let million = vec![b'a'; 1_000_000];
    assert_eq!(hex(&sha256(&million)), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
}

#[test]
fn project_keys_are_claude_codes() {
    assert_eq!(key("/Users/jeff/workspace/herdr/herdr-pool"), "-Users-jeff-workspace-herdr-herdr-pool");
    assert_eq!(key("/data/herdr-pool/repos/jeffarese-herdr-pool.git"), "-data-herdr-pool-repos-jeffarese-herdr-pool-git");
}

#[test]
fn one_side_changed_wins_and_both_changed_is_kept() {
    use Step::*;
    let (a, b, c) = (Some("a"), Some("b"), Some("c"));
    assert_eq!(plan(a, a, None), Same);
    assert_eq!(plan(None, None, a), Gone);
    assert_eq!(plan(a, None, None), Push);
    assert_eq!(plan(None, a, None), Pull);
    assert_eq!(plan(a, b, a), Pull, "changed there");
    assert_eq!(plan(b, a, a), Push, "changed here");
    assert_eq!(plan(a, None, a), DropHere, "deleted there");
    assert_eq!(plan(None, a, a), DropThere, "deleted here");
    assert_eq!(plan(None, b, a), Pull, "deleted here, changed there: the change stays");
    assert_eq!(plan(b, None, a), Push, "changed here, deleted there: the change stays");
    assert_eq!(plan(b, c, a), Both);
    assert_eq!(plan(b, c, None), Both, "new on both sides");
}

#[test]
fn the_index_keeps_lines_from_both_sides() {
    let base = "- [A](a.md) — a\n- [B](b.md) — b\n";
    let here = "- [A](a.md) — a\n- [B](b.md) — b\n- [C](c.md) — mine\n";
    let there = "- [A](a.md) — a\n- [D](d.md) — theirs\n";
    // B was removed there and untouched here: it goes. C and D both stay.
    assert_eq!(merge_index(Some(base), here, there), "- [A](a.md) — a\n- [C](c.md) — mine\n- [D](d.md) — theirs\n");
    // Without an agreed copy nothing counts as removed.
    assert_eq!(merge_index(None, "x\n", "y\nx\n"), "x\ny\n");
}

#[test]
fn a_copy_from_elsewhere_sits_beside_yours() {
    assert_eq!(beside("user_role.md", "isengard", "0123456789abcdef"), "user_role.from-isengard-01234567.md");
    assert_eq!(beside("notes", "my box", "abcdef01"), "notes.from-my-box-abcdef01");
    assert!(safe("topic/a.md") && !safe(".git/config") && !safe("a/../b") && !safe("a/.hidden"));
}

#[test]
fn the_report_says_only_what_happened() {
    assert_eq!(Report::default().line(), None);
    let r = Report { sent: 2, brought: 1, ..Report::default() };
    assert_eq!(r.line().as_deref(), Some("project memory: 2 sent, 1 brought back"));
}

#[cfg(unix)]
mod host {
    use serde_json::{json, Value};
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn ask(home: &std::path::Path, request: Value) -> Value {
        let mut child = Command::new("python3")
            .args(["-I", "-S", "-c", super::SCRIPT])
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        child.stdin.take().unwrap().write_all(request.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    }

    #[test]
    fn the_host_script_reads_and_writes_only_what_it_read() {
        if Command::new("python3").arg("-V").output().is_err() {
            return eprintln!("needs Python 3");
        }
        let home = std::env::temp_dir().join(format!("hp-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("pool/repos/acme-web.git")).unwrap();
        let req = |op: &str, extra: Value| {
            let mut r = json!({"op": op, "root": home.join("pool").to_str().unwrap(), "key": "acme-web"});
            for (k, v) in extra.as_object().unwrap() {
                r[k] = v.clone();
            }
            r
        };
        let none = ask(&home, req("read", json!({})));
        let dir = none["dir"].as_str().unwrap().to_string();
        let mirror = std::fs::canonicalize(home.join("pool/repos/acme-web.git")).unwrap();
        assert!(dir.ends_with(&format!("/projects/{}/memory", super::key(mirror.to_str().unwrap()))), "{dir}");
        assert_eq!(none["files"], json!({}));
        let blob = |s: &str| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, s);
        let wrote = ask(&home, req("write", json!({"write": {"MEMORY.md": blob("- a\n"), "a.md": blob("A")}, "expect": {}})));
        assert_eq!(wrote["raced"], json!([]));
        let digest = super::hex(&super::sha256(b"A"));
        assert_eq!(wrote["files"]["a.md"], json!(digest));
        // Base says a.md is known: only MEMORY.md comes back with content.
        let again = ask(&home, req("read", json!({"base": {"a.md": digest}})));
        assert!(again["data"].get("a.md").is_none() && again["data"].get("MEMORY.md").is_some());
        // An agent wrote a.md meanwhile: our write over the old copy loses.
        std::fs::write(std::path::Path::new(&dir).join("a.md"), "agent").unwrap();
        let raced = ask(&home, req("write", json!({"write": {"a.md": blob("B")}, "expect": {"a.md": digest}})));
        assert_eq!(raced["raced"], json!(["a.md"]));
        assert_eq!(std::fs::read_to_string(std::path::Path::new(&dir).join("a.md")).unwrap(), "agent");
        // Dot names and climbing out are never touched.
        let sneaky = ask(&home, req("write", json!({"write": {"../x.md": blob("x"), ".git/config": blob("x")}, "expect": {}})));
        assert!(!home.join("pool/x.md").exists() && sneaky["files"].get(".git/config").is_none());
        let gone = ask(&home, req("write", json!({"delete": ["MEMORY.md"], "expect": {"MEMORY.md": super::hex(&super::sha256(b"- a\n"))}})));
        assert!(gone["files"].get("MEMORY.md").is_none());
        let missing = ask(&home, json!({"op": "read", "root": home.join("pool").to_str().unwrap(), "key": "other"}));
        assert_eq!(missing["error"], "missing");
        std::fs::remove_dir_all(&home).unwrap();
    }
}
