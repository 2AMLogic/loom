//! #17035: a Doctor hand-back restores `loom:review-requested` but leaves the
//! `loom:merge-conflict` it found beside it. On the reporting repository one
//! such PR sat `MERGEABLE` for 33 h with both labels, because a mergeable
//! review-queue PR reached neither the approved-PR cleanup nor `ClearIfOurs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::claim_reconciliation::open_pr_listing::test_support::{
    listing, mergeable_arm, pulls_arm, pulls_arm_cmd, row, Row,
};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

const PR: u32 = 286;

/// PR `n`'s head as the fake `gh` reports it: `n` in 40-digit hex.
fn head_of(n: u32) -> String {
    format!("{n:040x}")
}

fn pr(mergeable: Mergeable, labels: &[&str]) -> ConflictPr {
    ConflictPr {
        number: PR,
        head_sha: Some(head_of(PR)),
        mergeable,
        labels: labels.iter().map(ToString::to_string).collect(),
        updated_at: None,
    }
}

/// A trusted comment row carrying `body`.
fn trusted(body: &str) -> String {
    format!(
        r#"[{{"user":{{"login":"loom-fleet-dispatch[bot]","type":"Bot"}},"author_association":"NONE","body":"{body}"}}]"#
    )
}

fn orphan_flag(head: &str) -> String {
    format!("<!-- loom:orphan-stack flagged parent=77 head={head} -->")
}

// ---- the pure decision ----

#[test]
fn mergeable_rereview_pr_loses_only_the_stale_conflict_label() {
    assert_eq!(
        decide_review_conflict(&pr(Mergeable::Mergeable, &[REVIEW_REQUESTED, MERGE_CONFLICT])),
        ConflictAction::RereviewLabelClear
    );
    // A sequencing hold beside it is a human's: only the conflict label is
    // this pass's to take off.
    assert_eq!(
        decide_review_conflict(&pr(
            Mergeable::Mergeable,
            &[
                REVIEW_REQUESTED,
                MERGE_CONFLICT,
                super::super::merge_sequence::SEQUENCE_LABEL
            ]
        )),
        ConflictAction::RereviewLabelClear
    );
    // Nothing stale to remove: an ordinary review-queue PR is left alone.
    assert_eq!(
        decide_review_conflict(&pr(Mergeable::Mergeable, &[REVIEW_REQUESTED])),
        ConflictAction::Keep(ConflictKeepReason::NoChange)
    );
}

#[test]
fn unknown_head_keeps_the_conflict_label() {
    assert_eq!(
        decide_review_conflict(&pr(Mergeable::Unknown, &[REVIEW_REQUESTED, MERGE_CONFLICT])),
        ConflictAction::Keep(ConflictKeepReason::Unknown)
    );
}

#[test]
fn hold_and_in_flight_guards_still_apply_at_re_review() {
    for hold in VERDICT_HOLD_LABELS.iter() {
        assert_eq!(
            decide_review_conflict(&pr(
                Mergeable::Mergeable,
                &[REVIEW_REQUESTED, MERGE_CONFLICT, hold]
            )),
            ConflictAction::Keep(ConflictKeepReason::Held),
            "{hold}"
        );
    }
    for claim in IN_FLIGHT_LABELS {
        assert_eq!(
            decide_review_conflict(&pr(
                Mergeable::Mergeable,
                &[REVIEW_REQUESTED, MERGE_CONFLICT, claim]
            )),
            ConflictAction::Keep(ConflictKeepReason::InFlight),
            "{claim}"
        );
    }
}

#[test]
fn an_orphan_stack_flag_counts_only_at_the_head_it_names() {
    let head = head_of(PR);
    let stale = head_of(PR + 1);
    assert!(orphan_flag_at_head(&[format!("flagged\n{}", orphan_flag(&head))], &head));
    assert!(
        !orphan_flag_at_head(&[orphan_flag(&stale)], &head),
        "a flag at an earlier head is spent"
    );
    assert!(!orphan_flag_at_head(&[orphan_flag(&head)], ""));
    assert!(!orphan_flag_at_head(
        &["<!-- loom:orphan-stack retargeted parent=77 -->".to_string()],
        &head
    ));
    assert!(!orphan_flag_at_head(&[], &head));
}

// ---- end to end through a fake `gh` ----

/// A fake `gh` that answers the REST listing with `before` until its first
/// `pr edit`, then with `after` (the relabel took). Every other `api` call is
/// the comments walk: it prints `comments`, or exits 1 when `comments` is
/// `None`.
fn fake_gh(dir: &Path, before: &Row, after: &Row, comments: Option<&str>) -> (PathBuf, PathBuf) {
    let single = mergeable_arm("true", std::slice::from_ref(before));
    let [before, after] = [before, after].map(|r| listing(std::slice::from_ref(r)));
    let log = dir.join("gh.log");
    let switched = dir.join("relabeled");
    std::fs::write(&log, "").unwrap();
    let comments_arm = match comments {
        Some(c) => format!("echo '{c}'; exit 0"),
        None => "exit 1".to_string(),
    };
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{}'
case "$*" in 'pr edit'*) : > '{}'; exit 0 ;; esac
{}
{}
if [ "$1" = "api" ]; then {}; fi
exit 0
"#,
        log.display(),
        switched.display(),
        pulls_arm_cmd(&format!(
            "if [ -e '{}' ]; then echo '{after}'; else echo '{before}'; fi",
            switched.display()
        )),
        single,
        comments_arm,
    );
    let bin = dir.join("fake-gh-rereview.sh");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn pass(gh: &Path, root: &Path, log: &Path) -> (ReviewConflictStats, Vec<String>) {
    let prev = std::env::var(REVIEW_CONFLICT_ENABLED_ENV).ok();
    std::env::remove_var(REVIEW_CONFLICT_ENABLED_ENV);
    let stats = reconcile_review_conflicts(gh, root);
    if let Some(v) = prev {
        std::env::set_var(REVIEW_CONFLICT_ENABLED_ENV, v);
    }
    let calls = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("pr "))
        .map(str::to_string)
        .collect();
    (stats, calls)
}

fn scene(comments: Option<&str>) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let before = row(PR, &[REVIEW_REQUESTED, MERGE_CONFLICT, "loom:sequenced"])
        .updated("2026-12-05T07:01:31Z");
    let after = row(PR, &[REVIEW_REQUESTED, "loom:sequenced"]).updated("2026-12-05T07:10:00Z");
    let (gh, log) = fake_gh(dir.path(), &before, &after, comments);
    (dir, root, gh, log)
}

/// The Doctor hand-back replayed: one relabel that removes
/// `loom:merge-conflict` and touches nothing else, then a second pass that
/// makes no edit at all.
#[test]
#[serial]
fn handback_replay_removes_only_the_conflict_label_then_nothing() {
    let (_dir, root, gh, log) = scene(Some("[]"));

    let (stats, calls) = pass(&gh, &root, &log);
    assert_eq!((stats.checked, stats.rereview_cleared), (1, 1), "{calls:?}");
    assert_eq!(
        calls,
        ["pr edit 286 --remove-label loom:merge-conflict"],
        "label only: no comment, review state untouched"
    );

    let (stats, calls) = pass(&gh, &root, &log);
    assert_eq!(stats.rereview_cleared, 0);
    assert_eq!(calls.len(), 1, "the second pass makes no edit: {calls:?}");
}

#[test]
#[serial]
fn an_orphan_stack_recovery_signal_at_the_current_head_keeps_the_label() {
    let head = head_of(PR);
    let (_dir, root, gh, log) = scene(Some(&trusted(&format!(
        "{}\\nStacked on a parent that closed unmerged",
        orphan_flag(&head)
    ))));

    let (stats, calls) = pass(&gh, &root, &log);
    assert_eq!(stats.rereview_cleared, 0);
    assert!(calls.is_empty(), "the recovery signal is not a stale label: {calls:?}");
}

#[test]
#[serial]
fn a_spent_or_untrusted_orphan_flag_does_not_keep_the_label() {
    let outsider = format!(
        r#"[{{"user":{{"login":"drive-by","type":"User"}},"author_association":"NONE","body":"{}"}}]"#,
        orphan_flag(&head_of(PR))
    );
    for comments in [trusted(&orphan_flag(&head_of(PR + 1))), outsider] {
        let (_dir, root, gh, log) = scene(Some(&comments));
        let (stats, calls) = pass(&gh, &root, &log);
        assert_eq!(stats.rereview_cleared, 1, "{comments}");
        assert_eq!(calls, ["pr edit 286 --remove-label loom:merge-conflict"], "{comments}");
    }
}

#[test]
#[serial]
fn an_unreadable_comment_thread_keeps_the_label() {
    let (_dir, root, gh, log) = scene(None);

    let (stats, calls) = pass(&gh, &root, &log);
    assert_eq!(stats.rereview_cleared, 0);
    assert!(calls.is_empty(), "{calls:?}");
}

#[test]
#[serial]
fn an_unknown_or_conflicting_head_never_loses_the_label() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let rows = [row(PR, &[REVIEW_REQUESTED, MERGE_CONFLICT])];

    for (state, flagged) in [("null", false), ("false", true)] {
        let log = dir.path().join(format!("gh-{state}.log"));
        std::fs::write(&log, "").unwrap();
        let script = format!(
            r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{}'
{}
{}
if [ "$1" = "api" ]; then echo '[]'; fi
exit 0
"#,
            log.display(),
            pulls_arm(&rows),
            mergeable_arm(state, &rows),
        );
        let gh = dir.path().join(format!("fake-gh-{state}.sh"));
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (stats, calls) = pass(&gh, &root, &log);
        assert_eq!(stats.rereview_cleared, 0, "{state}");
        assert!(
            calls
                .iter()
                .all(|c| !c.contains("--remove-label loom:merge-conflict")),
            "{state}: {calls:?}"
        );
        if flagged {
            assert!(
                calls
                    .iter()
                    .any(|c| c.contains("--add-label loom:merge-conflict")),
                "a still-conflicting head keeps the conflict label: {calls:?}"
            );
        } else {
            assert!(calls.is_empty(), "UNKNOWN is no information: {calls:?}");
        }
    }
}
