//! The captain's input-aware no-progress hold (#16722).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::fleet_dispatch::proto::RefusalReason;
use crate::step_dispatch::input_fingerprint::{
    checks_field, labels_field, reviews_field, trusted_field, trusted_from_comments,
    trusted_from_reviews, trusted_inputs, CiSeen, Comparison,
};
use std::collections::BTreeSet;
use std::time::Duration;

const A: &str = "worker-a";
const B: &str = "worker-b";
const C: &str = "worker-c";
const R: &str = "acme/w";
const ROLES: [&str; 5] = ["builder", "judge", "doctor", "curator", "champion"];

const HOUR: u64 = 3600;
const RUNGS: [u64; 4] = [1800, 2 * HOUR, 6 * HOUR, 24 * HOUR];

fn at(secs: u64) -> Mono {
    Mono(Duration::from_secs(secs))
}

fn hb(host: &str) -> HeartbeatRequest {
    HeartbeatRequest {
        host_id: host.to_string(),
        live: vec![],
        free_slots: 8,
        roles_ok: ROLES.iter().map(|r| (*r).to_string()).collect(),
        codex_holds: None,
        codex_releases: None,
    }
}

fn table(now: u64) -> Table {
    let mut t = Table::new("epoch-0001", Policy::default(), at(0), BTreeSet::new());
    assert!(!t.in_grace(at(90)));
    for h in [A, B, C] {
        t.heartbeat(at(now), h, &hb(h));
    }
    t
}

fn fp() -> InputFingerprint {
    InputFingerprint {
        head: Some("head-1".into()),
        base: Some("base-1".into()),
        labels: Some(labels_field(["loom:pr"])),
        checks: Some("p0:aaaa".into()),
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

fn inputs(kind: &str, fingerprint: InputFingerprint) -> Inputs {
    Inputs {
        kind: kind.into(),
        fingerprint,
    }
}

/// `host` claims `item` for `step` with `inp`.
fn claim(
    t: &mut Table,
    now: u64,
    host: &str,
    item: u64,
    step: &str,
    inp: Option<&Inputs>,
) -> ClaimDecision {
    t.claim_with_inputs(at(now), host, R, item, step, inp).0
}

fn granted(d: &ClaimDecision) -> String {
    match d {
        ClaimDecision::Granted { assignment_id, .. } => assignment_id.clone(),
        other => panic!("expected a grant, got {other:?}"),
    }
}

fn refused_as(d: &ClaimDecision) -> (RefusalReason, u64) {
    match d {
        ClaimDecision::Refused {
            reason,
            retry_after_s,
            ..
        } => (*reason, *retry_after_s),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Run `step` on `item` from `host` at `now` and release it with `outcome`
/// and `inp`.
fn run(
    t: &mut Table,
    now: u64,
    host: &str,
    item: u64,
    step: &str,
    outcome: &str,
    inp: Option<Inputs>,
) {
    let id = granted(&claim(t, now, host, item, step, None));
    assert!(
        t.release_with_inputs(at(now), host, &id, outcome, inp)
            .known
    );
}

fn stored(t: &Table, item: u64, step: &str) -> Option<Cooldown> {
    t.cooldowns
        .get(&(R.to_string(), item, step.to_string()))
        .cloned()
}

#[test]
fn a_no_progress_release_stores_its_inputs_and_kind() {
    let mut t = table(100);
    let inp = inputs("champion_hold_reevaluate", fp());
    run(&mut t, 100, A, 9, "champion_merge", "noop", Some(inp.clone()));
    let c = stored(&t, 9, "champion_merge").unwrap();
    assert_eq!((c.streak, c.inputs), (1, Some(inp.clone())));

    // A `ci_wait` release stores them too.
    run(&mut t, 100, A, 10, "judge", CI_WAIT_OUTCOME, Some(inputs("judge", fp())));
    assert_eq!(
        stored(&t, 10, "judge").unwrap().inputs.map(|i| i.kind),
        Some("judge".to_string())
    );
}

#[test]
fn progress_and_environment_releases_store_nothing() {
    for outcome in [
        "verdict",
        "merged",
        HOST_LOST_OUTCOME,
        PROVIDER_EXHAUSTED_OUTCOME,
        RATE_LIMITED_OUTCOME,
        SANDBOX_UNAVAILABLE_OUTCOME,
        BROKER_UNAVAILABLE_OUTCOME,
        HOST_CHECKOUT_REQUIRED_OUTCOME,
        crate::session_exec::refusal::SEAT_BUSY_REASON,
    ] {
        let mut t = table(100);
        run(&mut t, 100, A, 9, "judge", outcome, Some(inputs("judge", fp())));
        assert_eq!(stored(&t, 9, "judge"), None, "{outcome}");
        // So a claim with the same inputs is decided as today: granted.
        granted(&claim(&mut t, 100, B, 9, "judge", Some(&inputs("judge", fp()))));
    }
}

#[test]
fn equal_inputs_are_refused_unchanged_on_every_host_while_the_hold_stands() {
    let mut t = table(100);
    let inp = inputs("judge", fp());
    run(&mut t, 100, A, 9, "judge", "noop", Some(inp.clone()));
    for host in [A, B, C] {
        let (reason, retry) = refused_as(&claim(&mut t, 200, host, 9, "judge", Some(&inp)));
        assert_eq!((reason, retry), (RefusalReason::Unchanged, 1800 - 100), "{host}");
    }
    // Refusals inside the hold do not climb it.
    assert_eq!(stored(&t, 9, "judge").unwrap().streak, 1);
    // A claim with no inputs still gets the time-only refusal.
    let (reason, _) = refused_as(&claim(&mut t, 200, B, 9, "judge", None));
    assert_eq!(reason, RefusalReason::Held);
}

#[test]
fn equal_inputs_after_the_hold_ends_climb_the_ladder_to_its_cap_across_hosts() {
    let mut t = table(100);
    let inp = inputs("champion_merge", fp());
    run(&mut t, 100, A, 9, "champion_merge", "noop", Some(inp.clone()));
    let mut now = 100 + RUNGS[0];
    // Each later draw, from whichever host, finds the hold over and the
    // inputs unchanged: no grant, and the next rung, up to the 24 h cap.
    for (host, rung) in [(B, RUNGS[1]), (C, RUNGS[2]), (A, RUNGS[3])] {
        let (reason, retry) =
            refused_as(&claim(&mut t, now, host, 9, "champion_merge", Some(&inp)));
        assert_eq!((reason, retry), (RefusalReason::Unchanged, rung), "{host} at {now}");
        assert!(t.row(R, 9).is_none(), "nothing was granted");
        now += rung;
    }
    assert_eq!(stored(&t, 9, "champion_merge").unwrap().streak, 4);
}

/// The backoff is bounded: once the hold at the last rung ends, an
/// unchanged item gets its run, one per last rung, as the time-only ladder
/// gives it there. An input the fingerprint cannot see delays a run by the
/// ladder at most, never forever.
#[test]
fn an_unchanged_item_at_the_cap_is_granted_once_per_last_rung() {
    let mut t = table(100);
    let inp = inputs("judge", fp());
    run(&mut t, 100, A, 9, "judge", "noop", Some(inp.clone()));
    let mut now = 100;
    for rung in RUNGS {
        now += rung;
        t.heartbeat(at(now), B, &hb(B));
        if rung == RUNGS[3] {
            break;
        }
        refused_as(&claim(&mut t, now, B, 9, "judge", Some(&inp)));
    }
    assert_eq!(stored(&t, 9, "judge").unwrap().streak, 4);
    // The 24 h hold ended with the inputs still equal: granted.
    let id = granted(&claim(&mut t, now, B, 9, "judge", Some(&inp)));
    assert!(
        t.release_with_inputs(at(now), B, &id, "noop", Some(inp.clone()))
            .known
    );
    // The run found nothing again: held for the last rung, then granted.
    let c = stored(&t, 9, "judge").unwrap();
    assert_eq!((c.streak, c.until), (5, at(now + RUNGS[3])));
    t.heartbeat(at(now + 60), C, &hb(C));
    let (reason, retry) = refused_as(&claim(&mut t, now + 60, C, 9, "judge", Some(&inp)));
    assert_eq!((reason, retry), (RefusalReason::Unchanged, RUNGS[3] - 60));
    now += RUNGS[3];
    t.heartbeat(at(now), C, &hb(C));
    granted(&claim(&mut t, now, C, 9, "judge", Some(&inp)));
}

/// A `ci_wait` release behind a longer hold a failure set leaves that hold
/// time-only: equal inputs never re-arm a hold the item did not earn by a
/// clean no-progress run (the #16725 review).
#[test]
fn a_ci_wait_release_never_gives_a_failure_hold_inputs() {
    let mut t = table(100);
    // A failure's hold, time-only, then a `ci_wait` release (from a grant
    // made while it stood, e.g. through the captain's own row) arrives.
    run(&mut t, 100, A, 9, "judge", "failed", None);
    let failed = stored(&t, 9, "judge").unwrap();
    assert_eq!(failed.inputs, None);
    t.arm_ci_wait(
        at(150),
        (R.to_string(), 9, "judge".to_string()),
        "a-x",
        Some(inputs("judge", fp())),
    );
    let after = stored(&t, 9, "judge").unwrap();
    assert_eq!((after.inputs, after.set_by_outcome), (None, "failed".to_string()));

    // A longer no-progress hold does take them.
    let mut t = table(100);
    run(&mut t, 100, A, 9, "judge", "noop", None);
    t.arm_ci_wait(
        at(150),
        (R.to_string(), 9, "judge".to_string()),
        "a-x",
        Some(inputs("judge", fp())),
    );
    assert_eq!(stored(&t, 9, "judge").unwrap().inputs, Some(inputs("judge", fp())));
}

#[test]
fn a_changed_input_grants_at_once_even_inside_the_hold_and_resets_the_streak() {
    let changes: [(&str, InputFingerprint); 4] = [
        (
            "a same-head new trusted review",
            InputFingerprint {
                trusted: Some(trusted_inputs(
                    &trusted_field([("c1", "LGTM")]),
                    &reviews_field([("r9", "APPROVED"), ("r5", "APPROVED")]),
                    Some("auth"),
                )),
                ..fp()
            },
        ),
        (
            "CI pending -> concluded",
            InputFingerprint {
                checks: Some("p1:aaaa".into()),
                ..fp()
            },
        ),
        (
            "a new base SHA",
            InputFingerprint {
                base: Some("base-2".into()),
                ..fp()
            },
        ),
        (
            "a new head",
            InputFingerprint {
                head: Some("head-2".into()),
                ..fp()
            },
        ),
    ];
    // The Doctor compares the same fields, the base SHA included.
    for kind in ["champion_merge", "doctor"] {
        for (what, changed) in changes.clone() {
            let mut t = table(100);
            run(&mut t, 100, A, 9, kind, "noop", Some(inputs(kind, fp())));
            run(&mut t, 100 + RUNGS[0], B, 9, kind, "noop", Some(inputs(kind, fp())));
            assert_eq!(stored(&t, 9, kind).unwrap().streak, 2, "{kind}: {what}");
            // Well inside the 2 h hold.
            let id =
                granted(&claim(&mut t, 2000, C, 9, kind, Some(&inputs(kind, changed.clone()))));
            assert!(stored(&t, 9, kind).is_none(), "{kind}: {what}: hold and streak dropped");
            // The next no-progress run starts again at the first rung.
            assert!(
                t.release_with_inputs(at(2000), C, &id, "noop", Some(inputs(kind, changed)))
                    .known
            );
            let c = stored(&t, 9, kind).unwrap();
            assert_eq!((c.streak, c.until), (1, at(2000 + RUNGS[0])), "{kind}: {what}");
        }
    }
}

/// The evidence a hold re-evaluation's claim carries beside its fingerprint:
/// the release it saw, and the hash of its inputs under `hash_name` (the
/// name a daemon from before #17692 used is `inputs`).
fn hold_claim(base: Option<&str>, hash_name: &str, hash: u64) -> Inputs {
    let observation = serde_json::json!({"release": 7, "reviews": null, hash_name: hash});
    inputs(
        "champion_hold_reevaluate",
        InputFingerprint {
            base: base.map(str::to_owned),
            released_hold: true,
            hold_observation: Some(serde_json::from_value(observation).unwrap()),
            ..fp()
        },
    )
}

/// #17692: a merge to the base branch is not a release of a Champion hold.
/// A hold re-evaluation that kept its hold is refused `unchanged` whatever
/// base each host names, inside the hold and after it, and the hold climbs
/// its ladder instead of starting again at the first rung. Before, each host
/// that read a new tip (or still had the old one cached) dropped the hold
/// and its streak and was granted.
#[test]
fn a_new_base_is_no_change_for_a_hold_reevaluation() {
    use crate::step_dispatch::reeval_ladder::INPUTS_KEY;
    let step = "champion_merge";
    let seen = |base| hold_claim(base, INPUTS_KEY, 0xfeed);
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, CHAMPION_HELD, Some(seen(Some("base-1"))));
    let armed = stored(&t, 9, step).unwrap();
    assert_eq!((armed.streak, armed.until), (1, at(100 + RUNGS[0])));
    // Inside the hold: the tip moved for one host, not yet for another, and
    // a third sends none (it no longer reads one).
    for (host, base) in [(A, Some("base-2")), (B, Some("base-1")), (C, None)] {
        let (reason, _) = refused_as(&claim(&mut t, 200, host, 9, step, Some(&seen(base))));
        assert_eq!(reason, RefusalReason::Unchanged, "{host}");
        assert_eq!(stored(&t, 9, step), Some(armed.clone()), "{host}: the hold is untouched");
    }
    // After it: the next rung, not a grant.
    let later = 100 + RUNGS[0] + 1;
    let (reason, retry) =
        refused_as(&claim(&mut t, later, B, 9, step, Some(&seen(Some("base-3")))));
    assert_eq!((reason, retry), (RefusalReason::Unchanged, RUNGS[1]));
    assert_eq!(stored(&t, 9, step).unwrap().streak, 2);
    // What does release a hold still lifts it at once.
    let pushed = inputs(
        "champion_hold_reevaluate",
        InputFingerprint {
            head: Some("head-2".into()),
            ..seen(None).fingerprint
        },
    );
    granted(&claim(&mut t, later + 1, C, 9, step, Some(&pushed)));
    assert!(stored(&t, 9, step).is_none());
}

/// #17692, while old and new workers share this captain. An old worker
/// hashes the base into the evidence it sends (under `inputs`) and names the
/// base in its fingerprint; a new one does neither. This captain compares
/// neither, so a hold either kind of worker set is lifted by neither kind's
/// claim for a base move, and the two never read each other's hash as a
/// change.
#[test]
fn old_and_new_workers_do_not_lift_each_others_hold_for_a_base_move() {
    use crate::step_dispatch::reeval_ladder::INPUTS_KEY;
    let step = "champion_merge";
    let old = |base: &str, hash| hold_claim(Some(base), "inputs", hash);
    let new = || hold_claim(None, INPUTS_KEY, 0xfeed);
    assert_eq!(
        old("base-1", 1)
            .fingerprint
            .hold_observation
            .unwrap()
            .inputs,
        None
    );
    assert_eq!(new().fingerprint.hold_observation.unwrap().inputs, Some(0xfeed));
    for (set_by, claims) in [
        (old("base-1", 1), [old("base-2", 2), new()]),
        (new(), [old("base-1", 1), old("base-2", 2)]),
    ] {
        let mut t = table(100);
        run(&mut t, 100, A, 9, step, CHAMPION_HELD, Some(set_by));
        let armed = stored(&t, 9, step).unwrap();
        for (host, claimed) in [B, C].into_iter().zip(&claims) {
            let (reason, _) = refused_as(&claim(&mut t, 200, host, 9, step, Some(claimed)));
            assert_eq!(reason, RefusalReason::Unchanged, "{claimed:?}");
            assert_eq!(stored(&t, 9, step), Some(armed.clone()));
        }
    }
}

#[test]
fn a_new_base_is_no_change_for_a_judge() {
    let mut t = table(100);
    run(&mut t, 100, A, 9, "judge", "noop", Some(inputs("judge", fp())));
    let rebased = InputFingerprint {
        base: Some("base-2".into()),
        ..fp()
    };
    let (reason, _) =
        refused_as(&claim(&mut t, 200, B, 9, "judge", Some(&inputs("judge", rebased))));
    assert_eq!(reason, RefusalReason::Unchanged);
}

/// The stall the flat hold prevents: CI is still running when the `ci_wait`
/// hold ends, the same host is refused `unchanged`, and only that host's
/// next claim (after its refusal's retry, the `skipped_unchanged` local
/// hold) can see CI conclude. The re-armed hold must stay at the flat 5 min,
/// never climb the ladder, so the green CI is seen within 5 min.
#[test]
fn a_ci_wait_hold_rearms_flat_on_unchanged_inputs_so_green_ci_is_seen_within_it() {
    const CI_WAIT: u64 = 300;
    let mut t = table(100);
    let pending = inputs(
        "judge",
        InputFingerprint {
            checks: Some("p1:aaaa".into()),
            ..fp()
        },
    );
    run(&mut t, 100, A, 9, "judge", CI_WAIT_OUTCOME, Some(pending.clone()));
    assert_eq!(stored(&t, 9, "judge").unwrap().streak, 0);
    // CI is still running at each expiry: host B is refused at the flat
    // wait every time, the streak never moves and the hold never outlasts it.
    let mut now = 100 + CI_WAIT;
    for _ in 0..4 {
        t.heartbeat(at(now), B, &hb(B));
        let (reason, retry) = refused_as(&claim(&mut t, now, B, 9, "judge", Some(&pending)));
        assert_eq!((reason, retry), (RefusalReason::Unchanged, CI_WAIT), "at {now}");
        let c = stored(&t, 9, "judge").unwrap();
        assert_eq!((c.streak, c.until), (0, at(now + CI_WAIT)), "at {now}");
        assert_eq!(c.set_by_outcome, CI_WAIT_OUTCOME);
        now += retry;
    }
    // CI turned green meanwhile: the same refused host's next claim, when
    // its local hold ends, is granted.
    t.heartbeat(at(now), B, &hb(B));
    granted(&claim(&mut t, now, B, 9, "judge", Some(&inputs("judge", fp()))));
    assert!(stored(&t, 9, "judge").is_none());
}

#[test]
fn a_missing_required_context_retries_at_expiry_even_if_the_rollup_stays_green() {
    let mut t = table(100);
    let kind = "champion_merge";
    let green = inputs(
        kind,
        InputFingerprint {
            checks: Some(crate::step_dispatch::input_fingerprint::checks_field(
                "success", false, None,
            )),
            ..fp()
        },
    );
    let release = crate::fleet_dispatch::worker::release_inputs(
        Some(&green),
        CI_WAIT_OUTCOME,
        Some("requeued"),
        Some("merge_rc5"),
    );
    run(&mut t, 100, A, 9, kind, CI_WAIT_OUTCOME, release);
    assert_eq!(refused_as(&claim(&mut t, 101, B, 9, kind, Some(&green))).0, RefusalReason::Held);
    t.heartbeat(at(400), B, &hb(B));
    granted(&claim(&mut t, 400, B, 9, kind, Some(&green)));
}

/// A wait that ends on time, not on an input (2am#6467: a head whose CI never
/// starts keeps the same summary forever, and the Judge only re-triggers or
/// parks it past two hours): the same host's claims on unchanged inputs are
/// refused at the flat wait until [`CI_WAIT_INPUT_CAP`] has passed since the
/// release armed the hold, then granted, so the hold never stands forever.
/// The next `ci_wait` release starts a fresh bound.
#[test]
fn a_ci_wait_hold_on_unchanged_inputs_is_granted_once_its_total_cap_passes() {
    const CI_WAIT: u64 = 300;
    let cap = CI_WAIT_INPUT_CAP.as_secs();
    assert_eq!(cap, 2 * HOUR);
    let mut t = table(100);
    let stuck = inputs(
        "judge",
        InputFingerprint {
            checks: Some("s0:none".into()),
            ..fp()
        },
    );
    run(&mut t, 100, A, 9, "judge", CI_WAIT_OUTCOME, Some(stuck.clone()));
    assert_eq!(stored(&t, 9, "judge").unwrap().armed_at, at(100));
    let mut now = 100 + CI_WAIT;
    let mut refusals = 0;
    while now < 100 + cap {
        t.heartbeat(at(now), A, &hb(A));
        let (reason, retry) = refused_as(&claim(&mut t, now, A, 9, "judge", Some(&stuck)));
        assert_eq!((reason, retry), (RefusalReason::Unchanged, CI_WAIT), "at {now}");
        // Re-arming keeps the stamp of the release that armed the hold.
        assert_eq!(stored(&t, 9, "judge").unwrap().armed_at, at(100), "at {now}");
        refusals += 1;
        now += retry;
    }
    assert_eq!(refusals, cap / CI_WAIT - 1);
    t.heartbeat(at(now), A, &hb(A));
    let id = granted(&claim(&mut t, now, A, 9, "judge", Some(&stuck)));
    // The run ends waiting on CI again: a fresh hold, a fresh bound.
    assert!(
        t.release_with_inputs(at(now), A, &id, CI_WAIT_OUTCOME, Some(stuck.clone()))
            .known
    );
    assert_eq!(stored(&t, 9, "judge").unwrap().armed_at, at(now));
    let next = now + CI_WAIT;
    t.heartbeat(at(next), A, &hb(A));
    let (reason, _) = refused_as(&claim(&mut t, next, A, 9, "judge", Some(&stuck)));
    assert_eq!(reason, RefusalReason::Unchanged);
}

/// A `ci_wait` hold re-arms flat even after no-progress runs: it keeps the
/// streak those set, and a later no-progress release climbs from there.
#[test]
fn a_ci_wait_rearm_keeps_the_streak_for_the_next_no_progress_release() {
    let mut t = table(100);
    let inp = inputs("judge", fp());
    run(&mut t, 100, A, 9, "judge", "noop", Some(inp.clone()));
    let later = 100 + RUNGS[0];
    t.heartbeat(at(later), A, &hb(A));
    run(&mut t, later, A, 9, "judge", CI_WAIT_OUTCOME, Some(inp.clone()));
    assert_eq!(stored(&t, 9, "judge").unwrap().streak, 1);
    let (reason, retry) = refused_as(&claim(&mut t, later + 300, B, 9, "judge", Some(&inp)));
    assert_eq!((reason, retry), (RefusalReason::Unchanged, 300));
    assert_eq!(stored(&t, 9, "judge").unwrap().streak, 1);
}

#[test]
fn a_missing_or_incomplete_fingerprint_keeps_the_time_only_hold() {
    let partial = InputFingerprint {
        trusted: None,
        ..fp()
    };
    // Stored complete, claimed incomplete; stored incomplete, claimed
    // complete; and nothing stored at all.
    let cases: [(Option<Inputs>, Option<Inputs>); 4] = [
        (Some(inputs("judge", fp())), Some(inputs("judge", partial.clone()))),
        (Some(inputs("judge", partial)), Some(inputs("judge", fp()))),
        (None, Some(inputs("judge", fp()))),
        (Some(inputs("judge", fp())), None),
    ];
    for (i, (release, claimed)) in cases.into_iter().enumerate() {
        let mut t = table(100);
        run(&mut t, 100, A, 9, "judge", "noop", release);
        // Inside the hold: the plain time-only refusal, never `unchanged`.
        let (reason, _) = refused_as(&claim(&mut t, 200, B, 9, "judge", claimed.as_ref()));
        assert_eq!(reason, RefusalReason::Held, "case {i}");
        // At its end: granted, as today.
        granted(&claim(&mut t, 100 + RUNGS[0], B, 9, "judge", claimed.as_ref()));
    }
}

#[test]
fn the_champion_merge_claim_requires_evidence_of_a_label_transition() {
    let mut t = table(100);
    let held = InputFingerprint {
        labels: Some(labels_field(["loom:pr", "loom:blocked"])),
        ..fp()
    };
    run(
        &mut t,
        100,
        A,
        9,
        "champion_merge",
        "noop",
        Some(inputs("champion_hold_reevaluate", held.clone())),
    );
    for unknown in [
        inputs("champion_merge", held),
        inputs("champion_merge", fp()),
        inputs("champion_merge", InputFingerprint { head: None, ..fp() }),
        inputs("doctor", fp()),
    ] {
        let (reason, _) = refused_as(&claim(&mut t, 160, B, 9, "champion_merge", Some(&unknown)));
        assert_eq!(reason, RefusalReason::Held);
    }
    // Another crew claims the approved PR as an ordinary merge five minutes later.
    granted(&claim(
        &mut t,
        400,
        B,
        9,
        "champion_merge",
        Some(&inputs(
            "champion_merge",
            InputFingerprint {
                released_hold: true,
                ..fp()
            },
        )),
    ));
    assert!(stored(&t, 9, "champion_merge").is_none());
}

#[test]
fn a_release_without_inputs_makes_the_hold_time_only_again() {
    let mut t = table(100);
    run(&mut t, 100, A, 9, "judge", "noop", Some(inputs("judge", fp())));
    run(&mut t, 100 + RUNGS[0], B, 9, "judge", "noop", None);
    let c = stored(&t, 9, "judge").unwrap();
    assert_eq!((c.streak, c.inputs), (2, None));
    granted(&claim(
        &mut t,
        100 + RUNGS[0] + RUNGS[1],
        C,
        9,
        "judge",
        Some(&inputs("judge", fp())),
    ));
}

#[test]
fn a_verified_champion_release_only_ends_a_champion_hold() {
    let step = "champion_merge";
    for (kind, complete) in [(step, true), ("champion_hold_reevaluate", false)] {
        let initial = inputs(kind, fp());
        let released = inputs(
            kind,
            InputFingerprint {
                head: initial.fingerprint.head.clone(),
                released_hold: true,
                hold_observation: Some(crate::step_dispatch::reeval_ladder::HoldObservation {
                    release: 1,
                    reviews: Some(2),
                    inputs: None,
                    thread: None,
                }),
                ..if complete {
                    fp()
                } else {
                    InputFingerprint::default()
                }
            },
        );
        for outcome in [
            CHAMPION_HELD,
            "champion_first_hold",
            "failed",
            FAST_FAIL_OUTCOME,
            "noop",
            CI_WAIT_OUTCOME,
        ] {
            let mut t = table(100);
            run(&mut t, 100, A, 9, step, outcome, None);
            for unverified in [
                initial.clone(),
                inputs("doctor", released.fingerprint.clone()),
                inputs(
                    kind,
                    InputFingerprint {
                        head: None,
                        ..released.fingerprint.clone()
                    },
                ),
            ] {
                let (reason, _) = refused_as(&claim(&mut t, 160, B, 9, step, Some(&unverified)));
                assert_eq!(reason, RefusalReason::Held);
            }
            let decision = claim(&mut t, 200, B, 9, step, Some(&released));
            if matches!(outcome, CHAMPION_HELD | "champion_first_hold") {
                granted(&decision);
                assert!(stored(&t, 9, step).is_none());
            } else {
                assert_eq!(refused_as(&decision).0, RefusalReason::Held);
            }
        }
    }
}

/// #17697: the run a release bought ended `held`, so the captain stored the
/// release it evaluated, by head and thread. The operator releases again at
/// the same head. A new thread lifts the hold before its time; the same
/// thread is the release that run already evaluated and keeps the timer, and
/// so is a thread not read (a claim that carries the release alone, from an
/// older worker or a draw that could not read comments).
#[test]
fn a_second_release_at_the_same_head_is_told_apart_by_its_thread() {
    use crate::step_dispatch::reeval_ladder::HoldObservation;
    let step = "champion_merge";
    let seen = |thread: Option<u64>, complete: bool| {
        inputs(
            step,
            InputFingerprint {
                released_hold: true,
                hold_observation: Some(HoldObservation {
                    release: 1,
                    reviews: None,
                    inputs: complete.then_some(7),
                    thread,
                }),
                ..if complete {
                    fp()
                } else {
                    InputFingerprint::default()
                }
            },
        )
    };
    // What a `champion_held` merge sends: the release it evaluated, alone.
    let evaluated = seen(Some(10), false);
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, CHAMPION_HELD, Some(evaluated.clone()));
    assert_eq!(stored(&t, 9, step).unwrap().until, at(100 + RUNGS[0]));
    // The same release, seen whole or alone, and a thread not read.
    for same in [
        evaluated,
        seen(Some(10), true),
        seen(None, true),
        seen(None, false),
    ] {
        let (reason, _) = refused_as(&claim(&mut t, 160, B, 9, step, Some(&same)));
        assert_eq!(reason, RefusalReason::Held, "{same:?}");
    }
    // A new thread is a new release: the hold and its streak are gone.
    granted(&claim(&mut t, 200, B, 9, step, Some(&seen(Some(11), true))));
    assert!(stored(&t, 9, step).is_none());
}

#[test]
fn a_merge_queue_read_failure_retries_even_when_the_pr_inputs_are_identical() {
    const RETRY: u64 = 300;
    let step = "champion_merge";
    let claimed = inputs(step, fp());
    let at_exit = |gate| {
        crate::fleet_dispatch::worker::release_inputs(
            Some(&claimed),
            CI_WAIT_OUTCOME,
            Some("requeued"),
            Some(gate),
        )
    };
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, CI_WAIT_OUTCOME, at_exit("merge_rc7"));
    assert!(stored(&t, 9, step).unwrap().inputs.is_none());
    t.heartbeat(at(100 + RETRY), B, &hb(B));
    granted(&claim(&mut t, 100 + RETRY, B, 9, step, Some(&claimed)));

    // When the label was in the saved set, removing it is a positive
    // change: an equal claim stays held and the eligible one runs at once.
    let sequenced = inputs(
        step,
        InputFingerprint {
            labels: Some(labels_field(["loom:pr", "loom:sequenced"])),
            sequenced: true,
            ..fp()
        },
    );
    let release = crate::fleet_dispatch::worker::release_inputs(
        Some(&sequenced),
        CI_WAIT_OUTCOME,
        Some("requeued"),
        Some("sequenced_hold"),
    );
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, CI_WAIT_OUTCOME, release);
    assert_eq!(
        refused_as(&claim(&mut t, 101, B, 9, step, Some(&sequenced))).0,
        RefusalReason::Unchanged
    );
    granted(&claim(&mut t, 102, B, 9, step, Some(&claimed)));

    // A label applied after this claim can trip the sequencing guard.
    // Removing just that label restores precisely the claim-time inputs.
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, CI_WAIT_OUTCOME, at_exit("sequenced_hold"));
    assert!(stored(&t, 9, step).unwrap().inputs.is_none());
    assert_eq!(
        refused_as(&claim(&mut t, 101, B, 9, step, Some(&claimed))),
        (RefusalReason::Held, RETRY - 1)
    );
    t.heartbeat(at(100 + RETRY), B, &hb(B));
    granted(&claim(&mut t, 100 + RETRY, B, 9, step, Some(&claimed)));
}

#[test]
fn a_progressing_release_starts_a_fresh_comparison() {
    let mut t = table(100);
    run(&mut t, 100, A, 9, "judge", "noop", Some(inputs("judge", fp())));
    // A Doctor push on the item clears every hold on it.
    run(&mut t, 200, B, 9, "doctor", "verdict", None);
    granted(&claim(&mut t, 300, C, 9, "judge", Some(&inputs("judge", fp()))));
}

#[test]
fn a_grant_offered_through_next_is_refused_when_its_claim_shows_no_change() {
    let mut t = table(100);
    let inp = inputs("judge", fp());
    run(&mut t, 100, A, 9, "judge", "noop", Some(inp.clone()));
    // The hold ends; `next` (no inputs) offers the item to B.
    let now = 100 + RUNGS[0];
    granted(&claim(&mut t, now, B, 9, "judge", None));
    // B's own claim of the offer, with what it sees, is refused and the row
    // is gone, so the item is free for nobody until the next rung ends.
    let (reason, retry) = refused_as(&claim(&mut t, now, B, 9, "judge", Some(&inp)));
    assert_eq!((reason, retry), (RefusalReason::Unchanged, RUNGS[1]));
    assert!(t.row(R, 9).is_none());
    // A changed claim of an offer renews it as today.
    let other = inputs(
        "judge",
        InputFingerprint {
            head: Some("h2".into()),
            ..fp()
        },
    );
    run(&mut t, now, C, 10, "judge", "noop", Some(inputs("judge", fp())));
    let offered = granted(&claim(&mut t, now + RUNGS[0], A, 10, "judge", None));
    let ClaimDecision::Granted {
        assignment_id,
        renewed,
        ..
    } = claim(&mut t, now + RUNGS[0], A, 10, "judge", Some(&other))
    else {
        panic!("a changed claim is granted")
    };
    assert_eq!((assignment_id, renewed), (offered, true));
}

#[test]
fn a_zero_rung_never_rearms() {
    let first = Duration::from_secs(RUNGS[0]);
    let mut t = Table::new(
        "epoch-0001",
        Policy::default().with_no_progress([first, Duration::ZERO, Duration::ZERO, Duration::ZERO]),
        at(0),
        BTreeSet::new(),
    );
    assert!(!t.in_grace(at(90)));
    t.heartbeat(at(100), A, &hb(A));
    let inp = inputs("judge", fp());
    run(&mut t, 100, A, 9, "judge", "noop", Some(inp.clone()));
    granted(&claim(&mut t, 100 + RUNGS[0], A, 9, "judge", Some(&inp)));
}

/// A failure is not a no-progress run the inputs can explain: a crash must
/// not park the item until something changes. Its hold is time-only.
#[test]
fn a_failed_or_fast_fail_release_keeps_its_hold_time_only() {
    for outcome in ["failed", FAST_FAIL_OUTCOME, "some_future_token"] {
        let mut t = table(100);
        let inp = inputs("judge", fp());
        run(&mut t, 100, A, 9, "judge", outcome, Some(inp.clone()));
        let c = stored(&t, 9, "judge").unwrap();
        assert_eq!((c.streak, c.inputs), (1, None), "{outcome}");
        // Equal inputs after the hold ends: granted, not re-armed.
        granted(&claim(&mut t, 100 + RUNGS[0], B, 9, "judge", Some(&inp)));
    }
}

#[test]
fn the_traced_hold_names_the_rung_and_kind() {
    let mut t = table(100);
    let inp = inputs("champion_hold_reevaluate", fp());
    run(&mut t, 100, A, 9, "champion_merge", "noop", Some(inp.clone()));
    let (_, cooled) =
        t.claim_with_inputs(at(100 + RUNGS[0]), B, R, 9, "champion_merge", Some(&inp));
    let c = cooled.unwrap();
    assert_eq!(c.streak, 2);
    assert_eq!(c.inputs.map(|i| i.kind).as_deref(), Some("champion_hold_reevaluate"));
}

#[test]
fn inputs_need_both_halves_of_the_wire_pair() {
    let f = fp();
    assert_eq!(Inputs::from_wire(None, Some(&f)), None);
    assert_eq!(Inputs::from_wire(Some("judge"), None), None);
    assert_eq!(Inputs::from_wire(Some("  "), Some(&f)), None);
    // Only a scoped kind is kept: a worker-supplied token is never stored.
    assert_eq!(Inputs::from_wire(Some("builder"), Some(&f)), None);
    assert_eq!(Inputs::from_wire(Some("x\u{7f}<script>"), Some(&f)), None);
    assert_eq!(Inputs::from_wire(Some(" doctor "), Some(&f)), Some(inputs("doctor", f.clone())));
    assert_eq!(Inputs::from_wire(Some("judge"), Some(&f)), Some(inputs("judge", f)));
}

/// The stall this slice ends (#16722): Champion re-read a hold at head H and
/// kept it, so the captain holds the step for 30 minutes and more. A trusted
/// operator then posts a release at the same head. The worker's marker read
/// sees a newer input and no standing record, so the held-at-head pass draws
/// the PR; the claim's inputs differ from the stored ones, and the captain
/// drops the hold and grants well before its time is up.
#[test]
fn a_trusted_release_at_the_held_head_is_granted_before_the_hold_ends() {
    use crate::work_finder::step_item::{PullMarkers, TrustedComments};
    use serde_json::json;
    // The launch role several Champion kinds share, and the kind compared.
    let (step, kind) = ("champion_merge", "champion_hold_reevaluate");
    let comment = |id: u64, at: &str, body: &str| {
        json!({
            "id": id, "body": body, "created_at": at, "updated_at": at,
            "user": {"login": "maintainer"}, "author_association": "MEMBER",
        })
    };
    let mut thread = vec![
        comment(1, "2026-12-03T09:00:00Z", "Approved at this head."),
        comment(
            2,
            "2026-12-03T10:00:00Z",
            "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head=abcdef0 -->\n\
             <!-- champion:protected-merge state=operator head=abcdef0 -->",
        ),
    ];
    let seen = |thread: &[serde_json::Value]| {
        inputs(
            kind,
            InputFingerprint {
                trusted: Some(trusted_inputs(
                    &trusted_from_comments(thread).unwrap(),
                    &trusted_from_reviews(&[]).unwrap(),
                    Some("auth"),
                )),
                ..fp()
            },
        )
    };
    let markers = |thread: &[serde_json::Value]| {
        let policy = crate::comment_trust::TrustPolicy::default();
        PullMarkers::from_trusted(&TrustedComments::filtered(&policy, thread.to_vec()), R, 9)
    };

    // The hold stands at its recorded head with nothing after it.
    let standing = markers(&thread);
    assert_eq!(standing.hold_head.as_deref(), Some("abcdef0"));
    assert!(!standing.newer_hold_input);
    let held = seen(&thread);
    let release =
        crate::fleet_dispatch::worker::release_inputs(Some(&held), "noop", Some("held"), None);
    assert_eq!(release, Some(held.clone()));
    let mut t = table(100);
    run(&mut t, 100, A, 9, step, "noop", release);
    assert_eq!(stored(&t, 9, step).unwrap().until, at(100 + RUNGS[0]));
    let (reason, _) = refused_as(&claim(&mut t, 160, B, 9, step, Some(&held)));
    assert!(
        matches!(reason, RefusalReason::Held | RefusalReason::Unchanged),
        "an unchanged thread stays held: {reason:?}"
    );

    // The operator releases the hold at the same head.
    thread.push(comment(3, "2026-12-03T10:05:00Z", "clear the hold"));
    let released = markers(&thread);
    assert!(released.newer_hold_input, "the release is a newer trusted input");
    assert_eq!(released.hold_head, None, "no unreleased record stands: the PR is drawn");
    let now = seen(&thread);
    assert_eq!(held.fingerprint.compare(&now.fingerprint, kind), Comparison::Changed);
    granted(&claim(&mut t, 220, B, 9, step, Some(&now)));
    assert!(stored(&t, 9, step).is_none(), "the hold and its streak are dropped");
}

/// A role that waited on CI the claim never saw running (#16722): the draw
/// read a green summary, a re-run was pending while the step ran, and it
/// finished green before the next draw. Both draws read the same value, so
/// the release sends none and the wait ends on the flat timer. A claim that
/// did see the run pending stores that state, and green CI reads as a change.
#[test]
fn a_ci_wait_the_claim_did_not_see_pending_ends_on_the_flat_timer() {
    const CI_WAIT: u64 = 300;
    let observed = |kind: &str, state: &str| {
        inputs(
            kind,
            InputFingerprint {
                checks: Some(checks_field(state, false, None)),
                ci: CiSeen::from_summary_state(state),
                ..fp()
            },
        )
    };
    for (kind, reason, gate) in [
        ("champion_merge", "requeued", Some("ci_pending")),
        ("champion_hold_reevaluate", "requeued", Some("ci_pending")),
        ("judge", "ci_pending", None),
    ] {
        let release = |claimed: &Inputs| {
            crate::fleet_dispatch::worker::release_inputs(
                Some(claimed),
                CI_WAIT_OUTCOME,
                Some(reason),
                gate,
            )
        };
        // The launch role: both Champion kinds run as `champion_merge`.
        let step = if kind == "judge" {
            kind
        } else {
            "champion_merge"
        };
        let green = observed(kind, "success");
        assert_eq!(release(&green), None, "{kind}");
        let mut t = table(100);
        run(&mut t, 100, A, 9, step, CI_WAIT_OUTCOME, release(&green));
        t.heartbeat(at(100 + CI_WAIT), B, &hb(B));
        granted(&claim(&mut t, 100 + CI_WAIT, B, 9, step, Some(&green)));

        let pending = observed(kind, "pending");
        assert_eq!(release(&pending), Some(pending.clone()), "{kind}");
        let mut t = table(100);
        run(&mut t, 100, A, 9, step, CI_WAIT_OUTCOME, release(&pending));
        t.heartbeat(at(100 + CI_WAIT), B, &hb(B));
        let (still, _) = refused_as(&claim(&mut t, 100 + CI_WAIT, B, 9, step, Some(&pending)));
        assert_eq!(still, RefusalReason::Unchanged, "{kind}");
        t.heartbeat(at(101 + CI_WAIT), B, &hb(B));
        granted(&claim(&mut t, 101 + CI_WAIT, B, 9, step, Some(&green)));
    }
}

/// A Doctor that stopped beside CI that is not green may have stopped on a
/// failure inherited from the base branch (#16722). A re-run of the base
/// workflow at the same base SHA moves no input, so that release sends none
/// and the next crew is granted when the timed hold ends.
#[test]
fn a_doctor_stop_beside_ci_that_is_not_green_is_retried_on_the_timer() {
    let kind = "doctor";
    let observed = |state: &str| {
        inputs(
            kind,
            InputFingerprint {
                checks: Some(checks_field(state, false, None)),
                ci: CiSeen::from_summary_state(state),
                ..fp()
            },
        )
    };
    let release = |claimed: &Inputs| {
        crate::fleet_dispatch::worker::release_inputs(
            Some(claimed),
            "noop",
            Some("no_fix_needed"),
            None,
        )
    };
    for state in ["failure", "pending"] {
        let red = observed(state);
        assert_eq!(release(&red), None, "{state}");
        let mut t = table(100);
        run(&mut t, 100, A, 9, kind, "noop", release(&red));
        assert_eq!(refused_as(&claim(&mut t, 101, B, 9, kind, Some(&red))).0, RefusalReason::Held);
        t.heartbeat(at(100 + RUNGS[0]), B, &hb(B));
        granted(&claim(&mut t, 100 + RUNGS[0], B, 9, kind, Some(&red)));
    }
    // Beside green CI the stop rests on the review thread, which is compared.
    let green = observed("success");
    assert_eq!(release(&green), Some(green.clone()));
    let mut t = table(100);
    run(&mut t, 100, A, 9, kind, "noop", release(&green));
    t.heartbeat(at(100 + RUNGS[0]), B, &hb(B));
    let (reason, _) = refused_as(&claim(&mut t, 100 + RUNGS[0], B, 9, kind, Some(&green)));
    assert_eq!(reason, RefusalReason::Unchanged);
}

// ---- #17966: a hold the worker caused ----------------------------------------

/// A worker-caused hold never climbs, not even on unchanged inputs, and a
/// newer daemon ends it whatever the claim's inputs say. No release sends
/// inputs at such a gate today (`facts_unread` is no `INPUT_RELEASES`), so
/// the hold is armed here with a complete fingerprint on purpose: the first
/// rung and the streak it kept, where an ordinary hold would climb.
#[test]
fn a_worker_caused_hold_rearms_flat_on_unchanged_inputs_and_ends_for_a_newer_daemon() {
    let a = Version::parse("0.20.187").unwrap();
    let b = Version::parse("0.20.192").unwrap();
    let mut t = table(100);
    let inp = inputs("champion_merge", fp());
    let id = granted(&claim(&mut t, 100, A, 9, "champion_merge", None));
    assert!(
        t.release_for_relaunch(
            at(100),
            A,
            &id,
            "noop",
            Some(inp.clone()),
            None,
            Some("facts_unread"),
            Some(a)
        )
        .known
    );
    let c = stored(&t, 9, "champion_merge").unwrap();
    assert_eq!(
        (c.streak, c.worker_gate.clone(), c.daemon_version),
        (0, Some("facts_unread".into()), Some(a))
    );

    // Equal inputs after the rung ended: refused `unchanged`, re-armed at the
    // first rung with no streak, where an ordinary hold takes the second.
    assert_eq!(
        refused_as(&claim(&mut t, 100 + 1800, B, 9, "champion_merge", Some(&inp))),
        (RefusalReason::Unchanged, 1800)
    );
    let c = stored(&t, 9, "champion_merge").unwrap();
    assert_eq!(
        (c.streak, c.until, c.worker_gate.as_deref()),
        (0, at(100 + 3600), Some("facts_unread"))
    );

    // A newer daemon is admitted whatever its inputs, and the hold keeps
    // nothing another claim could be refused on.
    granted(
        &t.claim_with_version(at(100 + 1800 + 1), C, R, 9, "champion_merge", Some(&inp), Some(b))
            .0,
    );
    let c = stored(&t, 9, "champion_merge").unwrap();
    assert_eq!(
        (c.until, c.worker_gate, c.inputs, c.streak),
        (at(100 + 1800 + 1), None, None, 0)
    );
}
