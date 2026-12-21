use super::*;
use crate::merge_pr::check_runs_rollup::{classify, fail_stranded_rows, failed_runs};
use serde_json::{json, Value};

const SHA: &str = "fb3be7df2";

fn row(name: &str, conclusion: &str, suite: u64) -> Value {
    json!({"name": name, "status": "completed", "conclusion": conclusion,
           "check_suite": {"id": suite}})
}

fn rollup(rows: Vec<Value>) -> Value {
    json!({"total_count": rows.len(), "check_runs": rows})
}

#[allow(clippy::too_many_arguments)]
fn wrun(
    id: u64,
    wf: u64,
    suite: u64,
    created: &str,
    status: &str,
    conclusion: Option<&str>,
) -> Value {
    json!({"id": id, "workflow_id": wf, "check_suite_id": suite, "event": "pull_request",
           "head_sha": SHA, "created_at": created, "status": status,
           "conclusion": conclusion, "pull_requests": [{"number": 10417}]})
}

fn runs(list: Vec<Value>) -> Value {
    json!({"total_count": list.len(), "workflow_runs": list})
}

/// Apply the module the way both callers do, then classify.
fn failing_after(mut doc: Value, payload: &Value) -> String {
    let rows = doc["check_runs"].as_array().unwrap();
    if needs_runs(rows) {
        if let Ok(s) = superseded_suites(payload, SHA, rows) {
            drop_superseded(&mut doc, &s);
        }
    }
    classify(&doc.to_string()).unwrap().failing
}

/// Two suites of ONE workflow on one SHA (the #10417 shape): suite 1 is the
/// older run, suite 2 the newer.
fn twin_rows(old: &str, new: &str) -> Value {
    rollup(vec![
        row("Structural Checks", old, 1),
        row("Daemon Checks", old, 1),
        row("Structural Checks", new, 2),
        row("Daemon Checks", new, 2),
    ])
}

fn twin_runs(old: &str, new: &str) -> Value {
    runs(vec![
        wrun(100, 7, 1, "2026-10-05T13:32:00Z", "completed", Some(old)),
        wrun(101, 7, 2, "2026-10-05T13:32:00Z", "completed", Some(new)),
    ])
}

#[test]
fn older_red_twin_is_dropped_when_newer_twin_is_green() {
    let f = failing_after(twin_rows("failure", "success"), &twin_runs("failure", "success"));
    assert_eq!(f, "");
}

#[test]
fn newer_red_twin_still_fails() {
    let f = failing_after(twin_rows("success", "failure"), &twin_runs("success", "failure"));
    assert_eq!(f, "Daemon Checks\nStructural Checks");
}

#[test]
fn cancelled_twin_is_dropped_even_when_newer() {
    // The twin that sat queued and was cancelled manually: its completed jobs
    // kept their red conclusions, but a cancelled run is not a verdict.
    let f = failing_after(twin_rows("success", "failure"), &twin_runs("success", "cancelled"));
    assert_eq!(f, "");
}

#[test]
fn no_completed_authority_drops_nothing() {
    // Older twin cancelled, newer still running: nothing has concluded, so
    // the cancelled twin's red stays (today's behaviour).
    let p = runs(vec![
        wrun(100, 7, 1, "2026-10-05T13:32:00Z", "completed", Some("cancelled")),
        wrun(101, 7, 2, "2026-10-05T13:32:01Z", "in_progress", None),
    ]);
    let doc = rollup(vec![
        row("Daemon Checks", "failure", 1),
        json!({"name": "Daemon Checks", "status": "in_progress", "conclusion": null,
               "check_suite": {"id": 2}}),
    ]);
    assert_eq!(failing_after(doc, &p), "Daemon Checks");
}

#[test]
fn running_newer_twin_is_never_superseded() {
    // An older green run must not settle a newer twin that is still running.
    let p = runs(vec![
        wrun(100, 7, 1, "2026-10-05T13:32:00Z", "completed", Some("failure")),
        wrun(101, 7, 2, "2026-10-05T13:33:00Z", "in_progress", None),
    ]);
    let s = superseded_suites(&p, SHA, &[]).unwrap();
    assert!(!s.contains_key(&2), "{s:?}");
}

#[test]
fn different_workflows_sharing_a_job_name_still_fail() {
    let doc = rollup(vec![row("lint", "failure", 1), row("lint", "success", 2)]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-10-05T13:32:00Z", "completed", Some("failure")),
        wrun(101, 8, 2, "2026-10-05T13:33:00Z", "completed", Some("success")),
    ]);
    assert_eq!(failing_after(doc, &p), "lint");
}

#[test]
fn same_sha_on_two_prs_is_not_a_twin() {
    let mut a = wrun(100, 7, 1, "2026-10-05T13:32:00Z", "completed", Some("failure"));
    a["pull_requests"] = json!([{"number": 1}]);
    let mut b = wrun(101, 7, 2, "2026-10-05T13:33:00Z", "completed", Some("success"));
    b["pull_requests"] = json!([{"number": 2}]);
    assert!(superseded_suites(&runs(vec![a, b]), SHA, &[])
        .unwrap()
        .is_empty());
}

#[test]
fn unmappable_suite_is_classified_exactly_as_before() {
    // A third-party app's check-run: its suite maps to no workflow run.
    let doc = rollup(vec![
        row("codecov", "failure", 99),
        row("Daemon Checks", "failure", 1),
        row("Daemon Checks", "success", 2),
    ]);
    let before = classify(&doc.to_string()).unwrap();
    let after = failing_after(doc, &twin_runs("failure", "success"));
    assert_eq!(after, "codecov");
    assert!(before.failing.contains("codecov"));
}

#[test]
fn rows_without_suite_ids_are_untouched() {
    // forge_get_check_runs' Gitea shape, and any older payload.
    let doc = json!({"total_count": 2, "check_runs": [
        {"name": "ci", "status": "completed", "conclusion": "failure"},
        {"name": "ci", "status": "completed", "conclusion": "success"}]});
    assert!(!needs_runs(doc["check_runs"].as_array().unwrap()));
    let mut d = doc.clone();
    assert_eq!(drop_superseded(&mut d, &BTreeMap::from([(1, vec![2]), (2, vec![1])])), 0);
    assert_eq!(d, doc);
}

#[test]
fn flat_check_suite_id_projection_is_read() {
    let doc = json!({"total_count": 2, "check_runs": [
        {"name": "ci", "status": "completed", "conclusion": "failure", "check_suite_id": 1},
        {"name": "ci", "status": "completed", "conclusion": "success", "check_suite_id": 2}]});
    assert_eq!(failing_after(doc, &twin_runs("failure", "success")), "");
}

#[test]
fn single_suite_needs_no_read() {
    let doc = rollup(vec![row("a", "failure", 1), row("b", "success", 1)]);
    assert!(!needs_runs(doc["check_runs"].as_array().unwrap()));
}

#[test]
fn green_duplicates_need_no_read() {
    let doc = twin_rows("success", "success");
    assert!(!needs_runs(doc["check_runs"].as_array().unwrap()));
}

#[test]
fn drop_lowers_total_count() {
    let mut doc = twin_rows("failure", "success");
    assert_eq!(drop_superseded(&mut doc, &BTreeMap::from([(1, vec![2])])), 2);
    assert_eq!(doc["total_count"], 2);
    assert_eq!(doc["check_runs"].as_array().unwrap().len(), 2);
}

#[test]
fn doubtful_payloads_supersede_nothing() {
    let mut missing = twin_runs("failure", "success");
    missing["workflow_runs"][0]
        .as_object_mut()
        .unwrap()
        .remove("check_suite_id");
    assert!(superseded_suites(&missing, SHA, &[]).is_err());
    let mut truncated = twin_runs("failure", "success");
    truncated["total_count"] = json!(150);
    assert!(superseded_suites(&truncated, SHA, &[]).is_err());
    assert!(superseded_suites(&json!({"total_count": 0}), SHA, &[]).is_err());
    // Doubt keeps the failure.
    assert_eq!(
        failing_after(twin_rows("failure", "success"), &missing),
        "Daemon Checks\nStructural Checks"
    );
}

#[test]
fn runs_for_another_sha_are_ignored() {
    let mut p = twin_runs("failure", "success");
    p["workflow_runs"][1]["head_sha"] = json!("other");
    assert!(superseded_suites(&p, SHA, &[]).unwrap().is_empty());
    assert!(superseded_suites(&twin_runs("failure", "success"), "", &[])
        .unwrap()
        .is_empty());
}

#[test]
fn check_unique_to_the_older_run_is_kept() {
    // Older run red on "Extra Job"; the newer green twin has no such row.
    // Nothing newer vouches for it, so it must still fail.
    let doc = rollup(vec![
        row("Structural Checks", "success", 1),
        row("Extra Job", "failure", 1),
        row("Structural Checks", "success", 2),
    ]);
    assert_eq!(failing_after(doc, &twin_runs("failure", "success")), "Extra Job");
}

#[test]
fn same_name_dropped_while_unique_name_kept() {
    let mut doc = rollup(vec![
        row("Structural Checks", "failure", 1),
        row("Extra Job", "failure", 1),
        row("Structural Checks", "success", 2),
    ]);
    let s = superseded_suites(&twin_runs("failure", "success"), SHA, &[]).unwrap();
    assert_eq!(drop_superseded(&mut doc, &s), 1);
    assert_eq!(doc["total_count"], 2);
}

/// #14571: the kicad-tools#9396 shape. Cancelled run 1 and successful run 2
/// both report the job; run 3 (a later `labeled` event) is skipped and its
/// only job has a different name.
fn flip_rows() -> Value {
    rollup(vec![
        row("Changelog Fragment Check", "cancelled", 1),
        row("Changelog Fragment Check", "success", 2),
        row("Changelog Gate", "skipped", 3),
    ])
}

fn flip_runs() -> Value {
    runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:12Z", "completed", Some("cancelled")),
        wrun(101, 7, 2, "2026-11-18T12:00:19Z", "completed", Some("success")),
        wrun(102, 7, 3, "2026-11-18T12:58:31Z", "completed", Some("skipped")),
    ])
}

#[test]
fn a_later_skipped_run_with_other_job_names_does_not_resurrect_a_cancelled_row() {
    assert_eq!(failing_after(flip_rows(), &flip_runs()), "");
    // Two-run snapshot, as before.
    let two = rollup(vec![
        row("Changelog Fragment Check", "cancelled", 1),
        row("Changelog Fragment Check", "success", 2),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:12Z", "completed", Some("cancelled")),
        wrun(101, 7, 2, "2026-11-18T12:00:19Z", "completed", Some("success")),
    ]);
    assert_eq!(failing_after(two, &p), "");
}

#[test]
fn row_order_does_not_change_the_three_run_answer() {
    let mut rows = flip_rows()["check_runs"].as_array().unwrap().clone();
    rows.reverse();
    let mut list = flip_runs()["workflow_runs"].as_array().unwrap().clone();
    list.reverse();
    assert_eq!(failing_after(rollup(rows), &runs(list)), "");
}

#[test]
fn an_older_replacement_still_covers_a_name_the_newest_run_omits() {
    // Red run 1, green run 2 on the same job, then run 3 reports another job.
    let doc = rollup(vec![
        row("Daemon Checks", "failure", 1),
        row("Daemon Checks", "success", 2),
        row("Other", "success", 3),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:00Z", "completed", Some("failure")),
        wrun(101, 7, 2, "2026-11-18T12:01:00Z", "completed", Some("success")),
        wrun(102, 7, 3, "2026-11-18T12:02:00Z", "completed", Some("success")),
    ]);
    assert_eq!(failing_after(doc, &p), "");
}

#[test]
fn a_job_absent_from_every_later_run_still_fails() {
    let doc = rollup(vec![
        row("Daemon Checks", "failure", 1),
        row("Other", "success", 2),
        row("Other", "success", 3),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:00Z", "completed", Some("failure")),
        wrun(101, 7, 2, "2026-11-18T12:01:00Z", "completed", Some("success")),
        wrun(102, 7, 3, "2026-11-18T12:02:00Z", "completed", Some("success")),
    ]);
    assert_eq!(failing_after(doc, &p), "Daemon Checks");
}

#[test]
fn a_newest_red_run_is_not_hidden_by_an_older_green_one() {
    let doc = rollup(vec![
        row("Daemon Checks", "success", 1),
        row("Daemon Checks", "failure", 2),
        row("Other", "skipped", 3),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:00Z", "completed", Some("success")),
        wrun(101, 7, 2, "2026-11-18T12:01:00Z", "completed", Some("failure")),
        wrun(102, 7, 3, "2026-11-18T12:02:00Z", "completed", Some("skipped")),
    ]);
    assert_eq!(failing_after(doc, &p), "Daemon Checks");
}

#[test]
fn an_outstanding_run_is_never_a_replacement() {
    // The only newer run is still running: the cancelled row stays.
    let doc = rollup(vec![
        row("Daemon Checks", "cancelled", 1),
        json!({"name": "Daemon Checks", "status": "in_progress", "conclusion": null,
               "check_suite": {"id": 2}}),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-11-18T12:00:00Z", "completed", Some("cancelled")),
        wrun(101, 7, 2, "2026-11-18T12:01:00Z", "in_progress", None),
    ]);
    assert!(superseded_suites(&p, SHA, &[]).unwrap().is_empty());
    assert_eq!(failing_after(doc, &p), "Daemon Checks");
}

// ---------------------------------------------------------------------------
// #17279: a zero-job startup failure created after the live run of its group
// ---------------------------------------------------------------------------

/// One group (workflow 7, `pull_request`, PR 10417). Suite 2 is the live run:
/// created first, green, and re-run at `live_started` — a re-run keeps
/// `created_at` and only advances `run_started_at`. Suite 9 was created after
/// it and died at startup before any job registered a check run, so it owns
/// no row. Returns the head's check-run rows and its workflow-runs payload.
fn rerun_live_and_jobless_failure(live_started: &str) -> (Vec<Value>, Value) {
    let rows = vec![
        row("Lint (ruff)", "success", 2),
        row("Tests (Python 3.10)", "success", 2),
    ];
    let mut live = wrun(200, 7, 2, "2026-12-07T19:18:32Z", "completed", Some("success"));
    live["run_started_at"] = json!(live_started);
    let mut dead = wrun(201, 7, 9, "2026-12-07T20:12:38Z", "completed", Some("startup_failure"));
    dead["run_started_at"] = json!("2026-12-07T20:12:38Z");
    (rows, runs(vec![live, dead]))
}

#[test]
fn a_newer_jobless_startup_failure_is_superseded_by_the_live_twin() {
    // The live run re-run after the failed twin was created, and before it
    // (the measured shape on klayout-tools#9368): neither can out-order the
    // failed twin by age, and the twin that ran is the verdict either way.
    for live_started in ["2026-12-07T20:20:00Z", "2026-12-07T20:10:05Z"] {
        let (rows, p) = rerun_live_and_jobless_failure(live_started);
        let s = superseded_suites(&p, SHA, &rows).unwrap();
        // Only the jobless run is superseded: a run that reported nothing
        // replaces nothing, so the live run is no key of the map.
        assert_eq!(s, BTreeMap::from([(9, vec![2])]), "{live_started}");
        assert!(failed_runs(&p, SHA, &rows).is_empty(), "{live_started}");
        assert_eq!(failing_after(rollup(rows), &p), "", "{live_started}");
    }
}

#[test]
fn a_jobless_failure_still_counts_while_no_twin_has_completed() {
    // The live twin still queued or in progress (re-run), or cancelled: no
    // completed replacement, so the failed twin stays this head's verdict.
    for (status, conclusion) in [
        ("queued", None),
        ("in_progress", None),
        ("completed", Some("cancelled")),
    ] {
        let (rows, mut p) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
        p["workflow_runs"][0]["status"] = json!(status);
        p["workflow_runs"][0]["conclusion"] = json!(conclusion);
        assert!(
            !superseded_suites(&p, SHA, &rows).unwrap().contains_key(&9),
            "{status}/{conclusion:?}"
        );
        assert_eq!(failed_runs(&p, SHA, &rows).len(), 1, "{status}/{conclusion:?}");
    }
}

#[test]
fn a_lone_jobless_failure_is_still_the_verdict() {
    // No twin at all (#13896): the only run died at startup, so it is RED.
    let (_, p) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
    let p = runs(vec![p["workflow_runs"][1].clone()]);
    assert!(superseded_suites(&p, SHA, &[]).unwrap().is_empty());
    assert_eq!(failed_runs(&p, SHA, &[]).len(), 1);
}

#[test]
fn a_failed_run_that_owns_a_row_keeps_the_age_rule() {
    // The #14128 shape: the newer startup-failed run DID register a (queued)
    // job. It started, so it is a verdict, and the older green twin — which
    // reported no row of that name — cannot supersede it.
    let (mut rows, p) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
    rows.push(json!({"name": "Stranded Job", "status": "queued", "conclusion": null,
                     "check_suite": {"id": 9}}));
    assert!(!superseded_suites(&p, SHA, &rows).unwrap().contains_key(&9));
    assert_eq!(failed_runs(&p, SHA, &rows).len(), 1);
    let mut doc = rollup(rows);
    assert_eq!(fail_stranded_rows(&mut doc, &p, SHA), 1);
    assert_eq!(doc["check_runs"][2]["conclusion"], "startup_failure");
}

#[test]
fn a_row_without_a_suite_id_disables_the_jobless_rule() {
    // That row could be the failed run's own, so the run may have started.
    let (mut rows, p) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
    rows.push(json!({"name": "codecov", "status": "completed", "conclusion": "success"}));
    let s = superseded_suites(&p, SHA, &rows).unwrap();
    assert!(!s.contains_key(&9), "{s:?}");
    assert_eq!(failed_runs(&p, SHA, &rows).len(), 1);
}

#[test]
fn two_jobless_failures_of_one_group_never_supersede_each_other() {
    // A broken workflow file fails both one-push twins at startup: neither
    // owns a row, so neither reported anything and neither is a replacement
    // for the other — whichever is newer, or both in the same second. Both
    // stay this head's verdict (the vanished-run fold reports them RED); the
    // green row of an unrelated workflow (suite 77) vouches for neither.
    for newer_created in ["2026-12-07T20:12:39Z", "2026-12-07T20:12:38Z"] {
        let rows = vec![row("Other Workflow", "success", 77)];
        let mut other = wrun(300, 8, 77, "2026-12-07T20:12:00Z", "completed", Some("success"));
        other["pull_requests"] = json!([{"number": 10417}]);
        let p = runs(vec![
            other,
            wrun(301, 7, 11, "2026-12-07T20:12:38Z", "completed", Some("startup_failure")),
            wrun(302, 7, 12, newer_created, "completed", Some("startup_failure")),
        ]);
        let s = superseded_suites(&p, SHA, &rows).unwrap();
        assert!(s.is_empty(), "{newer_created}: {s:?}");
        let failed: Vec<u64> = failed_runs(&p, SHA, &rows)
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(failed, vec![11, 12], "{newer_created}");
    }
}

#[test]
fn a_jobless_failure_beside_a_failed_twin_with_jobs_stays_red() {
    // The twin that ran FAILED. It can supersede an older jobless failure
    // by age, and the jobless failure remains listed when it is newer.
    // The twin's actual failing job is kept in both cases.
    for (twin_created, jobless_created, expected, expected_failed) in [
        ("2026-12-07T19:18:32Z", "2026-12-07T20:12:38Z", BTreeMap::new(), vec![2, 9]),
        (
            "2026-12-07T20:12:38Z",
            "2026-12-07T19:18:32Z",
            BTreeMap::from([(9, vec![2])]),
            vec![2],
        ),
    ] {
        let rows = vec![row("Lint (ruff)", "failure", 2)];
        let p = runs(vec![
            wrun(200, 7, 2, twin_created, "completed", Some("failure")),
            wrun(201, 7, 9, jobless_created, "completed", Some("startup_failure")),
        ]);
        let s = superseded_suites(&p, SHA, &rows).unwrap();
        assert_eq!(s, expected, "{twin_created}");
        let failed: Vec<u64> = failed_runs(&p, SHA, &rows)
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(failed, expected_failed, "{twin_created}");
        assert_eq!(failing_after(rollup(rows), &p), "Lint (ruff)", "{twin_created}");
    }
}

#[test]
fn a_jobless_failure_needs_explicit_success_at_both_levels_to_waive_age() {
    let (_, payload) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
    for conclusion in [
        Some("failure"),
        Some("startup_failure"),
        Some("timed_out"),
        Some("action_required"),
        Some("stale"),
        Some("neutral"),
        Some("skipped"),
        Some("cancelled"),
        Some("unknown"),
        None,
    ] {
        let mut p = payload.clone();
        p["workflow_runs"][0]["conclusion"] = json!(conclusion);
        let rows = vec![row("Job", "success", 2)];
        let s = superseded_suites(&p, SHA, &rows).unwrap();
        assert!(!s.contains_key(&9), "{conclusion:?}: {s:?}");
        assert!(failed_runs(&p, SHA, &rows)
            .iter()
            .any(|(suite, _)| *suite == 9));
    }
    for conclusion in ["failure", "startup_failure", "action_required", "unknown"] {
        let rows = vec![row("Job", conclusion, 2)];
        let s = superseded_suites(&payload, SHA, &rows).unwrap();
        assert!(!s.contains_key(&9), "{conclusion}: {s:?}");
    }
    let rows = vec![row("Job", "success", 2), row("Optional", "skipped", 2)];
    assert_eq!(superseded_suites(&payload, SHA, &rows).unwrap(), BTreeMap::from([(9, vec![2])]));
}

#[test]
fn a_twin_with_no_decisive_verdict_row_vouches_for_no_jobless_failure() {
    // The Judge's counterexample on #17292: run A concluded `success` but its
    // only row is `skipped` (or `neutral`, `cancelled`, or still queued); run
    // B is a newer jobless `startup_failure`. No run of the workflow reported
    // a decisive result about the commit, so A may not waive the age rule for
    // B: B stays this head's verdict and the fold reports it RED.
    let only_rows = [
        row("Job", "skipped", 2),
        row("Job", "neutral", 2),
        row("Job", "cancelled", 2),
        json!({"name": "Job", "status": "queued", "conclusion": null,
               "check_suite": {"id": 2}}),
    ];
    for only in only_rows {
        let rows = vec![only.clone()];
        let p = runs(vec![
            wrun(200, 7, 2, "2026-12-07T19:00:00Z", "completed", Some("success")),
            wrun(201, 7, 9, "2026-12-07T20:00:00Z", "completed", Some("startup_failure")),
        ]);
        let s = superseded_suites(&p, SHA, &rows).unwrap();
        assert!(!s.contains_key(&9), "{only}: {s:?}");
        let failed: Vec<u64> = failed_runs(&p, SHA, &rows)
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(failed, vec![9], "{only}");
    }
}

#[test]
fn a_jobless_failure_supersedes_no_run_it_is_newer_than() {
    // An older twin that ran and passed is not replaced by a newer run that
    // started no job: the jobless run is the superseded one, never the
    // replacement (it cannot vouch for the commit).
    let (rows, p) = rerun_live_and_jobless_failure("2026-12-07T20:20:00Z");
    let s = superseded_suites(&p, SHA, &rows).unwrap();
    assert!(!s.contains_key(&2), "{s:?}");
}

// ---------------------------------------------------------------------------
// #17354: a `skipped` check-run stands in for no earlier result
// ---------------------------------------------------------------------------

const SMOKE: &str = "PDK-gated harness smoke test";

/// The sky130-ldo#982 shape: one label-gated job that concluded `old` on the
/// run its label fired, then a later label write ran the workflow again and
/// skipped the job, publishing a newer `skipped` check run under the same
/// name.
fn label_gate_rows(old: &str) -> Value {
    rollup(vec![row(SMOKE, old, 1), row(SMOKE, "skipped", 2)])
}

fn label_gate_runs(old: &str) -> Value {
    runs(vec![
        wrun(48547433580, 7, 1, "2026-12-10T10:00:00Z", "completed", Some(old)),
        wrun(48547476435, 7, 2, "2026-12-10T10:00:05Z", "completed", Some("skipped")),
    ])
}

#[test]
fn a_later_skipped_run_never_drops_an_earlier_failure() {
    for old in ["failure", "timed_out"] {
        let p = label_gate_runs(old);
        let rows = label_gate_rows(old)["check_runs"]
            .as_array()
            .unwrap()
            .clone();
        assert!(superseded_suites(&p, SHA, &rows).unwrap().is_empty(), "{old}");
        assert_eq!(failing_after(label_gate_rows(old), &p), SMOKE, "{old}");
    }
}

/// The case #17354 left open, decided: a `skipped` row is no verdict, so it
/// does not replace a `cancelled` row either. The merge_pr rollup classifies
/// a kept cancellation as failing (the retired filter's list); `forge
/// wait-checks` holds on it instead.
#[test]
fn a_later_skipped_run_does_not_replace_a_cancelled_row() {
    let p = label_gate_runs("cancelled");
    let rows = label_gate_rows("cancelled")["check_runs"]
        .as_array()
        .unwrap()
        .clone();
    assert!(superseded_suites(&p, SHA, &rows).unwrap().is_empty());
    assert_eq!(failing_after(label_gate_rows("cancelled"), &p), SMOKE);
}

/// The rule is per ROW: a replacement run that succeeded overall but skipped
/// this very job vouches for nothing on its name, while the job it did re-run
/// is covered.
#[test]
fn a_skipped_job_in_a_successful_replacement_drops_no_failure() {
    let doc = rollup(vec![
        row(SMOKE, "failure", 1),
        row("Lint", "failure", 1),
        row(SMOKE, "skipped", 2),
        row("Lint", "success", 2),
    ]);
    let p = runs(vec![
        wrun(100, 7, 1, "2026-12-10T10:00:00Z", "completed", Some("failure")),
        wrun(101, 7, 2, "2026-12-10T10:00:05Z", "completed", Some("success")),
    ]);
    let rows = doc["check_runs"].as_array().unwrap().clone();
    assert_eq!(superseded_suites(&p, SHA, &rows).unwrap(), BTreeMap::from([(1, vec![2])]));
    assert_eq!(failing_after(doc, &p), SMOKE);
}

/// #14571's other half still holds: a successful replacement covers a
/// cancelled or failed twin, whether the skipped run after it reports another
/// job or the same one.
#[test]
fn a_successful_replacement_still_supersedes_a_cancelled_or_failed_twin() {
    for old in ["cancelled", "failure", "timed_out"] {
        for later in ["Changelog Gate", SMOKE] {
            let doc = rollup(vec![
                row(SMOKE, old, 1),
                row(SMOKE, "success", 2),
                row(later, "skipped", 3),
            ]);
            let p = runs(vec![
                wrun(100, 7, 1, "2026-12-10T10:00:00Z", "completed", Some(old)),
                wrun(101, 7, 2, "2026-12-10T10:00:05Z", "completed", Some("success")),
                wrun(102, 7, 3, "2026-12-10T10:00:09Z", "completed", Some("skipped")),
            ]);
            assert_eq!(failing_after(doc, &p), "", "{old}, then {later}");
        }
    }
}

/// Only a verdict row replaces: a replacement run's row of the same name
/// that is itself `cancelled`, carries no conclusion, or has not settled
/// leaves the earlier row in place.
#[test]
fn a_replacement_row_without_a_verdict_drops_nothing() {
    let p = runs(vec![
        wrun(100, 7, 1, "2026-12-10T10:00:00Z", "completed", Some("failure")),
        wrun(101, 7, 2, "2026-12-10T10:00:05Z", "completed", Some("success")),
    ]);
    let rows = vec![row(SMOKE, "failure", 1), row(SMOKE, "success", 2)];
    assert_eq!(superseded_suites(&p, SHA, &rows).unwrap(), BTreeMap::from([(1, vec![2])]));
    for no_verdict in [
        json!({"name": SMOKE, "status": "completed", "conclusion": "cancelled",
               "check_suite": {"id": 2}}),
        json!({"name": SMOKE, "status": "completed", "conclusion": null,
               "check_suite": {"id": 2}}),
        json!({"name": SMOKE, "status": "in_progress", "conclusion": null,
               "check_suite": {"id": 2}}),
    ] {
        let doc = rollup(vec![row(SMOKE, "failure", 1), no_verdict.clone()]);
        assert_eq!(failing_after(doc, &p), SMOKE, "{no_verdict}");
    }
    // #13758's settled row — a conclusion and a `completed_at` under a status
    // GitHub left at `in_progress` — is a verdict.
    let settled = json!({"name": SMOKE, "status": "in_progress", "conclusion": "success",
                         "completed_at": "2026-12-10T10:00:06Z", "check_suite": {"id": 2}});
    let doc = rollup(vec![row(SMOKE, "failure", 1), settled]);
    assert_eq!(failing_after(doc, &p), "");
}
