#![allow(clippy::unwrap_used)]

use super::*;
use crate::fleet_dispatch::proto::{
    HeartbeatRequest, LiveStep, ParkEndCause, RefusalReason, REFUSE_CLAIM_LOST, REFUSE_REASONS,
};
use crate::sweep_registry::step_spawn::CI_PENDING_REASON;
use std::collections::BTreeSet;
use std::time::Duration;

const A: &str = "worker-a";
const B: &str = "worker-b";
const ALL_ROLES: [&str; 5] = ["builder", "judge", "doctor", "curator", "champion"];

fn at(secs: u64) -> Mono {
    Mono(Duration::from_secs(secs))
}

fn expected(hosts: &[&str]) -> BTreeSet<String> {
    hosts.iter().map(|h| (*h).to_string()).collect()
}

/// A table past its grace window, so claims are decided by policy.
fn open_table() -> Table {
    let mut t = Table::new("epoch-0001", Policy::default(), at(0), BTreeSet::new());
    assert!(!t.in_grace(at(90)));
    t
}

fn hb(host: &str, live: Vec<LiveStep>, free: u32) -> HeartbeatRequest {
    HeartbeatRequest {
        host_id: host.to_string(),
        live,
        free_slots: free,
        roles_ok: ALL_ROLES.iter().map(|r| (*r).to_string()).collect(),
        codex_holds: None,
        codex_releases: None,
    }
}

fn live(repo: &str, item: u64, step: &str, id: Option<&str>) -> LiveStep {
    LiveStep {
        repo: repo.into(),
        item,
        step: step.into(),
        assignment_id: id.map(str::to_string),
        started_at: None,
    }
}

fn granted_id(d: &ClaimDecision) -> String {
    match d {
        ClaimDecision::Granted { assignment_id, .. } => assignment_id.clone(),
        other => panic!("expected a grant, got {other:?}"),
    }
}

fn refusal(d: &ClaimDecision) -> (RefusalReason, Option<String>) {
    match d {
        ClaimDecision::Refused {
            reason, held_by, ..
        } => (*reason, held_by.clone()),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_free_item_is_granted_with_the_assignment_ttl() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let d = t.claim(at(100), A, "acme/w", 7, "builder");
    let ClaimDecision::Granted {
        assignment_id,
        ttl_s,
        renewed,
        lineage,
    } = d
    else {
        panic!("{d:?}")
    };
    assert!(assignment_id.starts_with("a-epoch-00-"));
    assert_eq!(ttl_s, 20 * 60, "forge lease 15 min + 5 min margin");
    assert!(!renewed);
    assert_eq!(lineage, None, "a first grant carries no lineage");
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!(row.state, RowState::Granted);
    assert_eq!(row.host.as_deref(), Some(A));
}

#[test]
fn the_policy_follows_the_resolved_lease_ttl() {
    assert_eq!(Policy::default().soft_affinity, Duration::from_secs(90));
    let p = Policy::for_lease_ttl_minutes(30.0, Duration::from_secs(10));
    assert_eq!(p.assignment_ttl, Duration::from_secs(35 * 60));
    assert_eq!(p.hold_ttl, Duration::from_secs(30 * 60));
    assert_eq!(p.grace, Duration::from_secs(10));
    assert_eq!(p.soft_affinity, Duration::from_secs(90));
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(Policy::for_lease_ttl_minutes(bad, DEFAULT_GRACE), Policy::default(), "{bad}");
    }
}

#[test]
fn a_second_host_is_refused_held_naming_the_holder() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    granted_id(&t.claim(at(100), A, "acme/w", 7, "builder"));
    let d = t.claim(at(101), B, "acme/w", 7, "builder");
    assert_eq!(refusal(&d), (RefusalReason::Held, Some(A.to_string())));
    let ClaimDecision::Refused { retry_after_s, .. } = d else {
        unreachable!()
    };
    assert!((1..=60).contains(&retry_after_s));
    // Another step on the same item is held too: one step per item.
    let d = t.claim(at(101), B, "acme/w", 7, "curator");
    assert_eq!(refusal(&d).0, RefusalReason::Held);
}

#[test]
fn a_duplicate_claim_from_the_holder_is_an_idempotent_regrant() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 1));
    let first = granted_id(&t.claim(at(100), A, "acme/w", 7, "judge"));
    // At its cap of 1, the same claim is still re-granted, same id.
    let again = t.claim(at(200), A, "acme/w", 7, "judge");
    assert_eq!(granted_id(&again), first);
    assert!(matches!(again, ClaimDecision::Granted { renewed: true, .. }));
    assert_eq!(t.row("acme/w", 7).unwrap().deadline, at(200 + 1200));
    assert_eq!(t.held_by(A), 1);
}

#[test]
fn a_same_step_regrant_returns_the_same_id_and_renews_the_row() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let first = granted_id(&t.claim(at(100), A, "acme/w", 7, "doctor"));
    for when in [150, 300] {
        let d = t.claim(at(when), A, "acme/w", 7, "doctor");
        assert!(matches!(d, ClaimDecision::Granted { renewed: true, .. }), "{d:?}");
        assert_eq!(granted_id(&d), first);
        let row = t.row("acme/w", 7).unwrap();
        assert_eq!(row.step, "doctor");
        assert_eq!(row.deadline, at(when + 1200));
    }
    assert_eq!(t.held_by(A), 1);
}

/// The Judge's reproduction on #12465: a host's own stale row must not let a
/// different step skip the merge lock and `roles_ok`.
#[test]
fn a_different_step_on_an_own_item_cannot_bypass_the_merge_lock_or_roles_ok() {
    let mut t = open_table();
    t.heartbeat(at(100), B, &hb(B, vec![], 8));
    let mut beat = hb(A, vec![], 8);
    beat.roles_ok = vec!["judge".into()];
    t.heartbeat(at(100), A, &beat);
    granted_id(&t.claim(at(100), B, "acme/w", 10, "champion_merge"));
    // A's `judge` on PR 11, whose `release` was lost: the row lives on.
    let judge = granted_id(&t.claim(at(100), A, "acme/w", 11, "judge"));

    let d = t.claim(at(110), A, "acme/w", 11, "champion_merge");
    assert_eq!(refusal(&d), (RefusalReason::Held, Some(B.to_string())));
    let merges = t
        .rows()
        .iter()
        .filter(|((repo, _), row)| repo == "acme/w" && row.step == "champion_merge")
        .count();
    assert_eq!(merges, 1, "exactly one champion_merge row in the repo");
    // The refused claim left A's row exactly as it was.
    let row = t.row("acme/w", 11).unwrap();
    assert_eq!(row.step, "judge");
    assert_eq!(row.assignment_id, judge);

    // With the merge lock gone, `roles_ok` still refuses it.
    let merge = t.row("acme/w", 10).unwrap().assignment_id.clone();
    assert!(t.release(B, &merge));
    let d = t.claim(at(120), A, "acme/w", 11, "champion_merge");
    assert_eq!(refusal(&d).0, RefusalReason::NotEligible);
    assert_eq!(t.row("acme/w", 11).unwrap().step, "judge");
}

#[test]
fn a_different_step_on_an_own_item_is_a_new_grant() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 1));
    let judge = granted_id(&t.claim(at(100), A, "acme/w", 7, "judge"));
    // The new step replaces the row.
    let d = t.claim(at(110), A, "acme/w", 7, "doctor");
    assert!(matches!(d, ClaimDecision::Granted { renewed: false, .. }), "{d:?}");
    let doctor = granted_id(&d);
    assert_ne!(doctor, judge, "a different step is a new assignment");
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!((row.step.as_str(), row.state), ("doctor", RowState::Granted));
    assert_eq!(t.held_by(A), 1);
    assert!(!t.release(A, &judge), "the replaced assignment is gone");

    // Holding two rows while reporting no free slots, a step change on
    // either is still granted: the captain applies no capacity limit
    // (#12864), the worker asked because it has room by its own limits.
    t.heartbeat(
        at(120),
        A,
        &hb(
            A,
            vec![
                live("acme/w", 7, "doctor", Some(&doctor)),
                live("acme/w", 8, "builder", None),
            ],
            0,
        ),
    );
    let d = t.claim(at(130), A, "acme/w", 7, "judge");
    assert!(matches!(d, ClaimDecision::Granted { renewed: false, .. }), "{d:?}");
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!(row.step, "judge");
    assert_eq!(t.held_by(A), 2);
}

#[test]
fn one_champion_merge_per_repo_fleet_wide() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    t.heartbeat(at(100), B, &hb(B, vec![], 8));
    granted_id(&t.claim(at(100), A, "acme/w", 10, "champion_merge"));
    // Another PR in the same repo, any host, including the holder.
    for host in [B, A] {
        let d = t.claim(at(101), host, "acme/w", 11, "champion_merge");
        assert_eq!(refusal(&d), (RefusalReason::Held, Some(A.to_string())), "{host}");
    }
    // Other steps in the repo, and merges in other repos, are unaffected.
    granted_id(&t.claim(at(101), B, "acme/w", 11, "judge"));
    granted_id(&t.claim(at(101), B, "acme/other", 3, "champion_merge"));
    // A merge learnt from a live set blocks just the same.
    t.heartbeat(at(102), B, &hb(B, vec![live("acme/x", 5, "champion_merge", None)], 8));
    let d = t.claim(at(103), A, "acme/x", 6, "champion_merge");
    assert_eq!(refusal(&d), (RefusalReason::Held, Some(B.to_string())));
    // Once released, the next merge in the repo is granted.
    let id = t.row("acme/w", 10).unwrap().assignment_id.clone();
    assert!(t.release(A, &id));
    granted_id(&t.claim(at(104), B, "acme/w", 12, "champion_merge"));
}

#[test]
fn eligibility_is_roles_ok_only() {
    let mut t = open_table();
    let mut beat = hb(A, vec![], 8);
    beat.roles_ok = vec!["judge".into()];
    t.heartbeat(at(100), A, &beat);
    assert_eq!(
        refusal(&t.claim(at(100), A, "acme/w", 1, "builder")).0,
        RefusalReason::NotEligible
    );
    // Both Champion steps are the `champion` role.
    assert_eq!(
        refusal(&t.claim(at(100), A, "acme/w", 2, "champion_merge")).0,
        RefusalReason::NotEligible
    );
    assert_eq!(
        refusal(&t.claim(at(100), A, "acme/w", 3, "sweep")).0,
        RefusalReason::NotEligible,
        "a step this build does not know has no role"
    );
    granted_id(&t.claim(at(100), A, "acme/w", 4, "judge"));
    // A host that has not heartbeated this epoch has no roles_ok to check.
    granted_id(&t.claim(at(100), B, "acme/w", 5, "builder"));
}

#[test]
fn a_claim_is_granted_regardless_of_the_captains_row_count() {
    // #12864: the captain never refuses `cap`. Reports 2 live + 1 free, and
    // the captain already holds 3 rows for A: more claims are still granted.
    let mut t = open_table();
    t.heartbeat(
        at(100),
        A,
        &hb(
            A,
            vec![
                live("acme/w", 1, "builder", None),
                live("acme/w", 2, "judge", None),
            ],
            1,
        ),
    );
    granted_id(&t.claim(at(100), A, "acme/w", 3, "builder"));
    assert_eq!(t.held_by(A), 3);
    for item in 4..=8 {
        granted_id(&t.claim(at(100), A, "acme/w", item, "builder"));
    }
    assert_eq!(t.held_by(A), 8);
    // A host reporting zero free slots is granted too.
    t.heartbeat(at(110), B, &hb(B, vec![], 0));
    granted_id(&t.claim(at(110), B, "acme/v", 1, "builder"));
    // So is a host that has never heartbeated this epoch.
    granted_id(&t.claim(at(110), "worker-c", "acme/u", 1, "builder"));
    granted_id(&t.claim(at(110), "worker-c", "acme/u", 2, "builder"));
    // The other refusals are unchanged: another host's row still holds.
    assert_eq!(
        refusal(&t.claim(at(111), B, "acme/w", 3, "builder")),
        (RefusalReason::Held, Some(A.to_string()))
    );
}

#[test]
fn the_captain_grants_a_hosts_own_other_step_claim_and_refuses_other_hosts() {
    // Session affinity (#11913) is the worker's: the host that ran the
    // earlier stage asks for the next one. The captain grants it to that
    // host however many rows it already holds, and holds it against others.
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 0));
    t.heartbeat(at(100), B, &hb(B, vec![], 8));
    for item in 1..=4 {
        granted_id(&t.claim(at(100), A, "acme/w", item, "builder"));
    }
    let judge = granted_id(&t.claim(at(100), A, "acme/w", 7, "judge"));
    // B, idle, cannot take the item while A holds it.
    assert_eq!(
        refusal(&t.claim(at(105), B, "acme/w", 7, "doctor")),
        (RefusalReason::Held, Some(A.to_string()))
    );
    // A asks for the later stage and gets it, replacing its own row.
    let doctor = granted_id(&t.claim(at(110), A, "acme/w", 7, "doctor"));
    assert_ne!(doctor, judge);
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!((row.host.as_deref(), row.step.as_str()), (Some(A), "doctor"));
    assert_eq!(t.held_by(A), 5);
}

#[test]
fn expiry_runs_on_the_monotonic_clock() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 7, "builder"));
    // One second short of the TTL, the row stands.
    assert!(t.expire(at(100 + 1199)).is_empty());
    assert!(t.row("acme/w", 7).is_some());
    let e = t.expire(at(100 + 1200));
    assert_eq!(
        e,
        Expired {
            assignments: 1,
            holds: 0
        }
    );
    assert!(t.row("acme/w", 7).is_none());
    // Its id is gone with it.
    assert!(!t.release(A, &id));
    // The item is free again.
    granted_id(&t.claim(at(1400), B, "acme/w", 7, "builder"));
}

#[test]
fn a_heartbeat_renews_listed_rows_and_never_releases_omitted_ones() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id1 = granted_id(&t.claim(at(100), A, "acme/w", 1, "builder"));
    let _id2 = granted_id(&t.claim(at(100), A, "acme/w", 2, "builder"));
    // Row 1 goes live; row 2 is not listed (a grant between heartbeat and spawn).
    t.heartbeat(at(1000), A, &hb(A, vec![live("acme/w", 1, "builder", Some(&id1))], 3));
    let r1 = t.row("acme/w", 1).unwrap();
    assert_eq!(r1.state, RowState::Live);
    assert_eq!(r1.deadline, at(1000 + 1200));
    let r2 = t.row("acme/w", 2).unwrap();
    assert_eq!(r2.state, RowState::Granted, "omitted, not released");
    assert_eq!(r2.deadline, at(100 + 1200));
    // At the original TTL only the unrenewed row goes.
    let e = t.expire(at(1300));
    assert_eq!(e.assignments, 1);
    assert!(t.row("acme/w", 1).is_some());
    assert!(t.row("acme/w", 2).is_none());
}

#[test]
fn claim_lost_holds_for_the_forge_ttl_and_a_stale_reason_drops() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let lost = granted_id(&t.claim(at(100), A, "acme/w", 1, "builder"));
    let stale = granted_id(&t.claim(at(100), A, "acme/w", 2, "builder"));
    // Another host cannot refuse A's assignment.
    assert_eq!(t.refuse(at(101), B, &lost, "claim_lost"), RefuseOutcome::Unknown);
    assert_eq!(t.refuse(at(101), A, &lost, "claim_lost"), RefuseOutcome::Held { granted: true });
    let row = t.row("acme/w", 1).unwrap();
    assert_eq!((row.state, row.host.clone()), (RowState::Held, None));
    assert_eq!(row.deadline, at(101 + 900));
    // Nobody, including the loser, is assigned it while held.
    for host in [A, B] {
        assert_eq!(
            refusal(&t.claim(at(500), host, "acme/w", 1, "builder")),
            (RefusalReason::Held, None)
        );
    }
    // A held row is nobody's to release or refuse again.
    assert!(!t.release(A, &lost));
    assert_eq!(t.refuse(at(502), A, &lost, "claim_lost"), RefuseOutcome::Unknown);
    // The hold ends at the forge TTL.
    let e = t.expire(at(101 + 900));
    assert_eq!(
        e,
        Expired {
            assignments: 0,
            holds: 1
        }
    );
    granted_id(&t.claim(at(1001), B, "acme/w", 1, "builder"));
    // A stale reason drops the row at once.
    assert_eq!(t.refuse(at(102), A, &stale, "already_closed"), RefuseOutcome::Dropped);
    assert!(t.row("acme/w", 2).is_none());
}

#[test]
fn a_held_item_listed_live_becomes_its_runners_again() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 1, "builder"));
    t.refuse(at(101), A, &id, "claim_lost");
    // B, outside fleet mode a moment ago, won the forge and now reports it.
    t.heartbeat(at(130), B, &hb(B, vec![live("acme/w", 1, "builder", None)], 4));
    let row = t.row("acme/w", 1).unwrap();
    assert_eq!((row.state, row.host.as_deref()), (RowState::Live, Some(B)));
}

#[test]
fn release_frees_the_item_and_only_for_its_holder() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 1, "doctor"));
    assert!(!t.release(B, &id));
    assert!(!t.release(A, "a-nope"));
    assert!(t.release(A, &id));
    assert!(t.row("acme/w", 1).is_none());
    granted_id(&t.claim(at(101), B, "acme/w", 1, "doctor"));
}

#[test]
fn claims_are_refused_with_grace_until_the_window_ends() {
    let mut t = Table::new("e", Policy::default(), at(1000), BTreeSet::new());
    let d = t.claim(at(1000), A, "acme/w", 1, "builder");
    assert_eq!(
        d,
        ClaimDecision::Refused {
            reason: RefusalReason::Grace,
            held_by: None,
            holder_assignment_id: None,
            retry_after_s: 90
        }
    );
    // Heartbeats are accepted (and say grace) during the window.
    assert!(t.heartbeat(at(1030), A, &hb(A, vec![], 4)));
    assert_eq!(refusal(&t.claim(at(1089), A, "acme/w", 1, "builder")).0, RefusalReason::Grace);
    granted_id(&t.claim(at(1090), A, "acme/w", 1, "builder"));
    // Once closed it stays closed.
    assert!(!t.in_grace(at(1091)));
}

#[test]
fn grace_ends_early_once_every_fleet_mode_host_has_reported() {
    let mut t = Table::new("e", Policy::default(), at(0), expected(&[A, B]));
    assert!(t.heartbeat(at(5), A, &hb(A, vec![], 4)), "B has not reported");
    // A host that is not expected does not end it either.
    assert!(t.heartbeat(at(6), "worker-c", &hb("worker-c", vec![], 4)));
    assert!(!t.heartbeat(at(7), B, &hb(B, vec![], 4)), "every expected host reported");
    granted_id(&t.claim(at(8), A, "acme/w", 1, "builder"));
    // With nobody expected, only the time bound ends it.
    let mut t = Table::new("e", Policy::default(), at(0), BTreeSet::new());
    assert!(t.heartbeat(at(5), A, &hb(A, vec![], 4)));
    // A reload can set the expected hosts.
    t.set_expected(expected(&[A]));
    assert!(!t.in_grace(at(6)));
}

#[test]
fn a_restart_rebuilds_the_table_from_heartbeats_under_a_new_epoch() {
    // Before the restart: A holds a grant and is live on it; B runs a step
    // the captain never granted.
    let mut old = open_table();
    old.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&old.claim(at(100), A, "acme/w", 1, "builder"));

    // The new process: a new epoch, an empty table, a grace window.
    let mut t = Table::new("epoch-0002", Policy::default(), at(0), expected(&[A, B]));
    assert_ne!(t.epoch(), old.epoch());
    assert!(t.rows().is_empty());
    assert!(t.heartbeat(at(10), A, &hb(A, vec![live("acme/w", 1, "builder", Some(&id))], 3)));
    assert!(!t.heartbeat(at(12), B, &hb(B, vec![live("acme/w", 2, "judge", None)], 3)));
    // A's grant is back under its old id; B's untracked step occupies its item.
    let r1 = t.row("acme/w", 1).unwrap();
    assert_eq!(
        (r1.host.as_deref(), r1.assignment_id.as_str(), r1.state),
        (Some(A), id.as_str(), RowState::Live)
    );
    assert!(r1.granted);
    let r2 = t.row("acme/w", 2).unwrap();
    assert!(r2.assignment_id.starts_with("l-"));
    assert!(!r2.granted);
    // The rebuilt rows refuse other hosts, and the old id still releases.
    assert_eq!(
        refusal(&t.claim(at(20), B, "acme/w", 1, "builder")),
        (RefusalReason::Held, Some(A.to_string()))
    );
    assert_eq!(
        refusal(&t.claim(at(20), A, "acme/w", 2, "judge")),
        (RefusalReason::Held, Some(B.to_string()))
    );
    assert!(t.release(A, &id));
}

#[test]
fn a_live_entry_cannot_steal_another_hosts_row_or_reuse_its_id() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 1, "builder"));
    // B lists the same item (a duplicate) and another item under A's id.
    t.heartbeat(
        at(110),
        B,
        &hb(
            B,
            vec![
                live("acme/w", 1, "builder", None),
                live("acme/w", 9, "judge", Some(&id)),
            ],
            4,
        ),
    );
    assert_eq!(t.row("acme/w", 1).unwrap().host.as_deref(), Some(A));
    let r9 = t.row("acme/w", 9).unwrap();
    assert_ne!(r9.assignment_id, id, "a colliding id is replaced");
    assert!(t.release(A, &id), "A's id still names A's row");
}

#[test]
fn a_live_entry_without_an_id_adopts_the_hosts_own_grant() {
    // The grant's response timed out at the worker, which claimed anyway and
    // now lists the item with no assignment id.
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 3, "builder"));
    t.heartbeat(at(400), A, &hb(A, vec![live("acme/w", 3, "builder", None)], 3));
    assert_eq!(t.rows().len(), 1, "no duplicate row");
    let row = t.row("acme/w", 3).unwrap();
    assert_eq!(row.assignment_id, id, "the grant's id is kept");
    assert_eq!(row.state, RowState::Live);
    assert!(row.granted);
    assert_eq!(row.deadline, at(400 + 1200), "renewed");
    assert_eq!(t.held_by(A), 1);
    // The id still names the adopted row.
    assert!(t.release(A, &id));
}

#[test]
fn an_in_flight_heartbeat_cannot_revert_a_just_replaced_row() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let judge = granted_id(&t.claim(at(100), A, "acme/w", 7, "judge"));
    t.heartbeat(at(105), A, &hb(A, vec![live("acme/w", 7, "judge", Some(&judge))], 3));
    let doctor = granted_id(&t.claim(at(110), A, "acme/w", 7, "doctor"));
    // The heartbeat was read before the replacement and lands after it.
    t.heartbeat(at(111), A, &hb(A, vec![live("acme/w", 7, "judge", Some(&judge))], 3));
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!((row.step.as_str(), row.assignment_id.as_str()), ("doctor", doctor.as_str()));
    assert_eq!(row.state, RowState::Granted);
    // An id-less entry of the old step is just as stale.
    t.heartbeat(at(112), A, &hb(A, vec![live("acme/w", 7, "judge", None)], 3));
    assert_eq!(t.row("acme/w", 7).unwrap().step, "doctor");
    // The next heartbeat carries the new id and adopts it.
    t.heartbeat(at(130), A, &hb(A, vec![live("acme/w", 7, "doctor", Some(&doctor))], 3));
    let row = t.row("acme/w", 7).unwrap();
    assert_eq!((row.step.as_str(), row.state), ("doctor", RowState::Live));
}

// ---------------------------------------------- no-progress cooldown (#12541)

const C: &str = "worker-c";

/// A table with three hosts heartbeated at `now`.
fn three_hosts(now: Mono) -> Table {
    let mut t = open_table();
    for h in [A, B, C] {
        t.heartbeat(now, h, &hb(h, vec![], 8));
    }
    t
}

fn retry(d: &ClaimDecision) -> u64 {
    match d {
        ClaimDecision::Refused { retry_after_s, .. } => *retry_after_s,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_no_progress_release_holds_the_triple_for_every_host_until_it_ends() {
    for outcome in ["noop", "refused", "failed", "", "something_new"] {
        let mut t = three_hosts(at(100));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "champion_merge"));
        assert!(t.release_outcome(at(200), A, &id, outcome));
        assert!(t.row("acme/w", 9).is_none(), "the row itself is gone");
        // Every host, the releaser included, is refused `held`, with no
        // holder and the hold's remaining time as the retry.
        for host in [A, B, C] {
            let d = t.claim(at(300), host, "acme/w", 9, "champion_merge");
            assert_eq!(refusal(&d), (RefusalReason::Held, None), "{outcome:?} {host}");
            assert_eq!(retry(&d), 30 * 60 - 100, "{outcome:?}");
        }
        assert!(t.cooldown(at(300), "acme/w", 9, "champion_merge").is_some());
        // Another step on the item, and the same step elsewhere, are free.
        granted_id(&t.claim(at(300), B, "acme/w", 9, "judge"));
        granted_id(&t.claim(at(300), C, "acme/w", 10, "champion_merge"));
        // At the hold's end the triple is claimable again.
        let id = t.row("acme/w", 9).unwrap().assignment_id.clone();
        assert!(t.release(B, &id));
        let id = t.row("acme/w", 10).unwrap().assignment_id.clone();
        assert!(t.release(C, &id));
        granted_id(&t.claim(at(200 + 30 * 60), C, "acme/w", 9, "champion_merge"));
    }
}

#[test]
fn consecutive_no_progress_releases_escalate_and_a_progressing_one_resets() {
    let mut t = three_hosts(at(100));
    let mut now = 100;
    let mut expect = Vec::new();
    for (host, rung) in [(A, 1800), (B, 7200), (C, 21_600), (A, 86_400), (B, 86_400)] {
        t.heartbeat(at(now), host, &hb(host, vec![], 8));
        let id = granted_id(&t.claim(at(now), host, "acme/w", 9, "champion_merge"));
        assert!(t.release_outcome(at(now), host, &id, "noop"));
        let c = t.cooldown(at(now), "acme/w", 9, "champion_merge").unwrap();
        expect.push(rung);
        assert_eq!(c.until, at(now + rung), "rung {}", expect.len());
        // Still held one second before the end, free at it.
        assert!(matches!(
            t.claim(at(now + rung - 1), C, "acme/w", 9, "champion_merge"),
            ClaimDecision::Refused { .. }
        ));
        now += rung;
    }
    assert_eq!(
        t.cooldown(at(now), "acme/w", 9, "champion_merge")
            .map_or(0, |c| c.streak),
        0,
        "the hold has ended"
    );

    // A progressing release of the triple clears the streak: the next
    // no-progress one starts again at the first rung.
    t.heartbeat(at(now), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(now), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(now), A, &id, "verdict"));
    assert!(t.cooldown(at(now), "acme/w", 9, "champion_merge").is_none());
    now += DEFAULT_SOFT_AFFINITY.as_secs();
    t.heartbeat(at(now), B, &hb(B, vec![], 8));
    let id = granted_id(&t.claim(at(now), B, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(now), B, &id, "noop"));
    let c = t.cooldown(at(now), "acme/w", 9, "champion_merge").unwrap();
    assert_eq!((c.until, c.streak), (at(now + 1800), 1));
}

#[test]
fn a_progressing_release_holds_nothing_and_clears_every_hold_on_the_item() {
    let mut t = three_hosts(at(100));
    for outcome in PROGRESS_OUTCOMES {
        let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
        assert!(t.release_outcome(at(100), A, &id, outcome));
        let id = granted_id(&t.claim(at(101), A, "acme/w", 9, "judge"));
        assert!(t.release_outcome(at(101), A, &id, outcome));
        let after = 101 + DEFAULT_SOFT_AFFINITY.as_secs();
        granted_id(&t.claim(at(after), B, "acme/w", 9, "judge"));
        let id = t.row("acme/w", 9).unwrap().assignment_id.clone();
        assert!(t.release(B, &id));
    }
    // A Champion step held the PR; a Judge verdict on it later (the item
    // moved) frees the Champion step at once.
    let id = granted_id(&t.claim(at(200), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(200), A, &id, "refused"));
    assert!(t.cooldown(at(201), "acme/w", 9, "champion_merge").is_some());
    let id = granted_id(&t.claim(at(201), B, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(202), B, &id, "verdict"));
    assert!(t.cooldown(at(203), "acme/w", 9, "champion_merge").is_none());
    let after = 202 + DEFAULT_SOFT_AFFINITY.as_secs();
    t.heartbeat(at(after), C, &hb(C, vec![], 8));
    granted_id(&t.claim(at(after), C, "acme/w", 9, "champion_merge"));
}

#[test]
fn a_host_lost_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(t.release_outcome(at(150), A, &id, HOST_LOST_OUTCOME));
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(t.cooldown(at(150), "acme/w", 9, "builder").is_none(), "no hold armed");
    let next = t.claim(at(151), B, "acme/w", 9, "builder");
    assert_eq!(
        lineage_of(&next),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::HostLost,
        }),
        "#12875: the next grant names the lost assignment"
    );
}

/// #13966: a step that died because its api-key seat was exhausted releases
/// `provider_exhausted` — the row ends, nothing is held, and the next draw
/// (which falls through to the next runtime) may take the item at once.
#[test]
fn a_provider_exhausted_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(t.release_outcome(at(150), A, &id, PROVIDER_EXHAUSTED_OUTCOME));
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(t.cooldown(at(150), "acme/w", 9, "builder").is_none(), "no hold armed");
    let next = t.claim(at(151), B, "acme/w", 9, "builder");
    assert_eq!(
        lineage_of(&next),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::Released,
        }),
        "#12875: the lineage reads the ordinary release, not a host loss"
    );
}

/// #13966: exhausted releases never climb the no-progress ladder (contrast
/// the `noop` shape, whose release arms the first rung), and an exhausted
/// release clears no hold another outcome armed — it is not progress.
#[test]
fn exhausted_releases_never_climb_the_ladder_nor_clear_other_holds() {
    let mut t = three_hosts(at(100));
    for host in [A, B, C, A] {
        let id = granted_id(&t.claim(at(100), host, "acme/w", 9, "builder"));
        assert!(t.release_outcome(at(100), host, &id, PROVIDER_EXHAUSTED_OUTCOME));
        assert!(
            t.cooldown(at(100), "acme/w", 9, "builder").is_none(),
            "no hold after any number of exhausted releases"
        );
    }
    // A noop hold on the item, then an exhausted release of another step on
    // the same item: not progress, so the noop hold survives untouched.
    let id = granted_id(&t.claim(at(101), A, "acme/w", 9, "builder"));
    assert!(t.release_outcome(at(101), A, &id, "noop"));
    assert_eq!(t.cooldown(at(102), "acme/w", 9, "builder").unwrap().streak, 1);
    let id = granted_id(&t.claim(at(102), B, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(102), B, &id, PROVIDER_EXHAUSTED_OUTCOME));
    let c = t
        .cooldown(at(102), "acme/w", 9, "builder")
        .expect("the noop hold stands");
    assert_eq!(c.streak, 1, "exhaustion is not progress: it cleared nothing");
}

/// #16599: a step that ended on its provider's rate limit releases
/// `rate_limited` — like an exhausted seat (#13966), not the item's fault: the
/// row ends, nothing is held, and the next draw may take the item at once.
#[test]
fn a_rate_limited_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert_eq!(
        t.release_ordered(at(150), A, &id, RATE_LIMITED_OUTCOME),
        Released {
            known: true,
            park: false
        }
    );
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(t.cooldown(at(150), "acme/w", 9, "builder").is_none(), "no hold armed");
    let next = t.claim(at(151), B, "acme/w", 9, "builder");
    assert_eq!(
        lineage_of(&next),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::Released,
        }),
        "#12875: the lineage reads the ordinary release"
    );
    // It is its own token, never spelled as the exhaustion's.
    assert_ne!(RATE_LIMITED_OUTCOME, PROVIDER_EXHAUSTED_OUTCOME);
}

#[test]
fn padded_seat_refusals_allow_an_immediate_reclaim() {
    for outcome in [
        SANDBOX_UNAVAILABLE_OUTCOME,
        crate::session_exec::refusal::SEAT_BUSY_REASON,
    ] {
        let mut t = three_hosts(at(100));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
        assert!(t.release_outcome(at(101), A, &id, &format!(" {outcome}\n")));
        granted_id(&t.claim(at(101), B, "acme/w", 9, "builder"));
    }
}

/// #16599: rate-limited releases never climb the no-progress ladder, never
/// count toward the fleet-wide fast-fail park, and neither reset a streak
/// another outcome built nor clear a hold another outcome armed.
#[test]
fn rate_limited_releases_never_climb_any_ladder_nor_clear_other_holds() {
    let mut t = three_hosts(at(100));
    for host in [A, B, C, A] {
        let released = run_release(&mut t, 100, host, 9, RATE_LIMITED_OUTCOME);
        assert!(released.known, "{host}");
        assert!(!released.park, "{host}: never orders the fast-fail park");
        assert!(
            t.cooldown(at(100), "acme/w", 9, "builder").is_none(),
            "no hold after any number of rate-limited releases ({host})"
        );
    }
    assert!(
        !t.fast_fails.contains_key(&("acme/w".to_string(), 9)),
        "a rate limit is not an attributable fast failure"
    );

    // Two fast failures, a rate-limited release in between, and the third:
    // the streak the two built was neither advanced nor reset by it, so the
    // third still orders the park. (Each claim is past the hold the previous
    // fast failure armed, as in the fast-fail tests below.)
    assert!(!run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME).park);
    assert!(!run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME).park);
    assert!(run_release(&mut t, 9_300, C, 5, RATE_LIMITED_OUTCOME).known);
    assert!(
        t.fast_fails
            .get(&("acme/w".to_string(), 5))
            .is_some_and(|tally| tally.count == 2),
        "the streak stands as the two fast failures left it"
    );
    assert!(
        run_release(&mut t, 9_301, A, 5, FAST_FAIL_OUTCOME).park,
        "the third attributable fast failure orders the park"
    );

    // A noop hold on the item survives a rate-limited release of another
    // step on it: not progress, so it cleared nothing.
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(101), A, "acme/w", 9, "builder"));
    assert!(t.release_outcome(at(101), A, &id, "noop"));
    assert_eq!(t.cooldown(at(102), "acme/w", 9, "builder").unwrap().streak, 1);
    let id = granted_id(&t.claim(at(102), B, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(102), B, &id, RATE_LIMITED_OUTCOME));
    let c = t
        .cooldown(at(102), "acme/w", 9, "builder")
        .expect("the noop hold stands");
    assert_eq!(c.streak, 1, "a rate limit is not progress: it cleared nothing");
}

/// #14506: a step whose seat's sandbox refused every tool call releases
/// `sandbox_unavailable` (#14455) — the seat's fault, like an exhausted seat.
/// The row ends, nothing is held, and the next draw may take the item at once.
#[test]
fn a_sandbox_unavailable_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(t.release_outcome(at(150), A, &id, SANDBOX_UNAVAILABLE_OUTCOME));
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(t.cooldown(at(150), "acme/w", 9, "builder").is_none(), "no hold armed");
    let next = t.claim(at(151), B, "acme/w", 9, "builder");
    assert_eq!(
        lineage_of(&next),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::Released,
        }),
        "#12875: the lineage reads the ordinary release"
    );
}

/// #16588: a Champion merge step whose session could not reach the status
/// broker its target requires releases `broker_unavailable` — the placement's
/// fault, not the item's. The row ends, nothing is held, and the next draw (on
/// a worker with a host-checkout session) may take the item at once.
#[test]
fn a_broker_unavailable_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(150), A, &id, BROKER_UNAVAILABLE_OUTCOME));
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(t.cooldown(at(150), "acme/w", 9, "champion_merge").is_none(), "no hold armed");
    let next = t.claim(at(151), B, "acme/w", 9, "champion_merge");
    assert_eq!(
        lineage_of(&next),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::Released,
        }),
        "#12875: the lineage reads the ordinary release"
    );
}

/// #16710: a private seat's refusal of a protected merge ends the row and
/// holds nothing, so a worker with a host checkout may take the item at once.
#[test]
fn a_host_checkout_required_release_ends_the_row_and_holds_nothing() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 50, A, 9, FAST_FAIL_OUTCOME);
    let streak = t
        .fast_fails
        .get(&("acme/w".to_string(), 9))
        .map(|f| f.count);
    let id = granted_id(&t.claim(at(9_000), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(9_050), A, &id, HOST_CHECKOUT_REQUIRED_OUTCOME));
    assert!(t.row("acme/w", 9).is_none(), "the row ends at once");
    assert!(
        t.cooldown(at(9_050), "acme/w", 9, "champion_merge")
            .is_none(),
        "no hold armed"
    );
    let after = t
        .fast_fails
        .get(&("acme/w".to_string(), 9))
        .map(|f| f.count);
    assert_eq!(after, streak, "the failure streak is neither counted nor reset");
    granted_id(&t.claim(at(9_051), B, "acme/w", 9, "champion_merge"));
}

/// #16588: a placement miss never climbs the no-progress ladder, and it is not
/// progress either — an item's fast-fail streak is neither counted nor reset,
/// so the next failure that *is* the item's is still the third.
#[test]
fn broker_unavailable_releases_never_climb_the_ladder_nor_touch_the_streak() {
    let mut t = three_hosts(at(100));
    for host in [A, B, C, A] {
        assert!(!run_release(&mut t, 100, host, 7, BROKER_UNAVAILABLE_OUTCOME).park);
        assert!(
            t.cooldown(at(100), "acme/w", 7, "builder").is_none(),
            "no hold after any number of placement misses"
        );
    }
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    let key = ("acme/w".to_string(), 5);
    assert!(!run_release(&mut t, 9_300, C, 5, BROKER_UNAVAILABLE_OUTCOME).park);
    assert_eq!(t.fast_fails[&key].count, 2, "still the two attributable failures");
    assert!(run_release(&mut t, 20_000, A, 5, FAST_FAIL_OUTCOME).park);
    assert_eq!(t.fast_fails[&key].count, 3);
}

#[test]
fn a_release_the_table_does_not_know_arms_nothing() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(!t.release_outcome(at(100), B, &id, "noop"), "another host's id");
    assert!(!t.release_outcome(at(100), A, "a-nope", "noop"));
    assert!(t.cooldown(at(100), "acme/w", 9, "builder").is_none());
}

#[test]
fn the_ladder_is_configurable_and_a_zero_rung_holds_nothing() {
    let policy = Policy::default().with_no_progress([Duration::ZERO; 4]);
    let mut t = Table::new("epoch-0001", policy, at(0), BTreeSet::new());
    assert!(!t.in_grace(at(90)));
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(100), A, &id, "noop"));
    granted_id(&t.claim(at(101), A, "acme/w", 9, "judge"));

    let p = Policy::default();
    assert_eq!(p.no_progress, DEFAULT_NO_PROGRESS_LADDER);
    assert_eq!(p.no_progress_hold(1), Duration::from_secs(1800));
    assert_eq!(p.no_progress_hold(4), Duration::from_secs(86_400));
    assert_eq!(p.no_progress_hold(99), Duration::from_secs(86_400));
    assert_eq!(
        Policy::for_lease_ttl_minutes(30.0, DEFAULT_GRACE).no_progress,
        DEFAULT_NO_PROGRESS_LADDER
    );
}

#[test]
fn a_streak_is_forgotten_a_last_rung_after_its_hold_ends() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(100), A, &id, "noop"));
    // Long after: the streak is gone, so the next hold is the first rung.
    let later = 100 + 1800 + 86_400;
    t.expire(at(later));
    t.heartbeat(at(later), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(later), A, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(later), A, &id, "noop"));
    assert_eq!(t.cooldown(at(later), "acme/w", 9, "judge").unwrap().streak, 1);
}

#[test]
fn a_ci_wait_release_holds_flat_and_never_climbs_the_ladder() {
    let mut t = three_hosts(at(100));
    // Repeated CI-wait releases stay at the flat hold, not 30 min / 2 h / ...
    let mut now = 100;
    for host in [A, B, C, A] {
        t.heartbeat(at(now), host, &hb(host, vec![], 8));
        let id = granted_id(&t.claim(at(now), host, "acme/w", 9, "judge"));
        assert!(t.release_outcome(at(now), host, &id, CI_WAIT_OUTCOME));
        let c = t.cooldown(at(now), "acme/w", 9, "judge").unwrap();
        assert_eq!((c.until, c.streak), (at(now + 300), 0));
        assert!(matches!(
            t.claim(at(now + 299), B, "acme/w", 9, "judge"),
            ClaimDecision::Refused { .. }
        ));
        now += 300;
    }
    granted_id(&t.claim(at(now), B, "acme/w", 9, "judge"));
}

#[test]
fn a_ci_wait_release_keeps_the_streak_and_a_longer_hold() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(100), A, &id, "noop"));
    // The 30 min hold ends at 1900; claim just after and wait on CI.
    t.heartbeat(at(1900), B, &hb(B, vec![], 8));
    let id = granted_id(&t.claim(at(1900), B, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(1900), B, &id, CI_WAIT_OUTCOME));
    let c = t.cooldown(at(1900), "acme/w", 9, "champion_merge").unwrap();
    assert_eq!((c.until, c.streak), (at(1900 + 300), 1), "streak kept");
}

// ------------------------------------------- `ci_pending` refuse (#15981)

#[test]
fn a_ci_pending_refuse_drops_the_row_and_arms_the_flat_ci_wait_hold() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    // Another host cannot refuse A's assignment, and that arms nothing.
    assert_eq!(t.refuse(at(101), B, &id, CI_PENDING_REASON), RefuseOutcome::Unknown);
    assert!(t.row("acme/w", 9).is_some(), "the row is still A's");
    assert!(t.cooldown(at(101), "acme/w", 9, "judge").is_none());
    // The owner's refuse drops the row like any stale reason, and arms the
    // flat `ci_wait` hold for the refused assignment, not a ladder rung.
    assert_eq!(t.refuse(at(101), A, &id, CI_PENDING_REASON), RefuseOutcome::Dropped);
    assert!(t.row("acme/w", 9).is_none(), "the row itself is gone");
    let c = t.cooldown(at(101), "acme/w", 9, "judge").unwrap();
    assert_eq!(c.until, at(101 + 300));
    assert_eq!(c.streak, 0);
    assert_eq!(c.set_by_outcome, CI_WAIT_OUTCOME);
    assert_eq!(c.set_by_assignment_id, id);
    // Every host, the refuser included, is refused by the hold itself, with
    // the remaining time as the retry.
    for host in [A, B, C] {
        let (d, cooled) = t.claim_traced(at(200), host, "acme/w", 9, "judge");
        assert_eq!(refusal(&d), (RefusalReason::Held, None), "{host}");
        assert_eq!(retry(&d), 201, "{host}");
        assert_eq!(
            cooled.as_ref().map(|c| c.set_by_outcome.as_str()),
            Some(CI_WAIT_OUTCOME),
            "{host}"
        );
    }
    assert!(matches!(
        t.claim(at(400), C, "acme/w", 9, "judge"),
        ClaimDecision::Refused { .. }
    ));
    // Another step on the item is free.
    granted_id(&t.claim(at(400), B, "acme/w", 9, "builder"));
    let other = t.row("acme/w", 9).unwrap().assignment_id.clone();
    assert!(t.release(B, &other));
    // At the hold's end the triple is claimable again.
    granted_id(&t.claim(at(401), C, "acme/w", 9, "judge"));
}

#[test]
fn every_other_refuse_reason_still_drops_the_row_and_arms_nothing() {
    assert!(REFUSE_REASONS.contains(&CI_PENDING_REASON));
    let mut t = three_hosts(at(100));
    let mut item = 0;
    for reason in REFUSE_REASONS
        .iter()
        .filter(|r| **r != REFUSE_CLAIM_LOST && **r != CI_PENDING_REASON)
    {
        item += 1;
        let id = granted_id(&t.claim(at(100), A, "acme/w", item, "judge"));
        assert_eq!(t.refuse(at(101), A, &id, reason), RefuseOutcome::Dropped, "{reason}");
        assert!(t.row("acme/w", item).is_none(), "{reason}");
        assert!(t.cooldown(at(101), "acme/w", item, "judge").is_none(), "{reason}");
        // Offerable again at once.
        granted_id(&t.claim(at(102), B, "acme/w", item, "judge"));
    }
    assert!(item >= 3, "the reason list shrank: {item}");
}

#[test]
fn a_ci_pending_refuse_keeps_the_streak_and_a_longer_hold() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "champion_merge"));
    assert!(t.release_outcome(at(100), A, &id, "noop"));
    // The 30 min hold ends at 1900; claim just after and find CI still running.
    t.heartbeat(at(1900), B, &hb(B, vec![], 8));
    let id = granted_id(&t.claim(at(1900), B, "acme/w", 9, "champion_merge"));
    assert_eq!(t.refuse(at(1900), B, &id, CI_PENDING_REASON), RefuseOutcome::Dropped);
    let c = t.cooldown(at(1900), "acme/w", 9, "champion_merge").unwrap();
    assert_eq!((c.until, c.streak), (at(1900 + 300), 1), "streak kept");

    // A longer hold already in force is not shortened: a host running the
    // step outside fleet mode lists it live inside the 30 min hold.
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    assert!(t.release_outcome(at(100), A, &id, "noop"));
    t.heartbeat(at(200), B, &hb(B, vec![live("acme/w", 9, "judge", Some("outside-1"))], 8));
    assert_eq!(t.refuse(at(210), B, "outside-1", CI_PENDING_REASON), RefuseOutcome::Dropped);
    let c = t.cooldown(at(210), "acme/w", 9, "judge").unwrap();
    assert_eq!(
        (c.until, c.streak, c.set_by_outcome.as_str()),
        (at(1900), 1, "noop"),
        "the release's hold stands"
    );
}

#[test]
fn a_ci_pending_refuse_arms_nothing_when_ci_wait_is_zero() {
    let policy = Policy {
        ci_wait: Duration::ZERO,
        ..Policy::default()
    };
    let mut t = Table::new("epoch-0001", policy, at(0), BTreeSet::new());
    assert!(!t.in_grace(at(90)));
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    assert_eq!(t.refuse(at(101), A, &id, CI_PENDING_REASON), RefuseOutcome::Dropped);
    assert!(t.row("acme/w", 9).is_none());
    assert!(t.cooldown(at(101), "acme/w", 9, "judge").is_none());
    granted_id(&t.claim(at(102), A, "acme/w", 9, "judge"));
}

#[test]
fn only_a_hold_refusal_is_traced_as_cooled() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "judge"));
    // Another host's live claim: held, but not by the hold.
    let (d, cooled) = t.claim_traced(at(110), B, "acme/w", 9, "judge");
    assert_eq!(refusal(&d).0, RefusalReason::Held);
    assert!(cooled.is_none());
    assert!(t.release_outcome(at(120), A, &id, "noop"));
    let (d, cooled) = t.claim_traced(at(130), B, "acme/w", 9, "judge");
    assert_eq!(refusal(&d).0, RefusalReason::Held);
    let hold = cooled.unwrap();
    assert_eq!(hold.streak, 1);
    assert_eq!(hold.set_by_outcome, "noop");
    assert_eq!(hold.set_by_assignment_id, id);
}

fn lineage_of(d: &ClaimDecision) -> Option<Lineage> {
    match d {
        ClaimDecision::Granted { lineage, .. } => lineage.clone(),
        other => panic!("expected a grant, got {other:?}"),
    }
}

/// #12875: an expired assignment is reported with its identity, a held row
/// is not, and the next grant names the expired one.
#[test]
fn an_expired_assignment_is_reported_and_the_next_grant_names_it() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let first = t.claim(at(100), A, "acme/w", 7, "builder");
    assert_eq!(lineage_of(&first), None, "a first grant carries no lineage");
    let id = granted_id(&first);
    // A held row (an item someone outside fleet mode owns) is not an assignment.
    let lost = granted_id(&t.claim(at(100), A, "acme/w", 8, "builder"));
    t.refuse(at(100), A, &lost, REFUSE_CLAIM_LOST);
    let ttl = Policy::default().assignment_ttl.as_secs();
    t.expire(at(100 + ttl));
    let rows = t.take_expired();
    assert_eq!(
        rows,
        vec![ExpiredAssignment {
            host: Some(A.into()),
            repo: "acme/w".into(),
            item: 7,
            step: "builder".into(),
            assignment_id: id.clone(),
            merge_slot_holder: None,
        }]
    );
    assert!(t.take_expired().is_empty(), "drained once");
    let again = t.claim(at(100 + ttl), B, "acme/w", 7, "builder");
    assert_eq!(
        lineage_of(&again),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: id,
            prev_end: PrevEnd::Expired,
        })
    );
}

/// #12875: an expiry found inside a claim is still reported.
#[test]
fn an_expiry_inside_a_claim_is_not_lost() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 7, "builder"));
    let ttl = Policy::default().assignment_ttl.as_secs();
    let d = t.claim(at(100 + ttl), A, "acme/w", 7, "builder");
    assert_eq!(lineage_of(&d).map(|l| l.prev_assignment_id), Some(id.clone()));
    assert_eq!(t.take_expired().len(), 1);
}

/// #12875: a release is `released`, the attempt counts every earlier end,
/// and a renewal is not a new attempt.
#[test]
fn a_release_is_recorded_and_a_renewal_is_not_an_attempt() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    let one = granted_id(&t.claim(at(100), A, "acme/w", 7, "builder"));
    let renewed = t.claim(at(110), A, "acme/w", 7, "builder");
    assert!(matches!(renewed, ClaimDecision::Granted { renewed: true, .. }));
    assert_eq!(lineage_of(&renewed), None);
    assert!(t.release_outcome(at(120), A, &one, "verdict"));
    let two_d = t.claim(at(130), A, "acme/w", 7, "builder");
    let two = granted_id(&two_d);
    assert_eq!(
        lineage_of(&two_d),
        Some(Lineage {
            attempt: 1,
            prev_assignment_id: one,
            prev_end: PrevEnd::Released,
        })
    );
    assert!(t.release_outcome(at(140), A, &two, "verdict"));
    let three = t.claim(at(150), A, "acme/w", 7, "builder");
    assert_eq!(lineage_of(&three).map(|l| l.attempt), Some(2));
    // Another step on the same item is its own triple.
    assert_eq!(lineage_of(&t.claim(at(150), B, "acme/w", 9, "judge")), None);
}

/// #12875: the record is bounded by size and by age.
#[test]
fn the_lineage_record_is_bounded() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    for item in 0..(LINEAGE_MAX as u64 + 10) {
        let id = granted_id(&t.claim(at(100), A, "acme/w", item, "builder"));
        assert!(t.release_outcome(at(101 + item), A, &id, "verdict"));
    }
    assert_eq!(t.lineage.len(), LINEAGE_MAX);
    assert!(
        !t.lineage
            .contains_key(&("acme/w".to_string(), 0, "builder".to_string())),
        "the oldest end is evicted first"
    );
    t.expire(at(100 + LINEAGE_MAX as u64 + 20 + LINEAGE_MAX_AGE.as_secs()));
    assert!(t.lineage.is_empty(), "records age out");
}

#[test]
fn a_live_row_refusal_names_the_holders_assignment_and_a_cooldown_names_none() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 1, "builder"));
    let holder = |d: ClaimDecision| match d {
        ClaimDecision::Refused {
            reason: RefusalReason::Held,
            holder_assignment_id,
            ..
        } => holder_assignment_id,
        other => panic!("expected a held refusal, got {other:?}"),
    };
    assert_eq!(holder(t.claim(at(101), B, "acme/w", 1, "builder")), Some(id));
    // A refusal that is not a live-row hold carries none.
    let d = t.claim(at(101), B, "acme/w", 2, "nonsense");
    assert!(
        matches!(
            d,
            ClaimDecision::Refused {
                holder_assignment_id: None,
                ..
            }
        ),
        "{d:?}"
    );
}

/// #12873: the gauge snapshot. A fresh host reports its slots, live count
/// and oldest start; a host whose heartbeat went stale keeps only its row
/// counts; a host never heard from has nothing; a held row is fleet-wide.
#[test]
fn the_gauge_snapshot_separates_rows_from_what_hosts_report() {
    let mut t = open_table();
    let start = |s: &str| Some(s.parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    let mut early = live("acme/w", 1, "judge", None);
    early.started_at = start("2026-10-20T10:00:00Z");
    let mut late = live("acme/w", 2, "builder", None);
    late.started_at = start("2026-10-20T11:00:00Z");
    t.heartbeat(at(100), A, &hb(A, vec![early, late], 3));
    granted_id(&t.claim(at(100), A, "acme/w", 3, "doctor"));
    // B heartbeats an old-worker step (no start), then goes silent.
    t.heartbeat(at(100), B, &hb(B, vec![live("acme/w", 4, "judge", None)], 2));
    // A held row: a granted item lost the forge order.
    let id = granted_id(&t.claim(at(100), A, "acme/w", 5, "judge"));
    t.refuse(at(100), A, &id, crate::fleet_dispatch::proto::REFUSE_CLAIM_LOST);

    let g = t.host_gauges(at(150), HEARTBEAT_FRESH);
    assert_eq!(g.held, 1);
    let a = &g.hosts[A];
    assert_eq!((a.granted, a.live), (1, 2));
    let reported = a.reported.as_ref().unwrap();
    assert_eq!((reported.free_slots, reported.live_reported), (3, 2));
    assert_eq!(reported.oldest_live_started_at, start("2026-10-20T10:00:00Z"));
    let b = &g.hosts[B];
    assert_eq!((b.granted, b.live), (0, 1));
    assert_eq!(b.reported.as_ref().unwrap().oldest_live_started_at, None, "no start sent");

    // A heartbeats again; B's last heartbeat is now stale.
    t.heartbeat(at(250), A, &hb(A, vec![], 4));
    let g = t.host_gauges(at(250), HEARTBEAT_FRESH);
    let b = &g.hosts[B];
    assert_eq!((b.granted, b.live), (0, 1), "a silent host keeps its stale rows");
    assert_eq!(b.reported, None, "a stale host reports nothing, never 0");
    let a = g.hosts[A].reported.as_ref().unwrap();
    assert_eq!((a.free_slots, a.live_reported), (4, 0));
    assert_eq!(a.oldest_live_started_at, None, "nothing live, no start");
    assert!(!g.hosts.contains_key("worker-never"), "an unknown host has no entry");

    // Once B's rows expire, B drops out entirely.
    let g = t.host_gauges(at(2000), HEARTBEAT_FRESH);
    t.expire(at(2000));
    let g_after = t.host_gauges(at(2000), HEARTBEAT_FRESH);
    assert!(g.hosts.contains_key(B));
    assert!(!g_after.hosts.contains_key(B));
}

#[test]
fn a_heartbeat_built_before_a_release_does_not_resurrect_the_merge_slot() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    t.heartbeat(at(100), B, &hb(B, vec![], 8));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 10, "champion_merge"));
    assert!(t.release_outcome(at(110), A, &id, "noop"));
    // The heartbeat was built while the step still ran.
    t.heartbeat(at(111), A, &hb(A, vec![live("acme/w", 10, "champion_merge", Some(&id))], 8));
    assert!(t.row("acme/w", 10).is_none());
    assert_eq!(t.merge_holder("acme/w"), None);
    granted_id(&t.claim(at(112), B, "acme/w", 11, "champion_merge"));
}

#[test]
fn a_heartbeat_naming_an_expired_assignment_does_not_resurrect_it() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 10, "champion_merge"));
    let late = at(100 + 3600);
    t.expire(late);
    t.heartbeat(late, A, &hb(A, vec![live("acme/w", 10, "champion_merge", Some(&id))], 8));
    assert!(t.row("acme/w", 10).is_none());
}

#[test]
fn a_heartbeat_naming_an_id_this_captain_never_saw_is_still_adopted() {
    let mut t = open_table();
    t.heartbeat(
        at(100),
        A,
        &hb(A, vec![live("acme/w", 10, "champion_merge", Some("a-old-1"))], 8),
    );
    assert_eq!(t.merge_holder("acme/w"), Some("a-old-1"));
}

#[test]
fn ended_ids_are_forgotten_after_their_age_and_bounded() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 8));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 10, "judge"));
    assert!(t.release_outcome(at(101), A, &id, "noop"));
    let later = at(101).plus(ENDED_ID_MAX_AGE).plus(Duration::from_secs(1));
    t.expire(later);
    t.heartbeat(later, A, &hb(A, vec![live("acme/w", 10, "judge", Some(&id))], 8));
    assert!(t.row("acme/w", 10).is_some(), "an old id is adopted again");
    for n in 0..(LINEAGE_MAX + 5) {
        let key = ("r".to_string(), n as u64);
        let row = Row {
            host: Some(A.into()),
            step: "judge".into(),
            assignment_id: format!("x-{n}"),
            state: RowState::Live,
            granted: true,
            deadline: later,
        };
        t.note_ended(&key, &row, PrevEnd::Released, later);
    }
    assert!(t.ended_ids.len() <= LINEAGE_MAX);
}

// ---- #13919: the fleet-wide fast-fail streak and its park order ----

/// Claim `item` as `step` on `host` at `now` (past any hold), release it with
/// `outcome`; the release's answer.
fn run_release(t: &mut Table, now: u64, host: &str, item: u64, outcome: &str) -> Released {
    t.heartbeat(at(now), host, &hb(host, vec![], 8));
    let id = granted_id(&t.claim(at(now), host, "acme/w", item, "builder"));
    t.release_ordered(at(now), host, &id, outcome)
}

#[test]
fn an_item_fast_failing_on_three_hosts_is_ordered_parked_once_by_the_third() {
    let mut t = three_hosts(at(100));
    // #11930: three hosts, each one fast failure, each past the previous hold.
    assert!(!run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME).park);
    assert!(!run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME).park);
    let third = run_release(&mut t, 9_300, C, 5, FAST_FAIL_OUTCOME);
    assert_eq!(
        third,
        Released {
            known: true,
            park: true
        }
    );
    // Further claims are refused while the park stands.
    t.heartbeat(at(12_000), A, &hb(A, vec![], 8));
    let d = t.claim(at(12_000), A, "acme/w", 5, "builder");
    assert_eq!(refusal(&d).0, RefusalReason::Held);
    let ClaimDecision::Refused { retry_after_s, .. } = d else {
        unreachable!()
    };
    assert_eq!(
        retry_after_s,
        9_300 + FAST_FAIL_PARK_HOLD.as_secs() - 12_000,
        "retry when the order lapses"
    );
    let d = t.claim(at(12_000), A, "acme/w", 5, "judge");
    assert_eq!(refusal(&d).0, RefusalReason::Held, "any step of the item");
    // Another item is untouched.
    granted_id(&t.claim(at(12_000), A, "acme/w", 6, "builder"));
}

/// Three fast failures of item 5 on three hosts, the third at 9 300: ordered.
fn ordered_park() -> Table {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    assert!(run_release(&mut t, 9_300, C, 5, FAST_FAIL_OUTCOME).park);
    t
}

/// Whether the park order refuses item 5 at `now`. Asked as a `judge` claim:
/// the order refuses every step of the item, while the no-progress hold the
/// three Builder failures also set is the `builder` step's alone.
fn order_refuses(t: &mut Table, now: u64) -> bool {
    t.heartbeat(at(now), A, &hb(A, vec![], 8));
    match t.claim(at(now), A, "acme/w", 5, "judge") {
        ClaimDecision::Refused { reason, .. } => {
            assert_eq!(reason, RefusalReason::Held);
            true
        }
        _ => false,
    }
}

/// The hold must not outlive the park (the Judge's finding on #13964): a park
/// that ended (TTL expiry, an operator's clear) ends the hold at once.
#[test]
fn a_park_that_ended_ends_the_hold_and_the_streak() {
    let mut t = ordered_park();
    let now = 9_300 + FAST_FAIL_PARK_HOLD.as_secs() - 60;
    assert!(order_refuses(&mut t, now));
    assert!(
        t.end_fast_fail_park("acme/w", 5, ParkEndCause::Expired),
        "there was an order to end"
    );
    assert!(!t.end_fast_fail_park("acme/w", 5, ParkEndCause::Expired), "and it is gone");
    assert!(
        !t.end_fast_fail_park("acme/w", 6, ParkEndCause::Expired),
        "another item had none"
    );
    assert!(t.fast_fails.is_empty(), "a later streak counts from zero");
    assert!(!order_refuses(&mut t, now), "drawable again, by any host");
}

/// Whether a `builder` claim for item 5 is refused at `now` (#14047): the
/// step the three failed Builder releases of `ordered_park` put a no-progress
/// hold on.
fn builder_refused(t: &mut Table, now: u64) -> bool {
    t.heartbeat(at(now), A, &hb(A, vec![], 8));
    match t.claim(at(now), A, "acme/w", 5, "builder") {
        ClaimDecision::Refused { reason, .. } => {
            assert_eq!(reason, RefusalReason::Held);
            true
        }
        _ => false,
    }
}

/// #14047: an operator's clear lifts the no-progress hold the failed Builder
/// releases set, for the item's every step, where it was refused before.
#[test]
fn an_operator_clear_lifts_the_no_progress_hold() {
    let mut t = ordered_park();
    // Third failure at 9 300 → the 6 h step; well past the park order's hold.
    let now = 9_300 + FAST_FAIL_PARK_HOLD.as_secs() + 600;
    assert!(builder_refused(&mut t, now), "refused `held` before the clear");
    assert!(t.end_fast_fail_park("acme/w", 5, ParkEndCause::Cleared));
    assert!(!builder_refused(&mut t, now), "granted right after the clear");
    assert!(
        !t.end_fast_fail_park("acme/w", 5, ParkEndCause::Cleared),
        "a second clear finds nothing"
    );
}

/// #14047: a TTL expiry ends the park but not the ladder's hold: otherwise an
/// automatic release would defeat a 6 h/24 h backoff and a hopeless item
/// would loop.
#[test]
fn a_ttl_expiry_leaves_the_no_progress_hold_standing() {
    let mut t = ordered_park();
    let now = 9_300 + FAST_FAIL_PARK_HOLD.as_secs() - 60;
    assert!(order_refuses(&mut t, now), "the order stands");
    assert!(builder_refused(&mut t, now));
    assert!(t.end_fast_fail_park("acme/w", 5, ParkEndCause::Expired), "the order ended");
    assert!(!order_refuses(&mut t, now), "the park order is gone");
    assert!(builder_refused(&mut t, now), "the no-progress hold stands");
}

/// #14047 edge cases: a clear on an item with nothing to forget is not an
/// error; a clear that finds only a hold (no streak) still lifts it; a
/// fourth-failure 24 h hold goes too; another item and its hold are untouched.
#[test]
fn a_clear_with_only_a_hold_or_none_or_a_24h_hold() {
    let mut t = three_hosts(at(100));
    assert!(!t.end_fast_fail_park("acme/w", 5, ParkEndCause::Cleared), "nothing to forget");
    // Four `failed` releases, each past the previous hold (30 min, 2 h, 6 h):
    // no fast-fail streak, a 24 h builder hold from the fourth.
    for (at_s, host) in [(100, A), (2_000, B), (9_300, C), (31_000, A)] {
        run_release(&mut t, at_s, host, 5, "failed");
    }
    run_release(&mut t, 31_000, B, 6, "failed");
    assert!(t.fast_fails.is_empty(), "only a no-progress hold exists");
    let now = 32_000;
    assert!(builder_refused(&mut t, now), "the 24 h step outlasts the 6 h one");
    assert!(t.end_fast_fail_park("acme/w", 5, ParkEndCause::Cleared), "the hold was known");
    assert!(!builder_refused(&mut t, now));
    assert!(
        t.cooldown(at(now), "acme/w", 6, "builder").is_some(),
        "another item keeps its hold"
    );
}

/// A park-ended call that never arrives: the order lapses by itself one
/// default quarantine TTL after it was made, not after the 24 h streak age.
#[test]
fn an_order_lapses_after_the_default_quarantine_ttl() {
    assert_eq!(
        FAST_FAIL_PARK_HOLD.as_secs(),
        crate::sweep_registry::DEFAULT_QUARANTINE_TTL_SECS
    );
    let mut t = ordered_park();
    let lapse = 9_300 + FAST_FAIL_PARK_HOLD.as_secs();
    assert!(order_refuses(&mut t, lapse - 1));
    assert!(!order_refuses(&mut t, lapse));
    // The streak went with the order: the next fast failure is a first one.
    let key = ("acme/w".to_string(), 5);
    assert!(!t.note_fast_fail(&key, at(lapse), FAST_FAIL_OUTCOME));
    assert_eq!(t.fast_fails[&key].count, 1);
}

/// A step that was already running when the park was ordered releases
/// `fast_fail` afterwards: no second order, and the hold still runs from the
/// order, not from that release.
#[test]
fn a_late_fast_fail_release_does_not_extend_the_hold() {
    let mut t = ordered_park();
    let key = ("acme/w".to_string(), 5);
    assert!(!t.note_fast_fail(&key, at(12_000), FAST_FAIL_OUTCOME));
    let lapse = 9_300 + FAST_FAIL_PARK_HOLD.as_secs();
    assert!(order_refuses(&mut t, lapse - 1));
    assert!(!order_refuses(&mut t, lapse));
}

#[test]
fn a_duplicate_or_retried_release_orders_no_second_park() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    t.heartbeat(at(9_300), C, &hb(C, vec![], 8));
    let id = granted_id(&t.claim(at(9_300), C, "acme/w", 5, "builder"));
    assert!(t.release_ordered(at(9_300), C, &id, FAST_FAIL_OUTCOME).park);
    // The retry finds no row: unknown, no order.
    assert_eq!(
        t.release_ordered(at(9_301), C, &id, FAST_FAIL_OUTCOME),
        Released {
            known: false,
            park: false
        }
    );
}

#[test]
fn a_progressing_or_other_release_resets_the_streak() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    // A progressing release (also clears the holds) restarts the count.
    assert!(!run_release(&mut t, 9_300, C, 5, "verdict").park);
    assert!(!run_release(&mut t, 9_400, A, 5, FAST_FAIL_OUTCOME).park);
    // A plain (non-attributable) failure restarts it too.
    assert!(!run_release(&mut t, 20_000, B, 5, "failed").park);
    assert!(!run_release(&mut t, 90_000, C, 5, FAST_FAIL_OUTCOME).park);
    assert!(!run_release(&mut t, 180_000, A, 5, FAST_FAIL_OUTCOME).park);
}

#[test]
fn ci_wait_and_host_lost_leave_the_streak_alone() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    assert!(!run_release(&mut t, 9_300, C, 5, HOST_LOST_OUTCOME).park);
    // `ci_wait` is neutral too. It sets its own short hold, so the next draw
    // is past it.
    assert!(!run_release(&mut t, 9_400, B, 5, CI_WAIT_OUTCOME).park);
    // And a provider seat that ran out (#13966): not the item's fault.
    assert!(!run_release(&mut t, 15_000, C, 5, PROVIDER_EXHAUSTED_OUTCOME).park);
    assert!(run_release(&mut t, 20_000, A, 5, FAST_FAIL_OUTCOME).park);
}

/// #14506: a seat whose sandbox refused every tool call is not the item's
/// failure, so its release (`sandbox_unavailable`, #14455) leaves an existing
/// fast-fail streak exactly as it was — never counted, never reset — and the
/// next failure that *is* the item's is still the third. The ledger already
/// charges such a step nothing; before this the captain counted it a
/// `fast_fail`, and a broken seat parked whatever issues were drawn onto it.
#[test]
fn a_sandbox_unavailable_release_leaves_the_streak_for_the_next_real_fast_fail() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    let key = ("acme/w".to_string(), 5);
    // The third draw lands on a seat whose sandbox refuses: nothing counted.
    assert!(!run_release(&mut t, 9_300, C, 5, SANDBOX_UNAVAILABLE_OUTCOME).park);
    assert_eq!(t.fast_fails[&key].count, 2, "the streak is the two attributable failures");
    // However many seats refuse in a row: still nothing counted, never a park.
    for (now, host) in [(9_400, A), (9_500, B), (9_600, C)] {
        assert!(!run_release(&mut t, now, host, 5, SANDBOX_UNAVAILABLE_OUTCOME).park);
        assert_eq!(t.fast_fails[&key].count, 2, "at {now}");
    }
    // The next item-attributable fast failure is the third: ordered, once,
    // and the order refuses the item like any park.
    assert!(run_release(&mut t, 20_000, A, 5, FAST_FAIL_OUTCOME).park);
    assert_eq!(t.fast_fails[&key].count, 3);
    assert!(order_refuses(&mut t, 20_001), "the park order stands");
}

/// #14506: a sandbox refusal never climbs the no-progress ladder, and it is
/// not progress either — a hold another outcome armed on the item stands
/// untouched, rung for rung.
#[test]
fn sandbox_releases_never_climb_the_ladder_nor_clear_other_holds() {
    let mut t = three_hosts(at(100));
    for host in [A, B, C, A] {
        assert!(!run_release(&mut t, 100, host, 7, SANDBOX_UNAVAILABLE_OUTCOME).park);
        assert!(
            t.cooldown(at(100), "acme/w", 7, "builder").is_none(),
            "no hold after any number of sandbox refusals"
        );
    }
    // A noop hold on the item's Builder step, then a sandbox refusal of a
    // Judge step on the same item: the noop hold survives exactly as it was.
    let id = granted_id(&t.claim(at(101), A, "acme/w", 7, "builder"));
    assert!(t.release_outcome(at(101), A, &id, "noop"));
    let before = t.cooldown(at(102), "acme/w", 7, "builder").unwrap();
    assert_eq!(before.streak, 1);
    let id = granted_id(&t.claim(at(102), B, "acme/w", 7, "judge"));
    assert!(t.release_outcome(at(102), B, &id, SANDBOX_UNAVAILABLE_OUTCOME));
    assert_eq!(t.cooldown(at(102), "acme/w", 7, "builder"), Some(before));
    assert!(
        t.cooldown(at(102), "acme/w", 7, "judge").is_none(),
        "the Judge step is held by nothing"
    );
}

/// #14506, a mixed-version fleet: a captain older than the
/// `sandbox_unavailable` outcome reads it as an unknown token — a plain
/// non-progress release, which ends the fast-fail streak and climbs the
/// ladder. That is the degradation `provider_exhausted` already accepted
/// (#13966), and it is no worse than the `fast_fail` a current worker used to
/// send for the same step: that climbed the ladder too, and counted the
/// seat's fault toward the park besides. An older worker is unaffected: it
/// still sends `fast_fail`, which this captain counts as before.
#[test]
fn an_unknown_outcome_is_a_plain_no_progress_release_to_an_older_captain() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    let older_captain_reads = "some_outcome_this_captain_predates";
    assert_eq!(
        run_release(&mut t, 9_300, C, 5, older_captain_reads),
        Released {
            known: true,
            park: false
        }
    );
    assert!(
        !t.fast_fails.contains_key(&("acme/w".to_string(), 5)),
        "an unknown token ends the streak"
    );
    let c = t
        .cooldown(at(9_300), "acme/w", 5, "builder")
        .expect("an unknown token climbs the ladder like a plain failed");
    assert_eq!(c.streak, 3);
    assert_eq!(c.set_by_outcome, older_captain_reads);
}

#[test]
fn a_streak_ages_out_and_so_does_the_order() {
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    // Past the 24 h age bound the old two do not count.
    let late = 2_000 + FAST_FAIL_STREAK_MAX_AGE.as_secs() + 1;
    assert!(!run_release(&mut t, late, C, 5, FAST_FAIL_OUTCOME).park);
    // The age-out sweep drops an unordered streak at its 24 h, an order at
    // its own (shorter) bound.
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    t.expire(at(100 + FAST_FAIL_STREAK_MAX_AGE.as_secs() - 1));
    assert_eq!(t.fast_fails.len(), 1);
    t.expire(at(100 + FAST_FAIL_STREAK_MAX_AGE.as_secs()));
    assert!(t.fast_fails.is_empty());
    let mut t = ordered_park();
    t.expire(at(9_300 + FAST_FAIL_PARK_HOLD.as_secs()));
    assert!(t.fast_fails.is_empty(), "the order and its streak are forgotten");
}

#[test]
fn a_captain_restart_forgets_the_streak() {
    // The accepted gap (ADR-0027): a fresh table counts from zero.
    let mut t = three_hosts(at(100));
    run_release(&mut t, 100, A, 5, FAST_FAIL_OUTCOME);
    run_release(&mut t, 2_000, B, 5, FAST_FAIL_OUTCOME);
    let mut fresh = three_hosts(at(100));
    assert!(!run_release(&mut fresh, 9_300, C, 5, FAST_FAIL_OUTCOME).park);
}

#[test]
fn the_incident_12024_noop_sequence_climbs_the_ladder_and_never_orders_a_park() {
    let mut t = three_hosts(at(100));
    for (now, host) in [(100, A), (2_000, B), (9_300, C), (40_000, A)] {
        assert!(!run_release(&mut t, now, host, 8, "noop").park);
    }
}

// ------------------------------------------- #16601: the rate-limit relaunch hold

/// At the key deadline the owning host can reclaim the assignment even
/// when a peer asks first. An old heartbeat cannot consume the reservation.
#[test]
fn a_rate_limited_release_with_a_relaunch_keeps_the_item_for_its_host() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert_eq!(
        t.release_for_relaunch(at(150), A, &id, RATE_LIMITED_OUTCOME, None, Some(600), None, None),
        Released {
            known: true,
            park: false
        },
        "a rate limit is never an attributable fast failure"
    );
    let row = t.row("acme/w", 9).expect("the row stays for the relaunch");
    assert_eq!(row.host.as_deref(), Some(A));
    assert_eq!(row.step, "builder");
    assert_eq!(row.assignment_id, id);
    assert_eq!(row.state, RowState::Relaunch { ready_at: at(750) });
    assert_eq!(row.deadline, at(750 + RELAUNCH_PICKUP_SECS));
    assert!(
        t.cooldown(at(150), "acme/w", 9, "builder").is_none(),
        "no fleet-wide hold: the host's own relaunch is the point"
    );
    // Another host, during the wait: held by A's row.
    assert_eq!(
        refusal(&t.claim(at(300), B, "acme/w", 9, "builder")),
        (RefusalReason::Held, Some(A.to_string())),
        "a fleet draw on another host does not start the step without the worktree"
    );
    t.heartbeat(at(301), A, &hb(A, vec![live("acme/w", 9, "builder", Some(&id))], 1));
    assert_eq!(refusal(&t.claim(at(749), A, "acme/w", 9, "builder")).0, RefusalReason::Held);
    assert_eq!(refusal(&t.claim(at(750), B, "acme/w", 9, "builder")).0, RefusalReason::Held);
    let ClaimDecision::Granted {
        assignment_id,
        renewed,
        lineage,
        ..
    } = t.claim(at(750), A, "acme/w", 9, "builder")
    else {
        panic!("the host's own claim is re-granted");
    };
    assert_eq!(assignment_id, id);
    assert!(renewed);
    assert_eq!(t.row("acme/w", 9).unwrap().state, RowState::Granted);
    assert!(
        lineage.is_none(),
        "the relaunch re-grants the assignment it had: no new attempt"
    );
    // The host claimed the relaunch but found its seat busy at spawn.
    assert_eq!(
        t.refuse_for_relaunch(at(751), A, &id, "seat_busy", Some(600)),
        RefuseOutcome::Reserved
    );
    assert_eq!(refusal(&t.claim(at(1351), B, "acme/w", 9, "builder")).0, RefusalReason::Held);
    assert_eq!(granted_id(&t.claim(at(1351), A, "acme/w", 9, "builder")), id);
    assert!(t.release_outcome(at(1352), A, &id, "verdict"));
    granted_id(&t.claim(at(1353), B, "acme/w", 9, "judge"));
}

/// The relaunch row is bounded like every row: it ends with its wait, and a
/// host lost in the meantime frees it at once with `host_lost`.
#[test]
fn a_relaunch_row_ends_with_its_wait_and_a_lost_host_frees_it() {
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(
        t.release_for_relaunch(at(150), A, &id, RATE_LIMITED_OUTCOME, None, Some(600), None, None)
            .known
    );
    assert_eq!(refusal(&t.claim(at(749), B, "acme/w", 9, "builder")).0, RefusalReason::Held);
    let end = at(750 + RELAUNCH_PICKUP_SECS);
    assert_eq!(
        t.expire(end),
        Expired {
            assignments: 0,
            holds: 1
        }
    );
    assert!(t.take_expired().is_empty(), "a reservation expiry emits no lost-lease event");
    let ClaimDecision::Granted {
        lineage: Some(prev),
        ..
    } = t.claim(end, B, "acme/w", 9, "builder")
    else {
        panic!("the item is free after the reservation expires");
    };
    assert_eq!(prev.prev_end, PrevEnd::Released);
    assert_eq!(prev.prev_assignment_id, id);

    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(800), A, "acme/w", 10, "builder"));
    assert!(
        t.release_for_relaunch(at(850), A, &id, RATE_LIMITED_OUTCOME, None, Some(600), None, None)
            .known
    );
    assert_eq!(refusal(&t.claim(at(851), B, "acme/w", 10, "builder")).0, RefusalReason::Held);
    assert!(
        t.release_ordered(at(852), A, &id, HOST_LOST_OUTCOME).known,
        "#12876: the lost host's release finds the row it kept"
    );
    granted_id(&t.claim(at(853), B, "acme/w", 10, "builder"));
}

/// Only a `rate_limited` release with a known wait keeps a row. Any other
/// outcome on a release that carries the figure ends the row as before, and
/// a figure past the ceiling is capped.
#[test]
fn only_a_rate_limited_release_keeps_a_relaunch_row() {
    for outcome in [
        PROVIDER_EXHAUSTED_OUTCOME,
        HOST_LOST_OUTCOME,
        "failed",
        "verdict",
    ] {
        let mut t = three_hosts(at(100));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
        assert!(
            t.release_for_relaunch(at(150), A, &id, outcome, None, Some(600), None, None)
                .known
        );
        assert!(
            t.rows()
                .values()
                .all(|row| !(row.host.as_deref() == Some(A) && row.state != RowState::Held)),
            "{outcome}: no row of A's is kept for a relaunch"
        );
    }
    // An exhaustion, a lost host and a verdict leave nothing held either.
    for outcome in [PROVIDER_EXHAUSTED_OUTCOME, HOST_LOST_OUTCOME, "verdict"] {
        let mut t = three_hosts(at(100));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
        assert!(
            t.release_for_relaunch(at(150), A, &id, outcome, None, Some(600), None, None)
                .known
        );
        if release_progressed(outcome) {
            let after = 150 + DEFAULT_SOFT_AFFINITY.as_secs();
            t.heartbeat(at(after), B, &hb(B, vec![], 8));
            granted_id(&t.claim(at(after), B, "acme/w", 9, "builder"));
        } else {
            granted_id(&t.claim(at(151), B, "acme/w", 9, "builder"));
        }
    }
    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(
        t.release_for_relaunch(at(150), A, &id, RATE_LIMITED_OUTCOME, None, None, None, None)
            .known
    );
    granted_id(&t.claim(at(151), B, "acme/w", 9, "builder"));

    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(
        t.release_for_relaunch(at(150), A, &id, RATE_LIMITED_OUTCOME, None, Some(0), None, None)
            .known
    );
    assert_eq!(refusal(&t.claim(at(150), B, "acme/w", 9, "builder")).0, RefusalReason::Held);
    assert_eq!(granted_id(&t.claim(at(150), A, "acme/w", 9, "builder")), id);

    let mut t = three_hosts(at(100));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 9, "builder"));
    assert!(
        t.release_for_relaunch(
            at(150),
            A,
            &id,
            RATE_LIMITED_OUTCOME,
            None,
            Some(u64::MAX),
            None,
            None
        )
        .known
    );
    assert_eq!(t.row("acme/w", 9).unwrap().deadline, at(150 + RELAUNCH_HOLD_MAX_SECS));
}

// ---- #17966: a hold the worker caused ---------------------------------------

const MERGE: &str = "champion_merge";

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

/// `host` runs `champion_merge` on item 9 at `now` (seconds) and releases it
/// there with `outcome`, `gate` and `version`.
fn run_gated(
    t: &mut Table,
    now: u64,
    host: &str,
    outcome: &str,
    gate: Option<&str>,
    version: Option<Version>,
) -> bool {
    let now = at(now);
    t.heartbeat(now, host, &hb(host, vec![], 8));
    let id = granted_id(&t.claim(now, host, "acme/w", 9, MERGE));
    t.release_for_relaunch(now, host, &id, outcome, None, None, gate, version)
        .known
}

fn claim_v(t: &mut Table, now: u64, host: &str, version: Option<Version>) -> ClaimDecision {
    t.claim_with_version(at(now), host, "acme/w", 9, MERGE, None, version)
        .0
}

/// AC1: a `facts_unread` release from daemon A holds the triple against A
/// (and against an older daemon), and a claim from a newer daemon is
/// admitted at once, which ends the hold for everyone. Versions order as
/// versions: 0.20.100 is newer than 0.20.99 though it sorts lower as text.
#[test]
fn a_hold_a_worker_caused_ends_for_a_claim_from_a_newer_daemon() {
    let a = v("0.20.99");
    let mut t = three_hosts(at(100));
    assert!(run_gated(&mut t, 100, A, "noop", Some("facts_unread"), Some(a)));
    let c = t.cooldown(at(100), "acme/w", 9, MERGE).unwrap();
    assert_eq!(
        (c.until, c.streak, c.worker_gate.clone(), c.daemon_version),
        (at(100 + 1800), 0, Some("facts_unread".to_string()), Some(a)),
        "the first rung, no streak, the gate and the version on record"
    );

    // The same daemon, whoever asks, is held for the rest of the rung.
    for host in [A, B, C] {
        let (d, hold) = t.claim_with_version(at(300), host, "acme/w", 9, MERGE, None, Some(a));
        assert_eq!(refusal(&d), (RefusalReason::Held, None), "{host}");
        assert_eq!(retry(&d), 1600, "{host}: the rung's remaining time");
        assert_eq!(hold.map(|h| h.worker_gate), Some(Some("facts_unread".into())));
    }
    // An older daemon is held too.
    assert_eq!(
        refusal(&claim_v(&mut t, 300, B, Some(v("0.20.98")))),
        (RefusalReason::Held, None)
    );
    // One second before the rung would end, a newer daemon is admitted.
    let b = v("0.20.100");
    let id = granted_id(&claim_v(&mut t, 100 + 1800 - 1, B, Some(b)));
    assert!(
        t.cooldown(at(100 + 1800 - 1), "acme/w", 9, MERGE).is_none(),
        "ended, not refused"
    );
    // The hold is gone for the fleet, and the streak it kept is still none:
    // the item's own climb starts at the first rung.
    assert!(t.release(B, &id));
    granted_id(&claim_v(&mut t, 100 + 1800, A, Some(a)));
    let id = t.row("acme/w", 9).unwrap().assignment_id.clone();
    assert!(t.release_outcome(at(100 + 1800), A, &id, "noop"));
    let c = t.cooldown(at(100 + 1800), "acme/w", 9, MERGE).unwrap();
    assert_eq!((c.streak, c.until), (1, at(100 + 1800 + 1800)));
    assert_eq!((c.worker_gate, c.daemon_version), (None, None), "an ordinary hold");
}

/// AC2: repeated worker-caused releases from one version never hold the
/// triple for more than the first rung, whatever gate the worker stopped
/// on, and the streak they leave is the one they found.
#[test]
fn repeated_worker_caused_releases_never_pass_the_first_rung() {
    for gate in WORKER_CAUSED_GATES {
        let a = v("0.20.187");
        let mut t = three_hosts(at(100));
        let mut now = 100;
        for nth in 1..=6 {
            assert!(run_gated(&mut t, now, A, "noop", Some(gate), Some(a)), "{gate} #{nth}");
            let c = t.cooldown(at(now), "acme/w", 9, MERGE).unwrap();
            assert_eq!(c.until, at(now + 1800), "{gate}: release #{nth} is still the first rung");
            assert_eq!(c.streak, 0, "{gate}: no streak after {nth} releases");
            assert_eq!(c.worker_gate.as_deref(), Some(gate));
            now += 1800;
        }
        // After six of them an ordinary no-progress release is still the
        // item's first: the ladder climbs from where the item left it.
        assert!(run_gated(&mut t, now, A, "noop", None, Some(a)));
        let c = t.cooldown(at(now), "acme/w", 9, MERGE).unwrap();
        assert_eq!((c.streak, c.until), (1, at(now + 1800)), "{gate}");
    }
    // A prior ordinary streak is kept, not added to and not forgotten.
    let a = v("0.20.187");
    let mut t = three_hosts(at(100));
    assert!(run_gated(&mut t, 100, A, "noop", None, Some(a)));
    assert_eq!(t.cooldown(at(100), "acme/w", 9, MERGE).unwrap().streak, 1);
    assert!(run_gated(&mut t, 1900, B, "noop", Some("facts_unread"), Some(a)));
    let c = t.cooldown(at(1900), "acme/w", 9, MERGE).unwrap();
    assert_eq!((c.streak, c.until), (1, at(1900 + 1800)));
    assert!(run_gated(&mut t, 3700, A, "noop", None, Some(a)));
    assert_eq!(
        t.cooldown(at(3700), "acme/w", 9, MERGE).unwrap().streak,
        2,
        "the item's second, not its third"
    );
}

/// AC3: an ordinary no-progress release climbs the ladder exactly as before,
/// and no daemon version lifts it.
#[test]
fn an_ordinary_hold_climbs_as_before_and_no_version_lifts_it() {
    let a = v("0.20.187");
    let b = v("0.20.192");
    let mut t = three_hosts(at(100));
    let mut now = 100;
    for (host, nth, rung) in [(A, 1, 1800), (B, 2, 7200), (C, 3, 21_600)] {
        assert!(run_gated(&mut t, now, host, "noop", None, Some(a)));
        let c = t.cooldown(at(now), "acme/w", 9, MERGE).unwrap();
        assert_eq!(
            (c.streak, c.until, c.worker_gate.clone(), c.daemon_version),
            (nth, at(now + rung), None, None),
            "rung {rung}"
        );
        // One second in, a newer daemon waits like everyone else.
        assert_eq!(
            refusal(&claim_v(&mut t, now + 1, A, Some(b))).0,
            RefusalReason::Held,
            "rung {rung}"
        );
        now += rung;
    }
}

/// AC4: a release or a claim that names no version keeps the time-only rule.
/// A worker-caused hold without a version lifts for nobody; a versioned one
/// is not lifted by a claim that names none.
#[test]
fn a_release_or_claim_without_a_version_keeps_the_time_only_rule() {
    let mut t = three_hosts(at(100));
    assert!(run_gated(&mut t, 100, A, "noop", Some("facts_unread"), None));
    let c = t.cooldown(at(100), "acme/w", 9, MERGE).unwrap();
    assert_eq!((c.worker_gate.as_deref(), c.daemon_version), (Some("facts_unread"), None));
    for host in [A, B] {
        assert_eq!(
            refusal(&claim_v(&mut t, 300, host, Some(v("0.20.192")))),
            (RefusalReason::Held, None),
            "no version on the release: {host}"
        );
    }
    // A claim with no version: time alone decides.
    let mut t = three_hosts(at(100));
    assert!(run_gated(&mut t, 100, A, "noop", Some("facts_unread"), Some(v("0.20.187"))));
    assert_eq!(refusal(&claim_v(&mut t, 300, B, None)), (RefusalReason::Held, None));
    granted_id(&claim_v(&mut t, 100 + 1800, B, None));
    // The legacy entry points name no version either.
    let mut t = three_hosts(at(100));
    assert!(run_gated(&mut t, 100, A, "noop", Some("facts_unread"), Some(v("0.20.187"))));
    assert_eq!(refusal(&t.claim(at(300), B, "acme/w", 9, MERGE)).0, RefusalReason::Held);
}

// ------------------------------------------------------------------
// #18047: a reader's read of the record for one item.
// ------------------------------------------------------------------

/// #18047: the read names the row that stands — granted, live, or held for
/// the forge TTL — with its host when it has one, and nothing for an item
/// nobody holds; a row past its deadline is not reported. It renews
/// nothing: a read does not move a row's deadline.
#[test]
fn held_names_the_row_that_stands_and_renews_nothing() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let granted = granted_id(&t.claim(at(100), A, "acme/w", 1, "judge"));
    let lost = granted_id(&t.claim(at(100), A, "acme/w", 2, "judge"));
    let doctor = granted_id(&t.claim(at(100), A, "acme/w", 3, "doctor"));
    let before = t.row("acme/w", 1).unwrap().deadline;
    t.heartbeat(at(130), A, &hb(A, vec![live("acme/w", 3, "doctor", Some(&doctor))], 3));
    assert_eq!(
        t.refuse(at(131), A, &lost, REFUSE_CLAIM_LOST),
        RefuseOutcome::Held { granted: true }
    );

    // Granted: named with its host, not yet in the live set.
    let read = t.held(at(140), "acme/w", 1);
    assert!(!read.grace);
    let row = read.row.unwrap();
    assert_eq!(
        (row.host.as_deref(), row.step.as_str(), row.state),
        (Some(A), "judge", RowState::Granted)
    );
    assert_eq!(row.assignment_id, granted);
    // The read renewed nothing: the row still ends when its grant did.
    assert_eq!(t.row("acme/w", 1).unwrap().deadline, before);

    // Live: its host's heartbeat keeps it.
    let row = t.held(at(140), "acme/w", 3).row.unwrap();
    assert_eq!((row.host.as_deref(), row.state), (Some(A), RowState::Live));

    // Held for the forge TTL: held, for no host.
    let row = t.held(at(140), "acme/w", 2).row.unwrap();
    assert_eq!((row.host.clone(), row.state), (None, RowState::Held));

    // Nobody holds it.
    assert!(t.held(at(140), "acme/w", 9).row.is_none());
    assert!(t.held(at(140), "other/r", 1).row.is_none());

    // Past its TTL with no heartbeat listing it, a grant is gone; the held
    // row keeps its own, the forge TTL, until then.
    let ttl = t.policy().assignment_ttl.as_secs();
    assert_eq!(t.held(at(100 + ttl - 1), "acme/w", 1).row.unwrap().state, RowState::Granted);
    assert!(t.held(at(100 + ttl), "acme/w", 1).row.is_none());
    assert_eq!(t.held(at(100 + ttl), "acme/w", 3).row.unwrap().state, RowState::Live);
}

/// #18047: before the grace window closes, a read says so — its `None` row
/// may only mean a holder has not heartbeated yet, while a row a heartbeat
/// already rebuilt stands.
#[test]
fn held_says_when_the_captain_is_still_rebuilding() {
    let mut t = Table::new("epoch-0002", Policy::default(), at(0), expected(&[A, B]));
    let fresh = t.held(at(10), "acme/w", 5);
    assert!(fresh.row.is_none() && fresh.grace, "an empty table in the window");
    // A holder heartbeats: its row is back, and the read says so.
    t.heartbeat(at(20), A, &hb(A, vec![live("acme/w", 5, "judge", Some("a-old"))], 3));
    let read = t.held(at(25), "acme/w", 5);
    assert!(read.grace, "B has not heartbeated: the window stands");
    assert_eq!(read.row.unwrap().host.as_deref(), Some(A));
    assert!(t.held(at(25), "acme/w", 6).row.is_none());
    // The window closed (every expected host heartbeated): a `None` is final.
    t.heartbeat(at(30), B, &hb(B, vec![], 4));
    let closed = t.held(at(31), "acme/w", 6);
    assert!(closed.row.is_none() && !closed.grace);
}

// ---- #18123: 90s soft host affinity -----------------------------------------

#[test]
fn soft_affinity_holds_peers_for_ninety_seconds_while_the_releasing_host_can_take_the_next_step() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));

    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
    assert!(t.release_outcome(at(110), A, &id, "verdict"));

    // Within the 90s window, peer B is held naming preferred host A, with the
    // remaining affinity window as retry_after_s and no no-progress cooldown.
    let (decision, cooled) = t.claim_traced(at(115), B, "acme/w", 42, "judge");
    assert_eq!(refusal(&decision), (RefusalReason::Held, Some(A.to_string())));
    assert_eq!(retry(&decision), 85);
    assert!(cooled.is_none(), "soft affinity is not a no-progress cooldown");

    // Soft affinity is scoped to (repo, item): other items are unaffected.
    granted_id(&t.claim(at(115), B, "acme/w", 43, "judge"));

    // Still held 1s before the 90s window expires; granted right at expiry.
    t.heartbeat(at(190), A, &hb(A, vec![], 4));
    t.heartbeat(at(190), B, &hb(B, vec![], 4));
    let d = t.claim(at(199), B, "acme/w", 42, "judge");
    assert_eq!(refusal(&d), (RefusalReason::Held, Some(A.to_string())));
    assert_eq!(retry(&d), 1);
    granted_id(&t.claim(at(200), B, "acme/w", 42, "judge"));
}

#[test]
fn soft_affinity_grants_the_preferred_host_immediately_and_clears_the_preference() {
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));

    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "judge"));
    assert!(t.release_outcome(at(110), A, &id, "verdict"));

    // Preferred host A takes the follow-up Doctor step immediately.
    let next = granted_id(&t.claim(at(112), A, "acme/w", 42, "doctor"));
    // If A subsequently refuses that grant without progressing, the consumed
    // affinity does not block B.
    assert_eq!(t.refuse(at(113), A, &next, "pool_exhausted"), RefuseOutcome::Dropped);
    granted_id(&t.claim(at(114), B, "acme/w", 42, "doctor"));
}

#[test]
fn soft_affinity_falls_open_without_starvation_when_preferred_host_cannot_take_the_step() {
    // 1. Preferred host reported free_slots == 0.
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
    assert!(t.release_outcome(at(110), A, &id, "verdict"));
    t.heartbeat(at(112), A, &hb(A, vec![], 0));
    granted_id(&t.claim(at(115), B, "acme/w", 42, "judge"));

    // 2. Preferred host lacks the requested step's role in roles_ok.
    let mut t = open_table();
    let mut builder_only = hb(A, vec![], 4);
    builder_only.roles_ok = vec!["builder".to_string()];
    t.heartbeat(at(100), A, &builder_only);
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
    assert!(t.release_outcome(at(110), A, &id, "verdict"));
    granted_id(&t.claim(at(115), B, "acme/w", 42, "judge"));

    // 3. Preferred host's heartbeat is stale (> HEARTBEAT_FRESH).
    let mut t = open_table();
    t.heartbeat(at(100), A, &hb(A, vec![], 4));
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
    assert!(t.release_outcome(at(210), A, &id, "verdict"));
    t.heartbeat(at(220), B, &hb(B, vec![], 4));
    assert!(225 - 100 > HEARTBEAT_FRESH.as_secs());
    granted_id(&t.claim(at(225), B, "acme/w", 42, "judge"));

    // 4. Preferred host has no heartbeat state recorded at all.
    let mut t = open_table();
    t.heartbeat(at(100), B, &hb(B, vec![], 4));
    let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
    assert!(t.release_outcome(at(110), A, &id, "verdict"));
    granted_id(&t.claim(at(115), B, "acme/w", 42, "judge"));
}

#[test]
fn non_progressing_and_environmental_releases_arm_no_soft_affinity() {
    for outcome in [
        HOST_LOST_OUTCOME,
        PROVIDER_EXHAUSTED_OUTCOME,
        RATE_LIMITED_OUTCOME,
        SANDBOX_UNAVAILABLE_OUTCOME,
        BROKER_UNAVAILABLE_OUTCOME,
        HOST_CHECKOUT_REQUIRED_OUTCOME,
        crate::session_exec::refusal::SEAT_BUSY_REASON,
    ] {
        let mut t = open_table();
        t.heartbeat(at(100), A, &hb(A, vec![], 4));
        t.heartbeat(at(100), B, &hb(B, vec![], 4));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
        assert!(t.release_outcome(at(110), A, &id, outcome), "{outcome}");
        granted_id(&t.claim(at(111), B, "acme/w", 42, "builder"));
    }
    for outcome in ["noop", "failed", CI_WAIT_OUTCOME] {
        let mut t = open_table();
        t.heartbeat(at(100), A, &hb(A, vec![], 4));
        t.heartbeat(at(100), B, &hb(B, vec![], 4));
        let id = granted_id(&t.claim(at(100), A, "acme/w", 42, "builder"));
        assert!(t.release_outcome(at(110), A, &id, outcome), "{outcome}");
        // Only (repo, item, "builder") is cooled; a different step on the item
        // is not held by soft affinity.
        granted_id(&t.claim(at(111), B, "acme/w", 42, "judge"));
    }
}
