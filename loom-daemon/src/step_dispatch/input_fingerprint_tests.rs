#![allow(clippy::unwrap_used)]

use super::*;

fn full() -> InputFingerprint {
    InputFingerprint {
        head: Some("abc123".into()),
        base: Some("def456".into()),
        labels: Some(labels_field(["loom:review-requested"])),
        checks: Some("p0:0123456789abcdef".into()),
        trusted: Some(trusted_field([("c1", "LGTM")])),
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
        trusted: Some(empty_trusted),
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
        trusted: Some(trusted_field([("c1", "LGTM"), ("r7", "Approved")])),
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
    for b in [&new_review, &ci_done, &new_head, &relabelled] {
        for kind in SCOPED_KINDS {
            assert_eq!(a.compare(b, kind), Comparison::Changed, "{kind} {b:?}");
        }
    }
}

#[test]
fn the_base_sha_counts_for_merge_kinds_only() {
    let a = full();
    let rebased = InputFingerprint {
        base: Some("new-base".into()),
        ..full()
    };
    assert_eq!(a.compare(&rebased, "champion_merge"), Comparison::Changed);
    assert_eq!(a.compare(&rebased, "champion_hold_reevaluate"), Comparison::Changed);
    assert_eq!(a.compare(&rebased, "judge"), Comparison::Equal);
    assert_eq!(a.compare(&rebased, "doctor"), Comparison::Equal);
    // A Judge or Doctor fingerprint need not carry a base at all.
    let no_base = InputFingerprint {
        base: None,
        ..full()
    };
    assert_eq!(no_base.compare(&a, "judge"), Comparison::Equal);
    assert_eq!(no_base.compare(&a, "champion_merge"), Comparison::Incomparable);
}

#[test]
fn an_out_of_scope_kind_is_never_compared() {
    let a = full();
    for kind in [
        "builder",
        "curator",
        "champion_promote",
        "champion_triage",
        "",
    ] {
        assert_eq!(a.compare(&a, kind), Comparison::Incomparable, "{kind}");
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
