use super::*;
use crate::sharing;

use crate::panel::tests::{discover, fixture, frame, world};
use crate::panel::Update;

fn press(p: &mut Panel, keys: impl IntoIterator<Item = Key>) -> String {
    let mut text = String::new();
    for key in keys {
        assert_eq!(p.key(key), Action::Draw);
        text = frame(p, 80, 24);
    }
    text
}

fn input(p: &mut Panel, keys: &str) -> String {
    press(
        p,
        keys.chars().map(|c| match c {
            ' ' => Key::Space,
            '\n' => Key::Enter,
            _ => Key::Char(c),
        }),
    )
}

fn draft(p: &Panel) -> &Policy {
    &p.editor.as_ref().unwrap().change.draft
}

#[test]
fn populated_pause_and_discard_leave_saved_policy_alone() {
    let mut p = fixture();
    let form = input(&mut p, "je ");
    for label in ["Edit participation", "mini", "Pause new work", "SAVED", "DRAFT", "CALLER", "EFFECTIVE", "1 reserved", "mini/t7"] {
        assert!(form.contains(label), "{label} missing from {form}");
    }
    let review = input(&mut p, "s");
    assert!(review.contains("Enter save") && !review.contains("What you share"), "{review}");
    press(&mut p, [Key::Esc]);
    assert!(draft(&p).paused);
    let cancel = press(&mut p, [Key::Esc]);
    assert!(cancel.contains("Draft discarded") && cancel.contains("mini/t7"));
    assert!(!p.computers()[2].info.paused);
    input(&mut p, "e ");
    input(&mut p, "s");
    assert_eq!(p.key(Key::Enter), Action::Save);
}

#[test]
fn all_limits_validate_and_effective_limits_narrow() {
    let mut p = fixture();
    let mut w = world();
    w.machines[1].conf.max_jobs = Some(1);
    discover(&mut p, w);
    let form = input(&mut p, "ejjjj");
    assert!(form.contains("1 override"));
    for (invalid, valid, msg) in
        [("-1", "0", "whole number"), ("4294967296", "5", "whole number"), ("101", "30", "0 to 100"), ("1e309", "0.75", "above 0")]
    {
        let old = draft(&p).limits;
        let error = input(&mut p, &format!("{invalid}\n"));
        assert!(error.contains(msg), "{error}");
        assert_eq!(old, draft(&p).limits);
        press(&mut p, [Key::Clear]);
        input(&mut p, &format!("{valid}\nj"));
    }
    let changed = draft(&p).limits;
    assert_eq!((changed.max_agents, changed.max_jobs, changed.min_free_pct, changed.max_load_per_core), (0, 5, 30, 0.75));
    let form = frame(&mut p, 120, 36);
    let row = form.lines().find(|line| line.contains("Job slots")).unwrap();
    assert!(row.ends_with('1') && row.contains("5 ") && row.contains("1 override"), "{form}");
    let review = input(&mut p, "s");
    assert!(review.contains("draining") && !review.contains("What you share"), "{review}");
}

#[test]
fn new_host_default_and_saved_opt_out_are_distinct() {
    for native in [true, false] {
        let mut p = fixture();
        if native {
            p.view.peers.get_mut("local-id").unwrap().capacity.as_mut().unwrap().policy = None;
        }
        input(&mut p, "kej\n \n");
        assert!(draft(&p).agents.contains("codex"));
        assert_eq!(draft(&p).lend_compute, native);
        let review = input(&mut p, "s");
        assert!(review.contains("What you share"), "{review}");
        assert!(review.contains("Lend compute") || !native);
        if native && !p.review_visible {
            press(&mut p, [Key::End]);
        }
        assert!(p.review_visible);
        assert!(input(&mut p, "\n").contains("Edit participation"), "consent must default to No");
        if native {
            input(&mut p, "j ");
        }
        assert!(!draft(&p).lend_compute);
        let note = input(&mut p, "s");
        assert!(note.contains("A cold install needs compute"), "{note}");
        press(&mut p, [Key::End]);
        assert_eq!(p.key(Key::Char('y')), Action::Save);
    }
}

#[test]
fn trusts_are_scoped_to_this_host_and_review_must_be_visible() {
    let mut p = fixture();
    let picker = input(&mut p, "ejjj\n");
    assert!(picker.contains("[ ] local") && picker.contains("[x] mini"), "{picker}");
    input(&mut p, " \n");
    assert_eq!(draft(&p).helpers, ["local-id".into(), "mini-id".into()].into());
    let review = input(&mut p, "s");
    for line in sharing::DISCLOSURE {
        assert!(review.contains(line), "{review}");
    }
    for (width, height) in [(120, 36), (80, 24), (68, 15), (39, 12), (21, 6), (10, 4), (1, 1)] {
        frame(&mut p, width, height);
    }
    frame(&mut p, 39, 12);
    assert!(!p.review_visible);
    assert_eq!(p.key(Key::Char('y')), Action::Draw);
    frame(&mut p, 39, 12);
    p.key(Key::End);
    frame(&mut p, 39, 12);
    assert!(p.review_visible);
    assert_eq!(p.key(Key::Char('y')), Action::Save);
}

#[test]
fn live_edits_never_retarget_or_overwrite_a_draft() {
    let mut p = fixture();
    input(&mut p, "je ");
    let mut w = world();
    w.machines.swap(1, 2);
    discover(&mut p, w);
    assert!(frame(&mut p, 80, 24).contains("Unsaved changes"));
    assert_eq!(p.selected().unwrap().name, "mini");
    let cap = p.view.peers.get_mut("mini-id").unwrap().capacity.as_mut().unwrap();
    cap.jobs.pending += 1;
    assert!(input(&mut p, "s").contains("2 reserved"));
    let cap = p.view.peers.get_mut("mini-id").unwrap().capacity.as_mut().unwrap();
    cap.policy.as_mut().unwrap().limits.max_jobs = 7;
    let conflict = press(&mut p, [Key::Enter]);
    assert!(conflict.contains("changed elsewhere") && draft(&p).paused, "{conflict}");
    let reload = input(&mut p, "l");
    assert!(!draft(&p).paused && draft(&p).limits.max_jobs == 7 && reload.contains("latest saved"));
    let mut w = world();
    w.machines[2].id = "replacement".into();
    discover(&mut p, w);
    assert!(input(&mut p, " s").contains("offline or renamed"));
    assert!(input(&mut p, "l").contains("Can't reload"));
    p.apply(Update::Lost);
    assert!(!input(&mut p, "s").contains("Enter save"));
    assert_eq!(p.editor.as_ref().unwrap().change.id, "mini-id");
}

#[test]
fn hints_connect_the_two_sides_of_trust() {
    let mut p = fixture();
    let cap = p.view.peers.get_mut("mini-id").unwrap().capacity.as_mut().unwrap();
    cap.policy.as_mut().unwrap().lend_compute = false;
    assert!(frame(&mut p, 80, 24).contains("To use mini"));
    assert!(input(&mut p, "j").contains("studio trusts this computer"));
    let cap = p.view.peers.get_mut("local-id").unwrap().capacity.as_mut().unwrap();
    cap.policy.as_mut().unwrap().lend_compute = true;
    assert!(press(&mut p, [Key::Home]).contains("edit studio and add local"));
}
