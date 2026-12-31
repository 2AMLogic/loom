//! Tests for the `--release-hold` decision (#13517), its stale-check
//! guard (#16144) and its head checks across a base merge (#16907).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::test_git_helpers::{git_out, run as git_ok, StackFixture};
use crate::verdict_gate::same_sha;
use serde_json::json;
use serial_test::serial;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

const H: &str = "abcdef1234567890abcdef1234567890abcdef12";
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
const LBL: &str = "loom:pr\nloom:blocked\n";
/// The head after `gh pr update-branch`: a merge commit the markers do not name.
const MERGED: &str = "9999999888888877777776666666555555554444";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn comments(hold: &str, verdict: &str, v: &str) -> String {
    format!(
        "<!-- champion:hold-state head={hold} -->\n<!-- loom:verdict-sha sha={verdict} verdict={v} -->\n"
    )
}

/// A lineage reader that must never be consulted: every recorded head equals
/// the current head, so nothing may be read (#16907).
fn unmoved() -> impl Fn(&str) -> Lineage {
    |recorded: &str| panic!("lineage asked about {recorded} on an unmoved head")
}

/// A lineage reader with nothing on record: the ordinary moved head.
fn moved() -> impl Fn(&str) -> Lineage {
    |_: &str| Lineage::Other
}

/// A lineage reader for a head that is `from` plus clean merges of the base,
/// and carries nothing from any other recorded head.
fn base_merge_from(from: &'static str) -> impl Fn(&str) -> Lineage {
    move |recorded: &str| {
        if same_sha(recorded, from) {
            Lineage::BaseMerge
        } else {
            Lineage::Other
        }
    }
}

fn run(name: &str, conclusion: &str, completed_at: Option<&str>) -> CheckRun {
    CheckRun {
        app_id: None,
        name: name.into(),
        status: "completed".into(),
        settled: true,
        conclusion: Some(conclusion.into()),
        started_at: None,
        completed_at: completed_at.map(at),
    }
}

fn status(context: &str, state: &str, created_at: Option<&str>) -> Status {
    Status {
        context: context.into(),
        state: state.into(),
        created_at: created_at.map(at),
    }
}

fn tip(s: &str) -> BaseTip {
    BaseTip {
        sha: BASE.into(),
        committed_at: at(s),
    }
}

/// `ci` green at `check`, `main` tip at `base`.
fn fresh(check: &str, base: &str) -> Freshness {
    Freshness {
        required: vec!["ci".into()],
        runs: vec![run("ci", "success", Some(check))],
        statuses: Vec::new(),
        base_tip: Some(tip(base)),
        base_ref: "main".into(),
        merge_queue: false,
    }
}

fn eval(f: &Freshness, allow: bool) -> Decision {
    evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        H,
        "alice",
        Ok(f),
        allow,
        &unmoved(),
    )
}

// --- the #13517 decision, unchanged ---------------------------------------------

#[test]
fn releases_at_matching_heads() {
    let d = eval(&fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z"), false);
    assert!(matches!(&d, Decision::Release(b) if b.contains("@alice") && b.contains(H)));
    // The audit names the branch as well as the unchanged approved head.
    let Decision::Release(b) = d else {
        panic!("expected a release")
    };
    assert_eq!(
        b,
        format!(
            "**Champion hold released by operator** @alice released the human-merge hold on this \
             PR and is merging it at approved head `{H}`.\n\n\
             `merge-pr.sh --release-hold` verified: labels were only `loom:pr` + `loom:blocked`, \
             the Champion hold-state head and the Judge-approved head both equal `{H}`.\n\n\
             **Stale-check guard (#16144):** required check `ci` completed 2026-11-22T10:00:00Z, \
             after `main` tip {BASE} was committed at 2026-11-22T09:00:00Z.\n\n\
             <!-- champion:hold-released-by-operator head={H} base=main -->"
        )
    );
}

#[test]
fn refuses_moved_hold_head() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments("1234567", H, "approved"),
        H,
        "alice",
        Ok(&f),
        false,
        &moved(),
    );
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("since Champion's hold")));
    // #14833: the stale-marker refusal names both heads and the recovery
    // path — rerun Champion so it records the hold at the current head,
    // then retry. The old refusal printed the SHAs and stopped there,
    // leaving the operator to strip `loom:blocked` by hand.
    assert!(matches!(&d, Decision::Refuse(m)
        if m.contains("1234567") && m.contains(H) && m.contains("Rerun Champion")));
}

#[test]
fn refuses_moved_judge_head() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, "1234567", "approved"),
        H,
        "alice",
        Ok(&f),
        false,
        &moved(),
    );
    assert!(matches!(d, Decision::Refuse(m) if m.contains("Judge approval")));
}

#[test]
fn refuses_rejected_or_missing_verdict() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "changes-requested"),
        H,
        "alice",
        Ok(&f),
        false,
        &unmoved(),
    );
    assert!(matches!(d, Decision::Refuse(_)));
    let only_hold = format!("<!-- champion:hold-state head={H} -->");
    assert!(matches!(
        evaluate("5", "main", LBL, &only_hold, H, "alice", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
}

#[test]
fn refuses_missing_marker() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let c = format!("<!-- loom:verdict-sha sha={H} verdict=approved -->");
    assert!(matches!(
        evaluate("5", "main", LBL, &c, H, "alice", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
}

#[test]
fn refuses_extra_contradicting_label() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let c = comments(H, H, "approved");
    for extra in [
        "loom:changes-requested",
        "loom:operator",
        "loom:sequenced",
        "loom:frozen",
    ] {
        let l = format!("{LBL}{extra}\n");
        assert!(
            matches!(
                evaluate("5", "main", &l, &c, H, "alice", Ok(&f), false, &unmoved()),
                Decision::Refuse(_)
            ),
            "{extra}"
        );
    }
    assert!(matches!(
        evaluate("5", "main", "loom:pr\n", &c, H, "alice", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
    assert!(matches!(
        evaluate("5", "main", "loom:blocked\n", &c, H, "alice", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
}

#[test]
fn refuses_unknown_operator_or_head() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let c = comments(H, H, "approved");
    assert!(matches!(
        evaluate("5", "main", LBL, &c, H, " ", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
    assert!(matches!(
        evaluate("5", "main", LBL, &c, "", "alice", Ok(&f), false, &unmoved()),
        Decision::Refuse(_)
    ));
}

// --- the head checks across a base merge (#16907) --------------------------------

#[test]
fn a_base_merge_descendant_of_both_heads_releases_and_names_both_heads() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let Decision::Release(b) = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(H),
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains("@alice"), "{b}");
    assert!(b.contains(&format!("merging it at current head `{MERGED}`")), "{b}");
    assert!(b.contains(&format!("which is the Judge-approved head `{H}`")), "{b}");
    assert!(
        b.contains(&format!(
            "Champion's hold-state head `{H}` reaches the current head only through clean \
             automatic merges of the base branch"
        )),
        "{b}"
    );
    assert!(
        b.contains(&format!("the Judge-approved head `{H}` reaches the current head")),
        "{b}"
    );
    assert!(b.contains("never from a marker"), "{b}");
    assert!(b.contains("git merge-tree --write-tree"), "{b}");
    assert!(b.contains(&format!("champion:hold-released-by-operator head={MERGED}")), "{b}");
    assert!(!b.contains("OVERRIDDEN"), "{b}");
}

#[test]
fn either_record_may_be_the_one_that_moved() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    // Champion re-recorded its hold at the merged head; Judge's approval is
    // still on the head the merge was made on.
    let Decision::Release(b) = evaluate(
        "5",
        "main",
        LBL,
        &comments(MERGED, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(H),
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains(&format!("is the Judge-approved head `{H}` plus")), "{b}");
    assert!(
        b.contains(&format!("Champion's hold-state head is the current head `{MERGED}`")),
        "{b}"
    );
    // And the reverse.
    let Decision::Release(b) = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, MERGED, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(H),
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains(&format!("which is Champion's hold-state head `{H}` plus")), "{b}");
    assert!(
        b.contains(&format!("the Judge-approved head is the current head `{MERGED}`")),
        "{b}"
    );
}

#[test]
fn an_abbreviated_verdict_sha_still_names_the_head_on_record() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, &H[..7], "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(H),
    );
    assert!(
        matches!(d, Decision::Release(b) if b.contains(&format!("Judge-approved head `{}`", &H[..7])))
    );
}

#[test]
fn the_lineage_is_asked_only_about_a_recorded_head_that_moved() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    // Both moved: asked once about each, in order.
    let asked = RefCell::new(Vec::new());
    let reader = |recorded: &str| {
        asked.borrow_mut().push(recorded.to_string());
        Lineage::BaseMerge
    };
    assert!(matches!(
        evaluate(
            "5",
            "main",
            LBL,
            &comments(H, H, "approved"),
            MERGED,
            "alice",
            Ok(&f),
            false,
            &reader
        ),
        Decision::Release(_)
    ));
    assert_eq!(*asked.borrow(), vec![H.to_string(), H.to_string()]);
    // The hold check refused: the Judge head is never asked.
    let asked = RefCell::new(Vec::new());
    let reader = |recorded: &str| {
        asked.borrow_mut().push(recorded.to_string());
        Lineage::Other
    };
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, "1234567", "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &reader,
    );
    assert!(matches!(&d, Decision::Refuse(m) if m.contains("since Champion's hold")));
    assert_eq!(*asked.borrow(), vec![H.to_string()]);
    // A verdict that is not an approval refuses before any lineage is read:
    // the hold is at the merged head, so only the verdict head moved.
    assert!(matches!(
        evaluate(
            "5",
            "main",
            LBL,
            &comments(MERGED, H, "changes-requested"),
            MERGED,
            "alice",
            Ok(&f),
            false,
            &unmoved()
        ),
        Decision::Refuse(_)
    ));
}

#[test]
fn a_prefix_equal_recorded_head_is_the_same_head() {
    // The hold-state check compares whole strings; `--head-sha` abbreviated
    // against a full marker is still the same commit, which the reader says.
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let short = &H[..12];
    let reader = |recorded: &str| {
        if same_sha(recorded, short) {
            Lineage::Same
        } else {
            Lineage::Other
        }
    };
    assert!(matches!(
        evaluate(
            "5",
            "main",
            LBL,
            &comments(H, H, "approved"),
            short,
            "alice",
            Ok(&f),
            false,
            &reader
        ),
        Decision::Release(_)
    ));
}

// --- the stale-check predicate (#16144) -------------------------------------------

#[test]
fn check_older_than_the_base_tip_is_stale() {
    let s = staleness(&fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z"));
    let Staleness::Stale(c) = s else {
        panic!("expected stale")
    };
    assert_eq!(c.check, "ci");
    assert_eq!(c.completed_at, at("2026-11-22T10:00:00Z"));
    assert_eq!(c.base, tip("2026-12-01T09:00:00Z"));
}

#[test]
fn check_at_or_after_the_base_tip_is_fresh() {
    for (check, base) in [
        ("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z"),
        ("2026-11-22T10:00:00Z", "2026-11-22T10:00:00Z"),
    ] {
        let s = staleness(&fresh(check, base));
        let Staleness::Fresh(Some(c)) = s else {
            panic!("expected fresh")
        };
        assert_eq!(c.check, "ci");
    }
}

#[test]
fn newest_successful_required_check_governs() {
    // `lint` is a week old; `ci` re-ran after the base tip moved. The PR
    // was built against the current base, so nothing is stale.
    let f = Freshness {
        required: vec!["lint".into(), "ci".into()],
        runs: vec![
            run("lint", "success", Some("2026-11-22T10:00:00Z")),
            run("ci", "success", Some("2026-11-28T10:00:00Z")),
        ],
        base_tip: Some(tip("2026-11-26T09:00:00Z")),
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    let Staleness::Fresh(Some(c)) = staleness(&f) else {
        panic!("expected fresh")
    };
    assert_eq!(c.check, "ci");
    // Move the tip past the newest success and THAT check is the one named.
    let f = Freshness {
        base_tip: Some(tip("2026-11-30T09:00:00Z")),
        ..f
    };
    let Staleness::Stale(c) = staleness(&f) else {
        panic!("expected stale")
    };
    assert_eq!(c.check, "ci");
}

#[test]
fn informational_checks_never_count() {
    // A green non-required check that postdates the tip does not rescue a
    // stale required one.
    let mut f = fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z");
    f.runs
        .push(run("docs", "success", Some("2026-12-02T10:00:00Z")));
    assert!(matches!(staleness(&f), Staleness::Stale(c) if c.check == "ci"));
}

#[test]
fn a_red_required_context_is_not_evidence() {
    // `ci` went green, then a re-run failed. The required-context gate owns
    // the red; this guard only declines to count the green as a success.
    let mut f = fresh("2026-11-28T10:00:00Z", "2026-11-26T09:00:00Z");
    f.runs.push(CheckRun {
        app_id: None,
        name: "ci".into(),
        status: "completed".into(),
        settled: true,
        conclusion: Some("failure".into()),
        started_at: Some(at("2026-11-28T11:00:00Z")),
        completed_at: Some(at("2026-11-28T11:10:00Z")),
    });
    assert_eq!(staleness(&f), Staleness::Fresh(None));
}

#[test]
fn a_success_the_forge_did_not_date_is_unreadable() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let undated = Freshness {
        runs: vec![run("ci", "success", None)],
        ..f.clone()
    };
    assert!(
        matches!(staleness(&undated), Staleness::Unreadable(w) if w.contains("`ci`") && w.contains("completed_at"))
    );
    // A dated older run does not rescue it: which one is newest is unknown.
    let mixed = Freshness {
        runs: vec![
            run("ci", "success", None),
            run("ci", "success", Some("2026-11-22T10:00:00Z")),
        ],
        ..f
    };
    assert!(matches!(staleness(&mixed), Staleness::Unreadable(_)));
}

#[test]
fn a_commit_status_proves_its_context_by_its_created_at() {
    let f = Freshness {
        runs: Vec::new(),
        statuses: vec![status("ci", "success", Some("2026-11-22T10:00:00Z"))],
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    assert!(matches!(staleness(&f), Staleness::Fresh(Some(c)) if c.check == "ci"));
    let stale = Freshness {
        base_tip: Some(tip("2026-12-01T09:00:00Z")),
        ..f.clone()
    };
    assert!(matches!(staleness(&stale), Staleness::Stale(c) if c.check == "ci"));
    let undated = Freshness {
        statuses: vec![status("ci", "success", None)],
        ..f
    };
    assert!(matches!(staleness(&undated), Staleness::Unreadable(w) if w.contains("created_at")));
}

#[test]
fn no_required_context_or_no_green_one_is_left_to_the_required_context_gate() {
    let none_required = Freshness {
        required: Vec::new(),
        base_tip: None,
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    assert_eq!(staleness(&none_required), Staleness::Fresh(None));
    // Green rows exist but none is required.
    let unrequired = Freshness {
        required: vec!["other".into()],
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    assert_eq!(staleness(&unrequired), Staleness::Fresh(None));
    // Required, but pending: the gate holds it (exit 5), nothing is stale.
    let pending = Freshness {
        runs: vec![CheckRun {
            app_id: None,
            name: "ci".into(),
            status: "in_progress".into(),
            settled: false,
            conclusion: None,
            started_at: Some(at("2026-11-22T10:00:00Z")),
            completed_at: None,
        }],
        base_tip: None,
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    assert_eq!(staleness(&pending), Staleness::Fresh(None));
}

#[test]
fn a_missing_base_tip_is_unreadable_once_there_is_something_to_compare() {
    let f = Freshness {
        base_tip: None,
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    assert!(matches!(staleness(&f), Staleness::Unreadable(w) if w.contains("`main` branch tip")));
}

#[test]
fn a_merge_queue_base_skips_the_guard() {
    // Stale by the timestamps, but the queue re-tests the merged result.
    let f = Freshness {
        merge_queue: true,
        ..fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z")
    };
    assert_eq!(staleness(&f), Staleness::Queued);
    // The queue answers first: nothing else needs to have been read.
    let f = Freshness {
        required: vec!["ci".into()],
        runs: Vec::new(),
        base_tip: None,
        merge_queue: true,
        ..Freshness::default()
    };
    assert_eq!(staleness(&f), Staleness::Queued);
}

// --- the guard through `evaluate` -----------------------------------------------

#[test]
fn stale_refuses_naming_check_tip_and_refresh_command() {
    let d = eval(&fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z"), false);
    let Decision::Refuse(m) = &d else {
        panic!("expected a refusal")
    };
    assert!(m.starts_with("Merge blocked: --release-hold refused for PR #5:"), "{m}");
    assert!(m.contains("`ci` completed 2026-11-22T10:00:00Z"), "{m}");
    assert!(
        m.contains(&format!("`main` tip {BASE} was committed at 2026-12-01T09:00:00Z")),
        "{m}"
    );
    assert!(m.contains("`gh pr update-branch 5`"), "{m}");
    assert!(m.contains("retry `merge-pr.sh 5 --release-hold`"), "{m}");
    assert!(m.contains("`--allow-stale-checks`"), "{m}");
    assert!(m.contains("Nothing was refreshed, waited for or retried"), "{m}");
    assert!(m.ends_with("Nothing was written."), "{m}");
}

#[test]
fn fresh_releases_and_the_audit_comment_records_what_the_guard_saw() {
    let Decision::Release(b) = eval(&fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z"), false)
    else {
        panic!("expected a release")
    };
    assert!(b.contains(&format!("champion:hold-released-by-operator head={H}")), "{b}");
    assert!(
        b.contains(&format!(
            "required check `ci` completed 2026-11-22T10:00:00Z, after `main` tip {BASE} was committed at 2026-11-22T09:00:00Z."
        )),
        "{b}"
    );
    assert!(!b.contains("OVERRIDDEN"), "{b}");
}

#[test]
fn override_releases_and_says_so_in_the_audit_comment() {
    let d = eval(&fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z"), true);
    let Decision::Release(b) = d else {
        panic!("expected a release")
    };
    assert!(b.contains("**OVERRIDDEN with `--allow-stale-checks`**"), "{b}");
    assert!(
        b.contains(&format!("`ci` completed 2026-11-22T10:00:00Z, before `main` tip {BASE}")),
        "{b}"
    );
    assert!(b.contains("the operator judged the release safe anyway"), "{b}");
    assert!(b.contains(&format!("champion:hold-released-by-operator head={H}")), "{b}");
    // A fresh head releases either way, but the trail still shows the flag.
    let Decision::Release(b) = eval(&fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z"), true)
    else {
        panic!("expected a release")
    };
    assert!(b.contains("the override was not needed"), "{b}");
}

#[test]
fn queue_base_releases_with_the_skip_on_record() {
    let f = Freshness {
        merge_queue: true,
        ..fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z")
    };
    let Decision::Release(b) = eval(&f, false) else {
        panic!("expected a release")
    };
    assert!(b.contains("a merge queue re-tests the merged result on `main`"), "{b}");
}

#[test]
fn unreadable_rows_refuse_unless_overridden() {
    let f = Freshness {
        runs: vec![run("ci", "success", None)],
        ..fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z")
    };
    let d = eval(&f, false);
    assert!(matches!(&d, Decision::Refuse(m)
        if m.contains("could not be completed: required check `ci` succeeded but reported no completed_at")
            && m.ends_with("Nothing was written.")));
    let Decision::Release(b) = eval(&f, true) else {
        panic!("expected a release")
    };
    assert!(b.contains("**OVERRIDDEN with `--allow-stale-checks`**"), "{b}");
    assert!(b.contains("reported no completed_at"), "{b}");
}

#[test]
fn unreadable_forge_refuses_unless_overridden() {
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        H,
        "alice",
        Err("gh api failed (exit 1)"),
        false,
        &unmoved(),
    );
    let Decision::Refuse(m) = &d else {
        panic!("expected a refusal")
    };
    assert!(
        m.contains("could not be completed: the forge could not be read: gh api failed (exit 1)"),
        "{m}"
    );
    assert!(m.contains("An unreadable guard is not permission to merge"), "{m}");
    let Decision::Release(b) = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        H,
        "alice",
        Err("gh api failed (exit 1)"),
        true,
        &unmoved(),
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains("**OVERRIDDEN with `--allow-stale-checks`**"), "{b}");
    assert!(b.contains("gh api failed (exit 1)"), "{b}");
}

#[test]
fn the_marker_checks_refuse_before_the_guard_is_consulted() {
    // An unreadable forge never masks the actionable refusal.
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments("1234567", H, "approved"),
        H,
        "alice",
        Err("down"),
        false,
        &moved(),
    );
    assert!(
        matches!(d, Decision::Refuse(m) if m.contains("Rerun Champion") && !m.contains("down"))
    );
}

// --- a moved head that is not a base merge, or cannot be shown to be ------------

#[test]
fn a_non_base_merge_head_refuses_with_the_unchanged_head_moved_messages() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &moved(),
    );
    assert_eq!(
        d,
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #5: the head moved since Champion's \
             hold (hold-state head={H}, current head={MERGED}). Rerun Champion on this PR so it \
             records its hold notice at the current head, then retry `merge-pr.sh 5 \
             --release-hold`. Nothing was written."
        ))
    );
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(MERGED, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &moved(),
    );
    assert_eq!(
        d,
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #5: the head moved since the Judge \
             approval (approved head={H}, current head={MERGED}). Nothing was written."
        ))
    );
}

#[test]
fn a_lineage_that_answers_for_another_head_carries_nothing() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let other = "1234567890abcdef1234567890abcdef12345678";
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(other),
    );
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("the head moved since Champion's hold"))
    );
    // And one record carried does not carry the other.
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(MERGED, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &base_merge_from(MERGED),
    );
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("the head moved since the Judge approval"))
    );
}

#[test]
fn an_unreadable_lineage_refuses_names_the_cause_and_no_override_reaches_it() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let shallow = |_: &str| Lineage::Unreadable("the clone is shallow".into());
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &shallow,
    );
    assert_eq!(
        d,
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #5: the head moved since Champion's \
             hold (hold-state head={H}, current head={MERGED}), and whether the current head is \
             only the base branch merged into it could not be determined: the clone is shallow. \
             An unreadable ancestry is not permission to release. Nothing was written."
        ))
    );
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(MERGED, H, "approved"),
        MERGED,
        "alice",
        Ok(&f),
        false,
        &shallow,
    );
    assert_eq!(
        d,
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #5: the head moved since the Judge \
             approval (approved head={H}, current head={MERGED}), and whether the current head is \
             only the base branch merged into the approved head could not be determined: the \
             clone is shallow. An unreadable ancestry is not permission to release. Nothing was \
             written."
        ))
    );
    // `--allow-stale-checks` overrides the stale-check guard (#16144) alone:
    // with the guard stale AND overridden, or unreadable AND overridden, an
    // unreadable ancestry still refuses.
    let stale = fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&stale),
        true,
        &shallow,
    );
    assert!(
        matches!(&d, Decision::Refuse(m) if m.contains("could not be determined: the clone is shallow"))
    );
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Err("gh api failed (exit 1)"),
        true,
        &shallow,
    );
    assert!(
        matches!(d, Decision::Refuse(m) if m.contains("could not be determined: the clone is shallow"))
    );
}

#[test]
fn the_stale_check_guard_still_governs_a_carried_head() {
    let stale = fresh("2026-11-22T10:00:00Z", "2026-12-01T09:00:00Z");
    let d = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&stale),
        false,
        &base_merge_from(H),
    );
    let Decision::Refuse(m) = &d else {
        panic!("expected a refusal")
    };
    assert!(m.contains("`ci` completed 2026-11-22T10:00:00Z"), "{m}");
    assert!(m.contains("`gh pr update-branch 5`"), "{m}");
    let Decision::Release(b) = evaluate(
        "5",
        "main",
        LBL,
        &comments(H, H, "approved"),
        MERGED,
        "alice",
        Ok(&stale),
        true,
        &base_merge_from(H),
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains("**OVERRIDDEN with `--allow-stale-checks`**"), "{b}");
    assert!(b.contains(&format!("Judge-approved head `{H}`")), "{b}");
}

// --- the lineage reader and the `--from-stdin` row --------------------------------

#[test]
fn the_stdin_lineage_row_parses_and_defaults_to_the_moved_head() {
    for doc in [
        json!({}),
        json!({"comments": "x"}),
        json!({"head_lineage": null}),
    ] {
        assert_eq!(parse_lineage_doc(&doc).unwrap(), LineageDoc::default(), "{doc}");
    }
    assert_eq!(LineageDoc::default().lineage(H), Lineage::Other);
    assert_eq!(LineageDoc::default().lineage(&H[..7]), Lineage::Other);

    let doc =
        parse_lineage_doc(&json!({"head_lineage": {"base_merge_from": [H, "1234567"]}})).unwrap();
    assert_eq!(doc.lineage(H), Lineage::BaseMerge);
    // An abbreviated marker SHA names the head on record.
    assert_eq!(doc.lineage(&H[..7]), Lineage::BaseMerge);
    assert_eq!(doc.lineage(&H[..40]), Lineage::BaseMerge);
    assert_eq!(doc.lineage(BASE), Lineage::Other);
    assert_eq!(doc.lineage("abc"), Lineage::Other);
    assert_eq!(doc.lineage("12345678"), Lineage::BaseMerge);

    let doc = parse_lineage_doc(&json!({"head_lineage": {"unreadable": "gh is down"}})).unwrap();
    assert_eq!(doc.lineage(H), Lineage::Unreadable("gh is down".into()));
    assert_eq!(doc.lineage(BASE), Lineage::Unreadable("gh is down".into()));
}

#[test]
fn a_malformed_lineage_row_is_an_error() {
    for bad in [
        json!({"head_lineage": []}),
        json!({"head_lineage": "clean-merge"}),
        json!({"head_lineage": {"base_merge_from": "abcdef1"}}),
        json!({"head_lineage": {"base_merge_from": [1]}}),
        json!({"head_lineage": {"base_merge_from": ["not-a-sha"]}}),
        json!({"head_lineage": {"base_merge_from": ["abcdef"]}}),
        json!({"head_lineage": {"unreadable": null}}),
        json!({"head_lineage": {"unreadable": 1}}),
        json!({"head_lineage": {"base_merge_from": [H], "unreadable": "gh is down"}}),
        json!({"head_lineage": {"clean_merge_from": [H]}}),
    ] {
        assert!(parse_lineage_doc(&bad).is_err(), "{bad}");
    }
    // An empty carry list is a well-formed row that carries nothing.
    assert_eq!(
        parse_lineage_doc(&json!({"head_lineage": {"base_merge_from": []}})).unwrap(),
        LineageDoc::default()
    );
}

#[test]
fn a_switched_off_equivalence_is_unreadable_and_reads_nothing() {
    // Not a git repository, and a `gh` with no answers: had anything been
    // read, the reason would name that instead of the switch.
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[]);
    assert_eq!(
        lineage_with(false, true, &gh, dir.path(), None, H, BASE, "main"),
        Lineage::Unreadable(
            "verdict equivalence is switched off (LOOM_VERDICT_TREE_CARVEOUT)".into()
        )
    );
    assert_eq!(
        lineage_with(true, false, &gh, dir.path(), None, H, BASE, "main"),
        Lineage::Unreadable(format!(
            "the clean-merge equivalence kind is switched off ({VERDICT_EQUIVALENCE_ENABLED_ENV})"
        ))
    );
    assert!(!dir.path().join("calls.log").exists(), "a switched-off switch must ask nothing");
    // Both on: now the clone is read, and it says so.
    assert!(matches!(
        lineage_with(true, true, &gh, dir.path(), None, H, BASE, "main"),
        Lineage::Unreadable(w) if w.contains("is not a git repository")
    ));
}

#[test]
fn an_unmoved_head_is_the_same_head_without_being_read() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[]);
    assert_eq!(
        lineage_with(false, false, &gh, dir.path(), None, H, &H[..12], "main"),
        Lineage::Same
    );
    assert_eq!(
        lineage_with(false, false, &gh, dir.path(), None, &H[..12], H, "main"),
        Lineage::Same
    );
    assert!(!dir.path().join("calls.log").exists());
}

#[test]
#[serial]
fn head_lineage_honours_the_kill_switches_from_the_environment() {
    let keys = [
        VERDICT_EQUIVALENCE_ENABLED_ENV,
        crate::forge_tree_unchanged::VERDICT_TREE_CARVEOUT_ENABLED_ENV,
    ];
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[]);
    {
        let _env = crate::env_test_support::EnvGuard::clear(&keys);
        assert!(matches!(
            head_lineage(&gh, dir.path(), None, H, BASE, "main"),
            Lineage::Unreadable(w) if w.contains("is not a git repository")
        ));
    }
    let _env = crate::env_test_support::EnvGuard::set(VERDICT_EQUIVALENCE_ENABLED_ENV, "0");
    assert_eq!(
        head_lineage(&gh, dir.path(), None, H, BASE, "main"),
        Lineage::Unreadable(format!(
            "the clean-merge equivalence kind is switched off ({VERDICT_EQUIVALENCE_ENABLED_ENV})"
        ))
    );
    // An unmoved head never reaches a switch.
    assert_eq!(head_lineage(&gh, dir.path(), None, H, H, "main"), Lineage::Same);
}

#[test]
#[serial]
fn the_verb_reader_touches_the_environment_only_for_a_head_that_moved() {
    let _env = crate::env_test_support::EnvGuard::clear(&[
        "LOOM_REPO",
        VERDICT_EQUIVALENCE_ENABLED_ENV,
        crate::forge_tree_unchanged::VERDICT_TREE_CARVEOUT_ENABLED_ENV,
    ]);
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[]);
    let cwd: Result<PathBuf, String> = Ok(dir.path().to_path_buf());
    let not_a_repo = "is not a git repository";

    // Unmoved head: nothing read, nothing pinned.
    assert_eq!(lineage_for(&gh, &cwd, "acme/widgets", None, H, H, "main"), Lineage::Same);
    assert_eq!(std::env::var("LOOM_REPO"), Err(std::env::VarError::NotPresent));

    // A moved head with a `--repo` that is not a plain slug is refused before
    // the forge can be addressed with it.
    assert!(matches!(
        lineage_for(&gh, &cwd, "../../pulls/9", None, H, BASE, "main"),
        Lineage::Unreadable(w) if w.contains("--repo is not a plain OWNER/REPO")
    ));
    assert_eq!(std::env::var("LOOM_REPO"), Err(std::env::VarError::NotPresent));

    // A moved head: the forge half is pointed at `--repo`, then the clone is
    // read — and here says it is not a clone.
    assert!(matches!(
        lineage_for(&gh, &cwd, "acme/widgets", None, H, BASE, "main"),
        Lineage::Unreadable(w) if w.contains(not_a_repo)
    ));
    assert_eq!(std::env::var("LOOM_REPO").as_deref(), Ok("acme/widgets"));
    assert!(!dir.path().join("calls.log").exists(), "no forge read reached `gh`");

    // A working directory that cannot be read.
    assert!(matches!(
        lineage_for(&gh, &Err("gone".into()), "acme/widgets", None, H, BASE, "main"),
        Lineage::Unreadable(w) if w.contains("the working directory could not be read: gone")
    ));
}

/// Skip rather than fail on a git with no `merge-tree --write-tree`, the
/// floor the clean-merge evidence function imposes.
fn merge_tree_available(repo: &Path) -> bool {
    if crate::git_merge_tree::supports_merge_tree(Some(repo)) {
        return true;
    }
    eprintln!("SKIP: git < 2.38 has no `merge-tree --write-tree`");
    false
}

/// A bare `origin`, the PR branch `feature` (one commit on `main`, PR #9) and
/// `main` moved once: the shape a held PR is in when the operator runs
/// `gh pr update-branch`. `repo` is a clone of `origin` taken BEFORE the head
/// moves, like a checkout that has not fetched since (#10134).
struct UpdateBranch {
    fx: StackFixture,
    reviewed: String,
    base: String,
}

fn update_branch_fixture(
    pr_file: &str,
    pr_body: &str,
    main_file: &str,
    main_body: &str,
) -> UpdateBranch {
    let fx = StackFixture::new();
    let reviewed = fx.branch("feature", "main", 9, pr_file, pr_body);
    let base = fx.advance_main(main_file, main_body);
    fx.clone_repo();
    UpdateBranch { fx, reviewed, base }
}

impl UpdateBranch {
    /// What `gh pr update-branch` mints: `main` merged INTO `feature`, on the
    /// forge only — the clone never sees it until it fetches.
    fn update_branch(&self) -> String {
        let a = &self.fx.author;
        git_ok(a, &["checkout", "-q", "feature"]);
        git_ok(
            a,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "Merge branch 'main' into feature",
                "main",
            ],
        );
        self.push_head()
    }

    fn push_head(&self) -> String {
        let a = &self.fx.author;
        let head = git_ok(a, &["rev-parse", "HEAD"]);
        git_ok(a, &["push", "-q", "-f", "origin", "feature:refs/pull/9/head"]);
        head
    }

    /// A `gh` that answers only the ancestry compare for the merged parent.
    fn gh(&self, dir: &Path, second_parent_on_main: bool) -> String {
        let status = if second_parent_on_main {
            "identical"
        } else {
            "diverged"
        };
        fake_gh(
            dir,
            &[(
                &format!("compare/{}...main", self.base),
                0,
                &format!(r#"{{"status": "{status}", "files": []}}"#),
                "",
            )],
        )
    }

    fn has(&self, sha: &str) -> bool {
        git_out(&self.fx.repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .status
            .success()
    }
}

#[test]
fn a_clean_update_branch_merge_is_a_base_merge_once_fetched() {
    let fx = update_branch_fixture("f.txt", "feature-1\n", "m.txt", "main-1\n");
    if !merge_tree_available(&fx.fx.repo) {
        return;
    }
    let head = fx.update_branch();
    assert!(fx.has(&fx.reviewed), "the reviewed head is in the clone");
    assert!(!fx.has(&head), "the merged head is not in the clone yet");
    let ghdir = tempfile::tempdir().unwrap();
    let gh = fx.gh(ghdir.path(), true);
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::BaseMerge
    );
    assert!(fx.has(&head), "the absent head was fetched (objects only)");
    // An abbreviated marker SHA is the same recorded head.
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed[..12], &head, "main"),
        Lineage::BaseMerge
    );
    // And no ref moved in the clone: the fetch wrote objects only.
    assert_eq!(
        git_ok(&fx.fx.repo, &["rev-parse", "refs/remotes/origin/main"]),
        fx.fx.origin_rev("main")
    );
}

#[test]
fn anything_but_a_clean_base_merge_is_other() {
    // A real commit after the approved head.
    let fx = update_branch_fixture("f.txt", "feature-1\n", "m.txt", "main-1\n");
    if !merge_tree_available(&fx.fx.repo) {
        return;
    }
    git_ok(&fx.fx.author, &["checkout", "-q", "feature"]);
    let head = crate::test_git_helpers::commit_file(
        &fx.fx.author,
        "f.txt",
        "feature-2\n",
        "a commit nobody approved",
    );
    fx.push_head();
    let ghdir = tempfile::tempdir().unwrap();
    let gh = fx.gh(ghdir.path(), true);
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Other
    );

    // A real commit stacked on the update-branch merge.
    fx.update_branch();
    let head = crate::test_git_helpers::commit_file(
        &fx.fx.author,
        "f.txt",
        "feature-3\n",
        "a commit nobody approved",
    );
    fx.push_head();
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Other
    );

    // A merge of a branch that is not the base: the same parent shape, and
    // the forge says the second parent is not on `main`.
    let fx = update_branch_fixture("f.txt", "feature-1\n", "m.txt", "main-1\n");
    let a = &fx.fx.author;
    git_ok(a, &["checkout", "-q", "-b", "someone-else", "main"]);
    let stranger = crate::test_git_helpers::commit_file(a, "x.txt", "unreviewed\n", "unreviewed");
    git_ok(a, &["checkout", "-q", "feature"]);
    git_ok(
        a,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge someone else",
            "someone-else",
        ],
    );
    let head = fx.push_head();
    let ghdir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        ghdir.path(),
        &[(
            &format!("compare/{stranger}...main"),
            0,
            r#"{"status": "diverged", "files": [{"filename": "x.txt"}]}"#,
            "",
        )],
    );
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Other
    );
}

#[test]
fn a_hand_resolved_merge_is_other_however_its_parents_look() {
    // Both sides rewrote the same file, so the merge conflicts; the author
    // resolved it by hand and pushed. Same two parents as update-branch.
    let fx = update_branch_fixture("shared.txt", "the PR's line\n", "shared.txt", "main's line\n");
    if !merge_tree_available(&fx.fx.repo) {
        return;
    }
    let a = &fx.fx.author;
    git_ok(a, &["checkout", "-q", "feature"]);
    let conflicted = git_out(a, &["merge", "-q", "--no-ff", "-m", "Merge main", "main"]);
    assert!(!conflicted.status.success(), "fixture must conflict");
    std::fs::write(a.join("shared.txt"), "resolved by hand\n").unwrap();
    git_ok(a, &["add", "-A"]);
    git_ok(a, &["commit", "-q", "--no-edit"]);
    let head = fx.push_head();
    let ghdir = tempfile::tempdir().unwrap();
    let gh = fx.gh(ghdir.path(), true);
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Other
    );
}

#[test]
fn the_forge_decides_whether_the_merged_parent_is_base_content() {
    let fx = update_branch_fixture("f.txt", "feature-1\n", "m.txt", "main-1\n");
    if !merge_tree_available(&fx.fx.repo) {
        return;
    }
    let head = fx.update_branch();
    let ghdir = tempfile::tempdir().unwrap();
    // The forge says the second parent is not on `main`: a clean merge of
    // some other branch, whose content nobody approved.
    let gh = fx.gh(ghdir.path(), false);
    assert_eq!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Other
    );
    // The forge is down: no answer, so nothing is proven either way.
    let gh = fake_gh(ghdir.path(), &[]);
    assert!(matches!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, &head, "main"),
        Lineage::Unreadable(w)
            if w.contains(&format!("could not confirm {} is on base branch `main`", fx.base))
    ));
}

#[test]
fn a_commit_the_clone_cannot_fetch_is_unreadable() {
    let fx = update_branch_fixture("f.txt", "feature-1\n", "m.txt", "main-1\n");
    if !merge_tree_available(&fx.fx.repo) {
        return;
    }
    let head = fx.update_branch();
    let ghdir = tempfile::tempdir().unwrap();
    let gh = fx.gh(ghdir.path(), true);
    // A recorded head no ref reaches any more (a force-push orphaned it).
    assert!(matches!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), BASE, &head, "main"),
        Lineage::Unreadable(w)
            if w.contains(&format!("reviewed commit {BASE} is not in the local clone"))
    ));
    // A current head the clone cannot fetch.
    assert!(matches!(
        lineage_with(true, true, &gh, &fx.fx.repo, Some(9), &fx.reviewed, H, "main"),
        Lineage::Unreadable(w) if w.contains(H) && w.contains("could not be fetched")
    ));
}

// --- `--from-stdin` and the forge reads --------------------------------------------

#[test]
fn stdin_doc_parses_every_field_and_defaults_the_branch() {
    let doc = json!({
        "comments": "<!-- champion:hold-state head=abc -->",
        "required": ["ci"],
        "check_runs": [{"name": "ci", "status": "completed", "conclusion": "success", "started_at": "2026-11-22T09:59:00Z", "completed_at": "2026-11-22T10:00:00Z"}],
        "statuses": {"total_count": 1, "statuses": [{"context": "ci", "state": "success", "created_at": "2026-11-22T10:00:01Z"}]},
        "base_tip": {"sha": BASE, "committed_at": "2026-11-22T09:00:00Z"},
        "merge_queue": false
    });
    let f = parse_freshness_doc(&doc).unwrap();
    assert_eq!(f.required, vec!["ci".to_string()]);
    assert_eq!(f.runs[0].completed_at, Some(at("2026-11-22T10:00:00Z")));
    assert_eq!(f.statuses[0].created_at, Some(at("2026-11-22T10:00:01Z")));
    assert_eq!(f.base_tip, Some(tip("2026-11-22T09:00:00Z")));
    assert_eq!(f.base_ref, "main");
    assert!(!f.merge_queue);
    assert_eq!(
        staleness(&f),
        Staleness::Fresh(Some(Compared {
            check: "ci".into(),
            completed_at: at("2026-11-22T10:00:01Z"),
            base: tip("2026-11-22T09:00:00Z")
        }))
    );
}

#[test]
fn stdin_doc_missing_keys_are_unreadable_not_empty() {
    let full = json!({"required": ["ci"], "check_runs": [], "statuses": null});
    assert!(parse_freshness_doc(&json!({"check_runs": []}))
        .unwrap_err()
        .contains("`required`"));
    assert!(parse_freshness_doc(&json!({"required": ["ci"]}))
        .unwrap_err()
        .contains("`check_runs`"));
    assert!(parse_freshness_doc(&json!({"required": [1], "check_runs": []})).is_err());
    assert!(
        parse_freshness_doc(&json!({"required": ["ci"], "check_runs": {}, "statuses": null}))
            .is_err()
    );
    assert!(parse_freshness_doc(&json!({"required": ["ci"], "check_runs": [], "statuses": {"statuses": [{"context": "ci"}]}})).is_err());
    assert!(parse_freshness_doc(
        &json!({"required": ["ci"], "check_runs": [], "statuses": null, "base_tip": {"sha": "abc"}})
    )
    .unwrap_err()
    .contains("`base_tip`"));
    // Absent optionals read as "not provided", which the predicate refuses
    // once it has something to compare.
    let f = parse_freshness_doc(&full).unwrap();
    assert_eq!(f.base_tip, None);
    assert!(matches!(
        staleness(&Freshness {
            runs: vec![run("ci", "success", Some("2026-11-22T10:00:00Z"))],
            ..f
        }),
        Staleness::Unreadable(_)
    ));
}

#[test]
fn base_tip_parses_the_committer_time_and_refuses_a_malformed_summary() {
    let v = json!({"name": "main", "commit": {"sha": BASE.to_uppercase(), "commit": {"author": {"date": "2026-11-01T00:00:00Z"}, "committer": {"date": "2026-12-01T09:00:00Z"}}}});
    assert_eq!(parse_base_tip(&v).unwrap(), tip("2026-12-01T09:00:00Z"));
    assert!(parse_base_tip(
        &json!({"commit": {"commit": {"committer": {"date": "2026-12-01T09:00:00Z"}}}})
    )
    .unwrap_err()
    .contains("commit.sha"));
    assert!(parse_base_tip(&json!({"commit": {"sha": "abc", "commit": {"committer": {"date": "2026-12-01T09:00:00Z"}}}})).unwrap_err().contains("commit.sha"));
    assert!(parse_base_tip(
        &json!({"commit": {"sha": BASE, "commit": {"author": {"date": "2026-12-01T09:00:00Z"}}}})
    )
    .unwrap_err()
    .contains("committer.date"));
    assert!(parse_base_tip(
        &json!({"commit": {"sha": BASE, "commit": {"committer": {"date": "yesterday"}}}})
    )
    .unwrap_err()
    .contains("RFC 3339"));
    // The fixture row: the same two facts, flat.
    let row = json!({"sha": BASE.to_uppercase(), "committed_at": "2026-12-01T09:00:00Z"});
    assert_eq!(parse_base_tip_row(&row).unwrap(), tip("2026-12-01T09:00:00Z"));
    assert!(
        parse_base_tip_row(&json!({"sha": "abc", "committed_at": "2026-12-01T09:00:00Z"}))
            .unwrap_err()
            .contains("`sha`")
    );
    assert!(parse_base_tip_row(&json!({"sha": BASE}))
        .unwrap_err()
        .contains("`committed_at`"));
    assert!(parse_base_tip_row(&json!({"sha": BASE, "committed_at": "2026-12-01"}))
        .unwrap_err()
        .contains("RFC 3339"));
}

/// A `gh` stand-in answering `needle` with `out` on stdout, `err` on stderr
/// and exit `code`; first match wins, anything else exits 9 and logs the call.
fn fake_gh(dir: &std::path::Path, arms: &[(&str, i32, &str, &str)]) -> String {
    let mut script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n",
        dir.join("calls.log").display()
    );
    for (needle, code, out, err) in arms {
        script.push_str(&format!(
            "  *\"{needle}\"*) cat <<'EOF'\n{out}\nEOF\n  printf '%s\\n' '{err}' >&2; exit {code} ;;\n"
        ));
    }
    script.push_str("  *) echo 'unexpected call' >&2; exit 9 ;;\nesac\n");
    let path = dir.join("gh");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_str().unwrap().to_string()
}

#[test]
fn read_base_tip_reads_the_branch_summary_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let summary = r#"{"name":"main","commit":{"sha":"0123456789abcdef0123456789abcdef01234567","commit":{"committer":{"date":"2026-12-01T09:00:00Z"}}}}"#;
    let gh = fake_gh(dir.path(), &[("repos/acme/widgets/branches/main", 0, summary, "")]);
    assert_eq!(read_base_tip(&gh, "acme/widgets", "main").unwrap(), tip("2026-12-01T09:00:00Z"));

    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        dir.path(),
        &[("repos/acme/widgets/branches/main", 1, "", "gh: Not Found (HTTP 404)")],
    );
    let e = read_base_tip(&gh, "acme/widgets", "main").unwrap_err();
    assert!(e.contains("`main` branch tip") && e.contains("Not Found"), "{e}");

    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[("repos/acme/widgets/branches/main", 0, "not json", "")]);
    assert!(read_base_tip(&gh, "acme/widgets", "main")
        .unwrap_err()
        .contains("unparseable"));

    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[("repos/acme/widgets/branches/main", 0, "", "")]);
    assert!(read_base_tip(&gh, "acme/widgets", "main")
        .unwrap_err()
        .contains("empty response"));
}

#[test]
fn merge_queue_detection_answers_for_the_branch_and_fails_closed() {
    const REPO: &str = r#"{"default_branch":"main","owner":{"type":"Organization"}}"#;
    const QUEUE_AND_CHECKS: &str = r#"[{"type":"merge_queue","ruleset_id":9,"parameters":{}},{"type":"required_status_checks","ruleset_id":9,"parameters":{"required_status_checks":[{"context":"build"}]}}]"#;
    const QUEUE_NO_CHECKS: &str = r#"[{"type":"merge_queue","ruleset_id":9,"parameters":{}}]"#;
    const CHECKS_ONLY: &str = r#"[{"type":"required_status_checks","ruleset_id":9,"parameters":{"required_status_checks":[{"context":"build"}]}}]"#;
    let answer = |rules: &str, repo: &str| {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            &[
                ("rules/branches/main", 0, rules, ""),
                ("repos/acme/widgets", 0, repo, ""),
            ],
        );
        merge_queue_gates(&gh, "acme/widgets", "main")
    };
    assert_eq!(answer(QUEUE_AND_CHECKS, REPO), Ok(true));
    assert_eq!(answer(QUEUE_NO_CHECKS, REPO), Ok(true));
    assert_eq!(answer(CHECKS_ONLY, REPO), Ok(false));
    assert_eq!(answer("[]", r#"{"default_branch":"main","owner":{"type":"User"}}"#), Ok(false));

    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        dir.path(),
        &[
            ("rules/branches/main", 1, "", "gh: Not Found (HTTP 404)"),
            ("repos/acme/widgets", 0, REPO, ""),
        ],
    );
    assert_eq!(
        merge_queue_gates(&gh, "acme/widgets", "main"),
        Err("could not read the rules on 'main' (gh: Not Found (HTTP 404))".to_string())
    );

    // #8844: a plan-gated ruleset read withholds rulesets, so it withholds a merge_queue rule too.
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh(
        dir.path(),
        &[
            ("repos/acme/widgets/rules", 1, "", "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)"),
            ("repos/acme/widgets", 0, REPO, ""),
        ],
    );
    assert_eq!(merge_queue_gates(&gh, "acme/widgets", "main"), Ok(false));
}

#[test]
fn a_base_that_requires_no_context_is_read_no_further() {
    let dir = tempfile::tempdir().unwrap();
    // The ruleset read is conditional (`--include`): answer in that shape.
    // GraphQL and every later read exit 9, so reaching any of them fails.
    let script = r#"#!/bin/sh
case " $* " in *" --include "*) inc=1 ;; *) inc=0 ;; esac
case "$*" in
  *rules/branches/main*) [ "$inc" = 1 ] || { echo "not a conditional read: $*" >&2; exit 9; }
    printf 'HTTP/2.0 200 OK\r\nEtag: "e"\r\n\r\n[]'; exit 0 ;;
  *graphql*) exit 0 ;;
  *) echo "unexpected: $*" >&2; exit 9 ;;
esac
"#;
    let path = dir.path().join("gh");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gh = path.to_str().unwrap().to_string();
    crate::forge_etag_store::set_test_daemon_store_dir(Some(dir.path().join("store")));
    let f = read_freshness(&gh, "acme/widgets", "main", H).unwrap();
    assert!(f.required.is_empty());
    assert_eq!(f.base_tip, None);
    assert!(!f.merge_queue);
    assert_eq!(staleness(&f), Staleness::Fresh(None));
}

// #16486: the operator must be a plausible forge login.
#[test]
fn accepts_plausible_logins() {
    let c = comments(H, H, "approved");
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    for op in ["alice", "a", "a-human", "rjwalters", "alice_emu", "A1"] {
        let d = evaluate("5", "main", LBL, &c, H, op, Ok(&f), false, &unmoved());
        assert!(matches!(&d, Decision::Release(b) if b.contains(&format!("@{op} "))), "{op}");
    }
}
#[test]
fn refuses_implausible_operator_logins() {
    let c = comments(H, H, "approved");
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let long = "a".repeat(40);
    let forbidden = [
        // #16486: the facade's 403 body on stdout, as seen live.
        r#"{"message":"Resource not accessible by integration","status":"403"}"#,
        "",
        " ",
        "alice\n",
        " alice",
        "alice ",
        "-alice",
        "_alice",
        "alice-",
        "al ice",
        "app/loom",
        "bot[bot]",
        long.as_str(),
    ];
    for op in forbidden {
        let d = evaluate("5", "main", LBL, &c, H, op, Ok(&f), false, &unmoved());
        assert!(
            matches!(&d, Decision::Refuse(m) if m.contains("forge login could not be read")),
            "{op:?} must be refused"
        );
    }
}

#[test]
fn clean_merge_release_uses_the_base_commit_from_the_pull() {
    let fx = update_branch_fixture("feature.txt", "feature", "base.txt", "base");
    let head = fx.update_branch();
    let assess =
        |base| clean_merge::assess_at_base(&fx.fx.repo, Some(9), &fx.reviewed, &head, base).0;
    assert_eq!(assess(&fx.base), Evidence::Proven);
    assert_eq!(assess(&fx.reviewed), Evidence::Refuted);
    assert_eq!(assess("0000000000000000000000000000000000000000"), Evidence::Indeterminate);
}
