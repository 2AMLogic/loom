#![allow(clippy::unwrap_used)]

use super::*;

fn full() -> InputFingerprint {
    InputFingerprint {
        head: Some("abc123".into()),
        blockers: None,
        base: Some("def456".into()),
        labels: Some(labels_field(["loom:review-requested"])),
        checks: Some("p0:0123456789abcdef".into()),
        trusted: Some(trusted_inputs(
            &trusted_field([("c1", "LGTM")]),
            &reviews_field([("r9", "APPROVED")]),
            Some("auth"),
        )),
        ci: CiSeen::default(),
        released_hold: false,
        hold_observation: None,
        sequenced: false,
    }
}

#[test]
fn label_order_and_duplicates_do_not_matter() {
    assert_eq!(
        labels_field(["loom:pr", "loom:important", "loom:pr"]),
        labels_field(["loom:important", "loom:pr"]),
    );
}

#[test]
fn a_retired_label_reads_as_its_replacement() {
    // `loom:operator-priority` was retired in favour of `loom:important`.
    assert_eq!(
        labels_field(["loom:pr", "loom:operator-priority"]),
        labels_field(["loom:pr", "loom:important"]),
    );
}

#[test]
fn claim_labels_are_bookkeeping_and_ignored() {
    for claim in ["loom:reviewing", "loom:treating", "loom:evaluating"] {
        assert!(is_bookkeeping_label(claim), "{claim}");
        assert_eq!(
            labels_field(["loom:review-requested", claim]),
            labels_field(["loom:review-requested"]),
            "{claim}"
        );
    }
    assert!(!is_bookkeeping_label("loom:pr"));
    assert_ne!(labels_field(["loom:pr"]), labels_field(["loom:changes-requested"]));
}

#[test]
fn lease_and_claim_activity_comments_are_ignored() {
    let base = trusted_field([("c1", "Please fix the test")]);
    for marker in BOOKKEEPING_MARKERS {
        let body = format!("{marker} host=h sweep=s -->\nlease");
        assert_eq!(
            trusted_field([("c1", "Please fix the test"), ("c9", body.as_str())]),
            base,
            "{marker}"
        );
    }
    // A new trusted review at the same head is a change.
    assert_ne!(trusted_field([("c1", "Please fix the test"), ("r2", "Approved")]), base);
    // Order does not matter.
    assert_eq!(
        trusted_field([("r2", "x"), ("c1", "y")]),
        trusted_field([("c1", "y"), ("r2", "x")]),
    );
}

#[test]
fn observed_empty_differs_from_unavailable() {
    let empty_labels = labels_field(std::iter::empty());
    let empty_trusted = trusted_field(std::iter::empty());
    assert!(!empty_labels.is_empty() && !empty_trusted.is_empty());
    assert_ne!(empty_labels, labels_field(["loom:pr"]));

    let observed_empty = InputFingerprint {
        labels: Some(empty_labels),
        trusted: Some(trusted_inputs(&empty_trusted, &reviews_field([]), None)),
        ..full()
    };
    assert!(observed_empty.is_complete_for("judge"));
    assert_eq!(observed_empty.compare(&observed_empty, "judge"), Comparison::Equal);

    let unavailable = InputFingerprint {
        labels: None,
        ..observed_empty.clone()
    };
    assert!(!unavailable.is_complete_for("judge"));
    assert_eq!(unavailable.compare(&unavailable, "judge"), Comparison::Incomparable);
    assert_eq!(observed_empty.compare(&unavailable, "judge"), Comparison::Incomparable);
}

#[test]
fn equality_needs_every_used_field_on_both_sides() {
    let a = full();
    for kind in SCOPED_KINDS {
        assert_eq!(a.compare(&a.clone(), kind), Comparison::Equal, "{kind}");
    }
    for strip in 0..5 {
        let mut b = full();
        match strip {
            0 => b.head = None,
            1 => b.labels = None,
            2 => b.checks = None,
            3 => b.trusted = None,
            _ => b.base = None,
        }
        assert_eq!(b.compare(&a, "champion_merge"), Comparison::Incomparable, "{strip}");
        assert_eq!(a.compare(&b, "champion_merge"), Comparison::Incomparable, "{strip}");
    }
    // A two-component value from a worker that did not read the hold's
    // standing authorization cannot establish equality for a re-evaluation.
    let without_auth = InputFingerprint {
        trusted: Some(trusted_inputs("t0:x", "r0:x", None)),
        ..full()
    };
    assert!(without_auth.is_complete_for("judge"));
    assert!(!without_auth.is_complete_for("champion_hold_reevaluate"));
    // An empty SHA is a malformed read.
    let blank = InputFingerprint {
        head: Some(String::new()),
        ..full()
    };
    assert_eq!(blank.compare(&blank, "judge"), Comparison::Incomparable);
}

#[test]
fn each_input_changes_the_comparison_on_its_own() {
    let a = full();
    let new_review = InputFingerprint {
        trusted: Some(trusted_inputs(
            &trusted_field([("c1", "LGTM"), ("c7", "Approved")]),
            &reviews_field([("r9", "APPROVED")]),
            Some("auth"),
        )),
        ..full()
    };
    let ci_done = InputFingerprint {
        checks: Some("p1:0123456789abcdef".into()),
        ..full()
    };
    let new_head = InputFingerprint {
        head: Some("fff000".into()),
        ..full()
    };
    let relabelled = InputFingerprint {
        labels: Some(labels_field(["loom:pr"])),
        ..full()
    };
    let review_dismissed = InputFingerprint {
        trusted: Some(trusted_inputs(
            &trusted_field([("c1", "LGTM")]),
            &reviews_field([("r9", "DISMISSED")]),
            Some("auth"),
        )),
        ..full()
    };
    for b in [
        &new_review,
        &ci_done,
        &new_head,
        &relabelled,
        &review_dismissed,
    ] {
        for kind in SCOPED_KINDS {
            assert_eq!(a.compare(b, kind), Comparison::Changed, "{kind} {b:?}");
        }
    }
}

#[test]
fn the_base_sha_counts_for_the_ordinary_merge_and_the_doctor() {
    let a = full();
    let rebased = InputFingerprint {
        base: Some("new-base".into()),
        ..full()
    };
    assert_eq!(a.compare(&rebased, "champion_merge"), Comparison::Changed);
    // A Doctor no-op on an inherited-red base sees the fix land there.
    assert_eq!(a.compare(&rebased, "doctor"), Comparison::Changed);
    assert_eq!(a.compare(&rebased, "judge"), Comparison::Equal);
    // A Judge fingerprint need not carry a base at all; those two must.
    let no_base = InputFingerprint {
        base: None,
        ..full()
    };
    assert_eq!(no_base.compare(&a, "judge"), Comparison::Equal);
    assert_eq!(BASE_KINDS[..], ["doctor", "champion_merge"][..]);
    for kind in BASE_KINDS {
        assert!(needs_base(kind));
        assert_eq!(no_base.compare(&a, kind), Comparison::Incomparable, "{kind}");
        // The worker's cooldown and the forge rung hash what the captain
        // compares, so a new base moves them too.
        assert_ne!(a.revision(kind), rebased.revision(kind), "{kind}");
        assert_eq!(no_base.revision(kind), None, "{kind}");
    }
}

/// #17692: a merge to the base branch is not a release of a Champion hold.
/// Two observations of a held PR that differ only in the base they name
/// (one host read the new tip, another still has the old one cached, a third
/// read none) are one observation: equal for the captain, and one revision
/// for the forge rung and the worker's cached refusal.
#[test]
fn the_base_sha_is_no_input_of_a_hold_reevaluation() {
    let kind = "champion_hold_reevaluate";
    assert!(!needs_base(kind));
    let a = full();
    let rebased = InputFingerprint {
        base: Some("new-base".into()),
        ..full()
    };
    let no_base = InputFingerprint {
        base: None,
        ..full()
    };
    assert!(no_base.is_complete_for(kind));
    for other in [&rebased, &no_base] {
        assert_eq!(a.compare(other, kind), Comparison::Equal);
        assert_eq!(other.compare(&a, kind), Comparison::Equal);
        assert!(a.revision(kind).is_some());
        assert_eq!(a.revision(kind), other.revision(kind));
    }
    // The inputs a hold does turn on still move it, base or no base.
    let authorized = InputFingerprint {
        trusted: Some(trusted_inputs(
            &trusted_field([("c1", "LGTM")]),
            &reviews_field([("r9", "APPROVED")]),
            Some("auth-2"),
        )),
        ..no_base.clone()
    };
    let pushed = InputFingerprint {
        head: Some("fed987".into()),
        ..no_base.clone()
    };
    for changed in [&authorized, &pushed] {
        assert_eq!(a.compare(changed, kind), Comparison::Changed, "{changed:?}");
        assert_ne!(a.revision(kind), changed.revision(kind), "{changed:?}");
    }
}

#[test]
fn a_quoted_bookkeeping_marker_is_a_human_input() {
    // The dispatch's own record: a marker as markup, first line or later.
    assert!(is_bookkeeping_comment("<!-- loom:lease host=h sweep=s -->\nThis issue…"));
    assert!(is_bookkeeping_comment(
        "Evaluating. <!-- loom:claim-activity sweep=step-judge-1-2 -->"
    ));
    assert!(is_bookkeeping_comment(
        "lease body\n\n<!-- loom:lease-renewed at=2026-12-03T19:16:31Z -->"
    ));
    // A person quoting one, in a fence, a quote line or inline code, is not.
    for quoted in [
        "Why did this happen?\n```\n<!-- loom:lease host=h sweep=s -->\n```",
        "> <!-- loom:pr-lease-released role=judge host=h -->\nThis is stale.",
        "The `<!-- loom:standdown` marker is wrong here.",
    ] {
        assert!(!is_bookkeeping_comment(quoted), "{quoted}");
        assert_ne!(
            trusted_field([("c1", "x"), ("c2", quoted)]),
            trusted_field([("c1", "x")]),
            "{quoted}"
        );
    }
}

#[test]
fn an_edit_to_a_trusted_comment_is_a_change() {
    let one = |edited: &str| {
        serde_json::json!([
            {"id": 11, "body": "Ruling: keep A", "updated_at": edited},
            {"id": 12, "body": "<!-- loom:lease host=h -->", "updated_at": "2026-12-03T00:00:00Z"},
        ])
    };
    let before = trusted_from_comments(one("2026-12-03T10:00:00Z").as_array().unwrap()).unwrap();
    let same = trusted_from_comments(one("2026-12-03T10:00:00Z").as_array().unwrap()).unwrap();
    let edited = trusted_from_comments(one("2026-12-03T11:00:00Z").as_array().unwrap()).unwrap();
    assert_eq!(before, same);
    assert_ne!(before, edited);
    // A lease renewal (the bookkeeping comment's own edit) is not.
    let renewed = serde_json::json!([
        {"id": 11, "body": "Ruling: keep A", "updated_at": "2026-12-03T10:00:00Z"},
        {"id": 12, "body": "<!-- loom:lease host=h -->", "updated_at": "2026-12-03T12:00:00Z"},
    ]);
    assert_eq!(trusted_from_comments(renewed.as_array().unwrap()).unwrap(), before);
    // No comments is an observed value; a malformed one is unread.
    assert!(trusted_from_comments(&[]).is_some());
    assert_eq!(trusted_from_comments(&[serde_json::json!({"body": "no id"})]), None);
}

#[test]
fn the_checks_field_moves_with_state_staleness_and_reruns() {
    let base = checks_field("success", false, Some("2026-12-03T10:00:00Z"));
    assert_eq!(base, checks_field("SUCCESS", false, Some("2026-12-03T10:00:00Z")));
    assert_ne!(base, checks_field("failure", false, Some("2026-12-03T10:00:00Z")));
    assert_ne!(base, checks_field("success", false, Some("2026-12-03T11:00:00Z")));
    // Pending CI that went past the draw's window reads as a change.
    assert_ne!(
        checks_field("pending", true, Some("2026-12-03T10:00:00Z")),
        checks_field("pending", false, Some("2026-12-03T10:00:00Z"))
    );
}

#[test]
fn only_listed_no_progress_endings_carry_inputs() {
    assert!(release_carries_inputs("judge", "ci_wait", Some("ci_pending"), None));
    assert!(release_carries_inputs("judge", "noop", Some("already_judged"), None));
    assert!(release_carries_inputs("judge", "noop", Some("fallback-skip"), None));
    assert!(release_carries_inputs("doctor", "noop", Some("no_fix_needed"), None));
    assert!(release_carries_inputs("champion_hold_reevaluate", "noop", Some("held"), None));
    for (kind, outcome, reason) in [
        ("judge", "noop", None),
        ("judge", "noop", Some("gate_refused")),
        ("judge", "refused", Some("head_moved")),
        ("judge", "refused", Some("claimed")),
        ("judge", "failed", Some("unclassified")),
        ("judge", "verdict", Some("approved")),
        ("judge", "ci_wait", Some("already_judged")),
        ("doctor", "noop", Some("already_judged")),
        ("doctor", "refused", Some("no_fix_needed")),
        ("doctor", "failed", Some("handback_failed")),
        ("builder", "noop", Some("no_changes_needed")),
        ("champion_merge", "noop", Some("held")),
        ("champion_merge", "noop", Some("skipped")),
        ("champion_hold_reevaluate", "noop", Some("skipped")),
        ("champion_merge", "noop", Some("merged")),
        ("champion_hold_reevaluate", "refused", Some("head_moved")),
    ] {
        assert!(
            !release_carries_inputs(kind, outcome, reason, None),
            "{kind} {outcome} {reason:?}"
        );
    }
    // Every listed ending is a captain hold that stores inputs.
    for (kind, outcome, _) in INPUT_RELEASES {
        assert!(is_scoped(kind), "{kind}");
        assert!(
            outcome == crate::fleet_dispatch::table::CI_WAIT_OUTCOME
                || crate::fleet_dispatch::table::INPUT_HOLD_OUTCOMES.contains(&outcome),
            "{outcome}"
        );
    }
}

/// A Champion `requeued` names its gate beside the outcome word, and only a
/// wait that ends on an input the fingerprint reads sends inputs: a failed
/// read, a placement miss, a guard refusal or a wait on time does not
/// establish an unchanged PR (#16722).
#[test]
fn a_champion_wait_sends_inputs_only_at_a_gate_an_input_ends() {
    for kind in ["champion_merge", "champion_hold_reevaluate"] {
        for gate in INPUT_GATES {
            assert!(
                release_carries_inputs(kind, "ci_wait", Some("requeued"), Some(gate)),
                "{gate}"
            );
        }
        for gate in [
            "facts_unread",
            "janitor_rc3",
            "verdict_rc11",
            "mergeable_unknown",
            "pin_missing",
            "guard_refused",
            "broker_unavailable",
            "merge_rc3",
            "merge_rc5",
            "merge_rc7",
            "merge_rc8",
            "merge_rc1",
            "unspecified",
            "",
        ] {
            assert!(
                !release_carries_inputs(kind, "ci_wait", Some("requeued"), Some(gate)),
                "{gate}"
            );
            // The same gate never sends on a `skipped` stop.
            assert!(!release_carries_inputs(kind, "noop", Some("skipped"), Some(gate)));
        }
        assert!(!release_carries_inputs(kind, "ci_wait", Some("requeued"), None));
    }
    // A kind with no gate ignores the one a line named.
    assert!(!release_carries_inputs("judge", "noop", Some("held"), Some("merge_rc5")));
    assert!(!release_carries_inputs("doctor", "noop", Some("requeued"), Some("ci_pending")));
}

#[test]
fn formal_reviews_are_an_input_by_id_and_state() {
    let review = |id: u64, state: &str| serde_json::json!({"id": id, "state": state});
    let none = trusted_from_reviews(&[]).unwrap();
    assert!(none.starts_with("r0:"));
    let one = trusted_from_reviews(&[review(9, "APPROVED")]).unwrap();
    assert_ne!(one, none);
    // Order and the state's case do not matter.
    assert_eq!(
        trusted_from_reviews(&[review(9, "approved"), review(2, "CHANGES_REQUESTED")]).unwrap(),
        trusted_from_reviews(&[review(2, "changes_requested"), review(9, "APPROVED")]).unwrap()
    );
    // A new review, a dismissed one and a changed one each move the value.
    assert_ne!(
        trusted_from_reviews(&[review(9, "APPROVED"), review(2, "CHANGES_REQUESTED")]).unwrap(),
        one
    );
    assert_ne!(trusted_from_reviews(&[review(9, "DISMISSED")]).unwrap(), one);
    assert_ne!(trusted_from_reviews(&[review(9, "CHANGES_REQUESTED")]).unwrap(), one);
    // A record that cannot be read whole is unread, not empty.
    assert_eq!(trusted_from_reviews(&[serde_json::json!({"id": 9})]), None);
    assert_eq!(trusted_from_reviews(&[serde_json::json!({"state": "APPROVED"})]), None);
    assert_eq!(trusted_from_reviews(&[serde_json::json!({"id": 9, "state":" "})]), None);
    let unread = InputFingerprint {
        trusted: None,
        ..full()
    };
    assert!(!unread.is_complete_for("judge"));
    assert_eq!(unread.compare(&full(), "judge"), Comparison::Incomparable);
}

#[test]
fn an_out_of_scope_kind_is_never_compared() {
    let a = full();
    for kind in ["builder", "curator", "champion_triage", ""] {
        assert!(!is_scoped(kind));
        assert_eq!(a.compare(&a, kind), Comparison::Incomparable, "{kind}");
    }
}

#[test]
fn issue_steps_compare_labels_even_if_the_blocker_read_failed() {
    let unread = InputFingerprint {
        labels: Some(labels_field(["loom:curated"])),
        ..Default::default()
    };
    let complete = InputFingerprint {
        blockers: Some(7),
        ..unread.clone()
    };
    let changed = InputFingerprint {
        labels: Some(labels_field(["loom:curated", "loom:important"])),
        ..Default::default()
    };
    for kind in ["champion_promote", "champion_reevaluate"] {
        assert!(is_scoped(kind));
        assert_eq!(full().compare(&full(), kind), Comparison::Incomparable);
        assert_eq!(complete.compare(&unread, kind), Comparison::Incomparable);
        assert_eq!(complete.compare(&complete, kind), Comparison::Equal);
        assert_eq!(complete.compare(&changed, kind), Comparison::Changed);
    }
}

#[test]
fn absent_fields_round_trip_as_unavailable() {
    let v: InputFingerprint = serde_json::from_str(r#"{"head":"abc"}"#).unwrap();
    assert_eq!(v.head.as_deref(), Some("abc"));
    assert_eq!((v.labels, v.checks, v.trusted, v.base), (None, None, None, None));
    let s = serde_json::to_string(&InputFingerprint::default()).unwrap();
    assert_eq!(s, "{}");
    let back: InputFingerprint =
        serde_json::from_str(&serde_json::to_string(&full()).unwrap()).unwrap();
    assert_eq!(back, full());
}

/// A release that turns on CI names the state the claim must itself have
/// seen; every other listed ending has no such condition (#16722).
#[test]
fn an_ending_that_turns_on_ci_names_the_state_the_claim_must_have_seen() {
    assert_eq!(release_ci_requirement("judge", Some("ci_pending"), None), Some(CiSeen::Pending));
    assert_eq!(release_ci_requirement("judge", Some("ci-pending"), None), Some(CiSeen::Pending));
    assert_eq!(
        release_ci_requirement("doctor", Some("no_fix_needed"), None),
        Some(CiSeen::Green)
    );
    for kind in ["champion_merge", "champion_hold_reevaluate"] {
        assert_eq!(
            release_ci_requirement(kind, Some("requeued"), Some("ci_pending")),
            Some(CiSeen::Pending),
            "{kind}"
        );
        assert_eq!(release_ci_requirement(kind, Some("requeued"), None), None);
        assert_eq!(release_ci_requirement(kind, Some("held"), None), None);
    }
    for reason in ["already_judged", "fallback_skip"] {
        assert_eq!(release_ci_requirement("judge", Some(reason), None), None, "{reason}");
    }
    assert_eq!(release_ci_requirement("judge", None, None), None);
}

/// The claim's CI note is the worker's own: it does not travel, and two
/// fingerprints that differ only in it are the same value.
#[test]
fn the_ci_note_stays_on_the_worker() {
    for (state, seen) in [
        ("success", CiSeen::Green),
        (" SUCCESS ", CiSeen::Green),
        ("pending", CiSeen::Pending),
        ("failure", CiSeen::Other),
        ("none", CiSeen::Other),
        ("", CiSeen::Other),
    ] {
        assert_eq!(CiSeen::from_summary_state(state), seen, "{state:?}");
    }
    let noted = InputFingerprint {
        ci: CiSeen::Pending,
        ..full()
    };
    assert_eq!(noted, full());
    let wire = serde_json::to_value(&noted).unwrap();
    assert!(wire.get("ci").is_none(), "{wire}");
    let back: InputFingerprint = serde_json::from_value(wire).unwrap();
    assert_eq!(back.ci, CiSeen::Unknown);
    assert_eq!(noted.compare(&back, "champion_merge"), Comparison::Equal);
}

/// A formal review amended in place keeps its id, state and submission
/// time: its body is part of the value, so the amendment is a change.
#[test]
fn an_amended_review_body_is_a_change() {
    let review = |body: serde_json::Value| {
        trusted_from_reviews(&[serde_json::json!({
            "id": 91, "state": "CHANGES_REQUESTED", "body": body,
            "submitted_at": "2026-12-03T09:30:00Z",
        })])
        .unwrap()
    };
    let first = review("The retry loop never backs off.".into());
    assert_eq!(first, review("  The retry loop never backs off.\n".into()));
    assert_ne!(first, review("The lock is taken twice.".into()));
    // No body at all is a value of its own, the same as an empty one.
    assert_eq!(review(serde_json::Value::Null), review("".into()));
    assert_ne!(first, review("".into()));
    let with = |reviews: &str| InputFingerprint {
        trusted: Some(trusted_inputs(&trusted_field([("c1", "LGTM")]), reviews, None)),
        ..full()
    };
    assert_eq!(
        with(&first).compare(&with(&review("The lock is taken twice.".into())), "doctor"),
        Comparison::Changed
    );
}

/// #17697: which release of a hold an ordinary merge answers. Champion's
/// hold notices and the trusted comments that are not Champion's output tell
/// two releases at one head apart; the acknowledgement a run posts for a
/// release carries the same hold record but is no hold, so it does not.
#[test]
fn a_release_is_told_apart_by_the_thread_around_it() {
    use serde_json::json;
    let comment =
        |id: u64, body: &str| json!({"id": id, "body": body, "updated_at": "2026-12-03T13:40:00Z"});
    let hold = format!(
        "{}\n<!-- champion:hold-state head=abc123 -->\nHolding\n\n*Automated by Champion role*",
        crate::champion_hold::MERGE_RISK_HOLD_MARKER
    );
    let released = format!(
        "{}\n<!-- champion:hold-state head=abc123 -->\nReleased.\n\n*Automated by Champion role*",
        crate::champion_hold::CRITICAL_FILE_RELEASED_MARKER
    );
    let first = vec![comment(1, "Approved at this head."), comment(2, &hold)];
    let thread = release_thread(&first);
    assert_eq!(
        thread,
        release_thread(&[comment(2, &hold), comment(1, "Approved at this head.")])
    );
    assert_eq!(
        thread,
        release_thread(&[
            comment(2, &hold),
            comment(1, "Approved at this head."),
            comment(3, &released)
        ]),
        "the run's own acknowledgement of the release is not a new release"
    );
    assert_eq!(
        thread,
        release_thread(&[
            comment(1, "Approved at this head."),
            comment(2, &hold),
            comment(3, "<!-- loom:pr-lease-released role=champion host=h -->"),
        ]),
        "bookkeeping is not a release"
    );
    assert_ne!(
        thread,
        release_thread(&[first.as_slice(), &[comment(3, "clear the hold")]].concat()),
        "a release comment is a new release"
    );
    let second = format!(
        "{}\n<!-- champion:hold-state head=abc123 -->\nHolding again\n\n*Automated by Champion role*",
        crate::champion_hold::CRITICAL_FILE_HOLD_MARKER
    );
    assert_ne!(
        thread,
        release_thread(&[first.as_slice(), &[comment(3, &second)]].concat()),
        "a new hold notice is a new release"
    );
    // A comment that cannot be read whole proves nothing.
    assert_eq!(release_thread(&[json!({"id": 3})]), None);
}
