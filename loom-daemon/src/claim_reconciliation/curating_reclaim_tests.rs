//! Stale `loom:curating` reconciliation (#14816): the pure lease classifier
//! and decision, one case per keep shape the acceptance criteria name, plus
//! end-to-end runs against a fake `gh` for the write paths — including the
//! #14811 incident's exact label shapes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use chrono::{TimeZone, Timelike};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

use CuratingAction as A;
use CuratingKeepReason as K;

/// A UTC timestamp from `(days_ago, h, m, s)` — ages below are relative to
/// `NOW`, so tests never touch the wall clock.
fn at(days_ago: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 21 - days_ago, hour, min, sec)
        .unwrap()
}

fn now() -> DateTime<Utc> {
    at(0, 12, 0, 0)
}

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn row(id: u64, minutes_ago: i64, body: &str) -> RoleLeaseRow {
    RoleLeaseRow {
        id,
        updated_at: now() - chrono::Duration::minutes(minutes_ago),
        body: body.to_string(),
    }
}

const LEASE: &str = "<!-- loom:pr-lease role=curator host=h sweep=s1 -->\nholds";
const LEASE_PEER: &str = "<!-- loom:pr-lease role=curator host=p sweep=s2 -->\nholds";
const RELEASED: &str = "<!-- loom:pr-lease-released role=curator host=h sweep=s1 -->\ndone";
const YIELD: &str =
    "<!-- loom:pr-lease-yield role=curator host=h sweep=s1 earliest_host=b earliest_sweep=s0 -->";

fn row_at(id: u64, at: DateTime<Utc>, body: &str) -> RoleLeaseRow {
    RoleLeaseRow {
        id,
        updated_at: at,
        body: body.to_string(),
    }
}

fn labeled(at: DateTime<Utc>) -> ClaimLabelEvent {
    ClaimLabelEvent { labeled: true, at }
}

fn unlabeled(at: DateTime<Utc>) -> ClaimLabelEvent {
    ClaimLabelEvent { labeled: false, at }
}

/// A claim applied a week ago and never removed.
fn stale_history() -> Vec<ClaimLabelEvent> {
    vec![labeled(at(7, 0, 0, 0))]
}

// -----------------------------------------------------------------------
// classify_curator_lease
// -----------------------------------------------------------------------

#[test]
fn a_fresh_lease_is_live_whatever_its_host() {
    for body in [LEASE, LEASE_PEER] {
        let got = classify_curator_lease(&[row(1, 5, body)], at(7, 0, 0, 0), None, now(), 15.0);
        assert_eq!(got, CuratorLeaseEvidence::Live { age_minutes: 5.0 });
    }
}

#[test]
fn a_renewed_lease_outranks_an_older_released_record_of_the_same_identity() {
    // The #14811 shape after a re-claim: the old record was edited to
    // released, a newer live lease exists. Renewal (self or peer) wins.
    let rows = [row(1, 600, RELEASED), row(2, 3, LEASE)];
    let got = classify_curator_lease(&rows, at(7, 0, 0, 0), None, now(), 15.0);
    assert_eq!(got, CuratorLeaseEvidence::Live { age_minutes: 3.0 });
}

#[test]
fn a_released_record_names_the_release() {
    let got = classify_curator_lease(&[row(1, 600, RELEASED)], at(7, 0, 0, 0), None, now(), 15.0);
    assert_eq!(got, CuratorLeaseEvidence::Released { age_minutes: 600.0 });
}

#[test]
fn an_unrenewed_lease_is_expired() {
    let got = classify_curator_lease(&[row(1, 40, LEASE)], at(7, 0, 0, 0), None, now(), 15.0);
    assert_eq!(got, CuratorLeaseEvidence::Expired { age_minutes: 40.0 });
}

#[test]
fn a_later_yield_kills_the_lease_it_names() {
    let rows = [row(1, 5, LEASE), row(2, 4, YIELD)];
    let got = classify_curator_lease(&rows, at(7, 0, 0, 0), None, now(), 15.0);
    assert_eq!(got, CuratorLeaseEvidence::Yielded);
}

#[test]
fn other_roles_records_do_not_count() {
    let judge = "<!-- loom:pr-lease role=judge host=h sweep=s1 -->\nholds";
    let got = classify_curator_lease(&[row(1, 5, judge)], at(7, 0, 0, 0), None, now(), 15.0);
    assert_eq!(got, CuratorLeaseEvidence::Absent);
}

#[test]
fn an_ambiguous_event_order_cannot_authorize_removal() {
    let rows = [row(1, 5, RELEASED)];
    // A record in the label's own second: the forge's whole-second stamps
    // cannot say whether it precedes or follows the application.
    assert_eq!(
        classify_curator_lease(&rows, rows[0].updated_at, None, now(), 15.0),
        CuratorLeaseEvidence::ClaimBoundaryUnknown
    );
    let live = [row(2, 6, LEASE_PEER)];
    assert_eq!(
        classify_curator_lease(&live, rows[0].updated_at, None, now(), 15.0),
        CuratorLeaseEvidence::Live { age_minutes: 6.0 }
    );
}

#[test]
fn no_records_at_all_is_absent() {
    assert_eq!(
        classify_curator_lease(&[], at(7, 0, 0, 0), None, now(), 15.0),
        CuratorLeaseEvidence::Absent
    );
}

// -----------------------------------------------------------------------
// classify_curator_lease: the pre-label fallback (#16614)
// -----------------------------------------------------------------------

/// 2026-11-13T23:42:26Z, the gf180-pll#753 application, with its lease 27 s earlier.
fn incident() -> (Vec<RoleLeaseRow>, DateTime<Utc>) {
    let labeled_at = Utc.with_ymd_and_hms(2026, 11, 13, 23, 42, 26).unwrap();
    let rows = vec![row_at(
        6867759281,
        labeled_at - chrono::Duration::seconds(27),
        LEASE,
    )];
    (rows, labeled_at)
}

#[test]
fn a_never_renewed_lease_taken_before_the_label_is_expired_once_stale() {
    // gf180-pll#753: the dispatch pre-took the lease 27 s before the session
    // applied the label, then died before the first renewal. The history
    // shows one claim, so the lease is its lease, and it is dead.
    let (rows, labeled_at) = incident();
    let got = classify_curator_lease(&rows, labeled_at, Some(&[labeled(labeled_at)]), now(), 15.0);
    assert_eq!(
        got,
        CuratorLeaseEvidence::Expired {
            age_minutes: ((now() - rows[0].updated_at).num_seconds() as f64) / 60.0
        }
    );
    // The same record without a readable history is not evidence.
    for history in [None, Some(&[][..]), Some(&[unlabeled(labeled_at)][..])] {
        assert_eq!(
            classify_curator_lease(&rows, labeled_at, history, now(), 15.0),
            CuratorLeaseEvidence::ClaimBoundaryUnknown,
            "{history:?}"
        );
    }
}

#[test]
fn an_earlier_claims_lease_does_not_release_the_reapplied_claim() {
    // The Champion counterexample: a 15-minute lease at 10:00, the label
    // applied at 10:01, removed at 10:02 and applied again at 10:03 by an
    // attended Curator who takes no lease. At 11:00 the 10:00 lease says
    // `Lease` and its TTL has ended — but it belongs to the removed claim.
    let third = at(7, 10, 3, 0);
    let rows = [row_at(1, at(7, 10, 0, 0), LEASE)];
    let history = [
        labeled(at(7, 10, 1, 0)),
        unlabeled(at(7, 10, 2, 0)),
        labeled(third),
    ];
    assert_eq!(
        classify_curator_lease(&rows, third, Some(&history), at(7, 11, 0, 0), 15.0),
        CuratorLeaseEvidence::Absent
    );
    // A removal alone (no re-claim yet) is not evidence either: the history
    // does not end in an application, so nothing ties the record to a claim.
    let removed_only = [labeled(at(7, 10, 1, 0)), unlabeled(at(7, 10, 2, 0))];
    assert_eq!(
        classify_curator_lease(&rows, at(7, 10, 1, 0), Some(&removed_only), now(), 15.0),
        CuratorLeaseEvidence::ClaimBoundaryUnknown
    );
}

#[test]
fn a_lease_inside_the_current_claim_is_expired_however_many_claims_came_before() {
    // The second dispatch pre-took its lease at 10:03:30, after the 10:02
    // removal, and applied the label at 10:04. That lease is the current
    // claim's; the first claim's lease (10:00) is not consulted.
    let fourth = at(7, 10, 4, 0);
    let rows = [
        row_at(1, at(7, 10, 0, 0), LEASE),
        row_at(2, at(7, 10, 3, 30), LEASE_PEER),
    ];
    let history = [
        labeled(at(7, 10, 1, 0)),
        unlabeled(at(7, 10, 2, 0)),
        labeled(at(7, 10, 3, 0)),
        unlabeled(at(7, 10, 3, 20)),
        labeled(fourth),
    ];
    assert_eq!(
        classify_curator_lease(&rows, fourth, Some(&history), at(7, 11, 0, 0), 15.0),
        CuratorLeaseEvidence::Expired { age_minutes: 56.5 }
    );
}

#[test]
fn a_same_second_tie_at_either_edge_of_the_claim_cannot_authorize_removal() {
    let third = at(7, 10, 3, 0);
    let history = [
        labeled(at(7, 10, 1, 0)),
        unlabeled(at(7, 10, 2, 0)),
        labeled(third),
    ];
    // The removal and the lease update share a second: the lease may be the
    // removed claim's or the current one's.
    let tied_to_removal = [row_at(1, at(7, 10, 2, 0), LEASE)];
    assert_eq!(
        classify_curator_lease(&tied_to_removal, third, Some(&history), at(7, 11, 0, 0), 15.0),
        CuratorLeaseEvidence::ClaimBoundaryUnknown
    );
    // The lease update and the application share a second.
    let tied_to_label = [row_at(1, third, LEASE)];
    assert_eq!(
        classify_curator_lease(&tied_to_label, third, Some(&history), at(7, 11, 0, 0), 15.0),
        CuratorLeaseEvidence::ClaimBoundaryUnknown
    );
}

#[test]
fn a_lease_that_had_ended_before_the_label_cannot_authorize_removal() {
    // 20 minutes before the application with a 15-minute TTL: whatever
    // applied the label, this lease did not cover it.
    let labeled_at = at(7, 0, 0, 0);
    let rows = [row_at(1, labeled_at - chrono::Duration::minutes(20), LEASE)];
    assert_eq!(
        classify_curator_lease(&rows, labeled_at, Some(&stale_history()), now(), 15.0),
        CuratorLeaseEvidence::Absent
    );
    // Ending exactly at the application is still "at or before" it.
    let ends_at_label = [row_at(1, labeled_at - chrono::Duration::minutes(15), LEASE)];
    assert_eq!(
        classify_curator_lease(&ends_at_label, labeled_at, Some(&stale_history()), now(), 15.0),
        CuratorLeaseEvidence::Absent
    );
}

#[test]
fn a_release_or_yield_before_the_label_cannot_authorize_removal() {
    let labeled_at = at(7, 0, 0, 0);
    let history = stale_history();
    let before = labeled_at - chrono::Duration::minutes(5);
    for rows in [
        vec![row_at(1, before, RELEASED)],
        vec![
            row_at(1, before - chrono::Duration::minutes(5), LEASE),
            row_at(2, before, YIELD),
        ],
    ] {
        assert_eq!(
            classify_curator_lease(&rows, labeled_at, Some(&history), now(), 15.0),
            CuratorLeaseEvidence::Absent,
            "{rows:?}"
        );
    }
}

#[test]
fn a_yield_of_the_leases_own_identity_ends_it() {
    // A yield posted after the lease comment (greater id) that the lease
    // row later aged past: the shared liveness rule reads it as yielded.
    let labeled_at = at(7, 0, 0, 0);
    let rows = [
        row_at(1, labeled_at - chrono::Duration::minutes(10), LEASE),
        row_at(2, labeled_at - chrono::Duration::minutes(11), YIELD),
    ];
    assert_eq!(
        classify_curator_lease(&rows, labeled_at, Some(&stale_history()), now(), 15.0),
        CuratorLeaseEvidence::Absent
    );
}

#[test]
fn an_inconsistent_label_history_keeps_the_claim() {
    let (rows, labeled_at) = incident();
    let m = chrono::Duration::minutes;
    for history in [
        // Ends in a removal: the label the decision is about is gone.
        vec![labeled(labeled_at - m(30)), unlabeled(labeled_at - m(5))],
        // The final application is not the one the decision is about.
        vec![labeled(labeled_at - m(5))],
        // Two applications with no removal between them.
        vec![labeled(labeled_at - m(5)), labeled(labeled_at)],
        // A removal before any application.
        vec![unlabeled(labeled_at - m(5)), labeled(labeled_at)],
        // Out of order (alternating, but a removal precedes its application).
        vec![
            labeled(labeled_at - m(5)),
            unlabeled(labeled_at - m(7)),
            labeled(labeled_at),
        ],
    ] {
        assert_eq!(
            classify_curator_lease(&rows, labeled_at, Some(&history), now(), 15.0),
            CuratorLeaseEvidence::ClaimBoundaryUnknown,
            "{history:?}"
        );
    }
}

#[test]
fn a_record_after_the_label_outranks_the_fallback() {
    // The incident's dead lease, then a later release the forge observed
    // after the label: that record is classified by its kind alone and the
    // history is not consulted.
    let (rows, labeled_at) = incident();
    let release_at = labeled_at + chrono::Duration::minutes(1);
    let rows = [rows[0].clone(), row_at(2, release_at, RELEASED)];
    let expected = CuratorLeaseEvidence::Released {
        age_minutes: (now() - release_at).num_seconds() as f64 / 60.0,
    };
    assert_eq!(classify_curator_lease(&rows, labeled_at, None, now(), 15.0), expected);
    assert_eq!(classify_curator_lease(&rows, labeled_at, Some(&[]), now(), 15.0), expected);
}

// -----------------------------------------------------------------------
// decide_curating_claim
// -----------------------------------------------------------------------

const STALE: f64 = 45.0;
/// A `labeled` event a week ago — comfortably past every threshold.
fn stale_labeled_at() -> Option<DateTime<Utc>> {
    Some(at(7, 0, 0, 0))
}

#[test]
fn a_frozen_issue_is_never_written() {
    let lease = CuratorLeaseEvidence::Released { age_minutes: 600.0 };
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:frozen", "loom:issue"]),
        stale_labeled_at(),
        lease,
        now(),
        STALE,
    );
    assert_eq!(got, A::Keep(K::FrozenItem));
}

#[test]
fn a_live_lease_keeps_the_claim_however_stale_the_label() {
    let lease = CuratorLeaseEvidence::Live { age_minutes: 2.0 };
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:issue"]),
        stale_labeled_at(),
        lease,
        now(),
        STALE,
    );
    assert_eq!(got, A::Keep(K::LeaseLive { age_minutes: 2.0 }));
}

#[test]
fn a_fresh_claim_is_kept_even_behind_a_released_lease() {
    // The arbitration window (`stale_after_minutes`, the same 45 minutes
    // `claim-staleness.sh` uses) still protects the claimant.
    let lease = CuratorLeaseEvidence::Released { age_minutes: 600.0 };
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:issue"]),
        Some(at(0, 11, 30, 0)), // 30 minutes old
        lease,
        now(),
        STALE,
    );
    assert_eq!(
        got,
        A::Keep(K::ClaimTooFresh {
            age_minutes: 30.0,
            stale_minutes: STALE,
        })
    );
}

#[test]
fn an_unknown_claim_age_is_kept() {
    let lease = CuratorLeaseEvidence::Released { age_minutes: 600.0 };
    let got =
        decide_curating_claim(&labels(&["loom:curating", "loom:issue"]), None, lease, now(), STALE);
    assert_eq!(got, A::Keep(K::ClaimAgeUnknown));
}

#[test]
fn no_lease_record_keeps_the_claim_however_stale_the_label() {
    // The attended Curator path takes no lease; `claim-staleness.sh` owns
    // that case. Absence is not evidence.
    let got = decide_curating_claim(
        &labels(&["loom:curating"]),
        stale_labeled_at(),
        CuratorLeaseEvidence::Absent,
        now(),
        STALE,
    );
    assert_eq!(got, A::Keep(K::NoLeaseRecord));
}

#[test]
fn an_unknown_claim_boundary_keeps_the_claim_however_stale_the_label() {
    // #16614: a dead record that cannot be placed in the current claim is
    // not evidence of abandonment either.
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:issue"]),
        stale_labeled_at(),
        CuratorLeaseEvidence::ClaimBoundaryUnknown,
        now(),
        STALE,
    );
    assert_eq!(got, A::Keep(K::ClaimBoundaryUnknown));
}

#[test]
fn a_pre_label_lease_expired_in_the_current_claim_releases_only_the_claim() {
    // The gf180-pll#753 shape: curating + an approval + a priority label,
    // behind a lease that predates the label and was never renewed.
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:issue", "loom:very-important"]),
        Some(Utc.with_ymd_and_hms(2026, 11, 13, 23, 42, 26).unwrap()),
        CuratorLeaseEvidence::Expired {
            age_minutes: 20_160.0,
        },
        now(),
        STALE,
    );
    assert_eq!(
        got,
        A::RemoveClaim {
            recuration_record: true
        }
    );
}

#[test]
fn the_incident_shape_releases_the_claim_and_records_recuration() {
    // #14811's klayout-tools shape: curating + triage + the requeue's
    // unearned `loom:issue`. Only the claim goes; the record flags the
    // approval's unknown provenance.
    let lease = CuratorLeaseEvidence::Released { age_minutes: 600.0 };
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:triage", "loom:issue"]),
        stale_labeled_at(),
        lease,
        now(),
        STALE,
    );
    assert_eq!(
        got,
        A::RemoveClaim {
            recuration_record: true
        }
    );
}

#[test]
fn an_earned_loom_curated_beside_loom_issue_needs_no_record() {
    let lease = CuratorLeaseEvidence::Expired { age_minutes: 90.0 };
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:curated", "loom:issue"]),
        stale_labeled_at(),
        lease,
        now(),
        STALE,
    );
    assert_eq!(
        got,
        A::RemoveClaim {
            recuration_record: false
        }
    );
}

#[test]
fn an_unadvanced_issue_releases_only_the_claim() {
    let lease = CuratorLeaseEvidence::Expired { age_minutes: 90.0 };
    let got =
        decide_curating_claim(&labels(&["loom:curating"]), stale_labeled_at(), lease, now(), STALE);
    assert_eq!(
        got,
        A::RemoveClaim {
            recuration_record: false
        }
    );
}

#[test]
fn an_operator_hold_releases_the_claim_without_touching_the_hold() {
    let lease = CuratorLeaseEvidence::Yielded;
    let got = decide_curating_claim(
        &labels(&["loom:curating", "loom:operator"]),
        stale_labeled_at(),
        lease,
        now(),
        STALE,
    );
    assert_eq!(
        got,
        A::RemoveClaim {
            recuration_record: false
        }
    );
}

#[test]
fn a_claim_missing_from_the_labels_is_already_gone() {
    let lease = CuratorLeaseEvidence::Released { age_minutes: 600.0 };
    let got =
        decide_curating_claim(&labels(&["loom:issue"]), stale_labeled_at(), lease, now(), STALE);
    assert_eq!(got, A::Keep(K::ClaimAlreadyGone));
}

#[test]
fn the_recuration_record_body_carries_the_marker_first_line() {
    let body =
        recuration_record_body(&CuratorLeaseEvidence::Released { age_minutes: 600.0 }, now());
    assert!(body.starts_with("<!-- loom:recuration-needed claim=loom:curating -->"));
}

// -----------------------------------------------------------------------
// End to end against a fake `gh`
// ---------------------------------------------------------------------------

const RELEASE: &str = "api -X DELETE repos/{owner}/{repo}/issues/300/labels/loom%3Acurating";

/// The fake forge's initial issue state.
struct FakeIssue<'a> {
    /// Labels of the discovery listing row AND the fresh `issue view` read.
    labels: &'a [&'a str],
    /// The trusted comments body (already a JSON array of lease-family and
    /// marker rows authored by the fleet App).
    comments: String,
    /// The `labeled`/`unlabeled` timeline records the forge serves for
    /// `loom:curating` (one `{event, created_at}` JSON object per line,
    /// oldest first, as `gh api --paginate --jq` prints them), or `None` to
    /// fail the read.
    history: Option<String>,
}

/// The history of a claim applied once at `labeled_at` (a JSON-quoted
/// RFC-3339 timestamp) and never removed.
fn applied_once(labeled_at: &str) -> Option<String> {
    Some(format!(r#"{{"event":"labeled","created_at":{labeled_at}}}"#))
}

/// The history of `(applied?, at)` events, oldest first, stamped the way the
/// forge stamps them (whole seconds).
fn history_of(events: &[(bool, DateTime<Utc>)]) -> Option<String> {
    Some(
        events
            .iter()
            .map(|(labeled, at)| {
                format!(
                    r#"{{"event":"{}","created_at":"{}"}}"#,
                    if *labeled { "labeled" } else { "unlabeled" },
                    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn fleet_row_at(id: u64, at: DateTime<Utc>, body: &str) -> String {
    let updated = at.to_rfc3339();
    format!(
        r#"{{"id":{id},"created_at":"{updated}","updated_at":"{updated}","body":{body},"user":{{"login":"loom-fleet-dispatch[bot]","type":"Bot"}},"author_association":"NONE"}}"#
    )
}

fn fleet_row(id: u64, minutes_ago: i64, body: &str) -> String {
    fleet_row_at(id, Utc::now() - chrono::Duration::minutes(minutes_ago), body)
}

/// JSON-quote a comment body for a fixture row.
fn quoted(body: &str) -> String {
    serde_json::to_string(body).unwrap()
}

fn write_fake_gh(
    dir: &std::path::Path,
    issue: &FakeIssue<'_>,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.join("gh.log");
    let bin = dir.join("fake-gh-curating.sh");
    let listing_labels = issue
        .labels
        .iter()
        .map(|l| format!(r#"{{"name":"{l}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let timeline = issue
        .history
        .as_deref()
        .map(|h| format!("printf '%s\\n' '{h}'"))
        .unwrap_or_else(|| "exit 1".to_string());
    let mut recorded_comments: Vec<serde_json::Value> =
        serde_json::from_str(&issue.comments).unwrap();
    let fresh_lease = fleet_row(15, 0, &quoted(LEASE));
    let fresh_lease: serde_json::Value = serde_json::from_str(&fresh_lease).unwrap();
    let record =
        fleet_row(14, 0, &quoted("<!-- loom:recuration-needed claim=loom:curating -->\nrecorded"));
    recorded_comments.push(serde_json::from_str(&record).unwrap());
    let recorded_comments_json = serde_json::to_string(&recorded_comments).unwrap();
    recorded_comments.push(fresh_lease);
    let renewed_comments = serde_json::to_string(&recorded_comments).unwrap();
    let labels_file = log.with_extension("log.labels");
    std::fs::write(labels_file, format!("{}\n", issue.labels.join("\n"))).unwrap();
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"api -X DELETE "*"issues/300/labels/loom%3Acurating"*)
    # An earned approval or a send-back can arrive after the final read.
    if [ -f '{log}.approve-on-write' ]; then
      printf '%s\n' loom:curated loom:issue >> '{log}.labels'
    fi
    if [ -f '{log}.triage-on-write' ]; then echo loom:triage >> '{log}.labels'; fi
    if [ -f '{log}.hold-on-write' ]; then echo loom:blocked >> '{log}.labels'; fi
    if [ -f '{log}.reject-delete' ]; then exit 1; fi
    awk '$0 != "loom:curating"' '{log}.labels' > '{log}.next' && mv '{log}.next' '{log}.labels'
    touch '{log}.removed'
    if [ -f '{log}.lost-delete-response' ]; then exit 1; fi
    exit 0 ;;
  *"api -X POST "*"issues/300/comments"*)
    if [ -f '{log}.reject-post' ]; then exit 1; fi
    if [ -f '{log}.post-renewal' ]; then touch '{log}.renewed'; fi
    if [ -f '{log}.lost-response' ]; then touch '{log}.recorded'; exit 1; fi
    if [ ! -f '{log}.unconfirmed-post' ]; then echo '123'; fi
    exit 0 ;;
  *"issues/300/comments"*)
    if [ -f '{log}.renewed' ]; then printf '%s' '{renewed_comments}';
    elif [ -f '{log}.recorded' ]; then printf '%s' '{recorded_comments}';
    else printf '%s' '{comments}'; fi
    exit 0 ;;
  *"issues/300/timeline"*)
    if [ -f '{log}.timeline-read' ]; then
      # The confirm read: a new application arrived since discovery, or the
      # read itself fails.
      if [ -f '{log}.relabel-during-read' ]; then printf '%s\n' '{fresh_history}'; exit 0; fi
      if [ -f '{log}.timeline-fails-on-confirm' ]; then exit 1; fi
    fi
    touch '{log}.timeline-read'; {timeline}
    exit 0 ;;
  *"issues?labels=loom:curating"*|*"labels=loom:curating"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    if [ -f '{log}.removed' ]; then echo '[]';
    else echo '[{{"number":300,"state":"open","labels":[{listing_labels}],"updated_at":"2026-11-20T00:00:00Z"}}]'; fi
    exit 0 ;;
esac
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  labels=''
  while IFS= read -r label; do
    labels="$labels${{labels:+,}}"'{{"name":"'"$label"'"}}'
  done < '{log}.labels'
  printf '{{"labels":[%s]}}\n' "$labels"
  exit 0
fi
exit 0
"#,
        log = log.display(),
        comments = issue.comments,
        recorded_comments = recorded_comments_json,
        renewed_comments = renewed_comments,
        timeline = timeline,
        fresh_history = applied_once(&quoted(&Utc::now().to_rfc3339())).unwrap(),
        listing_labels = listing_labels,
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn released_lease_comments(extra: &[String]) -> String {
    let mut rows = vec![fleet_row(11, 600, &quoted(RELEASED))];
    rows.extend(extra.iter().cloned());
    format!("[{}]", rows.join(","))
}

/// The pass against a fake `gh`. The process-global ETag cache stays cold
/// (a fresh tempdir root per call; the fake serves no ETag, so nothing is
/// cached anyway).
fn run_pass(gh: &std::path::Path, root: &std::path::Path) {
    reconcile_curating_claims(gh, root);
}

#[test]
#[serial]
fn the_incident_shape_releases_the_claim_posts_the_record_and_preserves_labels() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &[
            "loom:curating",
            "loom:triage",
            "loom:issue",
            "loom:very-important",
        ],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains(RELEASE), "expected the claim release; got: {calls}");
    assert!(
        !calls.contains("--add-label"),
        "no label may be added to an advanced item: {calls}"
    );
    assert!(
        calls.contains("api -X POST repos/{owner}/{repo}/issues/300/comments")
            && calls.contains("--jq .id"),
        "expected the re-curation record post: {calls}"
    );
}

#[test]
#[serial]
fn an_unconfirmed_recuration_record_keeps_the_claim_for_retry() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let mut fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);

    for failure in ["reject-post", "unconfirmed-post"] {
        let flag = log.with_extension(format!("log.{failure}"));
        std::fs::write(&flag, "").unwrap();
        run_pass(&gh, &root);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches("-X POST").count(), 1, "{calls}");
        assert!(!calls.contains(RELEASE), "leave the claim discoverable: {calls}");
        std::fs::remove_file(&flag).unwrap();
        std::fs::write(&log, "").unwrap();
    }

    // A new owner can arrive between attempts. The next pass must read that
    // lease afresh and leave both the comment and the claim alone.
    let fresh_lease = fleet_row(12, 5, &quoted(LEASE));
    fake.comments = released_lease_comments(&[fresh_lease]);
    write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("-X POST") && !calls.contains(RELEASE), "{calls}");
    std::fs::write(&log, "").unwrap();

    // The intended stale claim remains discoverable and the issue is eligible
    // again. A confirmed record must precede the release.
    fake.comments = released_lease_comments(&[]);
    write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 1, "{calls}");
    assert!(calls.find("-X POST").unwrap() < calls.find(RELEASE).unwrap(), "{calls}");
}

#[test]
#[serial]
fn a_live_lease_writes_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: format!("[{}]", fleet_row(11, 5, &quoted(LEASE))),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains(RELEASE), "no write may happen: {calls}");
    assert!(!calls.contains("-X POST"), "no record may be posted: {calls}");
}

#[test]
#[serial]
fn an_unreadable_lease_read_writes_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: "[]".to_string(),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (_gh, log) = write_fake_gh(dir.path(), &fake);
    // Serve the listing, fail the comments read: rewrite the comments arm.
    let bin = dir.path().join("fake-gh-curating.sh");
    let script = std::fs::read_to_string(&bin)
        .unwrap()
        .replace("*\"issues/300/comments\"*)\n", "*\"issues/300/comments\"*)\n    exit 1\n");
    std::fs::write(&bin, script).unwrap();
    run_pass(&bin, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains(RELEASE), "an unverifiable read must not write: {calls}");
}

#[test]
#[serial]
fn no_lease_record_writes_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &["loom:curating"],
        comments: "[]".to_string(),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains(RELEASE),
        "absence is not evidence; the attended no-lease path must not be touched: {calls}"
    );
}

#[test]
#[serial]
fn a_later_claim_cannot_be_released_by_an_earlier_episodes_lease() {
    let labeled_at = quoted(&(Utc::now() - chrono::Duration::minutes(60)).to_rfc3339());
    let previous = fleet_row(1, 1510, &quoted(LEASE));
    let ended = fleet_row(2, 1500, &quoted(RELEASED));
    for (case, rows, should_release) in [
        ("no history", vec![], false),
        ("earlier release", vec![previous.clone(), ended.clone()], false),
        ("earlier expired lease", vec![previous.clone()], false),
        ("earlier yield", vec![previous, fleet_row(2, 1500, &quoted(YIELD))], false),
        (
            "current release",
            vec![ended.clone(), fleet_row(3, 10, &quoted(RELEASED))],
            true,
        ),
        ("current expired lease", vec![fleet_row(3, 40, &quoted(LEASE_PEER))], true),
        ("current renewal", vec![ended, fleet_row(3, 1, &quoted(LEASE_PEER))], false),
    ] {
        let dir = tempdir().unwrap();
        let fake = FakeIssue {
            labels: &[CLAIM, "loom:issue"],
            comments: format!("[{}]", rows.join(",")),
            history: applied_once(&labeled_at),
        };
        let (gh, log) = write_fake_gh(dir.path(), &fake);
        run_pass(&gh, dir.path());
        let calls = std::fs::read_to_string(log).unwrap();
        assert_eq!(calls.contains("-X POST"), should_release, "{case}: {calls}");
        assert_eq!(calls.contains(RELEASE), should_release, "{case}: {calls}");
    }
}

// -----------------------------------------------------------------------
// End to end: the pre-label fallback (#16614)
// -----------------------------------------------------------------------

const INCIDENT_LABELED_AT: &str = "2026-11-13T23:42:26Z";

/// gf180-pll#753's only trusted record: lease 6867759281, taken 27 s before
/// the label and never renewed, released or yielded.
fn incident_comments() -> String {
    let lease_at = Utc.with_ymd_and_hms(2026, 11, 13, 23, 41, 59).unwrap();
    format!("[{}]", fleet_row_at(6867759281, lease_at, &quoted(LEASE)))
}

/// `minutes` before now, on a whole second like the forge's own stamps.
fn minutes_ago(minutes: i64) -> DateTime<Utc> {
    Utc::now().with_nanosecond(0).unwrap() - chrono::Duration::minutes(minutes)
}

fn remaining_labels(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log.with_extension("log.labels"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
#[serial]
fn a_never_renewed_lease_taken_before_the_label_releases_the_incident_claim() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &[CLAIM, "loom:issue", "loom:very-important"],
        comments: incident_comments(),
        history: applied_once(&quoted(INCIDENT_LABELED_AT)),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 1, "one re-curation record: {calls}");
    assert_eq!(calls.matches(RELEASE).count(), 1, "one claim release: {calls}");
    assert!(
        calls.find("-X POST") < calls.find(RELEASE),
        "the record precedes the release: {calls}"
    );
    assert!(!calls.contains("--add-label"), "{calls}");
    assert_eq!(
        remaining_labels(&log),
        ["loom:issue", "loom:very-important"],
        "approval and priority labels survive"
    );
}

#[test]
#[serial]
fn a_reapplied_claim_survives_an_earlier_claims_unrenewed_lease() {
    // A 15-minute lease at 10:00; the label is applied at 10:01, removed at
    // 10:02 and applied again at 10:03 by an attended Curator. At 11:00 the
    // claim is old enough to reclaim and an approval label is present. The
    // lease was never renewed, released or yielded, so it still says
    // `Lease` — but it is the removed claim's.
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ten = minutes_ago(60);
    let fake = FakeIssue {
        labels: &[CLAIM, "loom:issue"],
        comments: format!("[{}]", fleet_row_at(1, ten, &quoted(LEASE))),
        history: history_of(&[
            (true, ten + chrono::Duration::minutes(1)),
            (false, ten + chrono::Duration::minutes(2)),
            (true, ten + chrono::Duration::minutes(3)),
        ]),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 0, "{calls}");
    assert_eq!(calls.matches(RELEASE).count(), 0, "{calls}");
    assert_eq!(remaining_labels(&log), [CLAIM, "loom:issue"]);
}

#[test]
#[serial]
fn a_removal_tying_the_lease_update_keeps_the_claim() {
    // The removal and the lease update share a second: nothing says which
    // came first, so the lease may be the current claim's.
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ten = minutes_ago(60);
    let fake = FakeIssue {
        labels: &[CLAIM, "loom:issue"],
        comments: format!("[{}]", fleet_row_at(1, ten, &quoted(LEASE))),
        history: history_of(&[(false, ten), (true, ten + chrono::Duration::minutes(3))]),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 0, "{calls}");
    assert_eq!(calls.matches(RELEASE).count(), 0, "{calls}");
}

#[test]
#[serial]
fn an_unreadable_label_history_keeps_the_claim() {
    // The incident's record shape, with the timeline unreadable at
    // discovery and again at the pre-write recheck.
    for failing_read in ["discovery", "confirm"] {
        let dir = tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let unreadable = failing_read == "discovery";
        let fake = FakeIssue {
            labels: &[CLAIM, "loom:issue"],
            comments: incident_comments(),
            history: if unreadable {
                None
            } else {
                applied_once(&quoted(INCIDENT_LABELED_AT))
            },
        };
        let (gh, log) = write_fake_gh(dir.path(), &fake);
        if !unreadable {
            std::fs::write(log.with_extension("log.timeline-fails-on-confirm"), "").unwrap();
        }
        run_pass(&gh, &root);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches("-X POST").count(), 0, "{failing_read}: {calls}");
        assert_eq!(calls.matches(RELEASE).count(), 0, "{failing_read}: {calls}");
    }
}

#[test]
fn the_label_history_read_keeps_removals_and_refuses_an_incomplete_record() {
    use forge::parse_claim_label_history;
    let applied = labeled(Utc.with_ymd_and_hms(2026, 11, 13, 23, 42, 26).unwrap());
    let removed = unlabeled(Utc.with_ymd_and_hms(2026, 11, 13, 23, 45, 0).unwrap());
    let page = |events: &[ClaimLabelEvent]| {
        events
            .iter()
            .map(|e| {
                format!(
                    r#"{{"event":"{}","created_at":"{}"}}"#,
                    if e.labeled { "labeled" } else { "unlabeled" },
                    e.at.to_rfc3339()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut stdout = page(&[applied]);
    stdout.push('\n');
    stdout.push_str(&page(&[]));
    stdout.push('\n');
    stdout.push_str(&page(&[removed]));
    assert_eq!(parse_claim_label_history(stdout.as_bytes()).unwrap(), [applied, removed]);
    // Nothing matched on any page: no application, so no claim to act on.
    assert_eq!(parse_claim_label_history(b"").unwrap(), Vec::<ClaimLabelEvent>::new());
    for incomplete in [
        &b"{\"event\":\"labeled\"}"[..],
        &b"{\"event\":\"labeled\",\"created_at\":\"yesterday\"}"[..],
        &b"{\"event\":\"locked\",\"created_at\":\"2026-11-13T23:42:26Z\"}"[..],
        b"garbage",
    ] {
        assert!(parse_claim_label_history(incomplete).is_none(), "{incomplete:?}");
    }
}

#[test]
#[serial]
fn an_earlier_recuration_note_does_not_suppress_this_claims_record() {
    let dir = tempdir().unwrap();
    let labeled_at = quoted(&(Utc::now() - chrono::Duration::minutes(60)).to_rfc3339());
    let mut old_note: serde_json::Value = serde_json::from_str(&fleet_row(
        1,
        1500,
        &quoted("<!-- loom:recuration-needed claim=loom:curating -->"),
    ))
    .unwrap();
    // Editing the historical note during this claim does not make it the current note.
    old_note["updated_at"] = Utc::now().to_rfc3339().into();
    let release = fleet_row(2, 10, &quoted(RELEASED));
    let fake = FakeIssue {
        labels: &[CLAIM, "loom:issue"],
        comments: format!("[{old_note},{release}]"),
        history: applied_once(&labeled_at),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, dir.path());
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 1, "{calls}");
    assert!(calls.contains(RELEASE), "{calls}");
}

/// Classify the actual remaining Forge labels through the same selector the
/// next draw runs, including the intentional priority of a triage send-back.
fn recovered_route(log: &std::path::Path) -> crate::work_finder::step_item::Verdict {
    use crate::work_finder::step_item::{classify, Inputs, IssueInput};
    let labels = std::fs::read_to_string(log.with_extension("log.labels")).unwrap();
    let inputs = Inputs {
        issues: vec![IssueInput {
            number: 300,
            labels: labels.lines().map(str::to_owned).collect(),
            ..IssueInput::default()
        }],
        ..Inputs::default()
    };
    classify(&inputs)[0].verdict
}

#[test]
#[serial]
fn recovery_preserves_the_next_draw_before_and_during_release() {
    use crate::work_finder::step_item::{PassReason, Step, Verdict};
    type Case = (&'static [&'static str], &'static [&'static str], Verdict);
    let cases: &[Case] = &[
        (&[CLAIM, "loom:very-important"], &[], Verdict::Step(Step::Curator)),
        (&[CLAIM, "loom:curated", "loom:issue"], &[], Verdict::Step(Step::Builder)),
        (&[CLAIM], &["approve-on-write"], Verdict::Step(Step::Builder)),
        (&[CLAIM, "loom:triage"], &["approve-on-write"], Verdict::Step(Step::Curator)),
        (&[CLAIM], &["approve-on-write", "triage-on-write"], Verdict::Step(Step::Curator)),
        (&[CLAIM], &["hold-on-write"], Verdict::Pass(PassReason::Blocked)),
    ];
    for &(labels, changes, expected) in cases {
        let dir = tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let fake = FakeIssue {
            labels,
            comments: released_lease_comments(&[]),
            history: applied_once("\"2026-11-13T23:42:26Z\""),
        };
        let (gh, log) = write_fake_gh(dir.path(), &fake);
        for change in changes {
            std::fs::write(log.with_extension(format!("log.{change}")), "").unwrap();
        }
        run_pass(&gh, &root);
        run_pass(&gh, &root);
        assert_eq!(recovered_route(&log), expected, "{labels:?} {changes:?}");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches(RELEASE).count(), 1, "{calls}");
        assert!(!calls.contains("--add-label"), "{calls}");
    }
}

#[test]
#[serial]
fn a_renewal_during_the_recuration_post_keeps_the_claim() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    std::fs::write(log.with_extension("log.post-renewal"), "").unwrap();
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("-X POST") && calls.contains("--jq .id"), "{calls}");
    assert!(log.with_extension("log.renewed").exists());
    assert!(!calls.contains(RELEASE), "keep the renewed claim: {calls}");
}

#[test]
#[serial]
fn a_lost_record_response_reuses_the_confirmed_marker_on_retry() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    std::fs::write(log.with_extension("log.lost-response"), "").unwrap();
    run_pass(&gh, &root);
    assert!(log.with_extension("log.recorded").exists());
    assert!(!log.with_extension("log.removed").exists());
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("-X POST").count(), 1, "{calls}");
    assert!(log.with_extension("log.removed").exists());
}

#[test]
#[serial]
fn a_failed_or_unacknowledged_claim_delete_recovers_on_restart() {
    use crate::work_finder::step_item::{Step, Verdict};
    for failure in ["reject-delete", "lost-delete-response"] {
        let dir = tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let fake = FakeIssue {
            labels: &[CLAIM, "loom:very-important"],
            comments: released_lease_comments(&[]),
            history: applied_once("\"2026-11-13T23:42:26Z\""),
        };
        let (gh, log) = write_fake_gh(dir.path(), &fake);
        let flag = log.with_extension(format!("log.{failure}"));
        std::fs::write(&flag, "").unwrap();
        run_pass(&gh, &root);
        let applied = failure == "lost-delete-response";
        assert_eq!(log.with_extension("log.removed").exists(), applied);
        std::fs::remove_file(flag).unwrap();
        run_pass(&gh, &root);
        assert_eq!(recovered_route(&log), Verdict::Step(Step::Curator));
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches(RELEASE).count(), if applied { 1 } else { 2 }, "{calls}");
        assert!(std::fs::read_to_string(log.with_extension("log.labels"))
            .unwrap()
            .lines()
            .any(|l| l == "loom:very-important"));
    }
}

#[test]
#[serial]
fn a_new_claim_after_discovery_is_not_removed() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        labels: &[CLAIM],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    std::fs::write(log.with_extension("log.relabel-during-read"), "").unwrap();
    for _ in 0..2 {
        run_pass(&gh, &root);
    }
    assert!(!log.with_extension("log.removed").exists());
}

#[test]
#[serial]
fn an_existing_record_is_not_reposted_on_the_retry_after_a_partial_repair() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    // A partial repair left the record posted but the label in place (the
    // edit failed last pass): the record row is in the comments, the claim
    // is still on the item. This pass must edit, not post again.
    let marker =
        fleet_row(12, 30, &quoted("<!-- loom:recuration-needed claim=loom:curating -->\nrecorded"));
    let fake = FakeIssue {
        labels: &["loom:curating", "loom:issue"],
        comments: released_lease_comments(&[marker]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains(RELEASE), "the edit must be retried: {calls}");
    assert!(!calls.contains("-X POST"), "the record must not be posted twice: {calls}");
}

#[test]
#[serial]
fn a_completed_repair_never_reaches_a_write() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeIssue {
        // The listing still shows the claim (it is the stale ETag row), but
        // the fresh read sees the repair completed: nothing to write.
        labels: &["loom:issue"],
        comments: released_lease_comments(&[]),
        history: applied_once("\"2026-11-13T23:42:26Z\""),
    };
    let (_gh, log) = write_fake_gh(dir.path(), &fake);
    // Force the decision past the listing gate by listing the claim but
    // reading it back healed: give the listing its own rendered row.
    let bin = dir.path().join("fake-gh-curating.sh");
    let healed = r#"echo '[{"number":300,"state":"open","labels":[{"name":"loom:issue"}],"updated_at":"2026-11-20T00:00:00Z"}]'"#;
    let claimed = r#"echo '[{"number":300,"state":"open","labels":[{"name":"loom:curating"},{"name":"loom:issue"}],"updated_at":"2026-11-20T00:00:00Z"}]'"#;
    let script = std::fs::read_to_string(&bin)
        .unwrap()
        .replacen(healed, claimed, 1);
    std::fs::write(&bin, script).unwrap();
    run_pass(&bin, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains(RELEASE), "a healed item must not be written: {calls}");
}

#[test]
#[serial]
fn a_fresh_claim_writes_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let fresh = (Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
    let fake = FakeIssue {
        labels: &["loom:curating"],
        comments: released_lease_comments(&[]),
        history: applied_once(&quoted(&fresh)),
    };
    let (gh, log) = write_fake_gh(dir.path(), &fake);
    run_pass(&gh, &root);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains(RELEASE),
        "a claim inside the arbitration window must not be touched: {calls}"
    );
}

#[test]
#[serial]
fn the_staleness_floor_resolves_through_claim_liveness() {
    // The registry (or `LOOM_STALE_CURATING_MINUTES`) must supply the
    // threshold — this pass adds no second knob.
    let minutes = crate::claim_liveness::stale_after_minutes("loom:curating");
    assert!(minutes.is_some_and(|m| m > 0.0), "no registry threshold");
}

// -----------------------------------------------------------------------
// The captain's record (#18065)
// ---------------------------------------------------------------------------

#[test]
fn outside_fleet_mode_the_captain_is_not_consulted() {
    assert_eq!(captain_verdict(false, None, now()), CaptainVerdict::Forge(None));
}

#[test]
fn a_row_or_no_answer_keeps_the_claim() {
    let row = Held::Row {
        host: Some("h".into()),
        step: "curator".into(),
        state: crate::fleet_dispatch::proto::HeldState::Live,
        record_only: true,
    };
    for held in [Some(&row), Some(&Held::Rebuilding), None] {
        assert_eq!(captain_verdict(true, held, now()), CaptainVerdict::Keep, "{held:?}");
    }
}

#[test]
fn an_ended_record_only_claim_stands_in_for_a_released_record() {
    let ended = now() - chrono::Duration::minutes(60);
    let lapsed = Held::Lapsed { ended_ago_s: 3600 };
    assert_eq!(captain_verdict(true, Some(&lapsed), now()), CaptainVerdict::Forge(Some(ended)));
    let labeled_before = ended - chrono::Duration::minutes(30);
    let got = with_captain_end(CuratorLeaseEvidence::Absent, labeled_before, Some(ended), now());
    assert_eq!(got, CuratorLeaseEvidence::CaptainEnded { age_minutes: 60.0 });
    // A label applied after the end is a later claim the record says nothing of.
    let labeled_after = ended + chrono::Duration::minutes(5);
    assert_eq!(
        with_captain_end(CuratorLeaseEvidence::Absent, labeled_after, Some(ended), now()),
        CuratorLeaseEvidence::Absent
    );
    // A live comment (a by-hand claim) is never overruled.
    let live = CuratorLeaseEvidence::Live { age_minutes: 1.0 };
    assert_eq!(with_captain_end(live, labeled_before, Some(ended), now()), live);
}

/// The whole pass, with a stale `loom:curating` and no lease comment at all:
/// only an ended record-only claim frees it.
#[test]
#[serial]
fn the_pass_releases_a_commentless_claim_only_on_the_captains_word() {
    use crate::fleet_dispatch::test_server::TestServer;
    let row = serde_json::json!({"server_epoch":"e1","held":true,"host":"h","step":"curator",
        "assignment_id":"a-1","state":"live","grace":false,"record_only":true});
    let free = serde_json::json!({"server_epoch":"e1","held":false,"grace":false});
    let lapsed = serde_json::json!({"server_epoch":"e1","held":false,"grace":false,
        "record_only_ended_s":3600});
    for (answer, released) in [
        (Some(row), false),
        (Some(free), false),
        (Some(lapsed), true),
        (None, false),
    ] {
        crate::fleet_dispatch::worker::reset_for_test();
        let dir = tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let server = answer
            .clone()
            .map(|a| TestServer::start(move |_, _| (200, a.clone())));
        let url = server
            .as_ref()
            .map_or_else(TestServer::dead_url, TestServer::url);
        crate::sweep_registry::test_support::write_config(
            &root,
            &serde_json::json!({"fleetDispatch": {"enabled": true, "url": url}}).to_string(),
        );
        let labeled_at = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
        let fake = FakeIssue {
            labels: &["loom:curating"],
            comments: "[]".to_string(),
            history: applied_once(&quoted(&labeled_at)),
        };
        let (gh, log) = write_fake_gh(dir.path(), &fake);
        run_pass(&gh, &root);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.contains(RELEASE), released, "{answer:?}: {calls}");
    }
    crate::fleet_dispatch::worker::reset_for_test();
}
