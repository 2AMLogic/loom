//! The Judge no-verdict backstop's pure rules (#11855).
#![allow(clippy::unwrap_used)]

use super::*;
use chrono::TimeZone;

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";

fn t(h: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 13, 0, 0, 0).unwrap() + Duration::minutes(h * 60)
}

fn rec(head: &str, labels: &str) -> NoVerdict {
    NoVerdict {
        head: head.into(),
        labels: labels.into(),
        refused: None,
        reaped: None,
        role: PassRole::Judge,
        review: Review::First,
    }
}

/// A protected hold's second review left owing at `head` (#17488).
fn second(head: &str, labels: &str) -> NoVerdict {
    NoVerdict {
        review: Review::Second,
        ..rec(head, labels)
    }
}

fn refused(head: &str, labels: &str, token: &str) -> NoVerdict {
    NoVerdict {
        refused: Some(token.into()),
        ..rec(head, labels)
    }
}

/// A Doctor's no-change record at `head`.
fn doc(head: &str, labels: &str) -> NoVerdict {
    NoVerdict {
        role: PassRole::Doctor,
        ..rec(head, labels)
    }
}

fn marker(head: &str, labels: &[&str]) -> String {
    format!(
        "{RELEASED_JUDGE_PREFIX}host=host-1 sweep=s-1{} -->\nPR #1's claim…",
        released_fields(head, labels)
    )
}

#[test]
fn a_release_marker_round_trips() {
    let body = marker(HEAD, &["loom:review-requested", "loom:reviewing"]);
    assert_eq!(parse(&body), Some(rec(HEAD, "review-requested")));
}

#[test]
fn only_no_verdict_release_records_parse() {
    // A plain release (the pass reached a verdict, or an older daemon).
    assert_eq!(parse("<!-- loom:pr-lease-released role=judge host=h sweep=s -->"), None);
    assert_eq!(parse("<!-- loom:pr-lease-released role=doctor host=h sweep=s -->"), None);
    // A live lease is not a release.
    let live = marker(HEAD, &["loom:review-requested"]).replace("-released", "");
    assert_eq!(parse(&live), None);
    // Only the first line is read.
    assert_eq!(parse(&format!("prose\n{}", marker(HEAD, &[]))), None);
    // A non-hex head is not a head.
    assert_eq!(parse(&marker("not-a-sha", &[])), None);
}

/// #15967: a Doctor's released record is a no-change record of its own role.
/// The windowed hold ignores it (below); the per-head bound counts it.
#[test]
fn a_doctor_release_record_parses_as_a_doctor_pass() {
    let labels = ["loom:changes-requested"];
    let body = format!(
        "{RELEASED_DOCTOR_PREFIX}host=h sweep=s step=doctor{} -->\nprose",
        doctor_released_fields(HEAD, &labels)
    );
    assert_eq!(parse(&body), Some(doc(HEAD, "changes-requested")));
    // The same fields under a Judge marker are a Judge record; a Doctor's
    // marker without the record (a hand-back) is nothing.
    assert_eq!(parse(&marker(HEAD, &labels)), Some(rec(HEAD, "changes-requested")));
    assert_eq!(parse(&format!("{RELEASED_DOCTOR_PREFIX}host=h sweep=s -->")), None);
}

#[test]
fn the_digest_ignores_claims_order_and_non_loom_labels() {
    let a = label_digest(&["loom:review-requested", "loom:reviewing", "bug"]);
    let b = label_digest(&["loom:review-requested", "loom:treating"]);
    assert_eq!(a, "review-requested");
    assert_eq!(a, b);
    assert_eq!(
        label_digest(&["loom:review-requested", "loom:important"]),
        "important,review-requested"
    );
    assert_eq!(label_digest::<&str>(&[]), "-");
}

#[test]
fn a_release_is_no_verdict_only_while_review_is_still_requested_without_a_verdict() {
    assert!(ended_without_verdict(true, &["loom:review-requested", "loom:reviewing"]));
    assert!(!ended_without_verdict(true, &["loom:pr"]));
    assert!(!ended_without_verdict(
        true,
        &["loom:review-requested", "loom:changes-requested"]
    ));
    assert!(!ended_without_verdict(false, &["loom:review-requested"]));
}

#[test]
fn the_hold_escalates_one_hour_four_hours_then_the_window() {
    let r = |h: i64| (t(h), rec(HEAD, "review-requested"));
    let held = |records: &[(DateTime<Utc>, NoVerdict)], now: i64| {
        hold_until(records, HEAD, "review-requested", t(now))
    };
    assert_eq!(held(&[], 0), None);
    // One record: an hour.
    assert_eq!(held(&[r(0)], 0), Some(t(1)));
    assert_eq!(held(&[r(0)], 1), None);
    // Two: four hours after the newest.
    assert_eq!(held(&[r(0), r(1)], 2), Some(t(5)));
    assert_eq!(held(&[r(0), r(1)], 5), None);
    // Three: until the oldest of the last three leaves the window.
    assert_eq!(held(&[r(5), r(0), r(1)], 6), Some(t(24)));
    assert_eq!(held(&[r(0), r(1), r(5)], 24), None);
}

#[test]
fn an_unchanged_pr_gets_at_most_three_runs_a_day() {
    // Simulate a Judge that is served whenever the PR is not held, and never
    // reaches a verdict, at a one-minute tick for 24 hours.
    let mut records = Vec::new();
    let mut runs = 0;
    for minute in 0..(24 * 60) {
        let now = t(0) + Duration::minutes(minute);
        if hold_until(&records, HEAD, "review-requested", now).is_none() {
            runs += 1;
            records.push((now, rec(HEAD, "review-requested")));
        }
    }
    assert_eq!(runs, MAX_PER_WINDOW);
}

#[test]
fn a_new_head_or_a_label_change_releases_the_hold() {
    let records = vec![
        (t(0), rec(OTHER, "review-requested")),
        (t(0), rec(OTHER, "review-requested")),
        (t(0), rec(OTHER, "review-requested")),
    ];
    assert!(hold_until(&records, OTHER, "review-requested", t(1)).is_some());
    assert_eq!(hold_until(&records, HEAD, "review-requested", t(1)), None);
    assert_eq!(hold_until(&records, OTHER, "important,review-requested", t(1)), None);
    // Case never matters for a head.
    assert!(hold_until(&records, &OTHER.to_ascii_uppercase(), "review-requested", t(1)).is_some());
}

#[test]
fn comments_are_read_by_their_updated_at() {
    let comments = vec![
        serde_json::json!({
            "body": marker(HEAD, &["loom:review-requested"]),
            "updated_at": "2026-10-13T00:00:00Z",
        }),
        serde_json::json!({"body": "an ordinary comment", "updated_at": "2026-10-13T00:00:00Z"}),
        serde_json::json!({"body": marker(HEAD, &["loom:review-requested"])}),
    ];
    let labels = ["loom:review-requested", "loom:reviewing"];
    assert_eq!(hold_from_comments(&comments, HEAD, &labels, t(0)), Some(t(1)));
    assert_eq!(hold_from_comments(&comments, OTHER, &labels, t(0)), None);
}

#[test]
fn pending_checks_exempt_only_while_young() {
    let at = |h: i64| t(h).to_rfc3339();
    assert!(pending_exempts(&[at(0)], t(5)));
    // A run stuck queued past the cutoff no longer exempts the pass.
    assert!(!pending_exempts(&[at(0)], t(PENDING_EXEMPT_HOURS)));
    assert!(pending_exempts(&[at(0), at(4)], t(7)));
    // Missing or garbled stamps never exempt.
    assert!(!pending_exempts(&[String::new(), "garbage".into()], t(0)));
    assert!(!pending_exempts(&[], t(0)));
}

#[test]
fn the_switch_reads_the_usual_falsy_values() {
    assert!(enabled_from(None));
    assert!(enabled_from(Some("1")));
    for off in ["0", "false", "NO", " off "] {
        assert!(!enabled_from(Some(off)), "{off}");
    }
}

#[test]
fn pending_check_runs_and_statuses_are_picked_out() {
    let page = serde_json::json!({"total_count": 3, "check_runs": [
        {"status": "completed", "started_at": "a"},
        {"status": "queued"},
        {"status": "in_progress", "started_at": "b"},
    ]});
    assert_eq!(pending_check_runs(&page), vec![String::new(), "b".to_string()]);
    assert_eq!(check_runs_listed(&page), 3);
    assert!(!more_check_runs(&page, 3), "a short page is the last");
    let full: Vec<_> = (0..CI_PAGE)
        .map(|_| serde_json::json!({"status": "completed"}))
        .collect();
    let full = serde_json::json!({"total_count": 101, "check_runs": full});
    assert!(more_check_runs(&full, CI_PAGE));
    assert!(!more_check_runs(&full, 101));
    let combined = serde_json::json!({"state": "pending", "statuses": [
        {"state": "success", "created_at": "x"},
        {"state": "pending", "created_at": "y"},
        {"state": "pending"},
    ]});
    assert_eq!(pending_statuses(&combined), vec!["y".to_string(), String::new()]);
    assert!(pending_statuses(&serde_json::json!({"state": "pending", "statuses": []})).is_empty());
    assert!(pending_check_runs(&serde_json::json!({})).is_empty());
}

/// #11931: a timed-out Judge's reaped record is a no-verdict record like any
/// other, so three of them at one head hold the PR for the rest of the window.
#[test]
fn reaped_timeout_records_count_toward_the_window() {
    let labels = ["loom:review-requested", "loom:reviewing"];
    let fields = reaped_fields(HEAD, &labels, "timeout");
    assert_eq!(
        fields,
        format!(" head={HEAD} verdict=none labels=review-requested reaped=timeout")
    );
    let body = format!("{RELEASED_JUDGE_PREFIX}host=h sweep=s{fields} -->\nprose");
    assert_eq!(
        parse(&body),
        Some(NoVerdict {
            reaped: Some("timeout".into()),
            ..rec(HEAD, "review-requested")
        })
    );
    let comment = |at: &str| serde_json::json!({"body": body, "updated_at": at});
    // One timeout: held an hour. Two: four hours. Three: until the first
    // ages out of the 24 h window.
    let one = [comment("2026-10-13T00:00:00Z")];
    assert_eq!(hold_from_comments(&one, HEAD, &labels, t(0)), Some(t(1)));
    let two = [
        comment("2026-10-13T00:00:00Z"),
        comment("2026-10-13T01:00:00Z"),
    ];
    assert_eq!(hold_from_comments(&two, HEAD, &labels, t(1)), Some(t(5)));
    let three = [
        comment("2026-10-13T00:00:00Z"),
        comment("2026-10-13T01:00:00Z"),
        comment("2026-10-13T05:00:00Z"),
    ];
    assert_eq!(hold_from_comments(&three, HEAD, &labels, t(5)), Some(t(24)));
    // The reason can never break the marker.
    assert!(reaped_fields(HEAD, &labels, "time out -->").ends_with(" reaped=timeout"));
    assert!(reaped_fields(HEAD, &labels, "  ").ends_with(" reaped=unknown"));
}

/// #11972: only the pass's own `ci-pending` is a pending-CI skip; no reason,
/// or an unknown one, keeps the default.
#[test]
fn only_ci_pending_is_a_pending_ci_skip() {
    assert!(skipped_for_pending_ci(Some(SKIP_CI_PENDING)));
    assert!(skipped_for_pending_ci(Some(" ci-pending\n")));
    assert!(!skipped_for_pending_ci(None));
    assert!(!skipped_for_pending_ci(Some("")));
    assert!(!skipped_for_pending_ci(Some("timeout")));
}

#[test]
fn a_gate_refused_record_round_trips_and_sanitises_its_token() {
    let fields = refused_fields(HEAD, &["loom:review-requested"], "stale-read");
    let body = format!("{RELEASED_JUDGE_PREFIX}host=h sweep=s{fields} -->\nx");
    assert_eq!(parse(&body), Some(refused(HEAD, "review-requested", "stale-read")));
    assert_eq!(refusal_token(Some("gate-refused:Stale Read!-->")), Some("taleead--".into()));
    assert_eq!(refusal_token(Some("gate-refused:")), Some("unknown".into()));
    assert_eq!(refusal_token(Some("ci-pending")), None);
    assert_eq!(refusal_token(None), None);
}

#[test]
fn a_gate_refused_pass_only_cools_down_briefly_and_never_escalates() {
    let r = |m: i64| (t(0) + Duration::minutes(m), refused(HEAD, "review-requested", "stale-read"));
    let held = |records: &[(DateTime<Utc>, NoVerdict)], m: i64| {
        hold(records, HEAD, "review-requested", t(0) + Duration::minutes(m))
    };
    let cool = Duration::minutes(REFUSED_COOLDOWN_MINUTES);
    assert_eq!(held(&[r(0)], 5), Some((t(0) + cool, Some("stale-read".into()))));
    assert_eq!(held(&[r(0)], REFUSED_COOLDOWN_MINUTES), None);
    // Three refused records never reach the window hold.
    let three = [r(0), r(20), r(40)];
    assert_eq!(held(&three, 41).map(|h| h.0), Some(t(0) + Duration::minutes(40) + cool));
    assert_eq!(held(&three, 56), None);
}

#[test]
fn refused_and_ordinary_records_mix_by_the_later_end() {
    let ord = (t(0), rec(HEAD, "review-requested"));
    let refd = (t(0) + Duration::minutes(10), refused(HEAD, "review-requested", "verdict-gate"));
    let at = |m: i64| t(0) + Duration::minutes(m);
    // The ordinary 1 h hold outlasts the cool-down: no reason is named.
    assert_eq!(
        hold(&[ord.clone(), refd.clone()], HEAD, "review-requested", at(12)),
        Some((t(1), None))
    );
    // The refused record does not count: one ordinary record still holds 1 h.
    let many = [ord, refd.clone(), refd.clone(), refd];
    assert_eq!(hold_until(&many, HEAD, "review-requested", at(12)), Some(t(1)));
}

/// #13758: a finished run GitHub left at `in_progress` is not pending.
#[test]
fn stuck_in_progress_run_with_conclusion_is_not_pending() {
    let page = serde_json::json!({"total_count": 2, "check_runs": [
        {"status": "in_progress", "conclusion": "success",
         "completed_at": "2026-11-10T03:25:28Z", "started_at": "a"},
        {"status": "in_progress", "conclusion": "success",
         "completed_at": null, "started_at": "b"},
    ]});
    assert_eq!(pending_check_runs(&page), vec!["b".to_string()]);
}

/// #15096: `clear_record` swaps exactly the `verdict=none` token, keeps every
/// other field and the prose below the marker, and leaves anything that is
/// not a live no-verdict record alone.
#[test]
fn clear_record_swaps_only_the_verdict_token() {
    let labels = ["loom:review-requested"];
    for fields in [
        released_fields(HEAD, &labels),
        refused_fields(HEAD, &labels, "stale-read"),
        reaped_fields(HEAD, &labels, "timeout"),
    ] {
        let body = format!(
            "{RELEASED_JUDGE_PREFIX}host=host-1 sweep=s-1 step=judge{fields} -->\nPR #1's claim…",
        );
        let cleared = clear_record(&body).unwrap_or_else(|| panic!("not cleared: {body}"));
        assert_eq!(cleared, body.replace("verdict=none", "verdict=cleared"), "{body}");
        assert_eq!(parse(&cleared), None, "no reader sees the record again");
        // Idempotent: an already-cleared record is not rewritten again.
        assert_eq!(clear_record(&cleared), None);
        // A trailing newline survives the rewrite.
        assert_eq!(clear_record(&format!("{body}\n")).unwrap(), format!("{cleared}\n"));
    }
}

/// #15096: only a record [`parse`] would count is clearable, and a cleared
/// record no longer holds the PR.
#[test]
fn clear_record_leaves_non_records_alone_and_ends_the_hold() {
    assert_eq!(clear_record("<!-- loom:pr-lease-released role=judge host=h sweep=s -->"), None);
    assert_eq!(clear_record("<!-- loom:pr-lease-released role=doctor host=h sweep=s -->"), None);
    assert_eq!(clear_record("an ordinary comment"), None);
    assert_eq!(clear_record(""), None);
    // #15967: a Doctor's no-change record clears like a Judge's, so the
    // per-head count restarts with the windowed hold.
    let doctor = format!(
        "{RELEASED_DOCTOR_PREFIX}host=h sweep=s{} -->\nx",
        doctor_released_fields(HEAD, &["loom:changes-requested"])
    );
    assert_eq!(clear_record(&doctor), Some(doctor.replace("verdict=none", "verdict=cleared")));
    assert_eq!(parse(&doctor.replace("verdict=none", "verdict=cleared")), None);
    // The hold the record carried is gone once it is cleared.
    let labels = ["loom:review-requested", "loom:reviewing"];
    let body = marker(HEAD, &labels);
    let cleared = clear_record(&body).unwrap();
    let comments = vec![serde_json::json!({
        "body": cleared,
        "updated_at": "2026-10-13T00:00:00Z",
    })];
    assert_eq!(hold_from_comments(&comments, HEAD, &labels, t(0)), None);
}

// ---------------------------------------------------------------------------
// The per-head bound (#15967)
// ---------------------------------------------------------------------------

fn judge(head: &str, digest: &str, h: i64) -> (DateTime<Utc>, NoVerdict) {
    (t(h), rec(head, digest))
}

/// The 2026-11-29 incident shape: one head, a red check on `main`, Judge and
/// Doctor cycling, the verdict label flipping between passes. The windowed
/// hold never sees the cycle (each pass is at a new digest); the per-head
/// count does, and trips at the limit however the labels flipped.
#[test]
fn the_incident_shape_trips_at_the_limit_despite_the_label_flips() {
    // Judge: no verdict while CI settles (digest A). The verdict then flips
    // the label to changes-requested; Doctor: nothing to repair. Back to
    // review (digest A again); Judge: no verdict once more.
    let cycle = [
        judge(HEAD, "review-requested", 0),
        (t(1), doc(HEAD, "changes-requested")),
        judge(HEAD, "review-requested", 2),
    ];
    let mut seen = Vec::new();
    for (when, record) in &cycle {
        seen.push((*when, record.clone()));
        let passes = no_change_passes(&seen, HEAD).len();
        let trips = reaches_hold(passes, 0, DEFAULT_NO_CHANGE_PASSES);
        assert_eq!(trips, passes >= DEFAULT_NO_CHANGE_PASSES, "{passes} passes");
        // The windowed hold the old backstop ran: at most one record per
        // digest here, so it only ever held an hour and re-served the PR.
        let held = hold_until(&seen, HEAD, &record.labels, *when);
        assert_eq!(held.is_some(), record.role == PassRole::Judge, "{record:?}");
    }
    assert_eq!(
        no_change_passes(&cycle, HEAD).len(),
        DEFAULT_NO_CHANGE_PASSES,
        "the count spans both roles and every digest"
    );
    // A new head starts the count over.
    assert!(no_change_passes(&cycle, OTHER).is_empty());
    assert!(!reaches_hold(
        no_change_passes(&cycle, OTHER).len(),
        1,
        DEFAULT_NO_CHANGE_PASSES
    ));
}

/// A gate-refused pass, a pass at another head, and an unknown role's marker
/// never count; a reaped pass does.
#[test]
fn only_real_no_change_passes_at_the_head_count() {
    let records = [
        judge(HEAD, "review-requested", 0),
        (t(1), refused(HEAD, "review-requested", "stale-read")),
        judge(OTHER, "review-requested", 2),
        (
            t(3),
            NoVerdict {
                reaped: Some("timeout".into()),
                ..rec(HEAD, "review-requested")
            },
        ),
    ];
    let passes = no_change_passes(&records, HEAD);
    assert_eq!(passes.len(), 2, "the refused one and the other head's drop");
    assert_eq!(passes[0].0, t(0), "oldest first");
    let pass = Pass::of(passes[1].0, &passes[1].1);
    assert_eq!(pass.outcome, "no verdict (reaped=timeout)");
    assert_eq!(pass.role, PassRole::Judge);
    assert_eq!(Pass::of(t(0), &doc(HEAD, "changes-requested")).outcome, "no change");
    // One more pass at the head is the third: that release trips.
    assert!(!reaches_hold(2, 0, DEFAULT_NO_CHANGE_PASSES));
    assert!(reaches_hold(2, 1, DEFAULT_NO_CHANGE_PASSES));
    // A limit of 0 never trips (a misconfigured value is read as the default).
    assert!(!reaches_hold(9, 1, 0));
}

/// The windowed hold is unchanged by a Doctor's record beside it: it neither
/// holds nor resets the Judge count.
#[test]
fn the_windowed_hold_ignores_doctor_records() {
    let one = [judge(HEAD, "review-requested", 0)];
    let with_doctor = [one[0].clone(), (t(0), doc(HEAD, "review-requested"))];
    let held = |records: &[(DateTime<Utc>, NoVerdict)]| {
        hold_until(records, HEAD, "review-requested", t(0))
    };
    assert_eq!(held(&one), Some(t(1)));
    assert_eq!(held(&with_doctor), Some(t(1)), "one Judge record still holds an hour");
}

/// A Doctor's record is written for any pass that did not park the PR: the
/// head comparison (the caller's) is what proves no fix was pushed, since a
/// Doctor with nothing to repair may hand the PR straight back to review.
#[test]
fn a_doctor_no_change_pass_is_an_open_unparked_pr_at_the_same_head() {
    assert!(doctor_ended_without_change(true, &["loom:changes-requested", "loom:treating"]));
    assert!(doctor_ended_without_change(
        true,
        &["loom:changes-requested", "loom:ci-failure"]
    ));
    // Handed back to review, or approved meanwhile, at the same head: the
    // pass itself still changed nothing.
    assert!(doctor_ended_without_change(true, &["loom:review-requested"]));
    assert!(doctor_ended_without_change(true, &["loom:pr"]));
    assert!(!doctor_ended_without_change(true, &["loom:changes-requested", "loom:blocked"]));
    assert!(!doctor_ended_without_change(false, &["loom:changes-requested"]));
    let fields = doctor_reaped_fields(HEAD, &["loom:changes-requested"], "timeout");
    assert_eq!(
        fields,
        format!(" head={HEAD} verdict=none labels=changes-requested reaped=timeout")
    );
}

fn hold_at(ci: &str, released: Option<&str>) -> Hold {
    Hold {
        head: HEAD.into(),
        ci: ci.into(),
        count: 3,
        role: PassRole::Doctor,
        label_applied: true,
        released: released.map(str::to_string),
    }
}

#[test]
fn a_legacy_hold_without_evidence_of_release_keeps_the_cooldown() {
    let mut hold = hold_at("p0:", None);
    hold.label_applied = false;
    let labels = ["loom:review-requested"];
    let mut comments = vec![
        serde_json::json!({"id":1, "body":marker(HEAD, &labels), "updated_at": t(0).to_rfc3339()}),
        serde_json::json!({"id":2, "body":hold_marker(&hold), "updated_at": t(0).to_rfc3339()}),
    ];
    assert_eq!(hold_from_comments(&comments, HEAD, &labels, t(0)), Some(t(1)));
    hold.released = Some(released::CI_CHANGED.into());
    comments[1]["body"] = serde_json::Value::from(hold_marker(&hold));
    assert_eq!(hold_from_comments(&comments, HEAD, &labels, t(0)), None);
}

#[test]
fn the_hold_record_round_trips_and_releases_exactly_once() {
    // The hold comment opens with the operator's reason line; the record
    // stands on its own line below, and only a line that opens with the
    // prefix is one.
    let record_line = hold_marker(&hold_at("p1:abc", None));
    let body = format!("Operator reason: decision — …\n\n{record_line}\nOperator prose stays.");
    assert_eq!(
        parse_hold(&body),
        Some(hold_at("p1:abc", None)),
        "the head is lower-cased like a record's"
    );
    let released = release_hold(&body, released::NEW_HEAD).unwrap();
    assert_eq!(
        released,
        format!(
            "Operator reason: decision — …\n\n{}\nOperator prose stays.",
            hold_marker(&hold_at("p1:abc", Some(released::NEW_HEAD)))
        )
    );
    assert_eq!(parse_hold(&released), Some(hold_at("p1:abc", Some(released::NEW_HEAD))));
    // A trailing newline survives the rewrite.
    let one_line = hold_marker(&hold_at("p0:", None));
    assert_eq!(
        release_hold(&format!("{one_line}\n"), released::CI_CHANGED).unwrap(),
        format!("{}\n", hold_marker(&hold_at("p0:", Some(released::CI_CHANGED))))
    );
    // Already released: never rewritten again; not a hold: nothing.
    assert_eq!(release_hold(&released, released::CI_CHANGED), None);
    assert_eq!(release_hold("prose", released::NEW_HEAD), None);
    assert_eq!(release_hold("", released::NEW_HEAD), None);
    // A quoted marker line is not a record.
    assert_eq!(parse_hold(&format!("> {record_line}\nreply")), None);
    assert_eq!(parse_hold(&marker(HEAD, &[])), None, "a release record is not a hold");
    assert_eq!(parse_hold(&format!("{HOLD_PREFIX}head=zz ci=x count=3 role=judge -->")), None);
    assert_eq!(
        parse_hold(&format!("{HOLD_PREFIX}head={HEAD} ci=x count=many role=judge -->")),
        None
    );
    assert_eq!(
        parse_hold(&format!("{HOLD_PREFIX}head={HEAD} ci=x count=3 role=curator -->")),
        None
    );
    // A head is lower-cased like a record's, so it matches the PR's.
    let upper = Hold {
        head: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".into(),
        ..hold_at("p0:", None)
    };
    assert_eq!(
        parse_hold(&hold_marker(&upper)).unwrap().head,
        "abcdef0123456789abcdef0123456789abcdef01"
    );
}

/// Released by a new head, or by a CI state change (one more look); never by
/// time, and never on an unreadable CI.
#[test]
fn a_hold_releases_on_a_new_head_or_a_ci_change_only() {
    let h = hold_at("p1:abc", None);
    assert_eq!(hold_release(&h, HEAD, Some("p1:abc")), None, "nothing changed");
    assert_eq!(hold_release(&h, HEAD, None), None, "CI unreadable now");
    assert_eq!(hold_release(&h, OTHER, None), Some(HoldRelease::NewHead));
    assert_eq!(hold_release(&h, OTHER, Some("p1:abc")), Some(HoldRelease::NewHead));
    // Pending concluded, or a different failing set: one more look.
    assert_eq!(hold_release(&h, HEAD, Some("p0:abc")), Some(HoldRelease::CiChanged));
    assert_eq!(hold_release(&h, HEAD, Some("p1:ffff")), Some(HoldRelease::CiChanged));
    assert_eq!(HoldRelease::CiChanged.token(), released::CI_CHANGED);
    assert_eq!(HoldRelease::NewHead.token(), released::NEW_HEAD);
    // CI unreadable at the trip: a new head only.
    let unreadable = hold_at(CI_UNREADABLE, None);
    assert_eq!(hold_release(&unreadable, HEAD, Some("p0:abc")), None);
    assert_eq!(hold_release(&unreadable, OTHER, None), Some(HoldRelease::NewHead));
    // A released hold binds nothing.
    assert_eq!(hold_release(&hold_at("p1:abc", Some(released::NEW_HEAD)), OTHER, None), None);
}

/// The fingerprint moves when CI concludes or the failing set changes, and
/// not when a successful run is added or a failed one re-fails.
#[test]
fn head_ci_fingerprints_the_pending_flag_and_the_failing_set() {
    let run = |name: &str, status: &str, conclusion: Option<&str>| {
        serde_json::json!({"name": name, "status": status, "conclusion": conclusion,
            "completed_at": conclusion.map(|_| "2026-11-29T10:00:00Z")})
    };
    let page = |runs: Vec<serde_json::Value>| serde_json::json!({"total_count": runs.len(), "check_runs": runs});
    let read = |runs: Vec<serde_json::Value>| {
        head_ci(HEAD, |kind, path| {
            assert!(path.starts_with("commits/"), "{path}");
            if kind == CiRead::CommitStatus {
                return Some(serde_json::json!({"state": "pending", "statuses": []}));
            }
            Some(page(runs.clone()))
        })
    };
    let pending = read(vec![run("dag and board", "in_progress", None)]).unwrap();
    assert!(pending.pending);
    assert!(pending.failing.is_empty());
    assert!(pending.fingerprint.starts_with("p1:") && pending.fingerprint.len() == 3 + 16);
    // The batch hits its time cap: concluded, cancelled = red.
    let red = read(vec![run("dag and board", "completed", Some("cancelled"))]).unwrap();
    assert!(!red.pending);
    assert_eq!(red.failing, vec!["dag and board=cancelled".to_string()]);
    assert!(red.fingerprint.starts_with("p0:"));
    assert_ne!(red.fingerprint, pending.fingerprint);
    // A passing run beside it changes nothing; a re-failure neither.
    let with_green = read(vec![
        run("dag and board", "completed", Some("cancelled")),
        run("lint", "completed", Some("success")),
    ])
    .unwrap();
    assert_eq!(with_green.fingerprint, red.fingerprint);
    assert_eq!(
        red.describe(),
        "CI concluded at this head; failing (1): `dag and board=cancelled`"
    );
    // A different failing set does.
    let other = read(vec![run("nodes", "completed", Some("failure"))]).unwrap();
    assert_ne!(other.fingerprint, red.fingerprint);
    assert_eq!(other.fingerprint.len(), "p0:".len() + 16);
    // Skipped and neutral pass; a legacy failure counts; the unreadable first
    // page is no answer.
    let skipped = read(vec![run("lint", "completed", Some("skipped"))]).unwrap();
    assert!(skipped.failing.is_empty() && !skipped.pending);
    let with_status = head_ci(HEAD, |kind, _| {
        if kind == CiRead::CommitStatus {
            Some(serde_json::json!({"state": "failure", "statuses": [
                {"state": "failure", "context": "ci/legacy"},
            ]}))
        } else {
            Some(page(vec![run("lint", "completed", Some("success"))]))
        }
    })
    .unwrap();
    assert_eq!(with_status.failing, vec!["status:ci/legacy=failure".to_string()]);
    assert!(head_ci(HEAD, |_, _| None).is_none());
}

#[test]
fn the_hold_comment_opens_with_the_reason_then_the_record_then_the_evidence() {
    let h = Hold {
        head: HEAD.into(),
        ci: "p0:abc".into(),
        count: 3,
        role: PassRole::Judge,
        label_applied: true,
        released: None,
    };
    let passes = [
        Pass::of(t(0), &rec(HEAD, "review-requested")),
        Pass::of(t(1), &doc(HEAD, "changes-requested")),
        Pass {
            role: PassRole::Judge,
            outcome: "no verdict (reaped=timeout)".into(),
            at: t(2),
            second_review: false,
        },
    ];
    let ci = HeadCi {
        fingerprint: "p0:abc".into(),
        pending: false,
        failing: vec!["dag and board=failure".into()],
    };
    let text = hold_comment(&h, &passes, Some(&ci), DEFAULT_NO_CHANGE_PASSES);
    let mut lines = text.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("Operator reason: decision — 3 review passes at head"),
        "{text}"
    );
    assert_eq!(lines.next(), Some(""));
    assert_eq!(lines.next(), Some(hold_marker(&h).as_str()), "the record is the third line");
    assert!(text.contains("| 2 | doctor | no change | "), "{text}");
    assert!(text.contains("| 3 | judge | no verdict (reaped=timeout) | "), "{text}");
    assert!(text.contains("failing (1): `dag and board=failure`"), "{text}");
    assert!(text.contains("1. **Fix the cause, then remove `loom:operator`.**"), "{text}");
    assert!(text.contains("3. **Remove `loom:operator` for one more look.**"), "{text}");
    assert!(text.contains("(default 3; currently 3)"), "{text}");
    // CI unreadable at the trip: the comment says so rather than inventing.
    let blind = hold_comment(&h, &passes, None, 2);
    assert!(blind.contains("CI at this head could not be read"), "{blind}");
    assert!(blind.contains("(default 3; currently 2)"), "{blind}");
}

/// #16721: a required context with no check run and no status on the head
/// is pending the way `forge wait-checks` reads it, stamped with when CI
/// began there: young inside the window, stuck past it. A head with no CI
/// rows, a required set that is all present, and the authorization context
/// keep the old answer.
#[test]
fn a_required_context_that_never_registered_is_pending_from_when_ci_began() {
    let page = |name: &str, at: i64| {
        serde_json::json!({"total_count": 1, "check_runs": [
            {"name": name, "status": "completed", "conclusion": "success",
             "started_at": t(at).to_rfc3339()}]})
    };
    let statuses = serde_json::json!({"state": "pending", "statuses": []});
    let state = |checks: Value, required: &[&str], now: i64| {
        let required: Vec<String> = required.iter().map(|s| (*s).to_string()).collect();
        ci_state_required(HEAD, t(now), &required, |kind, _| match kind {
            CiRead::CheckRuns => Some(checks.clone()),
            CiRead::CommitStatus => Some(statuses.clone()),
        })
    };
    // sky130-ble-baseband PR #301: only CodeQL ran; `sim` never registered.
    assert_eq!(state(page("CodeQL", 0), &["sim"], 1), CiState::Young);
    assert_eq!(state(page("CodeQL", 0), &["sim"], PENDING_EXEMPT_HOURS), CiState::Stuck);
    // Present, or nothing required: concluded CI is settled as before.
    assert_eq!(state(page("sim", 0), &["sim"], 1), CiState::Settled);
    assert_eq!(state(page("CodeQL", 0), &[], 1), CiState::Settled);
    // The authorization context is an output of approval, never awaited.
    let auth = crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
    assert_eq!(state(page("CodeQL", 0), &[auth], 1), CiState::Settled);
    // No CI rows at all: nothing registered yet is not a missing context.
    let empty = serde_json::json!({"total_count": 0, "check_runs": []});
    assert_eq!(state(empty, &["sim"], 1), CiState::Settled);
    // A legacy status carries the context too.
    let by_status = serde_json::json!({"state": "success", "statuses": [
        {"context": "sim", "state": "success", "created_at": t(0).to_rfc3339()}]});
    let s = ci_state_required(HEAD, t(1), &["sim".to_string()], |kind, _| match kind {
        CiRead::CheckRuns => Some(page("CodeQL", 0)),
        CiRead::CommitStatus => Some(by_status.clone()),
    });
    assert_eq!(s, CiState::Settled);
    // `ci_state` reads no required set at all.
    let plain = ci_state(HEAD, t(1), |kind, _| match kind {
        CiRead::CheckRuns => Some(page("CodeQL", 0)),
        CiRead::CommitStatus => Some(statuses.clone()),
    });
    assert_eq!(plain, CiState::Settled);
}

/// #17037: only a head whose every row is settled and green or cancelled, with
/// a cancellation nothing replaced, reads as held by unreplaced cancellations.
#[test]
fn only_unreplaced_cancellations_hold_a_settled_head() {
    use serde_json::json;
    let url = |run: u64| format!("https://github.com/o/r/actions/runs/{run}/job/1");
    let run = |name: &str, status: &str, conclusion: Option<&str>, run_id: u64| json!({"name": name, "status": status, "conclusion": conclusion, "details_url": url(run_id)});
    let page = |rows: Vec<Value>| json!({"total_count": rows.len(), "check_runs": rows});
    let no_status = json!({"state": "pending", "statuses": [], "total_count": 0});
    let one = |row: Value| cancelled_only(&[page(vec![row])], Some(&no_status));
    let design = "design netlist checks";
    let held = || {
        Some(vec![Cancelled {
            name: design.into(),
            run_id: Some("744".into()),
        }])
    };
    // gf180-antifuse#744: the job ended `cancelled`, and nothing replaced it.
    assert_eq!(one(run(design, "completed", Some("cancelled"), 744)), held());
    // Nothing read, an empty page, or all green: no claim either way.
    assert_eq!(cancelled_only(&[], Some(&no_status)), None);
    assert_eq!(one(run(design, "completed", Some("success"), 744)), None);
    // A passing row of the same name replaced it; other green rows do not.
    let replaced = page(vec![
        run(design, "completed", Some("cancelled"), 744),
        run(design, "completed", Some("success"), 745),
    ]);
    assert_eq!(cancelled_only(&[replaced], Some(&no_status)), None);
    for conclusion in ["success", "neutral", "skipped"] {
        let beside = page(vec![
            run(design, "completed", Some("cancelled"), 744),
            run("lint", "completed", Some(conclusion), 745),
        ]);
        assert_eq!(cancelled_only(&[beside], Some(&no_status)), held(), "{conclusion}");
    }
    // A replacement still queued or running is the pending-CI handback.
    for status in ["queued", "in_progress", "waiting"] {
        let running = page(vec![
            run(design, "completed", Some("cancelled"), 744),
            run(design, status, None, 745),
        ]);
        assert_eq!(cancelled_only(&[running], Some(&no_status)), None, "{status}");
        assert_eq!(one(run(design, status, None, 744)), None, "{status}");
    }
    // A failure about the commit is the red path, `timed_out` included.
    for conclusion in ["failure", "timed_out", "action_required", "startup_failure"] {
        assert_eq!(one(run(design, "completed", Some(conclusion), 744)), None, "{conclusion}");
    }
    // A page short of the forge's `total_count` could hide any of those.
    let short =
        json!({"total_count": 2, "check_runs": [run(design, "completed", Some("cancelled"), 744)]});
    assert_eq!(cancelled_only(&[short], Some(&no_status)), None);
    // A legacy status pending or failing is not settled either; an unreadable
    // one contributes nothing, and a truncated listing is no answer.
    let rows = [page(vec![run(design, "completed", Some("cancelled"), 744)])];
    let legacy = |state: &str, total: u64| json!({"total_count": total, "statuses": [{"context": "ci/ci", "state": state}]});
    assert_eq!(cancelled_only(&rows, Some(&legacy("pending", 1))), None);
    assert_eq!(cancelled_only(&rows, Some(&legacy("error", 1))), None);
    assert_eq!(cancelled_only(&rows, Some(&legacy("success", 2))), None, "truncated");
    assert_eq!(cancelled_only(&rows, Some(&legacy("success", 1))), held());
    assert_eq!(cancelled_only(&rows, None), held());
    // Sorted and de-duplicated; a check no run can address carries no run id.
    let mut bare = run("lint", "completed", Some("cancelled"), 0);
    bare.as_object_mut().unwrap().remove("details_url");
    let two = page(vec![
        bare,
        run(design, "completed", Some("cancelled"), 744),
        run(design, "completed", Some("cancelled"), 744),
    ]);
    assert_eq!(
        cancelled_only(&[two], None),
        Some(vec![
            Cancelled {
                name: design.into(),
                run_id: Some("744".into())
            },
            Cancelled {
                name: "lint".into(),
                run_id: None
            },
        ])
    );
}

/// #17037: the rerun record names its head, and only a trusted comment's own
/// first line is the record.
#[test]
fn the_rerun_record_names_its_head_and_only_that_head() {
    let line = rerun_record(HEAD, &["744".to_string(), "745".to_string()]);
    assert_eq!(line, format!("<!-- loom:judge-ci-rerun sha={HEAD} runs=744,745 -->"));
    assert_eq!(
        rerun_record(HEAD, &[]),
        format!("<!-- loom:judge-ci-rerun sha={HEAD} runs=- -->")
    );
    let note = format!("{line}\n**Judge: CI re-run requested.**\n");
    assert!(rerun_requested(&note, HEAD));
    assert!(rerun_requested(&note, &HEAD.to_ascii_uppercase()));
    assert!(!rerun_requested(&note, OTHER), "another head has its own allowance");
    // A quote is prose, and only the first line is the record.
    assert!(!rerun_requested(&format!("see {line}"), HEAD));
    assert!(!rerun_requested(&format!("a note\n{line}"), HEAD));
    assert!(!rerun_requested("", HEAD));
}

/// #17488: the independent second review of a protected hold is the one Judge
/// pass the ordinary rule never saw — its PR is approved and held, not
/// asking for review — so it has a shape of its own and a record of its own.
#[test]
fn a_held_approval_is_the_second_review_pending_shape() {
    use crate::verdict_gate::independent::approved_hold_labels;
    let held = ["loom:blocked", "loom:pr"];
    assert!(second_review_pending(
        true,
        &held.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    ));
    // A claim label changes nothing; the first review of a held PR is not it.
    let claiming = ["loom:blocked", "loom:pr", "loom:reviewing"];
    assert!(second_review_pending(
        true,
        &claiming.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    ));
    for labels in [
        vec!["loom:review-requested", "loom:blocked"],
        vec!["loom:pr"],
        vec!["loom:pr", "loom:blocked", "loom:review-requested"],
        vec!["loom:pr", "loom:blocked", "loom:changes-requested"],
        vec!["loom:pr", "loom:blocked", "loom:sequenced"],
        vec!["loom:pr", "loom:blocked", "loom:operator"],
    ] {
        let labels: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
        assert!(!second_review_pending(true, &labels), "{labels:?}");
    }
    assert!(!second_review_pending(
        false,
        &held.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    ));
    // One shape with the dispatcher's own predicate, so they cannot disagree.
    for labels in [held.as_slice(), claiming.as_slice()] {
        let labels: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
        assert_eq!(second_review_pending(true, &labels), approved_hold_labels(&labels));
    }
}

/// #17488: a second review's record is an ordinary no-verdict record with
/// `review=second` added, on release and on reap alike, and a gate-refused
/// one keeps its short cool-down. It parses, and both holds count it.
#[test]
fn a_second_review_record_round_trips_and_counts() {
    let labels = ["loom:blocked", "loom:pr"];
    let wanted = second(HEAD, "blocked,pr");
    let body = format!(
        "{RELEASED_JUDGE_PREFIX}host=h sweep=step-judge-7-2 step=judge runtime=codex{} -->\nprose",
        second_review_fields(HEAD, &labels)
    );
    assert_eq!(parse(&body), Some(wanted.clone()));
    assert_eq!(
        body,
        format!(
            "{RELEASED_JUDGE_PREFIX}host=h sweep=step-judge-7-2 step=judge runtime=codex \
             head={HEAD} verdict=none labels=blocked,pr review=second -->\nprose"
        )
    );
    let reaped = format!(
        "{RELEASED_JUDGE_PREFIX}host=h sweep=s{} -->",
        second_review_reaped_fields(HEAD, &labels, "timed out")
    );
    assert_eq!(
        parse(&reaped),
        Some(NoVerdict {
            reaped: Some("timedout".into()),
            ..wanted.clone()
        })
    );
    let refused = second(HEAD, "blocked,pr");
    let gate = format!(
        "{RELEASED_JUDGE_PREFIX}host=h sweep=s{} -->",
        second_review_refused_fields(HEAD, &labels, "stale-read")
    );
    assert_eq!(
        parse(&gate),
        Some(NoVerdict {
            refused: Some("stale-read".into()),
            ..refused
        })
    );
    // A token but `verdict=none` is what makes a record: the unattempted
    // reap's bare reason is no record, and `backstop-clear` leaves it alone.
    let bare = format!(
        "{RELEASED_JUDGE_PREFIX}host=h sweep=s{} -->",
        unattempted_fields("probe_failed")
    );
    assert_eq!(bare, format!("{RELEASED_JUDGE_PREFIX}host=h sweep=s reaped=probefailed -->"));
    assert_eq!(parse(&bare), None);
    assert_eq!(clear_record(&bare), None);
    assert_eq!(unattempted_fields("seat busy!"), " reaped=seatbusy");
    // An ordinary record never reads as a second review's.
    assert_eq!(parse(&marker(HEAD, &labels)), Some(rec(HEAD, "blocked,pr")));
    assert_eq!(parse(&marker(HEAD, &labels)).map(|r| r.review), Some(Review::First));

    // The windowed hold: one miss an hour, at the held shape's digest only.
    let comment = |at: &str, fields: &str| {
        serde_json::json!({
            "body": format!("{RELEASED_JUDGE_PREFIX}host=h sweep=s{fields} -->\nprose"),
            "updated_at": at,
        })
    };
    let one = [comment(
        "2026-10-13T00:00:00Z",
        &second_review_fields(HEAD, &labels),
    )];
    assert_eq!(hold_from_comments(&one, HEAD, &labels, t(0)), Some(t(1)));
    assert_eq!(hold_from_comments(&one, OTHER, &labels, t(0)), None, "a new head releases it");
    let review_requested = ["loom:review-requested", "loom:blocked"];
    assert_eq!(hold_from_comments(&one, HEAD, &review_requested, t(0)), None);
    // The per-head bound counts it with any other pass at the head.
    let records = [
        (t(0), second(HEAD, "blocked,pr")),
        (t(1), rec(HEAD, "review-requested")),
        (t(2), second(HEAD, "blocked,pr")),
    ];
    assert_eq!(no_change_passes(&records, HEAD).len(), 3);
    let gate_records = [(
        t(0),
        NoVerdict {
            refused: Some("x".into()),
            ..second(HEAD, "blocked,pr")
        },
    )];
    assert!(no_change_passes(&gate_records, HEAD).is_empty());
    // The hold's evidence names the stalled lane.
    let passes = [
        Pass::of(t(0), &records[0].1),
        Pass::of(t(1), &records[1].1),
        Pass::of(t(2), &records[2].1),
    ];
    assert_eq!(passes[0].outcome, "no verdict (independent second review)");
    assert!(!passes[1].second_review);
    let h = Hold {
        head: HEAD.into(),
        ci: "p0:abc".into(),
        count: 3,
        role: PassRole::Judge,
        label_applied: true,
        released: None,
    };
    let text = hold_comment(&h, &passes, None, DEFAULT_NO_CHANGE_PASSES);
    assert!(
        text.contains("| 1 | judge | no verdict (independent second review) | "),
        "{text}"
    );
    assert!(text.contains("**Independent second review stalled (#16709).**"), "{text}");
    assert!(text.contains("needs another's before it can merge"), "{text}");
    assert!(!hold_comment(&h, &[Pass::of(t(0), &records[1].1)], None, 3).contains("second review"));
}
