//! The red-main-fix lane (#9244 §6): a halted repo admits only its fixes on
//! a verified-red `main`, the CI fallback when the gate is disabled, and
//! #10118's unpromoted fixes and escalation, through
//! [`evaluate`](crate::work_finder::main_red_fix::evaluate) —
//! the one call the step tick makes per repo
//! (`step_dispatch::driver::list_one`). The order and admission the old
//! `loom:issue` tick gave the lane are the step engine's now
//! (`step_dispatch::item_draw_tests`, `step_dispatch::driver_tests`).

use super::*;
use crate::work_finder::main_red_fix::latest_run_is_failure;

fn fix(n: u32) -> WorkItem {
    WorkItem::new(n, vec!["loom:issue".into()])
        .with_body(Some("Fixes red main.\n\n<!-- loom:main-red-fix -->\n".into()))
}

fn dated(item: WorkItem, created_at: &str) -> WorkItem {
    WorkItem {
        created_at: Some(created_at.to_string()),
        ..item
    }
}

const RED: RedMainLane = RedMainLane {
    verified_red: true,
    gate_disabled: false,
    other_hold: false,
};

#[test]
fn the_marker_is_line_anchored() {
    assert!(fix(1).is_main_red_fix());
    assert!(!issue(1).is_main_red_fix());
    let quoted = issue(2).with_body(Some("Add `<!-- loom:main-red-fix -->` to it".into()));
    assert!(!quoted.is_main_red_fix(), "prose quoting the marker does not fire");
}

#[test]
fn with_the_gate_disabled_ci_decides_red() {
    let gate_off = RedMainLane {
        gate_disabled: true,
        ..RedMainLane::default()
    };
    // #11508 removed the ordering boost this used to be observed through;
    // what CI decides now is whether `main` counts as red (which admits an
    // unpromoted fix, see the `..._unpromoted_fix_is_admitted` test).
    assert!(gate_off.is_red(&[issue(1), fix(9)], || true), "CI red");
    assert!(!gate_off.is_red(&[issue(1), fix(9)], || false), "CI green");
    // The CI read happens only when a marker-bearing candidate exists.
    let mut asked = false;
    assert!(!gate_off.is_red(&[issue(1)], || {
        asked = true;
        true
    }));
    assert!(!asked, "no marker, no forge read");
    // An enabled gate never consults CI.
    assert!(!RedMainLane::default().is_red(&[fix(9)], || true));
}

#[test]
fn the_ci_fallback_reads_the_newest_commits_runs() {
    let red = r#"[
        {"headSha":"new","status":"completed","conclusion":"failure","workflowName":"CI"},
        {"headSha":"new","status":"completed","conclusion":"success","workflowName":"Lint"},
        {"headSha":"old","status":"completed","conclusion":"success","workflowName":"CI"}
    ]"#;
    assert!(latest_run_is_failure(red));
    let green = r#"[
        {"headSha":"new","status":"completed","conclusion":"success","workflowName":"CI"},
        {"headSha":"old","status":"completed","conclusion":"failure","workflowName":"CI"}
    ]"#;
    assert!(!latest_run_is_failure(green), "an older red commit is not today's main");
    assert!(!latest_run_is_failure("[]"));
    assert!(!latest_run_is_failure("not json"));
}

#[test]
fn the_ci_fallback_reads_the_repos_default_branch() {
    use crate::work_finder::main_red_fix::default_branch_for;
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    // No `origin/HEAD`: fall back to `main`.
    assert_eq!(default_branch_for(dir.path()), "main");
    git(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    assert_eq!(default_branch_for(dir.path()), "trunk");
}

// ---- #10118: unpromoted fixes (triage / curated) and escalation ----

use crate::comment_trust::{Author, TrustPolicy};
use crate::forge_identity::FleetLogins;
use crate::work_finder::main_red_fix::{merge_red_fix_candidates, RedFixWatch};

const MARKER_BODY: &str = "Fixes red main.\n\n<!-- loom:main-red-fix -->\n";

/// A marker-bearing fix still carrying `label` (`loom:triage` / `loom:curated`),
/// filed by the repo owner (a trusted author, #9548).
fn unpromoted(n: u32, label: &str) -> WorkItem {
    unpromoted_by(n, label, Author::new(Some("rjwalters"), Some("OWNER")))
}

/// [`unpromoted`], filed by `author`.
fn unpromoted_by(n: u32, label: &str, author: Author) -> WorkItem {
    WorkItem::new(n, vec![label.into()])
        .with_body(Some(MARKER_BODY.into()))
        .with_author(Some(author))
}

/// The trust rules a repo with one fleet App (`loom-fleet-dispatch`) resolves
/// to: insiders by association, the fleet App, nothing else.
fn policy() -> TrustPolicy {
    TrustPolicy::new(FleetLogins::single("loom-fleet-dispatch"), None, Vec::new())
}

/// [`merge_red_fix_candidates`] under [`policy`].
fn merge(ready: Vec<WorkItem>, rows: Vec<WorkItem>) -> Vec<WorkItem> {
    let policy = policy();
    merge_red_fix_candidates(ready, rows, |a| policy.trusts(a))
}

/// A [`WorkDispatcher`] recording what the lane asks of it.
#[derive(Default)]
struct LaneRecorder {
    in_flight: HashSet<u32>,
    /// What the CI fallback answers.
    ci_red: bool,
    /// How many times the CI fallback was asked.
    ci_reads: std::cell::Cell<usize>,
    escalations: Vec<(bool, Vec<u32>)>,
    autofiles: Vec<RedMainLane>,
}

impl WorkDispatcher for LaneRecorder {
    fn in_flight(&self) -> HashSet<u32> {
        self.in_flight.clone()
    }
    fn main_red_via_ci(&self) -> bool {
        self.ci_reads.set(self.ci_reads.get() + 1);
        self.ci_red
    }
    fn escalate_red_fix(&mut self, red: bool, waiting: &[u32]) {
        self.escalations.push((red, waiting.to_vec()));
    }
    fn autofile_red_main(&mut self, lane: RedMainLane) {
        self.autofiles.push(lane);
    }
}

/// [`evaluate`](crate::work_finder::main_red_fix::evaluate) over `items`.
fn lane_tick(
    items: Vec<WorkItem>,
    lane: RedMainLane,
    dispatcher: &mut LaneRecorder,
) -> (bool, Vec<u32>) {
    let mut ready = items;
    let red = crate::work_finder::main_red_fix::evaluate(lane, &mut ready, dispatcher);
    (red, ready.iter().map(|i| i.number).collect())
}

/// Only the verified-red halt, with nothing else holding the repo, still
/// admits a halted repo's fixes: a green repo, or a gate run in flight, a
/// drain, a breaker or a pool hold, admits nothing.
#[test]
fn only_a_verified_red_main_with_no_other_hold_admits_fixes_while_halted() {
    assert!(RED.admits_fixes_while_halted());
    assert!(!RedMainLane::default().admits_fixes_while_halted());
    assert!(!RedMainLane {
        other_hold: true,
        ..RED
    }
    .admits_fixes_while_halted());
}

/// #10118: an unpromoted fix (`loom:triage` / `loom:curated`) is kept as a
/// candidate while `main` is red and dropped when `main` is green, so a
/// marker on a green repo is inert.
#[test]
fn evaluate_keeps_an_unpromoted_fix_on_a_red_repo_and_drops_it_on_a_green_one() {
    for label in ["loom:triage", "loom:curated"] {
        let unpromoted = unpromoted(9, label);
        assert!(unpromoted.is_unpromoted_red_fix(), "{label}");
        let items = || {
            vec![
                dated(issue(1), "2026-01-01T00:00:00Z"),
                dated(unpromoted.clone(), "2026-09-01T00:00:00Z"),
            ]
        };

        let mut red = LaneRecorder::default();
        assert_eq!(lane_tick(items(), RED, &mut red), (true, vec![1, 9]), "{label}");
        assert_eq!(red.ci_reads.get(), 0, "an enabled gate never consults CI");

        let mut green = LaneRecorder::default();
        assert_eq!(
            lane_tick(items(), RedMainLane::default(), &mut green),
            (false, vec![1]),
            "{label}: on a green repo the fix is not a candidate at all"
        );
    }
}

/// With the gate disabled, the CI fallback decides whether `main` counts as
/// red, and so whether an unpromoted fix is a candidate at all.
#[test]
fn with_the_gate_disabled_ci_decides_whether_an_unpromoted_fix_is_admitted() {
    let gate_off = RedMainLane {
        gate_disabled: true,
        ..RedMainLane::default()
    };
    let items = || vec![unpromoted(9, "loom:triage")];

    let mut ci_red = LaneRecorder {
        ci_red: true,
        ..LaneRecorder::default()
    };
    assert_eq!(lane_tick(items(), gate_off, &mut ci_red), (true, vec![9]), "CI red");
    assert_eq!(ci_red.ci_reads.get(), 1);

    let mut ci_green = LaneRecorder::default();
    assert_eq!(
        lane_tick(items(), gate_off, &mut ci_green),
        (false, Vec::new()),
        "CI green or unavailable"
    );
}

/// The escalation is fed with the marker-bearing fixes still waiting on a red
/// `main`, and with `false` and nothing on a green one. The auto-filer is
/// asked on every call, with the lane.
#[test]
fn evaluate_feeds_the_escalation_with_the_fixes_waiting_on_a_red_main() {
    let items = || vec![issue(1), unpromoted(9, "loom:triage"), fix(7)];
    let mut red = LaneRecorder::default();
    assert_eq!(lane_tick(items(), RED, &mut red), (true, vec![1, 9, 7]));
    assert_eq!(red.escalations, vec![(true, vec![9, 7])]);
    assert_eq!(red.autofiles, vec![RED]);

    let mut green = LaneRecorder::default();
    assert_eq!(lane_tick(items(), RedMainLane::default(), &mut green), (false, vec![1, 7]));
    assert_eq!(green.escalations, vec![(false, Vec::new())]);
    assert_eq!(green.autofiles, vec![RedMainLane::default()]);
}

#[test]
fn the_unpromoted_listing_keeps_only_unclaimed_marker_rows() {
    let ready = vec![fix(1)];
    let mut rows = vec![
        unpromoted(1, "loom:triage"), // already listed as loom:issue
        unpromoted(2, "loom:triage"),
        WorkItem::new(3, vec!["loom:triage".into()]), // no marker
        issue(4).with_body(Some("Quote `<!-- loom:main-red-fix -->` here".into())),
    ];
    for (n, extra) in [
        (5, "loom:building"),
        (6, "loom:curating"),
        (7, "loom:epic"),
        (8, "loom:architect"),
        (9, "loom:hermit"),
        (10, "loom:auditor"),
    ] {
        let mut row = unpromoted(n, "loom:curated");
        row.labels.push(extra.into());
        rows.push(row);
    }
    let merged = merge(ready, rows);
    let numbers: Vec<u32> = merged.iter().map(|i| i.number).collect();
    assert_eq!(numbers, vec![1, 2]);
    // The second listing dedups against the first.
    let merged = merge(merged, vec![unpromoted(2, "loom:curated")]);
    assert_eq!(merged.len(), 2);
    // A promoted fix is not "unpromoted": it is a candidate anyway. A
    // priority label does not promote it (#11508): it still needs a red main.
    assert!(!fix(1).is_unpromoted_red_fix());
    for label in ["loom:important", "loom:very-important"] {
        let mut prioritised = unpromoted(2, "loom:triage");
        prioritised.labels.push(label.into());
        assert!(prioritised.is_unpromoted_red_fix(), "{label}");
    }
}

/// #10118 / #9548: the marker is content, not control, unless a trusted
/// identity filed the issue. An outsider's marker-bearing triage issue is not
/// admitted unpromoted (it would otherwise skip the human `loom:issue`
/// promotion on a red repo); the fleet App's and an insider's are.
#[test]
fn an_untrusted_authors_marker_is_not_admitted_unpromoted() {
    let rows = vec![
        unpromoted_by(1, "loom:triage", Author::new(Some("mallory"), Some("NONE"))),
        // A merged fork PR makes anyone a contributor: still untrusted.
        unpromoted_by(2, "loom:triage", Author::new(Some("eve"), Some("CONTRIBUTOR"))),
        // A user account named like the fleet App is not the App.
        unpromoted_by(3, "loom:curated", Author::new(Some("loom-fleet-dispatch"), Some("NONE"))),
        // Another installation's App is not ours.
        unpromoted_by(4, "loom:triage", Author::new(Some("other-fleet[bot]"), Some("NONE"))),
        // No author at all (a listing without one) is never trusted.
        WorkItem::new(5, vec!["loom:triage".into()]).with_body(Some(MARKER_BODY.into())),
        // Trusted: the fleet App, a member, the owner.
        unpromoted_by(
            6,
            "loom:triage",
            Author::new(Some("loom-fleet-dispatch[bot]"), Some("NONE")),
        ),
        unpromoted_by(7, "loom:curated", Author::new(Some("teammate"), Some("MEMBER"))),
        unpromoted(8, "loom:triage"),
    ];
    let merged = merge(Vec::new(), rows);
    let numbers: Vec<u32> = merged.iter().map(|i| i.number).collect();
    assert_eq!(numbers, vec![6, 7, 8]);

    assert_eq!(numbers, vec![6, 7, 8]);
}

/// The trust policy is consulted only for marker-bearing rows that survive
/// the other filters, so a repo with no such row never resolves one.
#[test]
fn trust_is_consulted_only_for_marker_rows() {
    let mut asked = Vec::new();
    let rows = vec![
        WorkItem::new(1, vec!["loom:triage".into()]),
        unpromoted_by(2, "loom:triage", Author::new(Some("mallory"), Some("NONE"))),
    ];
    let merged = merge_red_fix_candidates(Vec::new(), rows, |a| {
        asked.push(a.login.clone());
        false
    });
    assert!(merged.is_empty());
    assert_eq!(asked, vec![Some("mallory".to_string())]);
}

#[test]
fn the_watch_alerts_once_per_fix_past_the_threshold() {
    let after = std::time::Duration::from_secs(1800);
    let t0 = std::time::Instant::now();
    let at = |mins: u64| t0 + std::time::Duration::from_secs(mins * 60);
    let mut watch = RedFixWatch::default();
    assert!(watch.observe(at(0), true, &[9], after).is_empty());
    assert!(watch.observe(at(29), true, &[9], after).is_empty());
    let due = watch.observe(at(30), true, &[9], after);
    assert_eq!(due.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![9]);
    watch.record_attempt(at(30), 9, true);
    assert!(watch.observe(at(45), true, &[9], after).is_empty(), "once");

    // Claimed (left the waiting set), then released again: the clock restarts.
    assert!(watch.observe(at(46), true, &[], after).is_empty());
    assert!(watch.observe(at(47), true, &[9], after).is_empty());
    assert!(watch.observe(at(76), true, &[9], after).is_empty());
    assert_eq!(watch.observe(at(77), true, &[9], after).len(), 1);
    watch.record_attempt(at(77), 9, true);

    // A green tick resets everything; a green repo never alerts.
    let mut watch = RedFixWatch::default();
    assert!(watch.observe(at(0), true, &[9], after).is_empty());
    assert!(watch.observe(at(20), false, &[9], after).is_empty());
    assert!(watch.observe(at(40), true, &[9], after).is_empty(), "clock restarted at 40");
    assert!(watch.observe(at(100), false, &[9], after).is_empty());
}

#[test]
fn a_failed_alert_filing_is_retried_with_backoff_until_it_succeeds() {
    let after = std::time::Duration::from_secs(30 * 60);
    let t0 = std::time::Instant::now();
    let at = |secs: u64| t0 + std::time::Duration::from_secs(secs);
    let mut watch = RedFixWatch::default();
    assert!(watch.observe(at(0), true, &[9], after).is_empty());
    assert_eq!(watch.observe(at(1800), true, &[9], after).len(), 1);
    watch.record_attempt(at(1800), 9, false); // sink failed once

    assert!(watch.observe(at(1830), true, &[9], after).is_empty(), "backing off 60s");
    assert_eq!(watch.observe(at(1860), true, &[9], after).len(), 1, "retried");
    watch.record_attempt(at(1860), 9, false); // failed again: 120s
    assert!(watch.observe(at(1950), true, &[9], after).is_empty());
    assert_eq!(watch.observe(at(1980), true, &[9], after).len(), 1);
    watch.record_attempt(at(1980), 9, true); // finally filed

    assert!(watch.observe(at(2100), true, &[9], after).is_empty(), "no refile after success");
    assert!(watch.observe(at(9000), true, &[9], after).is_empty());
}
