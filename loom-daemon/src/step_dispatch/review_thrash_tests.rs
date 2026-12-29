//! #17167: the thrash bound's cap record — what is due, what is posted, and
//! the spans it leaves, against a fake forge.

use std::collections::HashMap;

use super::*;
use crate::champion_hold::review_thrash::{self, Reviewer};

fn row(number: u32, pr: bool, labels: &[&str]) -> RestIssue {
    RestIssue {
        number,
        title: Some(format!("row {number}")),
        labels: labels.iter().map(ToString::to_string).collect(),
        created_at: None,
        updated_at: None,
        closed_at: None,
        state: "open".into(),
        body: None,
        author: Some("bot".into()),
        author_association: None,
        is_pull_request: pr,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

fn ee(verdict: &str, head: usize) -> String {
    format!(
        "<!-- RATIFY-KEY: ee verdict={verdict} block=o/r#7 sha={head:040x} \
         reviewer=ratification-ee date=2026-12-06T00:00:00Z -->"
    )
}

fn market(verdict: &str, head: usize) -> String {
    format!(
        "<!-- RATIFY-KEY: market verdict={verdict} block=o/r#7 sha={head:040x} \
         reviewer=ratification-market date=2026-12-06T00:00:00Z -->"
    )
}

/// A `changes-requested` verdict comment, attributed to `runtime` when given
/// and to nobody (a routing mirror) when not.
fn rejected(head: usize, runtime: Option<&str>) -> String {
    match runtime {
        Some(runtime) => format!(
            "<!-- loom:verdict-runtime runtime={runtime} session=s -->\n\
             <!-- loom:verdict-sha sha={head:040x} verdict=changes-requested -->"
        ),
        None => format!("<!-- loom:verdict-sha sha={head:040x} verdict=changes-requested -->"),
    }
}

/// A fired streak over `0..n`, read off the thread that made it, as the
/// gather's marker read hands it to the pass.
fn fired(thread: &[String], n: usize) -> Option<crate::champion_hold::review_thrash::Thrash> {
    review_thrash::read(thread, n).thrash
}

#[derive(Default)]
struct FakeForge {
    posted: Vec<(u32, String)>,
    fail: Vec<u32>,
}

impl CapForge for FakeForge {
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String> {
        if self.fail.contains(&pr) {
            return Err("rate limited".into());
        }
        self.posted.push((pr, body.to_string()));
        Ok(())
    }
}

#[test]
fn only_blocked_prs_whose_streak_has_no_record_are_due() {
    let thread: Vec<String> = (0..5).map(|h| ee("request-changes", h)).collect();
    let due_thrash = fired(&thread, 5).unwrap();
    let mut markers = HashMap::new();
    markers.insert(
        7,
        PullMarkers {
            champion_hold: true,
            doctor_cycle_capped: true,
            thrash_record_due: Some(due_thrash.clone()),
            ..PullMarkers::default()
        },
    );
    // The same streak once its cap record stands: it still holds Doctor, but
    // nothing is owed.
    let mut recorded = thread.clone();
    recorded.push(due_thrash.cap_comment());
    let standing = review_thrash::read(&recorded, 5);
    assert!(standing.thrash.is_some() && !standing.record_due);
    markers.insert(
        8,
        PullMarkers {
            champion_hold: true,
            doctor_cycle_capped: true,
            thrash_record_due: None,
            ..PullMarkers::default()
        },
    );
    let rows = vec![
        row(7, true, &["loom:blocked", "loom:changes-requested"]),
        row(8, true, &["loom:blocked", "loom:changes-requested"]),
        // Not held: the pass never writes on it.
        row(9, true, &["loom:changes-requested"]),
        // A blocked issue, and a blocked PR whose comments were not read.
        row(10, false, &["loom:blocked"]),
        row(11, true, &["loom:blocked"]),
    ];
    let due = due(&rows, &markers);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0, 7);
    assert_eq!(due[0].1, due_thrash);
}

#[test]
fn each_due_record_is_posted_and_a_failed_post_stays_due() {
    let thread: Vec<String> = (0..5).map(|h| ee("request-changes", h)).collect();
    let thrash = fired(&thread, 5).unwrap();
    let owed = vec![(7, thrash.clone()), (8, thrash)];
    let mut forge = FakeForge::default();
    let posted = apply(Some(&mut forge), &owed);
    assert_eq!(posted.len(), 2);
    assert_eq!(forge.posted.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(), [7, 8]);
    let (pr, body) = &forge.posted[0];
    assert_eq!(*pr, 7);
    assert!(body.starts_with(crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER), "{body}");
    assert!(body.contains("**Parked: 5 consecutive reviewed heads"), "{body}");
    assert!(body.contains("| Head | Judge / second review | EE key | market key | unattributed |"));
    assert_eq!(body.matches("| `").count(), 5, "one row per head");

    // A post the forge refuses is not reported as made: nothing else changed
    // on the PR, so the next tick finds the streak due again.
    let thread: Vec<String> = (0..5).map(|h| ee("request-changes", h)).collect();
    let thrash = fired(&thread, 5).unwrap();
    let owed = vec![(7, thrash.clone()), (8, thrash)];
    let mut forge = FakeForge {
        fail: vec![7],
        ..Default::default()
    };
    let posted = apply(Some(&mut forge), &owed);
    assert_eq!(posted.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(), [8]);
    assert_eq!(forge.posted.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(), [8]);
    // No forge (a gate refused): nothing is posted, nothing is reported.
    let forge = FakeForge::default();
    assert!(apply(None::<&mut FakeForge>, &owed).is_empty());
    assert!(forge.posted.is_empty());
}

#[test]
fn a_stale_listing_or_nothing_due_posts_nothing() {
    // A stale listing is refused before any forge gate is consulted.
    let markers = HashMap::new();
    assert_eq!(
        tick(
            "o/r",
            Path::new("."),
            Path::new("gh"),
            &[row(7, true, &["loom:blocked"])],
            &markers,
            true
        ),
        0
    );
}

#[test]
fn every_record_is_one_park_span_and_one_head_span_per_head() {
    use crate::observability::ops::capture;
    let thread = vec![
        ee("request-changes", 0),
        rejected(0, Some("claude")),
        rejected(0, Some("opencode")),
        market("uncompetitive", 1),
        rejected(1, None),
        market("escalate", 2),
        market("adequate-for-catalog", 2),
        ee("request-changes", 2),
        ee("request-changes", 3),
        ee("request-changes", 4),
    ];
    let thrash = fired(&thread, 5).expect("five blocked heads");
    let (_, captured) = capture::capture(|| emit("o/r", 7, &thrash));
    assert_eq!(captured.spans.len(), 6, "a park span and one per head");
    let names: Vec<&str> = captured.spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "review_thrash.park",
            "review_thrash.head",
            "review_thrash.head",
            "review_thrash.head",
            "review_thrash.head",
            "review_thrash.head",
        ]
    );
    let attr = |i: usize, k: &str| captured.spans[i].attributes.get(k).map(String::as_str);
    // The park span: the streak's length, the `(head, reviewer)` pairs of it
    // that are blocked, and each reviewer's blocked-head count (two Judge
    // runtimes on one head are one).
    assert_eq!(attr(0, "loom.repo"), Some("o/r"));
    assert_eq!(attr(0, "loom.pr_number"), Some("7"));
    assert_eq!(attr(0, "loom.review_thrash.heads"), Some("5"));
    assert_eq!(attr(0, "loom.review_thrash.blocking"), Some("7"));
    assert_eq!(attr(0, "loom.review_thrash.judge"), Some("1"));
    assert_eq!(attr(0, "loom.review_thrash.ee_key"), Some("4"));
    assert_eq!(attr(0, "loom.review_thrash.market_key"), Some("1"));
    assert_eq!(attr(0, "loom.review_thrash.unattributed"), Some("1"));
    // A head span: the head, its place in the streak, the reviewers blocking
    // it, and each reviewer's count of blocking verdicts there.
    assert_eq!(attr(1, "loom.review_thrash.index"), Some("1"));
    assert_eq!(attr(1, "loom.head_sha"), Some(thrash.heads[0].head.as_str()));
    assert_eq!(attr(1, "loom.review_thrash.blocking"), Some("2"));
    assert_eq!(attr(1, "loom.review_thrash.judge"), Some("2"));
    assert_eq!(attr(1, "loom.review_thrash.ee_key"), Some("1"));
    assert_eq!(attr(2, "loom.review_thrash.index"), Some("2"));
    assert_eq!(attr(2, "loom.review_thrash.ee_key"), Some("0"));
    assert_eq!(attr(2, "loom.review_thrash.market_key"), Some("1"));
    assert_eq!(attr(2, "loom.review_thrash.unattributed"), Some("1"));
    assert_eq!(attr(3, "loom.review_thrash.index"), Some("3"));
    assert_eq!(attr(3, "loom.review_thrash.ee_key"), Some("1"));
    assert_eq!(attr(3, "loom.review_thrash.market_key"), Some("0"), "the market key retracted");
    assert_eq!(attr(5, "loom.review_thrash.index"), Some("5"));
    assert_eq!(attr(5, "loom.review_thrash.blocking"), Some("1"));
    // Every key is on the export allowlist, and the collector keeps it.
    let collector = include_str!("../../../defaults/observability/collector/config.yaml");
    for key in [
        "loom.review_thrash.heads",
        "loom.review_thrash.index",
        "loom.review_thrash.blocking",
        "loom.review_thrash.judge",
        "loom.review_thrash.ee_key",
        "loom.review_thrash.market_key",
        "loom.review_thrash.unattributed",
    ] {
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
        assert!(collector.contains(&format!("\"{key}\"")), "{key} not in collector keep_keys");
    }
    assert_eq!(
        Reviewer::ALL.map(|r| format!("loom.review_thrash.{}", r.wire())),
        [
            "loom.review_thrash.judge",
            "loom.review_thrash.ee_key",
            "loom.review_thrash.market_key",
            "loom.review_thrash.unattributed",
        ]
    );
}

/// A completion this process already recorded is not posted again when a
/// lagging listing still shows the streak as unrecorded; a post that failed
/// is retried, a newer completion is recorded, and so is another repo's PR.
#[test]
fn a_recorded_completion_is_not_posted_twice_from_a_lagging_listing() {
    let thread: Vec<String> = (0..5).map(|h| ee("request-changes", h)).collect();
    let thrash = fired(&thread, 5).unwrap();
    let mut recorded = Ledger::default();
    let due = vec![(7, thrash.clone()), (8, thrash.clone())];
    assert_eq!(unrecorded("o/r", due.clone(), &mut recorded).len(), 2, "nothing recorded yet");
    // The first tick posted PR 7's record; PR 8's post failed.
    note("o/r", &[(7, thrash.clone())], &mut recorded);
    let again = unrecorded("o/r", due, &mut recorded);
    assert_eq!(
        again.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(),
        [8],
        "only the failed post is retried"
    );
    // Another repo's PR 7 is another PR.
    assert_eq!(unrecorded("other/r", vec![(7, thrash.clone())], &mut recorded).len(), 1);
    // A streak that completes again at a newer verdict is recorded again.
    let mut newer = thrash;
    newer.completed_at += 1;
    assert_eq!(unrecorded("o/r", vec![(7, newer)], &mut recorded).len(), 1);
}

#[test]
fn an_app_derived_streak_is_derived_again_whatever_the_policy_now_counts() {
    let thread: Vec<String> = (0..5).map(|h| ee("request-changes", h)).collect();
    let thrash = fired(&thread, 5).unwrap();
    let due = vec![(7, thrash.clone())];
    let app = HashSet::from([7]);
    let none = HashSet::new();
    // Switched to comments-only: the App rejections no longer count.
    assert!(still_due(due.clone(), true, &app, |_| None).is_empty());
    // An approval arrived after discovery, so the fresh read finds no streak.
    assert!(still_due(due.clone(), false, &none, |_| None).is_empty());
    // The same streak read again stands.
    assert_eq!(still_due(due.clone(), false, &app, |_| Some(thrash.clone())), due);
    // Comments only, and App reviews never had a part: no second read.
    assert_eq!(still_due(due.clone(), true, &none, |_| unreachable!()), due);
}
