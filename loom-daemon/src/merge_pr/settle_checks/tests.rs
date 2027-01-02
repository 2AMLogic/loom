//! The re-bucketing rule behind `forge settle-checks` (#18135), on the
//! issue's acceptance rows and on every shape that must stay pending.

#![allow(clippy::unwrap_used)]

use serde_json::{json, Value};

use super::settle;

const HEAD: &str = "b7a400d4b7a400d4b7a400d4b7a400d4b7a400d4";
const DONE_AT: &str = "2026-11-10T03:25:28Z";

/// One `gh pr checks --json bucket,name` row.
fn row(name: &str, bucket: &str) -> Value {
    json!({"bucket": bucket, "name": name})
}

/// One raw check run. `conclusion` and `completed_at` are JSON `null` when `None`.
fn run(name: &str, status: &str, conclusion: Option<&str>, completed_at: Option<&str>) -> Value {
    json!({"head_sha": HEAD, "name": name, "status": status, "conclusion": conclusion, "completed_at": completed_at})
}

/// A finished run GitHub left at `status: in_progress`.
fn stuck(name: &str, conclusion: &str) -> Value {
    run(name, "in_progress", Some(conclusion), Some(DONE_AT))
}

fn runs(mut rows: Vec<Value>) -> Value {
    for (i, row) in rows.iter_mut().enumerate() {
        row["id"] = json!(i + 1);
    }
    json!({"total_count": rows.len(), "check_runs": rows})
}

fn no_statuses() -> Value {
    json!({"sha": HEAD, "state": "pending", "statuses": [], "total_count": 0})
}

fn statuses(state: &str, rows: &[(&str, &str)]) -> Value {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(context, state)| json!({"context": context, "state": state}))
        .collect();
    json!({"sha": HEAD, "state": state, "total_count": rows.len(), "statuses": rows})
}

/// The buckets `settle` leaves, in row order.
fn buckets(rows: Vec<Value>, check_runs: &Value, status: &Value) -> Vec<String> {
    settle(&Value::Array(rows), check_runs, status, HEAD)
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
        only_build(
            json!({"head_sha": HEAD, "name": "build", "status": "in_progress", "completed_at": DONE_AT})
        ),
        ["pending"]
    );
    assert_eq!(
        only_build(
            json!({"head_sha": HEAD, "name": "build", "status": "in_progress", "conclusion": 1,
                          "completed_at": DONE_AT})
        ),
        ["pending"]
    );
    // A conclusion, but no `completed_at` (null or absent).
    assert_eq!(only_build(run("build", "in_progress", Some("success"), None)), ["pending"]);
    assert_eq!(
        only_build(
            json!({"head_sha": HEAD, "name": "build", "status": "in_progress", "conclusion": "success"})
        ),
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
fn a_completed_check_must_also_have_valid_evidence() {
    let build = stuck("build", "success");
    for (valid, invalid, bucket) in [
        ("success", "Success", "pass"),
        ("skipped", "Skipped", "skipping"),
        ("neutral", "NEUTRAL", "skipping"),
    ] {
        let rows = json!([row("build", "pending"), row("lint", bucket)]);
        let lint = run("lint", "completed", Some(valid), Some(DONE_AT));
        let mut raw = runs(vec![build.clone(), lint]);
        assert!(settle(&rows, &raw, &no_statuses(), HEAD).is_ok());
        raw["check_runs"][1]["conclusion"] = json!(invalid);
        assert!(settle(&rows, &raw, &no_statuses(), HEAD).is_err(), "{invalid}");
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
    let status = statuses("failure", &[("legacy", "pending"), ("legacy-red", "failure")]);
    assert_eq!(buckets(rows, &raw, &status), ["pass", "pending", "fail", "pending", "fail"]);
}

#[test]
fn an_unfinished_legacy_status_of_the_same_name_keeps_the_name_pending() {
    let raw = runs(vec![stuck("build", "success")]);
    let rows = || vec![row("build", "pending"), row("build", "pending")];
    assert_eq!(
        buckets(rows(), &raw, &statuses("pending", &[("build", "pending")])),
        ["pending", "pending"]
    );
    // A terminal status of that name is its own, already bucketed row.
    assert_eq!(
        buckets(
            vec![row("build", "pending"), row("build", "fail")],
            &raw,
            &statuses("failure", &[("build", "failure")])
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
}

#[test]
fn differing_snapshots_never_settle_even_when_the_lengths_match() {
    let raw = runs(vec![
        stuck("build", "success"),
        run("lint", "completed", Some("failure"), Some(DONE_AT)),
    ]);
    for rows in [
        vec![row("build", "pending")],
        vec![row("build", "pending"), row("lint", "pass")],
        vec![row("build", "pending"), row("test", "fail")],
        vec![row("build", "pending"), row("build", "pending")],
        vec![
            row("build", "pending"),
            row("lint", "fail"),
            row("lint", "fail"),
        ],
    ] {
        assert!(settle(&Value::Array(rows), &raw, &no_statuses(), HEAD).is_err());
    }
    let duplicates = runs(vec![stuck("build", "success"), stuck("build", "success")]);
    assert!(settle(&json!([row("build", "pending")]), &duplicates, &no_statuses(), HEAD).is_err());
    // Both observations can arrive in different orders.
    assert_eq!(
        buckets(vec![row("lint", "fail"), row("build", "pending")], &raw, &no_statuses()),
        ["fail", "pass"]
    );
}

#[test]
fn duplicate_run_ids_do_not_prove_two_builds_finished() {
    let rows = json!([row("build", "pending"), row("build", "pending")]);
    let mut raw = runs(vec![stuck("build", "success"), stuck("build", "success")]);
    raw["check_runs"][1]["id"] = json!(1);
    assert!(settle(&rows, &raw, &no_statuses(), HEAD).is_err());
}

#[test]
fn the_worst_finished_run_of_a_name_decides_its_rows() {
    for (conclusion, expected) in [
        ("failure", "fail"),
        ("cancelled", "cancel"),
        ("skipped", "skipping"),
        ("stale", "pending"),
    ] {
        let raw = runs(vec![stuck("build", "success"), stuck("build", conclusion)]);
        let rows = vec![row("build", "pending"), row("build", "pending")];
        assert_eq!(buckets(rows, &raw, &no_statuses()), [expected, expected]);
    }
}

#[test]
fn rows_that_are_not_pending_and_their_other_fields_are_printed_as_read() {
    let raw = runs(vec![
        run("build", "completed", Some("success"), Some(DONE_AT)),
        stuck("docs", "success"),
    ]);
    let rows = json!([
        {"bucket": "pass", "name": "build", "link": "https://example.invalid/1"},
        {"bucket": "pending", "name": "docs", "link": "https://example.invalid/2"},
    ]);
    let out = settle(&rows, &raw, &no_statuses(), HEAD).unwrap();
    assert_eq!(
        out.to_string(),
        r#"[{"bucket":"pass","name":"build","link":"https://example.invalid/1"},{"bucket":"pass","name":"docs","link":"https://example.invalid/2"}]"#
    );
}

#[test]
fn evidence_outside_the_contract_is_refused() {
    let rows = json!([row("build", "pending")]);
    let raw = runs(vec![stuck("build", "success")]);
    for bad in [
        json!({}),
        json!([{"bucket":"pending"}]),
        json!([{"name":"build"}]),
        json!(["build"]),
    ] {
        assert!(settle(&bad, &raw, &no_statuses(), HEAD).is_err(), "{bad}");
    }

    for bad in [
        json!({"total_count": 2, "check_runs": [stuck("build", "success")]}),
        json!({"check_runs": [stuck("build", "success")]}),
        json!({"total_count": 0}),
        json!([]),
        json!({"total_count": 1, "check_runs": [7]}),
    ] {
        assert!(settle(&rows, &bad, &no_statuses(), HEAD).is_err(), "{bad}");
    }

    for (key, value) in [
        ("id", Value::Null),
        ("id", json!("1")),
        ("id", json!(-1)),
        ("name", json!(null)),
        ("status", json!(null)),
        ("status", json!("unknown")),
        ("started_at", json!(true)),
        ("started_at", json!("not-a-timestamp")),
        ("completed_at", json!(true)),
        ("completed_at", json!("not-a-timestamp")),
        ("head_sha", json!("another head")),
    ] {
        let mut bad = raw.clone();
        bad["check_runs"][0][key] = value;
        assert!(settle(&rows, &bad, &no_statuses(), HEAD).is_err(), "{bad}");
    }
}

#[test]
fn only_a_complete_combined_status_can_establish_absence() {
    let rows = json!([row("build", "pending")]);
    let raw = runs(vec![stuck("build", "success")]);
    for bad in [
        Value::Null,
        json!([]),
        json!({}),
        json!({"total_count":"2", "statuses":[]}),
    ] {
        assert!(settle(&rows, &raw, &bad, HEAD).is_err(), "{bad}");
    }
    for key in ["total_count", "statuses", "state", "sha"] {
        let mut bad = no_statuses();
        bad.as_object_mut().unwrap().remove(key);
        assert!(settle(&rows, &raw, &bad, HEAD).is_err(), "{bad}");
    }
    for (key, value) in [
        ("total_count", json!("0")),
        ("total_count", json!(1)),
        ("total_count", json!(-1)),
        ("statuses", Value::Null),
        ("statuses", json!({})),
        ("state", json!("failure")),
        ("sha", json!("another head")),
    ] {
        let mut bad = no_statuses();
        bad[key] = value;
        assert!(settle(&rows, &raw, &bad, HEAD).is_err(), "{bad}");
    }
    assert_eq!(
        settle(&rows, &raw, &no_statuses(), HEAD).unwrap(),
        json!([row("build", "pass")])
    );
}

#[test]
fn invalid_or_contradictory_legacy_rows_are_refused() {
    let rows = json!([row("build", "pending"), row("legacy", "pass")]);
    let raw = runs(vec![stuck("build", "success")]);
    let valid = statuses("success", &[("legacy", "success")]);
    for (key, value) in [
        ("context", Value::Null),
        ("state", Value::Null),
        ("state", json!("expected")),
        ("created_at", json!(true)),
        ("created_at", json!("not-a-timestamp")),
    ] {
        let mut bad = valid.clone();
        bad["statuses"][0][key] = value;
        assert!(settle(&rows, &raw, &bad, HEAD).is_err(), "{bad}");
    }
    for (key, value) in [("total_count", json!(0)), ("state", json!("pending"))] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert!(settle(&rows, &raw, &bad, HEAD).is_err(), "{bad}");
    }
}
