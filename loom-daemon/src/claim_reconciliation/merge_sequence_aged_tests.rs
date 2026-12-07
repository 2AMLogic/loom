//! #17035: an aged bare `loom:sequenced` hold whose subject is gone reaches
//! the operator digest, and the scan that finds it changes nothing.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::claim_reconciliation::merge_sequence::{stall_hours, SEQUENCE_LABEL};
use crate::claim_reconciliation::open_pr_listing::test_support::{listing, pulls_arm_cmd, row};
use crate::forge_pull_listing::{parse_rest_pulls, RestPull};
use chrono::{DateTime, Utc};
use serial_test::serial;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

const REVIEW: &str = "loom:review-requested";
/// When the hold under test was applied.
const APPLIED: &str = "2026-12-04T11:07:33Z";
/// The same scene on the forge: applied long enough ago that any clock sees
/// it aged.
const OLD: &str = "2020-06-01T00:00:00Z";
const OLD_PUSH: &str = "2020-06-02T04:10:00Z";
/// The scan's clock: 48 h 52 m 27 s later.
const NOW: &str = "2026-12-06T12:00:00Z";
const MERGED_AT: &str = "2026-12-05T05:54:05Z";
const A: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";
const B: &str = "e4f5a6b7e4f5a6b7e4f5a6b7e4f5a6b7e4f5a6b7";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    at(NOW)
}

const BOUND: f64 = 12.0;

fn label_event(event: &str, at_: &str) -> serde_json::Value {
    serde_json::json!({
        "event": event,
        "label": {"name": SEQUENCE_LABEL},
        "created_at": at_,
        "actor": {"login": "operator"},
    })
}

fn timeline(rows: &[serde_json::Value]) -> Vec<u8> {
    serde_json::Value::Array(rows.to_vec())
        .to_string()
        .into_bytes()
}

/// A PR body naming a predecessor the way `builder-pr.md` tells a
/// conflict-stacked Builder to.
fn follower(number: u32, labels: &[&str], body: &str) -> RestPull {
    parse_rest_pulls(&listing(&[row(number, labels).base("main").body(body)]))
        .unwrap()
        .remove(0)
}

fn open(rows: &[RestPull]) -> Vec<RestPull> {
    rows.to_vec()
}

fn push(at_: &str, before: &str, after: &str) -> ForcePush {
    ForcePush {
        at: at(at_),
        before: before.to_string(),
        after: after.to_string(),
    }
}

fn compare(status: &str) -> Vec<u8> {
    format!(r#"{{"status":"{status}","ahead_by":3,"behind_by":5}}"#).into_bytes()
}

/// Every read canned, every read logged as `"<name> <target>"`.
#[derive(Default)]
struct Fake {
    open: Vec<RestPull>,
    timelines: BTreeMap<u32, Vec<u8>>,
    comments: BTreeMap<u32, Vec<String>>,
    pulls: BTreeMap<u32, Vec<u8>>,
    /// Base branch → the force pushes its activity feed reports.
    pushes: BTreeMap<String, Vec<ForcePush>>,
    /// `(before, after)` → the compare body.
    compares: BTreeMap<(String, String), Vec<u8>>,
    /// Reads that fail, by name.
    fail: Vec<&'static str>,
    log: Vec<String>,
}

impl Fake {
    fn can(&self, name: &'static str) -> bool {
        !self.fail.contains(&name)
    }

    /// The reported incident, genericized: a review-queue PR held behind a
    /// parent that has since merged.
    fn incident() -> Self {
        let mut f = Self {
            open: open(&[follower(
                86,
                &[REVIEW, SEQUENCE_LABEL],
                "This PR checks the parent stream. Stacked on #83.",
            )]),
            ..Self::default()
        };
        f.timelines
            .insert(86, timeline(&[label_event("labeled", APPLIED)]));
        f.pulls.insert(
            83,
            format!(r#"{{"state":"closed","merged":true,"merged_at":"{MERGED_AT}"}}"#).into_bytes(),
        );
        f
    }

    fn run(&mut self) -> Report {
        scan_with(self, now(), BOUND).expect("the canned listing always reads")
    }
}

impl AgedForge for Fake {
    fn open_prs(&self) -> anyhow::Result<Vec<RestPull>> {
        Ok(self.open.clone())
    }

    fn timeline(&mut self, pr: u32) -> Option<Vec<u8>> {
        self.log.push(format!("timeline {pr}"));
        if !self.can("timeline") {
            return None;
        }
        self.timelines.get(&pr).cloned()
    }

    fn trusted_bodies(&mut self, pr: u32) -> Option<Vec<String>> {
        self.log.push(format!("comments {pr}"));
        if !self.can("comments") {
            return None;
        }
        Some(self.comments.get(&pr).cloned().unwrap_or_default())
    }

    fn pull(&mut self, number: u32) -> Option<Vec<u8>> {
        self.log.push(format!("pull {number}"));
        if !self.can("pull") {
            return None;
        }
        self.pulls.get(&number).cloned()
    }

    fn force_pushes(&mut self, base_ref: &str, since: DateTime<Utc>) -> Option<Vec<ForcePush>> {
        self.log
            .push(format!("activity {base_ref} since {}", since.to_rfc3339()));
        if !self.can("activity") {
            return None;
        }
        Some(self.pushes.get(base_ref).cloned().unwrap_or_default())
    }

    fn compare(&mut self, before: &str, after: &str) -> Option<Vec<u8>> {
        self.log.push(format!("compare {before} {after}"));
        if !self.can("compare") {
            return None;
        }
        self.compares
            .get(&(before.to_string(), after.to_string()))
            .cloned()
    }
}

fn kinds(report: &Report) -> Vec<ReasonKind> {
    report.holds[0].reasons.iter().map(|r| r.kind).collect()
}

fn evidences(report: &Report) -> Vec<String> {
    report.holds[0]
        .reasons
        .iter()
        .map(|r| r.evidence.clone())
        .collect()
}

// ---- the two qualifying reasons ----

/// The reported shape: a named predecessor that merged.
#[test]
fn an_aged_bare_hold_behind_a_merged_predecessor_is_surfaced() {
    let mut f = Fake::incident();
    let report = f.run();
    assert_eq!((report.checked, report.stall_hours), (1, BOUND));
    assert_eq!(report.unreadable, Vec::<u32>::new());
    assert_eq!(report.holds.len(), 1);
    let hold = &report.holds[0];
    assert_eq!(hold.pr, 86);
    assert_eq!(hold.base, "main");
    assert_eq!(hold.since, at(APPLIED));
    assert!((hold.age_hours - 48.9).abs() < 0.06, "{}", hold.age_hours);
    assert_eq!(hold.labels, [REVIEW]);
    assert_eq!(kinds(&report), [ReasonKind::PredecessorGone]);
    assert_eq!(
        evidences(&report),
        [format!(
            "predecessor #83 named in the PR body (\"Stacked on #83\") merged at {MERGED_AT}"
        )]
    );
}

#[test]
fn a_predecessor_closed_without_merging_counts_too() {
    for (merged, verb) in [(true, "merged"), (false, "closed without merging")] {
        let mut f = Fake::incident();
        let (merged_at, closed_at) = if merged {
            (format!("\"{MERGED_AT}\""), "null".to_string())
        } else {
            ("null".to_string(), format!("\"{MERGED_AT}\""))
        };
        f.pulls.insert(
            83,
            format!(
                r#"{{"state":"closed","merged":{merged},"merged_at":{merged_at},"closed_at":{closed_at}}}"#
            )
            .into_bytes(),
        );
        let report = f.run();
        assert_eq!(report.holds.len(), 1, "{verb}");
        assert_eq!(
            evidences(&report),
            [format!(
                "predecessor #83 named in the PR body (\"Stacked on #83\") {verb} at {MERGED_AT}"
            )],
            "{verb}"
        );
    }
}

/// The other reason, separately: the base branch was rewritten during the
/// hold.
#[test]
fn a_verified_non_fast_forward_of_the_base_during_the_hold_is_surfaced() {
    let mut f = Fake::incident();
    f.pulls.clear();
    f.pulls
        .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
    f.pushes
        .insert("main".to_string(), vec![push("2026-12-05T04:10:00Z", A, B)]);
    f.compares
        .insert((A.to_string(), B.to_string()), compare("diverged"));
    let report = f.run();
    assert_eq!(kinds(&report), [ReasonKind::BaseRewritten]);
    assert_eq!(
        evidences(&report),
        [format!(
            "base `main` was force-pushed at 2026-12-05T04:10:00Z ({} → {}), a verified \
             non-fast-forward (compare: diverged)",
            &A[..7],
            &B[..7]
        )]
    );
    assert_eq!(f.log, ["timeline 86", "comments 86", "pull 83", "activity main since 2026-12-04T11:07:33+00:00", "compare a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4 e4f5a6b7e4f5a6b7e4f5a6b7e4f5a6b7e4f5a6b7"]);
}

#[test]
fn a_force_push_that_cannot_be_compared_still_counts_as_evidence() {
    for fail in ["compare", "activity-no-compare"] {
        let mut f = Fake::incident();
        f.pulls.clear();
        f.pulls
            .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
        f.pushes
            .insert("main".to_string(), vec![push("2026-12-05T04:10:00Z", A, B)]);
        if fail == "compare" {
            f.fail.push("compare");
        }
        let report = f.run();
        assert_eq!(kinds(&report), [ReasonKind::BaseRewritten], "{fail}");
        assert_eq!(
            evidences(&report),
            [format!(
                "base `main` was force-pushed at 2026-12-05T04:10:00Z ({} → {}); the push could \
                 not be verified as a fast-forward",
                &A[..7],
                &B[..7]
            )],
            "{fail}"
        );
        assert_eq!(report.evidence_unreadable, [86], "{fail}");
    }
}

/// One follower, one row, however many reasons qualify.
#[test]
fn both_reasons_on_one_hold_make_one_row() {
    let mut f = Fake::incident();
    f.pushes
        .insert("feature/issue-83".to_string(), vec![push("2026-12-05T06:00:00Z", B, A)]);
    f.compares
        .insert((B.to_string(), A.to_string()), compare("behind"));
    f.open[0].base_ref = Some("feature/issue-83".to_string());
    let report = f.run();
    assert_eq!(report.holds.len(), 1);
    assert_eq!(kinds(&report), [ReasonKind::PredecessorGone, ReasonKind::BaseRewritten]);
    assert_eq!(report.holds[0].base, "feature/issue-83");
}

// ---- what does not qualify ----

#[test]
fn a_fresh_hold_is_not_surfaced() {
    let mut f = Fake::incident();
    f.timelines
        .insert(86, timeline(&[label_event("labeled", "2026-12-06T06:00:00Z")]));
    let report = f.run();
    assert!(report.holds.is_empty() && report.unreadable.is_empty());
    assert_eq!(f.log, ["timeline 86"], "a fresh hold costs no comments read");
}

#[test]
fn the_age_is_measured_from_the_latest_application() {
    let mut f = Fake::incident();
    // Applied early, lifted, applied again an hour ago: the hold is fresh.
    f.timelines.insert(
        86,
        timeline(&[
            label_event("labeled", APPLIED),
            label_event("unlabeled", "2026-12-06T10:00:00Z"),
            label_event("labeled", "2026-12-06T11:00:00Z"),
        ]),
    );
    assert!(f.run().holds.is_empty());

    // The same history, re-applied a day ago: aged, from the second time.
    let mut f = Fake::incident();
    f.timelines.insert(
        86,
        timeline(&[
            label_event("labeled", APPLIED),
            label_event("unlabeled", "2026-12-05T10:00:00Z"),
            label_event("labeled", "2026-12-05T11:00:00Z"),
        ]),
    );
    let report = f.run();
    assert_eq!(report.holds.len(), 1);
    assert_eq!(report.holds[0].since, at("2026-12-05T11:00:00Z"));
    assert!((report.holds[0].age_hours - 25.0).abs() < 0.06);
}

#[test]
fn an_unrelated_pr_mention_is_not_a_predecessor() {
    for body in [
        "Relates to #83 and refs #99.",
        "The carrier from 83, restacked.",
        "Stacked on the parent branch.",
    ] {
        let mut f = Fake::incident();
        f.open = open(&[follower(86, &[REVIEW, SEQUENCE_LABEL], body)]);
        let report = f.run();
        assert!(report.holds.is_empty(), "{body}");
        assert!(!f.log.iter().any(|l| l.starts_with("pull ")), "{body}");
    }
}

#[test]
fn a_failed_predecessor_read_is_evidence_unreadable_not_an_open_predecessor() {
    let mut f = Fake::incident();
    f.fail.push("pull");
    let report = f.run();
    assert!(report.holds.is_empty() && report.unreadable.is_empty());
    assert_eq!(report.evidence_unreadable, [86]);
}

#[test]
fn an_open_predecessor_keeps_the_hold_quiet() {
    let mut f = Fake::incident();
    f.pulls
        .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
    let report = f.run();
    assert!(report.holds.is_empty() && report.unreadable.is_empty());
}

#[test]
fn an_ordinary_fast_forward_of_the_base_is_not_a_rewrite() {
    // A force push the compare proves to be a plain fast-forward.
    let mut f = Fake::incident();
    f.pulls.clear();
    f.pulls
        .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
    f.pushes
        .insert("main".to_string(), vec![push("2026-12-05T04:10:00Z", A, B)]);
    f.compares
        .insert((A.to_string(), B.to_string()), compare("ahead"));
    assert!(f.run().holds.is_empty());
    assert!(
        report_of_push_before_hold(f).holds.is_empty(),
        "a rewrite before the hold was applied is not during it"
    );
}

fn report_of_push_before_hold(mut f: Fake) -> Report {
    f.pushes.clear();
    f.pushes
        .insert("main".to_string(), vec![push("2026-12-04T10:00:00Z", A, B)]);
    f.compares.clear();
    f.run()
}

#[test]
fn the_newest_rewrite_during_the_hold_is_the_evidence() {
    let mut f = Fake::incident();
    f.pulls.clear();
    f.pulls
        .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
    let c = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
    f.pushes.insert(
        "main".to_string(),
        vec![
            push("2026-12-05T04:10:00Z", A, B),
            push("2026-12-05T09:30:00Z", B, c),
        ],
    );
    f.compares
        .insert((B.to_string(), c.to_string()), compare("diverged"));
    let report = f.run();
    assert_eq!(kinds(&report), [ReasonKind::BaseRewritten]);
    assert!(
        evidences(&report)[0].starts_with("base `main` was force-pushed at 2026-12-05T09:30:00Z")
    );
    assert_eq!(f.log.iter().filter(|l| l.starts_with("compare ")).count(), 1);
}

#[test]
fn a_hold_with_a_trusted_marker_is_the_passes_to_evaluate() {
    let mut f = Fake::incident();
    f.comments.insert(
        86,
        vec![format!(
            "<!-- loom:sequence after=83 pred_head={A} follower_head={B} plan=p1 source=pass -->"
        )],
    );
    let report = f.run();
    assert!(report.holds.is_empty() && report.unreadable.is_empty());
    assert_eq!(f.log, ["timeline 86", "comments 86"]);
}

#[test]
fn a_released_plan_followed_by_a_fresh_label_is_still_a_bare_hold() {
    let mut f = Fake::incident();
    f.comments.insert(
        86,
        vec![
            format!(
                "<!-- loom:sequence after=83 pred_head={A} follower_head={B} plan=p1 source=pass -->"
            ),
            "<!-- loom:sequence released plan=p1 -->".to_string(),
        ],
    );
    let report = f.run();
    assert_eq!(report.holds.iter().map(|h| h.pr).collect::<Vec<_>>(), [86]);
    assert!(report.unreadable.is_empty());
}

// ---- an unknown is never a row ----

#[test]
fn an_unknown_age_or_bareness_is_reported_as_unreadable() {
    for (fail, timeline_rows) in [
        ("timeline", None),
        ("comments", Some(vec![label_event("labeled", APPLIED)])),
    ] {
        let mut f = Fake::incident();
        f.fail.push(fail);
        if let Some(rows) = timeline_rows {
            f.timelines.insert(86, timeline(&rows));
        }
        let report = f.run();
        assert!(report.holds.is_empty(), "{fail}");
        assert_eq!(report.unreadable, [86], "{fail}");
    }

    // A timeline that names no application of the label, or whose newest
    // event for it is a removal, has no age to judge.
    for rows in [
        vec![],
        vec![label_event("unlabeled", APPLIED)],
        vec![label_event("labeled", "not a timestamp")],
        vec![
            serde_json::json!({"event": "labeled", "label": {"name": "loom:pr"}, "created_at": APPLIED}),
        ],
    ] {
        let mut f = Fake::incident();
        f.timelines.insert(86, timeline(&rows));
        let report = f.run();
        assert!(report.holds.is_empty(), "{rows:?}");
        assert_eq!(report.unreadable, [86], "{rows:?}");
    }

    let mut f = Fake::incident();
    f.timelines.insert(86, b"not json".to_vec());
    assert_eq!(f.run().unreadable, [86]);
}

#[test]
fn a_pr_without_the_hold_is_never_read() {
    let mut f = Fake::incident();
    f.open = open(&[
        follower(86, &[REVIEW, SEQUENCE_LABEL], "Stacked on #83."),
        follower(87, &[REVIEW], ""),
    ]);
    let report = f.run();
    assert_eq!(report.checked, 1);
    assert_eq!(report.holds.len(), 1);
    assert!(!f.log.iter().any(|l| l.contains(" 87")));
}

// ---- the digest contract: once, and gone once a human lifts the hold ----

#[test]
fn a_lifted_hold_leaves_the_report_and_its_labels_were_never_touched() {
    let mut f = Fake::incident();
    let before = f.open.clone();
    assert_eq!(f.run().holds.len(), 1);

    // A human removes `loom:sequenced`; the review state is what it was.
    f.open = open(&[follower(
        86,
        &[REVIEW],
        "This PR checks the parent stream. Stacked on #83.",
    )]);
    let report = f.run();
    assert_eq!(report.checked, 0);
    assert!(report.holds.is_empty() && report.unreadable.is_empty());
    assert_eq!(before[0].labels, [REVIEW, SEQUENCE_LABEL]);
}

#[test]
fn the_report_serializes_to_the_shape_the_digest_reads() {
    let mut f = Fake::incident();
    let json = serde_json::to_value(f.run()).unwrap();
    assert_eq!(json["stall_hours"], serde_json::json!(BOUND));
    assert_eq!(json["checked"], 1);
    assert_eq!(json["unreadable"], serde_json::json!([]));
    assert_eq!(json["evidence_unreadable"], serde_json::json!([]));
    assert_eq!(json["holds"][0]["pr"], 86);
    assert_eq!(json["holds"][0]["since"], "2026-12-04T11:07:33Z");
    assert_eq!(json["holds"][0]["age_hours"], serde_json::json!(48.9));
    assert_eq!(json["holds"][0]["labels"], serde_json::json!(["loom:review-requested"]));
    assert_eq!(json["holds"][0]["reasons"][0]["kind"], "predecessor_gone");
    assert!(json["holds"][0]["reasons"][0]["evidence"]
        .as_str()
        .is_some_and(|e| e.ends_with("merged at 2026-12-05T05:54:05Z")));
}

// ---- the pure pieces ----

#[test]
fn named_predecessor_reads_only_an_explicit_stack_reference() {
    for (body, want) in [
        ("It checks the stream. Stacked on #283.", Some(283)),
        ("Stacked on #283 (conflict stacking, depth 1)", Some(283)),
        ("**Stacked on #283**", Some(283)),
        ("stacked ON #9", Some(9)),
        ("\n- stacked on #12\n", Some(12)),
        ("first stacked on #4 then stacked on #6", Some(4)),
        ("unstacked on #4", None),
        ("stacked on 283", None),
        ("stacked on the parent branch", None),
        ("stacked on #0", None),
        ("stacked on #abc", None),
        ("Relates to #283", None),
        ("", None),
    ] {
        assert_eq!(named_predecessor(body), want, "{body:?}");
    }
}

#[test]
fn label_applied_at_reads_a_paginated_timeline_oldest_page_first() {
    let pages = format!(
        "{}{}",
        serde_json::Value::Array(vec![label_event("labeled", APPLIED)]),
        serde_json::Value::Array(vec![label_event("labeled", "2026-12-05T11:00:00Z")]),
    );
    assert_eq!(label_applied_at(pages.as_bytes()), Some(at("2026-12-05T11:00:00Z")));
    assert_eq!(label_applied_at(b"[]"), None);
    assert_eq!(label_applied_at(b"not json"), None);
}

#[test]
fn predecessor_gone_needs_a_closed_pull() {
    for (json, want) in [
        (
            r#"{"state":"closed","merged":true,"merged_at":"2026-12-05T05:54:05Z"}"#,
            Some((PredecessorOutcome::Merged, Some(MERGED_AT.to_string()))),
        ),
        (
            r#"{"state":"closed","merged":false,"closed_at":"2026-12-05T05:54:05Z"}"#,
            Some((PredecessorOutcome::ClosedUnmerged, Some(MERGED_AT.to_string()))),
        ),
        (r#"{"state":"closed","merged":true}"#, Some((PredecessorOutcome::Merged, None))),
        (r#"{"state":"open","merged":false}"#, None),
        (r#"{"state":"closed"}"#, None),
        (r#"{"merged":true}"#, None),
        ("not json", None),
    ] {
        assert_eq!(predecessor_gone(json.as_bytes()), want, "{json}");
    }
}

#[test]
fn only_force_push_activity_is_a_force_push() {
    let activity = serde_json::json!([
        {"activity_type": "push", "ref": "refs/heads/main", "before": A, "after": B,
         "timestamp": "2026-12-05T04:00:00Z", "actor": {"login": "builder"}},
        {"activity_type": "force_push", "ref": "refs/heads/main", "before": A, "after": B,
         "timestamp": "2026-12-05T04:10:00Z", "actor": {"login": "operator"}},
        {"activity_type": "force_push", "ref": "refs/heads/main", "before": "short", "after": B,
         "timestamp": "2026-12-05T04:20:00Z"},
        {"activity_type": "force_push", "ref": "refs/heads/main", "before": A, "after": B,
         "timestamp": "yesterday"},
    ])
    .to_string();
    assert_eq!(
        parse_force_pushes(activity.as_bytes()),
        vec![push("2026-12-05T04:10:00Z", A, B)]
    );
    assert!(parse_force_pushes(b"not json").is_empty());
    // Two `--paginate` pages back to back.
    let paged = format!("{activity}{activity}");
    assert_eq!(parse_force_pushes(paged.as_bytes()).len(), 2);
}

#[test]
fn ancestry_reads_the_compare_status() {
    for (status, want) in [
        ("ahead", Ancestry::FastForward),
        ("behind", Ancestry::NonFastForward),
        ("diverged", Ancestry::NonFastForward),
        ("identical", Ancestry::Unchanged),
        ("something-new", Ancestry::Unverified),
    ] {
        assert_eq!(ancestry(Some(&compare(status))), want, "{status}");
    }
    assert_eq!(ancestry(None), Ancestry::Unverified);
    assert_eq!(ancestry(Some(b"not json")), Ancestry::Unverified);
}

#[test]
fn the_activity_window_is_the_smallest_period_that_covers_the_hold() {
    for (age, want) in [
        (0.5, "day"),
        (23.9, "day"),
        (24.0, "week"),
        (167.9, "week"),
        (168.0, "month"),
        (719.0, "month"),
        (720.0, "quarter"),
        (2_159.0, "quarter"),
        (2_160.0, "year"),
        (9_999.0, "year"),
    ] {
        assert_eq!(activity_period(age), want, "{age}");
    }
}

#[test]
fn a_body_without_a_base_branch_never_asks_the_activity_feed() {
    let mut f = Fake::incident();
    f.pulls
        .insert(83, br#"{"state":"open","merged":false}"#.to_vec());
    f.open[0].base_ref = None;
    assert!(f.run().holds.is_empty());
    assert!(!f.log.iter().any(|l| l.starts_with("activity ")));
}

// ---- end to end through a fake `gh`: the production reads ----

/// A fake `gh` serving every read the production forge makes. Writing
/// `<dir>/relabeled` switches the listing to `listing_b`.
fn fake_gh(dir: &Path, listing_a: &str, listing_b: &str, arms: &str) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let rel = dir.join("relabeled");
    std::fs::write(&log, "").unwrap();
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{}'
if [ "$1" != "api" ]; then exit 0; fi
[ -e '{}' ] && SWITCHED=1
{}
{}
exit 0
"#,
        log.display(),
        rel.display(),
        pulls_arm_cmd(&format!(
            "if [ -n \"${{SWITCHED:-}}\" ]; then echo '{listing_b}'; else echo '{listing_a}'; fi"
        )),
        arms,
    );
    let bin = dir.join("fake-gh-aged.sh");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

/// A fake `gh` whose open-PR listing fails: a failed read, never an empty one.
fn failing_gh(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    std::fs::write(&log, "").unwrap();
    let bin = dir.join("fake-gh-aged.sh");
    std::fs::write(&bin, "#!/usr/bin/env bash\nexit 3\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn arms(timeline_json: &str, comments_json: &str) -> String {
    format!(
        r#"case "$*" in
  *'/issues/86/timeline'*) echo '{timeline_json}' ;;
  *'/issues/86/comments'*) echo '{comments_json}' ;;
  *'/pulls/83') echo '{{"state":"closed","merged":true,"merged_at":"{MERGED_AT}"}}' ;;
  *'/activity?'*) echo '[{{"activity_type":"force_push","ref":"refs/heads/main","before":"{A}","after":"{B}","timestamp":"{OLD_PUSH}","actor":{{"login":"operator"}}}}]' ;;
  *'/compare/{A}...{B}'*) echo '{{"status":"diverged"}}' ;;
  *) echo "unexpected read: $*" >&2; exit 3 ;;
esac
"#
    )
}

fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Every logged `gh` call is a plain `api` read: no method override, no
/// request body, no `pr` / `issue` write verb.
fn assert_reads_only(calls: &[String]) {
    assert!(!calls.is_empty(), "the scan made no call at all");
    for c in calls {
        assert!(c.starts_with("api "), "not a read: {c}");
        for write in ["--method", "--raw-field", "--input", "-X ", "-F ", "-f "] {
            assert!(!c.contains(write), "a write-shaped call: {c}");
        }
    }
}

/// Every production read against the forge, and the JSON the digest reads.
#[test]
#[serial]
fn the_production_reads_surface_the_incident_and_write_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let body = "This PR checks the parent stream. Stacked on #83.";
    let timeline_json = timeline(&[label_event("labeled", OLD)]);
    let (gh, log) = fake_gh(
        dir.path(),
        &listing(&[row(86, &[REVIEW, SEQUENCE_LABEL]).body(body)]),
        &listing(&[row(86, &[REVIEW]).body(body)]),
        &arms(&String::from_utf8(timeline_json).unwrap(), "[]"),
    );

    let report = scan(&gh, &root).unwrap();
    assert_eq!(report.stall_hours, stall_hours());
    assert_eq!(report.unreadable, Vec::<u32>::new());
    assert_eq!(report.holds.len(), 1);
    assert_eq!(kinds(&report), [ReasonKind::PredecessorGone, ReasonKind::BaseRewritten]);

    let calls = calls(&log);
    assert_reads_only(&calls);
    for needle in [
        "pulls?state=open",
        "issues/86/timeline?per_page=100 --paginate",
        "issues/86/comments?per_page=100 --paginate",
        "pulls/83",
        "activity?activity_type=force_push&ref=refs/heads/main&time_period=year&per_page=100",
        &format!("compare/{A}...{B}"),
    ] {
        assert!(calls.iter().any(|c| c.contains(needle)), "missing {needle}: {calls:#?}");
    }
    assert_eq!(
        calls.iter().filter(|c| c.contains("compare/")).count(),
        1,
        "one compare per scanned force push: {calls:#?}"
    );
}

/// Criterion 3: after a human lifts the hold the same scan reports nothing,
/// and the review label is still what it was.
#[test]
#[serial]
fn a_lifted_hold_disappears_on_the_next_scan() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let body = "This PR checks the parent stream. Stacked on #83.";
    let timeline_json = timeline(&[label_event("labeled", OLD)]);
    let (gh, log) = fake_gh(
        dir.path(),
        &listing(&[row(86, &[REVIEW, SEQUENCE_LABEL]).body(body)]),
        &listing(&[row(86, &[REVIEW]).body(body)]),
        &arms(&String::from_utf8(timeline_json).unwrap(), "[]"),
    );
    assert_eq!(scan(&gh, &root).unwrap().holds.len(), 1);

    std::fs::write(dir.path().join("relabeled"), "").unwrap();
    let report = scan(&gh, &root).unwrap();
    assert_eq!(report.checked, 0);
    assert!(report.holds.is_empty());
    assert_reads_only(&calls(&log));
}

/// A failed listing is an error, never an empty report.
#[test]
#[serial]
fn a_failed_listing_is_not_zero_holds() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let (gh, log) = failing_gh(dir.path());
    assert!(scan(&gh, &root).is_err());
    assert!(calls(&log).is_empty(), "a failed listing reads nothing else: the scan stops");
}
