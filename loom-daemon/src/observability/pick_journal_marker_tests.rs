//! #12027: comment markers and daemon-subcommand writes in the pick journal.

use super::*;

fn with_journal<T>(f: impl FnOnce() -> T) -> (T, Vec<JournalEntry>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j.jsonl");
    set_test_journal(Some(path.clone()));
    let out = f();
    set_test_journal(None);
    let entries = parse(&std::fs::read_to_string(&path).unwrap_or_default());
    (out, entries)
}

#[test]
fn a_comment_opening_with_a_marker_journals_it() {
    let ((), entries) = with_journal(|| {
        record_marker(
            11277,
            true,
            "<!-- champion:reject:ci-status:a,b -->\n**Champion: Cannot Auto-Merge**",
        );
    });
    match entries.as_slice() {
        [JournalEntry::Marker {
            number,
            is_pr,
            marker,
            ..
        }] => {
            assert_eq!(*number, 11277);
            assert!(*is_pr);
            assert_eq!(marker, "<!-- champion:reject:ci-status:a,b -->");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn every_leading_marker_line_is_journaled_and_the_rest_are_not() {
    let body = "<!-- champion:proposal-verdict:body-ab12 -->\n\
                <!-- champion:revise:body-ab12 -->\n\
                **Champion Review: NEEDS REVISION**\n\
                <!-- champion:not-leading -->";
    assert_eq!(
        leading_markers(body),
        vec![
            "<!-- champion:proposal-verdict:body-ab12 -->".to_string(),
            "<!-- champion:revise:body-ab12 -->".to_string(),
        ]
    );
    let ((), entries) = with_journal(|| record_marker(42, false, body));
    assert_eq!(entries.len(), 2);
}

#[test]
fn a_body_without_a_leading_marker_journals_nothing() {
    for body in [
        "plain text\n<!-- champion:reject:ci-status:a -->",
        "<!-- just a comment -->",
        "<!--champion:reject:x-->",
        "",
    ] {
        assert!(leading_markers(body).is_empty(), "{body:?}");
        let ((), entries) = with_journal(|| record_marker(1, true, body));
        assert!(entries.is_empty(), "{body:?}");
    }
    assert_eq!(
        leading_markers("<!-- champion:hold-state head=abc -->"),
        vec!["<!-- champion:hold-state head=abc -->".to_string()]
    );
}

#[test]
fn a_long_marker_is_cut_at_the_bound() {
    let body = format!("<!-- champion:reject:ci-status:{} -->", "x".repeat(400));
    let markers = leading_markers(&body);
    assert_eq!(markers[0].chars().count(), MAX_MARKER_LEN);
}

#[test]
fn writers_are_no_ops_without_a_journal() {
    set_test_journal(None);
    if std::env::var_os(PICK_JOURNAL_ENV).is_none() {
        record_marker(1, true, "<!-- champion:reject:ci-status:a -->");
        record_applied(1, false, "blocked", "park_record");
    }
}

#[test]
fn an_applied_write_journals_one_entry() {
    let ((), entries) = with_journal(|| record_applied(42, false, "blocked", "park_record"));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { number: 42, is_pr: false, action, by, .. }]
            if action == "blocked" && by == "park_record"
    ));
}

/// #12362: `head_sha` is additive on an `Applied` line.
#[test]
fn an_applied_line_without_a_head_still_parses_and_one_with_it_round_trips() {
    let old = r#"{"kind":"applied","at":"2026-10-15T03:00:00Z","number":7,"is_pr":true,"action":"approved","by":"verdict-labels"}"#;
    assert!(matches!(
        parse(old).as_slice(),
        [JournalEntry::Applied {
            number: 7,
            head_sha: None,
            ..
        }]
    ));
    let ((), entries) =
        with_journal(|| record_applied_at(7, true, "approved", "verdict-labels", Some("abc123")));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { head_sha: Some(sha), .. }] if sha == "abc123"
    ));
    let line = serde_json::to_string(&entries[0]).unwrap();
    assert_eq!(parse(&line), entries);
    let ((), none) = with_journal(|| record_applied(7, true, "approved", "x"));
    assert!(!serde_json::to_string(&none[0])
        .unwrap()
        .contains("head_sha"));
}

/// #12362: `forge verdict-labels` journals through `record_verdict`; a run
/// without a journal makes no write, and the helper makes no forge call.
#[test]
fn a_verdict_write_journals_one_applied_entry_with_the_head() {
    let ((), entries) = with_journal(|| record_verdict(31, "changes_requested", Some("abc123")));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { number: 31, is_pr: true, action, by, head_sha: Some(sha), .. }]
            if action == "changes_requested" && by == "verdict-labels" && sha == "abc123"
    ));
    set_test_journal(None);
    if std::env::var_os(PICK_JOURNAL_ENV).is_none() {
        record_verdict(31, "approved", None);
    }
}

/// #16102: `forge doctor-handback` journals through `record_handback`: one
/// `Applied` line naming the head the forge confirmed, and nothing outside a
/// journaled run.
#[test]
fn a_hand_back_journals_one_applied_entry_with_the_confirmed_head() {
    let ((), entries) = with_journal(|| record_handback(31, Some("abc1234")));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { number: 31, is_pr: true, action, by, head_sha: Some(sha), .. }]
            if action == HANDED_BACK_ACTION
                && by == DOCTOR_HANDBACK_BY
                && action == "handed_back"
                && by == "doctor-handback"
                && sha == "abc1234"
    ));
    let line = serde_json::to_string(&entries[0]).unwrap();
    assert_eq!(parse(&line), entries);
    set_test_journal(None);
    if std::env::var_os(PICK_JOURNAL_ENV).is_none() {
        record_handback(31, Some("abc1234"));
    }
}

/// #17555: the two hand-back lines that are not "held at a pushed head". A
/// same-SHA hand-back that held journals the same `handed_back` action with
/// no head; a hand-back that confirmed the pushed head and then answered
/// `FAILED` journals the head under its own action, never as `handed_back`.
#[test]
fn a_same_sha_hand_back_names_no_head_and_a_failed_one_names_its_own_action() {
    let ((), entries) = with_journal(|| record_handback(31, None));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { number: 31, is_pr: true, action, by, head_sha: None, .. }]
            if action == "handed_back" && by == "doctor-handback"
    ));
    assert!(!serde_json::to_string(&entries[0])
        .unwrap()
        .contains("head_sha"));
    let ((), entries) = with_journal(|| record_handback_failed(31, "abc1234"));
    assert!(matches!(
        entries.as_slice(),
        [JournalEntry::Applied { number: 31, is_pr: true, action, by, head_sha: Some(sha), .. }]
            if action == HANDBACK_FAILED_ACTION
                && action == "handback_failed"
                && by == DOCTOR_HANDBACK_BY
                && sha == "abc1234"
    ));
    let line = serde_json::to_string(&entries[0]).unwrap();
    assert_eq!(parse(&line), entries);
}
