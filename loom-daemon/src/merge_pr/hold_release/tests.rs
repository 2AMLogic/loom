//! Tests for the `--release-hold` decision (#13517) and its stale-check
//! guard (#16144).

#![allow(clippy::unwrap_used)]

use super::*;
use serde_json::json;

const H: &str = "abcdef1234567890abcdef1234567890abcdef12";
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
const LBL: &str = "loom:pr\nloom:blocked\n";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn comments(hold: &str, verdict: &str, v: &str) -> String {
    format!(
        "<!-- champion:hold-state head={hold} -->\n<!-- loom:verdict-sha sha={verdict} verdict={v} -->\n"
    )
}

fn run(name: &str, conclusion: &str, completed_at: Option<&str>) -> CheckRun {
    CheckRun {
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
    evaluate("5", LBL, &comments(H, H, "approved"), H, "alice", Ok(f), allow)
}

// --- the #13517 decision, unchanged ---------------------------------------------

#[test]
fn releases_at_matching_heads() {
    let d = eval(&fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z"), false);
    assert!(matches!(&d, Decision::Release(b) if b.contains("@alice") && b.contains(H)));
}

#[test]
fn refuses_moved_hold_head() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate("5", LBL, &comments("1234567", H, "approved"), H, "alice", Ok(&f), false);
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
    let d = evaluate("5", LBL, &comments(H, "1234567", "approved"), H, "alice", Ok(&f), false);
    assert!(matches!(d, Decision::Refuse(m) if m.contains("Judge approval")));
}

#[test]
fn refuses_rejected_or_missing_verdict() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let d = evaluate("5", LBL, &comments(H, H, "changes-requested"), H, "alice", Ok(&f), false);
    assert!(matches!(d, Decision::Refuse(_)));
    let only_hold = format!("<!-- champion:hold-state head={H} -->");
    assert!(matches!(
        evaluate("5", LBL, &only_hold, H, "alice", Ok(&f), false),
        Decision::Refuse(_)
    ));
}

#[test]
fn refuses_missing_marker() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let c = format!("<!-- loom:verdict-sha sha={H} verdict=approved -->");
    assert!(matches!(evaluate("5", LBL, &c, H, "alice", Ok(&f), false), Decision::Refuse(_)));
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
            matches!(evaluate("5", &l, &c, H, "alice", Ok(&f), false), Decision::Refuse(_)),
            "{extra}"
        );
    }
    assert!(matches!(
        evaluate("5", "loom:pr\n", &c, H, "alice", Ok(&f), false),
        Decision::Refuse(_)
    ));
    assert!(matches!(
        evaluate("5", "loom:blocked\n", &c, H, "alice", Ok(&f), false),
        Decision::Refuse(_)
    ));
}

#[test]
fn refuses_unknown_operator_or_head() {
    let f = fresh("2026-11-22T10:00:00Z", "2026-11-22T09:00:00Z");
    let c = comments(H, H, "approved");
    assert!(matches!(evaluate("5", LBL, &c, H, " ", Ok(&f), false), Decision::Refuse(_)));
    assert!(matches!(
        evaluate("5", LBL, &c, "", "alice", Ok(&f), false),
        Decision::Refuse(_)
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
        LBL,
        &comments(H, H, "approved"),
        H,
        "alice",
        Err("gh api failed (exit 1)"),
        false,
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
        LBL,
        &comments(H, H, "approved"),
        H,
        "alice",
        Err("gh api failed (exit 1)"),
        true,
    ) else {
        panic!("expected a release")
    };
    assert!(b.contains("**OVERRIDDEN with `--allow-stale-checks`**"), "{b}");
    assert!(b.contains("gh api failed (exit 1)"), "{b}");
}

#[test]
fn the_marker_checks_refuse_before_the_guard_is_consulted() {
    // An unreadable forge never masks the actionable refusal.
    let d = evaluate("5", LBL, &comments("1234567", H, "approved"), H, "alice", Err("down"), false);
    assert!(
        matches!(d, Decision::Refuse(m) if m.contains("Rerun Champion") && !m.contains("down"))
    );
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
        let d = evaluate("5", LBL, &c, H, op, Ok(&f), false);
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
        let d = evaluate("5", LBL, &c, H, op, Ok(&f), false);
        assert!(
            matches!(&d, Decision::Refuse(m) if m.contains("forge login could not be read")),
            "{op:?} must be refused"
        );
    }
}
