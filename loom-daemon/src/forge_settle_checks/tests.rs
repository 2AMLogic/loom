//! The re-bucketing rule behind `forge settle-checks` (#18135), on the
//! issue's acceptance rows and on every shape that must stay pending.

#![allow(clippy::unwrap_used)]

use serde_json::{json, Value};

use super::settle;

const DONE_AT: &str = "2026-11-10T03:25:28Z";

/// One `gh pr checks --json bucket,name` row.
fn row(name: &str, bucket: &str) -> Value {
    json!({"bucket": bucket, "name": name})
}

/// One raw check run. `conclusion` and `completed_at` are JSON `null` when `None`.
fn run(name: &str, status: &str, conclusion: Option<&str>, completed_at: Option<&str>) -> Value {
    json!({"name": name, "status": status, "conclusion": conclusion, "completed_at": completed_at})
}

/// A finished run GitHub left at `status: in_progress`.
fn stuck(name: &str, conclusion: &str) -> Value {
    run(name, "in_progress", Some(conclusion), Some(DONE_AT))
}

fn runs(rows: Vec<Value>) -> Value {
    json!({"total_count": rows.len(), "check_runs": rows})
}

fn no_statuses() -> Value {
    json!({"state": "pending", "statuses": [], "total_count": 0})
}

fn statuses(rows: &[(&str, &str)]) -> Value {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(context, state)| json!({"context": context, "state": state}))
        .collect();
    json!({"total_count": rows.len(), "statuses": rows})
}

/// The buckets `settle` leaves, in row order.
fn buckets(rows: Vec<Value>, check_runs: &Value, status: &Value) -> Vec<String> {
    settle(&Value::Array(rows), check_runs, status)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["bucket"].as_str().unwrap().to_string())
        .collect()
}

/// `build` as the only check, `pending` in `gh`'s read, with this raw run.
fn only_build(raw: Value) -> Vec<String> {
    buckets(vec![row("build", "pending")], &runs(vec![raw]), &no_statuses())
}

#[test]
fn a_finished_run_left_in_progress_takes_its_conclusions_bucket() {
    assert_eq!(only_build(stuck("build", "success")), ["pass"]);
    assert_eq!(only_build(stuck("build", "failure")), ["fail"]);
}

#[test]
fn a_run_missing_either_piece_of_completion_evidence_stays_pending() {
    // No conclusion (null, absent, or not a string), `completed_at` set.
    assert_eq!(only_build(run("build", "in_progress", None, Some(DONE_AT))), ["pending"]);
    assert_eq!(
        only_build(json!({"name": "build", "status": "in_progress", "completed_at": DONE_AT})),
        ["pending"]
    );
    assert_eq!(
        only_build(json!({"name": "build", "status": "in_progress", "conclusion": 1,
                          "completed_at": DONE_AT})),
        ["pending"]
    );
    // A conclusion, but no `completed_at` (null or absent).
    assert_eq!(only_build(run("build", "in_progress", Some("success"), None)), ["pending"]);
    assert_eq!(
        only_build(json!({"name": "build", "status": "in_progress", "conclusion": "success"})),
        ["pending"]
    );
    // Genuinely unfinished.
    assert_eq!(only_build(run("build", "queued", None, None)), ["pending"]);
}

#[test]
fn every_terminal_conclusion_buckets_as_gh_buckets_a_completed_run() {
    for (conclusion, bucket) in [
        ("success", "pass"),
        ("skipped", "skipping"),
        ("neutral", "skipping"),
        ("failure", "fail"),
        ("timed_out", "fail"),
        ("action_required", "fail"),
        ("cancelled", "cancel"),
        // `gh` has no terminal bucket for these, so neither does this.
        ("stale", "pending"),
        ("startup_failure", "pending"),
    ] {
        assert_eq!(only_build(stuck("build", conclusion)), [bucket], "{conclusion}");
    }
}

#[test]
fn a_settled_success_hides_no_other_check() {
    let raw = runs(vec![
        stuck("build", "success"),
        run("lint", "in_progress", None, None),
        run("test", "completed", Some("failure"), Some(DONE_AT)),
    ]);
    let rows = vec![
        row("build", "pending"),
        row("lint", "pending"),
        row("test", "fail"),
        row("legacy", "pending"),
        row("legacy-red", "fail"),
    ];
    let status = statuses(&[("legacy", "pending"), ("legacy-red", "failure")]);
    assert_eq!(buckets(rows, &raw, &status), ["pass", "pending", "fail", "pending", "fail"]);
}

#[test]
fn an_unfinished_legacy_status_of_the_same_name_keeps_the_name_pending() {
    let raw = runs(vec![stuck("build", "success")]);
    let rows = || vec![row("build", "pending"), row("build", "pending")];
    assert_eq!(
        buckets(rows(), &raw, &statuses(&[("build", "pending")])),
        ["pending", "pending"]
    );
    // An unknown status state is not a terminal one either.
    assert_eq!(
        buckets(vec![row("build", "pending")], &raw, &statuses(&[("build", "expected")])),
        ["pending"]
    );
    // A terminal status of that name is its own, already bucketed row.
    assert_eq!(
        buckets(
            vec![row("build", "pending"), row("build", "fail")],
            &raw,
            &statuses(&[("build", "failure")])
        ),
        ["pass", "fail"]
    );
}

#[test]
fn an_unfinished_run_of_the_same_name_keeps_the_name_pending() {
    let raw = runs(vec![
        stuck("build", "success"),
        run("build", "in_progress", None, None),
    ]);
    assert_eq!(
        buckets(vec![row("build", "pending"), row("build", "pending")], &raw, &no_statuses()),
        ["pending", "pending"]
    );
    assert_eq!(buckets(vec![row("build", "pending")], &raw, &no_statuses()), ["pending"]);
}

#[test]
fn a_pending_row_no_raw_run_accounts_for_stays_pending() {
    // Two pending rows, one stuck run: the other row's run finished between
    // the two reads, and its conclusion was never one of the rows.
    let raw = runs(vec![
        stuck("build", "success"),
        run("build", "completed", Some("failure"), Some(DONE_AT)),
    ]);
    assert_eq!(
        buckets(vec![row("build", "pending"), row("build", "pending")], &raw, &no_statuses()),
        ["pending", "pending"]
    );
    // No raw run of that name at all.
    assert_eq!(
        buckets(
            vec![row("build", "pending")],
            &runs(vec![stuck("other", "success")]),
            &no_statuses()
        ),
        ["pending"]
    );
    // The run reads `completed`: the next `gh` read buckets it itself.
    let done = runs(vec![run("build", "completed", Some("success"), Some(DONE_AT))]);
    assert_eq!(buckets(vec![row("build", "pending")], &done, &no_statuses()), ["pending"]);
}

#[test]
fn the_worst_finished_run_of_a_name_decides_its_rows() {
    let mixed = runs(vec![stuck("build", "success"), stuck("build", "failure")]);
    assert_eq!(
        buckets(vec![row("build", "pending"), row("build", "pending")], &mixed, &no_statuses()),
        ["fail", "fail"]
    );
    let cancelled = runs(vec![stuck("build", "success"), stuck("build", "cancelled")]);
    assert_eq!(buckets(vec![row("build", "pending")], &cancelled, &no_statuses()), ["cancel"]);
    let skipped = runs(vec![stuck("build", "success"), stuck("build", "skipped")]);
    assert_eq!(buckets(vec![row("build", "pending")], &skipped, &no_statuses()), ["skipping"]);
    // One run with no terminal bucket holds the name unless another failed.
    let unknown = runs(vec![stuck("build", "success"), stuck("build", "stale")]);
    assert_eq!(buckets(vec![row("build", "pending")], &unknown, &no_statuses()), ["pending"]);
}

#[test]
fn rows_that_are_not_pending_and_their_other_fields_are_printed_as_read() {
    let raw = runs(vec![stuck("build", "failure"), stuck("docs", "success")]);
    let rows = json!([
        {"bucket": "pass", "name": "build", "link": "https://example.invalid/1"},
        {"bucket": "pending", "name": "docs", "link": "https://example.invalid/2"},
    ]);
    let out = settle(&rows, &raw, &no_statuses()).unwrap();
    assert_eq!(
        out.to_string(),
        r#"[{"bucket":"pass","name":"build","link":"https://example.invalid/1"},{"bucket":"pass","name":"docs","link":"https://example.invalid/2"}]"#
    );
    // Nothing pending: the rows come back byte for byte.
    let green = json!([{"bucket": "pass", "name": "build"}]);
    assert_eq!(settle(&green, &raw, &no_statuses()).unwrap(), green);
}

#[test]
fn evidence_outside_the_contract_is_refused_not_read_as_settled() {
    let rows = json!([{"bucket": "pending", "name": "build"}]);
    let raw = runs(vec![stuck("build", "success")]);
    let refused =
        |rows: &Value, raw: &Value, status: &Value| settle(rows, raw, status).unwrap_err();

    // The rows.
    assert!(
        refused(&json!({"bucket": "pending"}), &raw, &no_statuses()).contains("not a JSON array")
    );
    assert!(refused(&json!([{"bucket": "pending"}]), &raw, &no_statuses()).contains("`name`"));
    assert!(refused(&json!([{"name": "build"}]), &raw, &no_statuses()).contains("`bucket`"));
    assert!(refused(&json!(["build"]), &raw, &no_statuses()).contains("`name`"));

    // The check runs: a short read can hide the one run still going.
    let short = json!({"total_count": 2, "check_runs": [stuck("build", "success")]});
    assert!(refused(&rows, &short, &no_statuses()).contains("total_count"));
    let uncounted = json!({"check_runs": [stuck("build", "success")]});
    assert!(refused(&rows, &uncounted, &no_statuses()).contains("total_count"));
    assert!(refused(&rows, &json!({"total_count": 0}), &no_statuses()).contains("`check_runs`"));
    assert!(refused(&rows, &json!([]), &no_statuses()).contains("`check_runs`"));
    let nameless =
        json!({"total_count": 2, "check_runs": [stuck("build", "success"), {"status": "queued"}]});
    assert!(refused(&rows, &nameless, &no_statuses()).contains("check run has no string `name`"));
    let not_an_object = json!({"total_count": 2, "check_runs": [stuck("build", "success"), 7]});
    assert!(
        refused(&rows, &not_an_object, &no_statuses()).contains("check run has no string `name`")
    );

    // The legacy statuses.
    assert!(refused(&rows, &raw, &json!({"statuses": {}})).contains("`statuses`"));
    let short = json!({"total_count": 3, "statuses": [{"context": "x", "state": "success"}]});
    assert!(refused(&rows, &raw, &short).contains("total_count"));
    assert!(refused(&rows, &raw, &json!({"statuses": [{"context": "build"}]})).contains("`state`"));
    assert!(
        refused(&rows, &raw, &json!({"statuses": [{"state": "pending"}]})).contains("`context`")
    );
}

#[test]
fn a_status_payload_with_no_statuses_key_reads_as_none() {
    let raw = runs(vec![stuck("build", "success")]);
    for status in [json!({}), json!({"statuses": null})] {
        assert_eq!(buckets(vec![row("build", "pending")], &raw, &status), ["pass"]);
    }
}
