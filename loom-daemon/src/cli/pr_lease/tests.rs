//! Tests for `loom-daemon lease pr` (#9401).
//!
//! The ordering, yield and fence decisions are pure and exercised directly;
//! `claim` is then driven end to end against a FAKE `gh` that keeps a
//! comment list on disk, so the pre-check, the post, the read-back and the
//! yield record are observed exactly as a claimant sees them.

use super::renew::{
    after_patch, decide, forge_guard, forge_state, pre_patch_guard, renew_margin_secs, wall_secs,
    Clocks, Patched, Step, LABEL_MISS_LIMIT, RENEW_MARGIN_SECS,
};
use super::*;
use crate::step_role::StepRole;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

use crate::forge_identity::{FleetLogins, Roster};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-11T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn ttl() -> chrono::Duration {
    chrono::Duration::minutes(15)
}

fn who(role: Role, sweep: &str) -> Identity {
    Identity {
        role,
        host: "host-a1b2c3d4".into(),
        sweep: sweep.into(),
        step: None,
        runtime: None,
    }
}

fn row(id: u64, age_min: i64, body: String) -> RoleLeaseRow {
    RoleLeaseRow {
        id,
        updated_at: now() - chrono::Duration::minutes(age_min),
        body,
    }
}

fn lease(id: u64, age_min: i64, holder: &Identity) -> RoleLeaseRow {
    row(id, age_min, format!("{}\nprose", holder.lease_marker()))
}

fn state(rows: &[RoleLeaseRow], me: &Identity) -> ClaimState {
    claim_state(Some(rows), me, now(), ttl())
}

// ---- markers ------------------------------------------------------------

/// #16709: a daemon Judge step's lease records the admitted runtime after
/// `step=`; it survives the release rewrite (which formats the parsed row),
/// is never written without a step, and is metadata (equality ignores it).
#[test]
fn a_step_lease_records_its_runtime_through_the_release() {
    let pre =
        Identity::new(Role::Judge, "host-a".into(), "step-judge-7-1".into(), Some(StepRole::Judge))
            .unwrap()
            .with_runtime(Some("codex"));
    assert_eq!(
        pre.lease_marker(),
        "<!-- loom:pr-lease role=judge host=host-a sweep=step-judge-7-1 step=judge runtime=codex -->"
    );
    let runtime_of = |body: &str| match parse_record(body) {
        Some(Record::Lease(w) | Record::Released(w) | Record::Yield(w)) => w.runtime,
        None => None,
    };
    assert_eq!(runtime_of(&pre.lease_marker()).as_deref(), Some("codex"));
    // The release rewrites from the parsed holder, extra fields after it.
    let Some(Record::Lease(holder)) = parse_record(&pre.lease_marker()) else {
        panic!("lease")
    };
    let released = holder.released_marker_with(" verdict=posted");
    assert!(released.contains("step=judge runtime=codex verdict=posted"), "{released}");
    assert_eq!(runtime_of(&released).as_deref(), Some("codex"));
    // A session's own identity (no runtime) is still the same claimant.
    let session =
        Identity::new(Role::Judge, "host-a".into(), "step-judge-7-1".into(), None).unwrap();
    assert_eq!(session, pre);
    // No step, no runtime token; a malformed value is dropped.
    let bare = who(Role::Judge, "s").with_runtime(Some("codex"));
    assert!(!bare.lease_marker().contains("runtime="), "{}", bare.lease_marker());
    let bad = pre.clone().with_runtime(Some("co dex"));
    assert!(!bad.lease_marker().contains("runtime="));
    // A token after a non-step fourth token is never read as a runtime.
    assert_eq!(
        runtime_of("<!-- loom:pr-lease role=judge host=h sweep=s runtime=codex -->"),
        None
    );
}

#[test]
fn markers_round_trip_and_only_the_first_line_is_read() {
    let a = who(Role::Doctor, "sweep-a");
    let b = who(Role::Judge, "sweep-b");
    assert_eq!(parse_record(&a.lease_marker()), Some(Record::Lease(a.clone())));
    assert_eq!(parse_record(&a.released_marker()), Some(Record::Released(a.clone())));
    assert_eq!(parse_record(&a.yield_marker(&b)), Some(Record::Yield(a.clone())));
    let spoof = format!("prose first\n{}", a.lease_marker());
    assert_eq!(parse_record(&spoof), None, "a marker below line one is prose");
}

#[test]
fn malformed_markers_are_not_records() {
    for body in [
        "<!-- loom:pr-lease role=builder host=h sweep=s -->",
        "<!-- loom:pr-lease role=doctor host= sweep=s -->",
        "<!-- loom:pr-lease role=doctor sweep=s host=h -->",
        "<!-- loom:pr-lease role=doctor host=h sweep=s",
    ] {
        assert_eq!(parse_record(body), None, "{body}");
    }
}

#[test]
fn issue_leases_and_pr_leases_never_read_as_each_other() {
    // The issue-path readers match `<!-- loom:lease host=`; a PR lease must
    // not, and an issue lease must not read as a PR lease.
    let pr = who(Role::Doctor, "s").lease_marker();
    assert!(!pr.starts_with(crate::sweep_registry::LEASE_MARKER_PREFIX));
    assert!(!pr.starts_with("<!-- loom:lease-yield host="));
    assert_eq!(parse_record("<!-- loom:lease host=h sweep=s -->"), None);
}

// ---- ordering: earliest live lease of the role wins ---------------------

#[test]
fn of_two_live_leases_the_earlier_comment_id_wins() {
    let a = who(Role::Doctor, "sweep-a");
    let b = who(Role::Doctor, "sweep-b");
    // B renewed more recently; order is still comment id, never updated_at.
    let rows = [lease(10, 4, &a), lease(20, 0, &b)];
    assert_eq!(state(&rows, &a), ClaimState::HeldBySelf { id: 10 });
    assert_eq!(
        state(&rows, &b),
        ClaimState::HeldByPeer {
            id: 10,
            holder: a.clone()
        }
    );
    assert_eq!(ordering(&state(&rows, &b)), Ordering::Lost(a));
}

#[test]
fn doctor_and_judge_leases_do_not_contend() {
    let doctor = who(Role::Doctor, "sweep-a");
    let judge = who(Role::Judge, "sweep-b");
    let rows = [lease(10, 1, &doctor), lease(20, 0, &judge)];
    assert_eq!(state(&rows, &judge), ClaimState::HeldBySelf { id: 20 });
    assert_eq!(state(&rows, &doctor), ClaimState::HeldBySelf { id: 10 });
    // Same sweep and host, different roles: still two separate claims.
    let judge_same_sweep = who(Role::Judge, "sweep-a");
    assert_eq!(state(&rows[..1], &judge_same_sweep), ClaimState::Free);
}

#[test]
fn a_stale_lease_outside_the_ttl_does_not_block() {
    let dead = who(Role::Doctor, "sweep-dead");
    let me = who(Role::Doctor, "sweep-me");
    assert_eq!(state(&[lease(10, 20, &dead)], &me), ClaimState::Free);
    let rows = [lease(10, 20, &dead), lease(20, 0, &me)];
    assert_eq!(state(&rows, &me), ClaimState::HeldBySelf { id: 20 });
    // Exactly at the TTL is no longer live.
    assert_eq!(state(&[lease(10, 15, &dead)], &me), ClaimState::Free);
    assert!(matches!(state(&[lease(10, 14, &dead)], &me), ClaimState::HeldByPeer { .. }));
}

#[test]
fn a_yielded_lease_does_not_block_but_an_older_yield_does_not_bury_a_new_claim() {
    let loser = who(Role::Doctor, "sweep-l");
    let me = who(Role::Doctor, "sweep-me");
    let winner = who(Role::Doctor, "sweep-w");
    let yielded = row(30, 0, loser.yield_marker(&winner));
    let rows = [lease(10, 0, &loser), lease(20, 0, &me), yielded.clone()];
    assert_eq!(state(&rows, &me), ClaimState::HeldBySelf { id: 20 });
    // A yield that predates the lease is from an earlier episode.
    let rows = [row(5, 0, loser.yield_marker(&winner)), lease(10, 0, &loser)];
    assert!(matches!(state(&rows, &me), ClaimState::HeldByPeer { id: 10, .. }));
}

#[test]
fn a_released_lease_frees_the_claim_at_once() {
    let done = who(Role::Judge, "sweep-done");
    let me = who(Role::Judge, "sweep-me");
    assert_eq!(state(&[row(10, 0, done.released_marker())], &me), ClaimState::Free);
}

#[test]
fn an_unreadable_list_is_unknown_never_free() {
    let me = who(Role::Doctor, "s");
    assert_eq!(claim_state(None, &me, now(), ttl()), ClaimState::Unknown);
    assert_eq!(ordering(&ClaimState::Unknown), Ordering::Unverified);
    assert_eq!(ordering(&ClaimState::Free), Ordering::Unverified);
}

// ---- fence --------------------------------------------------------------

#[test]
fn fence_passes_the_holder_and_stops_everyone_else() {
    let a = who(Role::Doctor, "sweep-a");
    let b = who(Role::Doctor, "sweep-b");
    let rows = [lease(10, 0, &a), lease(20, 0, &b)];
    assert_eq!(fence(Some(&rows), &a, now(), ttl()), Fence::Pass);
    assert_eq!(fence(Some(&rows), &b, now(), ttl()), Fence::Superseded(a.clone()));
    // Own lease aged out with no peer: expired, not a pass.
    assert_eq!(fence(Some(&[lease(10, 30, &a)]), &a, now(), ttl()), Fence::Expired);
    // Never leased (an older prompt) or unreadable: no evidence, proceed.
    assert_eq!(fence(Some(&[]), &a, now(), ttl()), Fence::NoEvidence);
    assert_eq!(fence(None, &a, now(), ttl()), Fence::NoEvidence);
    // A Judge's live lease never fences a Doctor.
    let judge = who(Role::Judge, "sweep-j");
    assert_eq!(
        fence(Some(&[lease(5, 0, &judge), lease(10, 0, &a)]), &a, now(), ttl()),
        Fence::Pass
    );
}

// ---- identity -----------------------------------------------------------

#[test]
fn sweep_identity_precedence() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    };
    assert_eq!(
        resolve_sweep(Some("explicit"), None, env(&[("LOOM_SWEEP_RUN_ID", "r")])),
        "explicit"
    );
    assert_eq!(
        resolve_sweep(
            None,
            None,
            env(&[("LOOM_SWEEP_RUN_ID", "r"), ("LOOM_TERMINAL_ID", "daemon-d")])
        ),
        "r"
    );
    assert_eq!(resolve_sweep(None, None, env(&[("LOOM_TERMINAL_ID", "daemon-d")])), "d");
    assert_eq!(
        resolve_sweep(None, None, env(&[("LOOM_TERMINAL_ID", "terminal-3")])),
        "pr-lease-unknown"
    );
    // A live pid gives the stable attended id `lease ensure` uses.
    let me = std::process::id();
    assert!(resolve_sweep(None, Some(me), env(&[])).starts_with(&format!("sweep-insession-s{me}-")));

    // Distinct Antigravity conversations sharing one watch_pid get distinct sweep IDs,
    // while explicit overrides still outrank the conversation discriminator.
    let conv_a = resolve_sweep(
        None,
        Some(me),
        env(&[
            ("ANTIGRAVITY_AGENT", "1"),
            ("ANTIGRAVITY_CONVERSATION_ID", "11111111-2222-3333-4444-555555555555"),
        ]),
    );
    let conv_b = resolve_sweep(
        None,
        Some(me),
        env(&[
            ("ANTIGRAVITY_AGENT", "1"),
            ("ANTIGRAVITY_CONVERSATION_ID", "99999999-2222-3333-4444-555555555555"),
        ]),
    );
    assert!(conv_a.starts_with(&format!("sweep-insession-s{me}-")), "{conv_a}");
    assert!(conv_b.starts_with(&format!("sweep-insession-s{me}-")), "{conv_b}");
    assert_ne!(conv_a, conv_b);
    assert_eq!(
        resolve_sweep(
            Some("explicit"),
            Some(me),
            env(&[("ANTIGRAVITY_CONVERSATION_ID", "11111111-2222-3333-4444-555555555555")]),
        ),
        "explicit"
    );
    assert_eq!(
        resolve_sweep(
            None,
            Some(me),
            env(&[
                ("LOOM_SWEEP_RUN_ID", "r"),
                ("ANTIGRAVITY_CONVERSATION_ID", "11111111-2222-3333-4444-555555555555"),
            ]),
        ),
        "r"
    );
    assert_eq!(
        resolve_sweep(
            None,
            Some(me),
            env(&[
                ("LOOM_TERMINAL_ID", "daemon-d"),
                ("ANTIGRAVITY_CONVERSATION_ID", "11111111-2222-3333-4444-555555555555"),
            ]),
        ),
        "d"
    );
}

#[test]
fn the_lease_body_starts_with_its_marker_and_a_renewal_changes_it() {
    let me = who(Role::Doctor, "s");
    let first = lease_body(&me, 7, None, None);
    assert_eq!(first.lines().next(), Some(me.lease_marker().as_str()));
    assert!(!first.contains("loom:provenance"));
    let renewed = lease_body(&me, 7, Some(now()), None);
    assert_ne!(first, renewed);
    assert_eq!(parse_record(&renewed), Some(Record::Lease(me)));
}

/// #15967: a Doctor lease's claim-time head rides the marker as a fifth token
/// past `step=`, and the renewer keeps it on every renewal.
#[test]
fn a_doctor_lease_keeps_its_claim_time_head_through_renewal() {
    let mut me = who(Role::Doctor, "s");
    me.step = Some(StepRole::Doctor);
    let marker = me.lease_marker_at(Some(HEAD));
    assert_eq!(
        marker,
        format!(
            "<!-- loom:pr-lease role=doctor host={} sweep=s step=doctor head={HEAD} -->",
            me.host
        )
    );
    assert_eq!(lease_marker_without_head(&me), me.lease_marker());
    assert_eq!(
        parse_record(&marker),
        Some(Record::Lease(me.clone())),
        "identity ignores the head"
    );
    assert_eq!(lease_head(&marker).as_deref(), Some(HEAD));
    let renewed = lease_body(&me, 7, Some(now()), Some(HEAD));
    assert_eq!(renewed.lines().next(), Some(marker.as_str()));
    assert_eq!(lease_head(&renewed).as_deref(), Some(HEAD));
}

fn lease_marker_without_head(me: &Identity) -> String {
    me.lease_marker_at(None)
}

// ---- renewer ------------------------------------------------------------

#[test]
fn the_renewer_stops_and_skips_on_the_right_signals() {
    let open = (true, vec!["loom:treating".to_string()]);
    let bare = (true, Vec::new());
    let closed = (false, vec!["loom:treating".to_string()]);
    let ok = lease_renewer_exit_renew();
    let mut m = 0;
    assert_eq!(
        decide(true, fresh(10, 100), ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Renew
    );
    assert!(matches!(
        decide(false, fresh(10, 100), ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
    assert!(matches!(
        decide(true, fresh(100, 100), ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
    assert!(matches!(
        decide(true, fresh(10, 100), 3, Some(&open), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
    assert!(matches!(
        decide(true, fresh(10, 100), ok, Some(&closed), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
    assert_eq!(
        decide(true, fresh(10, 100), ok, None, Some("loom:treating"), &mut m),
        Step::Skip
    );
    // The label must be gone for LABEL_MISS_LIMIT consecutive cycles.
    m = 0;
    for _ in 1..LABEL_MISS_LIMIT {
        assert_eq!(
            decide(true, fresh(10, 100), ok, Some(&bare), Some("loom:treating"), &mut m),
            Step::Skip
        );
    }
    assert!(matches!(
        decide(true, fresh(10, 100), ok, Some(&bare), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
    m = 1;
    assert_eq!(
        decide(true, fresh(10, 100), ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Renew
    );
    assert_eq!(m, 0, "a present label resets the streak");
}

/// Clocks for a lease renewed a minute ago, `elapsed` into a `cap` lifetime.
fn fresh(elapsed: i64, cap: u64) -> Clocks {
    Clocks {
        elapsed_secs: elapsed,
        cap_secs: cap,
        since_renewal_secs: 60,
        ttl_secs: 900,
    }
}

#[test]
fn the_renewer_stops_once_its_last_renewal_is_a_ttl_old_by_the_wall_clock() {
    let open = (true, vec!["loom:treating".to_string()]);
    let ok = lease_renewer_exit_renew();
    let mut m = 0;
    let at = |since: i64| Clocks {
        since_renewal_secs: since,
        ..fresh(10, 14_400)
    };
    // Inside the TTL less the margin: renew.
    let limit = i64::try_from(900 - RENEW_MARGIN_SECS).unwrap();
    assert_eq!(
        decide(true, at(limit - 1), ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Renew
    );
    // At or past it, even with the PR open and labelled and the forge
    // unreadable: stop, never renew.
    for since in [limit, 900, 20 * 60, 3 * 3600] {
        assert!(
            matches!(
                decide(true, at(since), ok, None, Some("loom:treating"), &mut m),
                Step::Stop(_)
            ),
            "{since}"
        );
        assert!(matches!(
            decide(true, at(since), ok, Some(&open), Some("loom:treating"), &mut m),
            Step::Stop(_)
        ));
    }
    // A short TTL clamps the margin to a quarter of it.
    let short = Clocks {
        since_renewal_secs: 44,
        ttl_secs: 60,
        ..fresh(10, 14_400)
    };
    assert_eq!(decide(true, short, ok, Some(&open), Some("loom:treating"), &mut m), Step::Renew);
    let short = Clocks {
        since_renewal_secs: 45,
        ..short
    };
    assert!(matches!(
        decide(true, short, ok, Some(&open), Some("loom:treating"), &mut m),
        Step::Stop(_)
    ));
}

#[test]
fn the_age_cap_and_the_renewal_age_are_wall_clock() {
    // A Mac asleep 5 h: `Instant` would read ~0 elapsed; the wall clock
    // reads 5 h, past both the cap and the TTL.
    let started = now() - chrono::Duration::hours(5);
    let woke = now();
    let clocks = Clocks {
        elapsed_secs: wall_secs(woke, started),
        cap_secs: 14_400,
        since_renewal_secs: wall_secs(woke, started),
        ttl_secs: 900,
    };
    let open = (true, vec!["loom:reviewing".to_string()]);
    let mut m = 0;
    assert_eq!(
        decide(
            true,
            clocks,
            lease_renewer_exit_renew(),
            Some(&open),
            Some("loom:reviewing"),
            &mut m
        ),
        Step::Stop("the age cap passed")
    );
    assert_eq!(wall_secs(woke, started), 5 * 3600);
}

#[test]
fn a_woken_renewer_never_revives_an_expired_lease_a_peer_has_since_claimed() {
    // A's lease (comment 100) went 20 min without a renewal (host asleep, or
    // three unreadable cycles); it aged out and peer B claimed (comment 200).
    let a = who(Role::Doctor, "sweep-a");
    let b = who(Role::Doctor, "sweep-b");
    let rows = vec![lease(100, 20, &a), lease(200, 1, &b)];
    assert_eq!(state(&rows, &b), ClaimState::HeldBySelf { id: 200 });
    // A's renewer wakes. The wall-clock guard stops it before any PATCH…
    let open = (true, vec!["loom:treating".to_string()]);
    let woke = Clocks {
        since_renewal_secs: 20 * 60,
        ..fresh(30 * 60, 14_400)
    };
    let mut m = 0;
    assert!(matches!(
        decide(
            true,
            woke,
            lease_renewer_exit_renew(),
            Some(&open),
            Some("loom:treating"),
            &mut m
        ),
        Step::Stop(_)
    ));
    // …and the forge guard stops it independently: B holds the claim.
    let seen_by_a = state(&rows, &a);
    assert!(matches!(seen_by_a, ClaimState::HeldByPeer { id: 200, .. }));
    assert!(matches!(forge_guard(Some(&seen_by_a), 100), Step::Stop(_)));
    // With no peer yet, A's aged-out lease reads Free: still no renewal.
    let alone = vec![lease(100, 20, &a)];
    assert!(matches!(forge_guard(Some(&state(&alone, &a)), 100), Step::Stop(_)));
    // Nothing was renewed, so B's fence still passes and A's refuses.
    assert_eq!(fence(Some(&rows), &b, now(), ttl()), Fence::Pass);
    assert_eq!(fence(Some(&rows), &a, now(), ttl()), Fence::Superseded(b));
}

#[test]
fn the_forge_guard_renews_only_the_holders_own_earliest_live_lease() {
    let a = who(Role::Judge, "sweep-a");
    let rows = vec![lease(100, 4, &a)];
    assert_eq!(forge_guard(Some(&state(&rows, &a)), 100), Step::Renew);
    // A different comment of the same identity is the earliest: not ours.
    assert!(matches!(forge_guard(Some(&state(&rows, &a)), 300), Step::Stop(_)));
    // Unreadable: defer to the wall-clock guard `decide` already applied.
    assert_eq!(forge_guard(None, 100), Step::Renew);
    assert_eq!(forge_guard(Some(&ClaimState::Unknown), 100), Step::Renew);
}

#[test]
fn the_margin_outlasts_the_gh_calls_after_the_clock_check() {
    // The forge read and the PATCH, each bounded by GH_TIMEOUT, plus slack.
    assert!(RENEW_MARGIN_SECS > 2 * GH_TIMEOUT.as_secs());
    // At the default TTL the clamp does not bite.
    assert_eq!(renew_margin_secs(900), RENEW_MARGIN_SECS);
    assert_eq!(renew_margin_secs(60), 15);
}

#[test]
fn the_wall_clock_is_rechecked_immediately_before_the_patch() {
    // The top-of-cycle check passes one second inside the margin…
    let open = (true, vec!["loom:treating".to_string()]);
    let limit = i64::try_from(900 - RENEW_MARGIN_SECS).unwrap();
    let last_renewed = now() - chrono::Duration::seconds(limit - 1);
    let checked = Clocks {
        since_renewal_secs: wall_secs(now(), last_renewed),
        ..fresh(10, 14_400)
    };
    let mut m = 0;
    assert_eq!(
        decide(
            true,
            checked,
            lease_renewer_exit_renew(),
            Some(&open),
            Some("loom:treating"),
            &mut m
        ),
        Step::Renew
    );
    assert_eq!(pre_patch_guard(now(), last_renewed, 900), Step::Renew);
    // …then a slow forge read (up to GH_TIMEOUT) carries it into the margin:
    // the pre-PATCH re-check stops the loop rather than PATCH.
    let after_read = now() + chrono::Duration::from_std(GH_TIMEOUT).unwrap();
    assert!(matches!(pre_patch_guard(after_read, last_renewed, 900), Step::Stop(_)));
    // One second is enough to cross it.
    assert!(matches!(
        pre_patch_guard(now() + chrono::Duration::seconds(1), last_renewed, 900),
        Step::Stop(_)
    ));
}

#[test]
fn the_forge_guard_judges_its_own_lease_against_ttl_less_the_margin() {
    let a = who(Role::Doctor, "sweep-a");
    let b = who(Role::Doctor, "sweep-b");
    // Live against the full TTL (13 min < 15) but inside the margin
    // (13 min > 15 min - RENEW_MARGIN_SECS): no renewal.
    let late = vec![lease(100, 13, &a)];
    assert_eq!(state(&late, &a), ClaimState::HeldBySelf { id: 100 });
    assert_eq!(forge_state(&late, &a, now(), ttl()), ClaimState::Free);
    assert!(matches!(
        forge_guard(Some(&forge_state(&late, &a, now(), ttl())), 100),
        Step::Stop(_)
    ));
    // Comfortably live: renew.
    let ok = vec![lease(100, 5, &a)];
    assert_eq!(forge_guard(Some(&forge_state(&ok, &a, now(), ttl())), 100), Step::Renew);
    // A peer's older lease inside the margin is still judged at the full
    // TTL, as its own fence judges it: the peer holds, A must not renew.
    let peer = vec![lease(100, 13, &b), lease(200, 1, &a)];
    assert!(matches!(
        forge_state(&peer, &a, now(), ttl()),
        ClaimState::HeldByPeer { id: 100, .. }
    ));
    assert!(matches!(
        forge_guard(Some(&forge_state(&peer, &a, now(), ttl())), 200),
        Step::Stop(_)
    ));
}

fn lease_renewer_exit_renew() -> i32 {
    super::super::lease_renewer::EXIT_RENEW
}

// ---- claim end to end, against a fake gh --------------------------------

const AUTHOR: &str =
    r#""user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"author_association":"NONE""#;

/// A fake `gh` keeping the PR's comments in `<dir>/rows` (NDJSON). A POST
/// appends the full comment, and a PATCH replaces that comment's body and
/// update time; rows in `<dir>/late` join
/// the list after the first comments read (a peer racing the pre-check).
/// `<dir>/pull` answers the PR read (already in its `--jq` shape) and
/// `<dir>/checks` the head's check runs; without them both are unreadable.
/// `<dir>/fail_reads` (`<lo> <hi>`) fails the comment reads numbered `lo..=hi`
/// (from 0, the pre-check) as a throttled forge would, and `<dir>/fail_patch`
/// fails every PATCH after recording it, as a 403; `<dir>/fail_patch_429`
/// and `<dir>/fail_patch_404` fail it as those statuses (#16621). `<dir>/labels` logs every label
/// write (the per-head bound's `loom:operator`, #15967); `<dir>/fail_label`
/// fails each as a 403 and `<dir>/fail_label_404` as a 404 (already absent).
/// `<dir>/post_id` answers a POST, exit 0, with that file's text in place of
/// the id (empty: a forge that took the comment and named no number, #17280).
/// `<dir>/bodies` holds the full body of every POST. `<dir>/reruns` logs each
/// workflow rerun request (#17037; `<dir>/fail_rerun` fails it with that
/// file's text as stderr), `<dir>/status` answers the legacy commit-status
/// read, `<dir>/pullbody` the PR description read and `<dir>/pr_bodies` each
/// PR description write (`<dir>/fail_pr_patch` fails it as a 403).
/// Every call runs under a lock, so claimants on several threads see one
/// consistent comment list, as they would on the forge. A POST takes its
/// comment id from `<dir>/next` and advances that counter by rename, so the
/// file is never seen half-written; a counter it cannot read a number from
/// fails the POST (exit 1, nothing recorded) rather than answering an empty
/// id, which `claim` rightly reads as an unverified write (#17280).
fn fake_gh(dir: &Path) -> PathBuf {
    let d = dir.display();
    let script = format!(
        r#"#!/usr/bin/env bash
D="{d}"
[ -f "$D/fail" ] && {{ echo 'HTTP 502' >&2; exit 1; }}
until mkdir "$D/lock" 2>/dev/null; do sleep 0.01; done
trap 'rmdir "$D/lock"' EXIT
# Keep the complete body. Lease markers open their comment, while a hold's
# marker is on a later line, and verdict confirmation edits the existing id.
comment_row() {{
    jq -cn --argjson id "$1" --arg at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --arg body "$2" \
        '{{id:$id,updated_at:$at,body:$body,{AUTHOR}}}'
}}
case " $* " in
  *"/issues/"*"/labels"*)
    echo "$*" >> "$D/labels"
    [ -f "$D/fail_label" ] && {{ echo 'HTTP 403' >&2; exit 1; }}
    [ -f "$D/fail_label_404" ] && {{ echo 'HTTP 404' >&2; exit 1; }}
    if [ -f "$D/pull" ]; then
      for arg in "$@"; do
        case "$arg" in
          "labels[]="*) label="${{arg#*=}}"; update='.labels |= (. + [$label] | unique)' ;;
          */labels/*) label="${{arg##*/}}"; label="${{label//%3A/:}}"; update='.labels -= [$label]' ;;
          *) continue ;;
        esac
        jq -c --arg label "$label" "$update" "$D/pull" > "$D/pull.tmp" && mv "$D/pull.tmp" "$D/pull" || exit 1
      done
    fi
    exit 0 ;;
  *" POST "*"/actions/runs/"*)
    echo "$*" >> "$D/reruns"
    if [ -f "$D/fail_rerun" ]; then cat "$D/fail_rerun" >&2; exit 1; fi
    printf 'HTTP/2.0 201 X\r\n\r\n{{}}' ;;
  *" POST "*)
    [ -f "$D/fail_post_ratelimit" ] && {{
      echo 'gh: API rate limit exceeded for installation ID 151241341 (HTTP 403)' >&2
      exit 1
    }}
    [ -f "$D/fail_post_secondary" ] && {{
      echo 'gh: You have exceeded a secondary rate limit. Please wait a few minutes before you try again. (HTTP 403)' >&2
      exit 1
    }}
    [ -f "$D/fail_post_content_block" ] && {{
      echo 'gh: You have exceeded a secondary rate limit and have been temporarily blocked from content creation. Please wait a few minutes before you try again. (HTTP 403)' >&2
      exit 1
    }}
    [ -f "$D/fail_post_auth" ] && {{ echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1; }}
    prev=""; body=""
    for a in "$@"; do [ "$prev" = "-f" ] && body="${{a#body=}}"; prev="$a"; done
    first="${{body%%$'\n'*}}"
    id=$(cat "$D/next")
    case $id in ''|*[!0-9]*) echo "fake gh: comment id counter unreadable (${{id:-empty}}); comment not posted" >&2; exit 1 ;; esac
    echo $((id + 1)) > "$D/next.tmp" && mv -f "$D/next.tmp" "$D/next"
    comment_row "$id" "$body" >> "$D/rows" || exit 1
    echo "$first" >> "$D/posted"
    printf '%s\n--\n' "$body" >> "$D/bodies"
    [ -f "$D/post_id" ] && {{ cat "$D/post_id"; echo; exit 0; }}
    echo "$id" ;;
  *" DELETE "*)
    echo "$*" >> "$D/deleted"
    [ -f "$D/fail_delete" ] && {{ echo 'HTTP 404' >&2; exit 1; }}
    cid=""
    for a in "$@"; do case "$a" in */issues/comments/*) cid="${{a##*/}}" ;; esac; done
    jq -c --argjson cid "$cid" 'select(.id != $cid)' "$D/rows" > "$D/rows.tmp" || exit 1
    mv "$D/rows.tmp" "$D/rows" ;;
  *" PATCH "*"/pulls/"*)
    prev=""; body=""
    for a in "$@"; do [ "$prev" = "-f" ] && body="${{a#body=}}"; prev="$a"; done
    printf '%s\n--\n' "$body" >> "$D/pr_bodies"
    [ -f "$D/fail_pr_patch" ] && {{ echo 'HTTP 403' >&2; exit 1; }}
    exit 0 ;;
  *" PATCH "*)
    echo "$*" >> "$D/patched"
    [ -f "$D/fail_patch" ] && {{ echo 'HTTP 403' >&2; exit 1; }}
    [ -f "$D/fail_patch_429" ] && {{ echo 'HTTP 429' >&2; exit 1; }}
    [ -f "$D/fail_patch_404" ] && {{ echo 'HTTP 404' >&2; exit 1; }}
    prev=""; body=""; cid=""
    for a in "$@"; do
      [ "$prev" = "-f" ] && body="${{a#body=}}"
      case "$a" in */issues/comments/*) cid="${{a##*/}}" ;; esac
      prev="$a"
    done
    first="${{body%%$'\n'*}}"
    jq -c --argjson cid "$cid" 'select(.id != $cid)' "$D/rows" > "$D/rows.tmp" || exit 1
    comment_row "$cid" "$body" >> "$D/rows.tmp" || exit 1
    mv "$D/rows.tmp" "$D/rows" ;;
  *"/issues/comments/"*)
    for a in "$@"; do case "$a" in */issues/comments/*) cid="${{a##*/}}" ;; esac; done
    cat "$D/comment-$cid" ;;
  *"/check-runs"*) [ -f "$D/checks" ] || exit 1; cat "$D/checks" ;;
  *"/rules/branches/"*) echo "$*" >> "$D/ruled"; [ -f "$D/rules" ] || exit 1; cat "$D/rules" ;;
  *"pulls?state=open"*) cat "$D/prs" 2>/dev/null || echo "" ;;
  *"/pulls/"*)
    case " $* " in
      *" --jq .body ") [ -f "$D/pullbody" ] || exit 1; cat "$D/pullbody" ;;
      *" --jq .comments ")
        if [ -f "$D/count_rows" ]; then wc -l < "$D/rows"
        elif [ -f "$D/pullcomments" ]; then cat "$D/pullcomments"
        else exit 1; fi ;;
      *) echo "$*" >> "$D/pulled"; cat "$D/pull" 2>/dev/null || echo "" ;;
    esac ;;
  *"/status"*) [ -f "$D/status" ] || exit 1; cat "$D/status" ;;
  *"/comments"*)
    n=$(cat "$D/reads" 2>/dev/null || echo 0); echo $((n + 1)) > "$D/reads"
    if [ -f "$D/fail_reads" ]; then
      read -r lo hi < "$D/fail_reads"
      if [ "$n" -ge "$lo" ] && [ "$n" -le "$hi" ]; then echo 'HTTP 403: rate limit' >&2; exit 1; fi
    fi
    if [ "$n" -ge 1 ] && [ -f "$D/late" ]; then cat "$D/late" >> "$D/rows"; rm "$D/late"; fi
    cat "$D/rows" ;;
  *"/issues/"*)
    case " $* " in
      *" --jq .comments ") [ -f "$D/issuecomments" ] || exit 1; cat "$D/issuecomments" ;;
      *) exit 1 ;;
    esac ;;
  *) exit 1 ;;
esac
"#
    );
    let path = dir.join("gh");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("rows"), "").unwrap();
    fs::write(dir.join("next"), "500").unwrap();
    path
}

fn live_row(id: u64, holder: &Identity) -> String {
    let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    format!(
        r#"{{"id":{id},"updated_at":"{at}","body":"{}",{AUTHOR}}}"#,
        holder.lease_marker()
    ) + "\n"
}

/// Two short pauses: [`STEP_VERIFY_BACKOFF`]'s shape without its seconds.
const TEST_STEP_BACKOFF: &[Duration] = &[Duration::from_millis(10), Duration::from_millis(10)];

fn ctx(dir: &Path, me: Identity) -> Ctx {
    Ctx {
        common: Common {
            pr: 77,
            role: me.role,
            step: me.step,
            watch_pid: None,
            sweep_id: Some(me.sweep.clone()),
            workspace: dir.to_path_buf(),
            runtime: None,
            lease_deferred: false,
            write_deferred: false,
        },
        me,
        gh: Gh {
            bin: fake_gh_path(dir),
            root: dir.to_path_buf(),
            write_repo: Ok("acme/widgets".to_string()),
        },
        policy: TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new()),
        ttl: ttl(),
        now: Utc::now,
        manage_renewer: false,
        lease_file: None,
        step_verify_backoff: TEST_STEP_BACKOFF,
    }
}

fn fake_gh_path(dir: &Path) -> PathBuf {
    dir.join("gh")
}

fn posted(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("posted"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn a_batch_holds_the_champion_claim_until_the_reservation_returns() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let peer = ctx(dir.path(), who(Role::Champion, "ordinary-merge"));
    let result = with_batch_reservation_lease(&peer.gh, 77, &peer.policy, || {
        assert_eq!(peer.claim(), EXIT_PEER);
        let posted = posted(dir.path());
        assert_eq!(posted.len(), 1);
        assert!(posted[0].contains("step=champion_merge"));
        let rows = fs::read_to_string(dir.path().join("rows")).unwrap();
        let comment = serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(champion_claimed_elsewhere(&[comment]), None);
        Err::<(), _>("reservation write failed")
    });
    assert_eq!(result, Some(Err("reservation write failed")));
    assert_eq!(peer.claim(), EXIT_HELD, "a failed reservation must release its lease");
    assert_eq!(with_batch_reservation_lease(&peer.gh, 77, &peer.policy, || ()), None);
    assert_eq!(posted(dir.path()).len(), 2);
}

#[test]
fn a_batch_losing_the_champion_lease_race_never_reserves_or_releases_the_peer() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let peer = ctx(dir.path(), who(Role::Champion, "ordinary-merge"));
    fs::write(dir.path().join("late"), live_row(100, &peer.me)).unwrap();
    assert_eq!(with_batch_reservation_lease(&peer.gh, 77, &peer.policy, || ()), None);
    let rows = peer.gh.read_rows(77, &peer.policy);
    assert_eq!(peer.state_of(rows.as_deref()), ClaimState::HeldBySelf { id: 100 });
    assert_eq!(live_leases(&rows.unwrap(), Role::Champion, Utc::now(), ttl()).len(), 1);
}

#[test]
fn a_batch_borrows_the_dispatching_champions_lease_without_releasing_it() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let caller = ctx(dir.path(), who(Role::Champion, "this-step"));
    fs::write(dir.path().join("rows"), live_row(100, &caller.me)).unwrap();
    let reservation = who(Role::Champion, "batch-reserve-temp");
    let result = with_temporary_lease(
        &caller.gh,
        77,
        &caller.policy,
        reservation,
        Some(caller.me.clone()),
        || (),
    );
    assert_eq!(result, Some(()));
    assert!(posted(dir.path()).is_empty());
    assert!(!dir.path().join("patched").exists());
}

#[test]
fn claim_first_claimant_wins_and_a_second_stands_down_without_writing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let a = who(Role::Doctor, "sweep-a");
    assert_eq!(ctx(dir.path(), a.clone()).claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()), vec![a.lease_marker()]);
    let b = who(Role::Doctor, "sweep-b");
    assert_eq!(ctx(dir.path(), b).claim(), EXIT_PEER);
    assert_eq!(posted(dir.path()).len(), 1, "a peer-held claim writes nothing");
    // Re-claiming as the holder re-attaches instead of posting again.
    assert_eq!(ctx(dir.path(), a.clone()).claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()).len(), 1);
    assert_eq!(ctx(dir.path(), a).fence(), EXIT_HELD);
}

#[test]
fn claim_that_loses_the_race_posts_a_yield_and_exits_peer() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    // A peer's lease with an EARLIER id lands after our pre-check read.
    let peer = who(Role::Doctor, "sweep-peer");
    fs::write(dir.path().join("late"), live_row(100, &peer)).unwrap();
    let me = who(Role::Doctor, "sweep-me");
    assert_eq!(ctx(dir.path(), me.clone()).claim(), EXIT_PEER);
    let posted = posted(dir.path());
    assert_eq!(posted.len(), 2, "{posted:?}");
    assert_eq!(posted[0], me.lease_marker());
    assert_eq!(posted[1], me.yield_marker(&peer));
    // The loser's own fence now refuses too, and the winner's passes.
    assert_eq!(ctx(dir.path(), me).fence(), EXIT_PEER);
    assert_eq!(ctx(dir.path(), peer).fence(), EXIT_HELD);
}

#[test]
fn claim_refuses_without_writing_when_the_list_is_unreadable() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail"), "").unwrap();
    assert_eq!(ctx(dir.path(), who(Role::Judge, "s")).claim(), EXIT_UNVERIFIED);
    assert!(posted(dir.path()).is_empty());
}

// ---- a writer rate limit is named, not misreported (#13746) -----------------

/// The context with the write target refused for `why` (the write-scope
/// probe's answer, as `with_context` builds it).
fn ctx_probe_denied(dir: &Path, me: Identity, why: &str) -> Ctx {
    let mut c = ctx(dir, me);
    c.gh.write_repo = Err(why.to_string());
    c
}

#[test]
fn a_ratelimited_post_is_a_writer_refusal_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail_post_ratelimit"), "").unwrap();
    let c = ctx(dir.path(), who(Role::Judge, "s"));
    assert_eq!(c.claim(), EXIT_UNVERIFIED, "the exit contract is unchanged");
    assert!(posted(dir.path()).is_empty(), "no claim taken");
    // The POST's failure classifies, with the bounded facts.
    let err = c.gh.post_detail(77, "x").unwrap_err();
    let limited = match err {
        PostFailure::WriterLimited(l) => l,
        PostFailure::Other(why) => panic!("not classified: {why}"),
        PostFailure::ContentBlocked(_) => panic!("a primary limit is not a content block"),
    };
    assert_eq!(limited.stage, crate::writer_limit::WriterStage::LeasePost);
    assert_eq!(limited.status, Some(403));
    assert_eq!(limited.installation.as_deref(), Some("151241341"));
    let line = limited.stderr_line();
    assert!(line.contains("stage=comment_post"), "{line}");
    assert!(line.contains("status=403"), "{line}");
    assert!(line.contains("resource=core"), "{line}");
    assert!(line.ends_with("— no claim taken; stand down"), "{line}");
}

#[test]
fn a_secondary_or_auth_post_refusal_keeps_its_own_diagnostic() {
    for fixture in ["fail_post_secondary", "fail_post_auth"] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fs::write(dir.path().join(fixture), "").unwrap();
        let c = ctx(dir.path(), who(Role::Judge, "s"));
        assert_eq!(c.claim(), EXIT_UNVERIFIED);
        assert!(posted(dir.path()).is_empty(), "{fixture}: no claim taken");
        match c.gh.post_detail(77, "x") {
            Err(PostFailure::Other(why)) => {
                assert!(!why.contains("writer rate-limited"), "{fixture}: {why}");
                assert!(!why.contains("content creation blocked"), "{fixture}: {why}");
                assert!(!why.is_empty(), "{fixture} names its cause");
            }
            Err(PostFailure::WriterLimited(_)) => panic!("{fixture} must not classify"),
            Err(PostFailure::ContentBlocked(_)) => {
                panic!("{fixture} is not a content-creation block")
            }
            Ok(_) => panic!("{fixture} must fail"),
        }
    }
}

/// #17575: GitHub's content-creation block on the lease POST is its own
/// typed handoff on stdout (so the daemon's preclaim tells the captain, and
/// a vendor stderr line alone never does), with the public exit contract
/// unchanged: unverified, nothing written.
#[test]
fn a_content_creation_block_hands_over_on_stdout_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail_post_content_block"), "").unwrap();
    let c = ctx(dir.path(), who(Role::Judge, "s"));
    assert_eq!(c.claim(), EXIT_UNVERIFIED, "the exit contract is unchanged");
    assert!(posted(dir.path()).is_empty(), "no claim taken");
    let block = match c.gh.post_detail(77, "x") {
        Err(PostFailure::ContentBlocked(b)) => b,
        Err(other) => panic!("not the content block: {other:?}"),
        Ok(_) => panic!("the POST must fail"),
    };
    assert_eq!(block.stage, crate::writer_limit::WriterStage::LeasePost);
    let line = block.stderr_line();
    assert!(line.starts_with("content creation blocked: stage=comment_post"), "{line}");
    assert!(line.ends_with("— no claim taken; stand down"), "{line}");
    let handoff = block.handoff_line();
    assert!(handoff.starts_with("loom-claim-content-blocked "), "{handoff}");
    assert_eq!(crate::writer_limit::parse_content_block_handoff(&handoff), Some(block));
}

// ---- a POST that names no id (#17280) --------------------------------------

/// A POST the forge accepted whose answer names no numeric id is no claim:
/// the cause is kept, `claim` exits unverified, and nothing follows the one
/// write it attempted — the answer CI's race test saw (exit 0, nothing where
/// `--jq .id` prints), which must keep reading as a stand-down.
#[test]
fn a_post_that_names_no_id_takes_no_claim_and_fails_closed() {
    for (answer, why) in [
        ("", "the comment id was not a number ()"),
        ("not-an-id", "the comment id was not a number (not-an-id)"),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fs::write(dir.path().join("post_id"), answer).unwrap();
        let me = who(Role::Judge, "s");
        let c = ctx(dir.path(), me.clone());
        assert_eq!(c.claim(), EXIT_UNVERIFIED, "{answer:?}: no claim taken");
        assert_eq!(
            posted(dir.path()),
            vec![me.lease_marker()],
            "{answer:?}: no yield, no second post"
        );
        assert!(!dir.path().join("labels").exists(), "{answer:?}: no label write");
        assert_eq!(
            c.gh.post_detail(77, "x"),
            Err(PostFailure::Other(why.to_string())),
            "{answer:?}: the cause is kept"
        );
    }
}

/// The fake never gives that answer itself: an id counter it cannot read
/// fails the POST, names the counter, and records no comment, so a fault in
/// the fixture reads as that fault — not as a forge that took a comment and
/// named no number, which turned a race loser into `EXIT_UNVERIFIED`.
#[test]
fn an_unreadable_id_counter_fails_the_post_instead_of_answering_no_id() {
    for (state, counter, shown) in [
        ("an empty counter", Some(""), "empty"),
        ("a non-numeric counter", Some("five hundred"), "five hundred"),
        ("a missing counter", None, "empty"),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        match counter {
            Some(text) => fs::write(dir.path().join("next"), text).unwrap(),
            None => fs::remove_file(dir.path().join("next")).unwrap(),
        }
        let c = ctx(dir.path(), who(Role::Judge, "s"));
        assert_eq!(
            c.gh.post_detail(77, "x"),
            Err(PostFailure::Other(format!(
                "fake gh: comment id counter unreadable ({shown}); comment not posted"
            ))),
            "{state}: the POST fails and names its cause"
        );
        assert!(posted(dir.path()).is_empty(), "{state}: no comment recorded");
        assert_eq!(fs::read_to_string(dir.path().join("rows")).unwrap(), "", "{state}: no row");
        assert_eq!(
            ctx(dir.path(), who(Role::Judge, "s")).claim(),
            EXIT_UNVERIFIED,
            "{state}: no claim taken"
        );
    }
}

#[test]
fn a_ratelimited_write_scope_probe_is_named_at_the_probe_stage() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let why = "the credential in use cannot write to acme/widgets (gh api exited with 1: \
               gh: API rate limit exceeded for installation ID 151241341 (HTTP 403))";
    let c = ctx_probe_denied(dir.path(), who(Role::Judge, "s"), why);
    assert_eq!(c.claim(), EXIT_UNVERIFIED, "the exit contract is unchanged");
    assert!(posted(dir.path()).is_empty());
    let limited = crate::writer_limit::WriterLimited::classify(
        crate::writer_limit::WriterStage::PermissionProbe,
        None,
        why,
    )
    .unwrap();
    assert_eq!(limited.stage, crate::writer_limit::WriterStage::PermissionProbe);
    assert_eq!(limited.status, Some(403));
}

#[test]
fn an_ordinary_permission_denial_keeps_its_own_diagnostic() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let why = "the credential in use cannot write to acme/widgets (repository role `triage`)";
    let c = ctx_probe_denied(dir.path(), who(Role::Judge, "s"), why);
    assert_eq!(c.claim(), EXIT_UNVERIFIED);
    assert!(posted(dir.path()).is_empty());
    assert!(
        crate::writer_limit::WriterLimited::classify(
            crate::writer_limit::WriterStage::PermissionProbe,
            None,
            why,
        )
        .is_none(),
        "an ordinary denial is not a writer rate limit"
    );
}

// ---- the cause of an unreadable list is named (#13743) ---------------------

#[test]
fn a_nonzero_gh_exit_and_an_unrunnable_gh_give_distinct_reasons() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail"), "").unwrap();
    let mut c = ctx(dir.path(), who(Role::Judge, "s"));
    let exited = c.gh.read_rows_why(77, &c.policy).unwrap_err();
    assert!(exited.starts_with("gh exited "), "{exited}");
    assert!(exited.ends_with("HTTP 502"), "{exited}");
    c.gh.bin = dir.path().join("no-such-gh");
    let unrunnable = c.gh.read_rows_why(77, &c.policy).unwrap_err();
    assert_ne!(exited, unrunnable);
    assert!(!unrunnable.starts_with("gh exited "), "{unrunnable}");
}

#[test]
fn the_claim_stand_down_line_carries_the_cause_last() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail"), "").unwrap();
    let c = ctx(dir.path(), who(Role::Judge, "s"));
    let why = c.gh.read_rows_retrying_why(77, &c.policy).unwrap_err();
    let line = unreadable_claim_line(Some(&why));
    assert!(line.contains("nothing written — stand down: gh exited "), "{line}");
    assert!(line.ends_with("HTTP 502"), "{line}");
    assert!(unreadable_claim_line(None).ends_with("stand down"));
}

#[test]
fn the_check_stderr_line_carries_the_cause_last() {
    // #15105: `check` reported `unknown` with empty stderr.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail"), "").unwrap();
    let c = ctx(dir.path(), who(Role::Judge, "s"));
    let why = c.gh.read_rows_retrying_why(77, &c.policy).unwrap_err();
    let line = unreadable_check_line(Some(&why));
    assert!(line.contains("(state unknown): gh exited "), "{line}");
    assert!(line.ends_with("HTTP 502"), "{line}");
    assert!(unreadable_check_line(None).ends_with("(state unknown)"));
}

#[test]
fn an_exhausted_check_read_is_unknown_and_exits_unverified() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail"), "").unwrap();
    assert_eq!(ctx(dir.path(), who(Role::Judge, "s")).check(), EXIT_UNVERIFIED);
}

#[test]
fn a_check_read_that_recovers_on_retry_reports_the_resolved_state() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let me = who(Role::Judge, "sweep-j");
    fs::write(dir.path().join("rows"), live_row(100, &me)).unwrap();
    // The first read fails; the retry succeeds and resolves held-self.
    fs::write(dir.path().join("fail_reads"), "0 0").unwrap();
    assert_eq!(ctx(dir.path(), me).check(), EXIT_HELD);
}

#[test]
fn a_failure_reason_is_bounded_and_free_of_control_characters() {
    let r = bounded_reason(&format!("  a\x1b[31m\tb{}\n", "x".repeat(500)));
    assert!(!r.chars().any(char::is_control), "{r:?}");
    assert_eq!(r.chars().count(), REASON_MAX_CHARS + 1, "capped plus the ellipsis");
    assert!(r.ends_with('…'));
    assert_eq!(bounded_reason("HTTP 502\n"), "HTTP 502");
}

// ---- a read-back failure after the claim write (#12252) -------------------

/// The step engine's Judge pre-claim identity (`--step judge`).
fn stepped_judge(sweep: &str) -> Identity {
    Identity {
        step: Some(StepRole::Judge),
        ..who(Role::Judge, sweep)
    }
}

/// Fail every comment read after the pre-check (reads 1 and on).
fn fail_read_back(dir: &Path) {
    fs::write(dir.join("fail_reads"), "1 1000\n").unwrap();
}

#[test]
fn a_step_claim_whose_read_back_fails_is_refused_and_its_lease_released() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fail_read_back(dir.path());
    let me = stepped_judge("sweep-step");
    assert_eq!(ctx(dir.path(), me.clone()).claim(), EXIT_UNVERIFIED);
    assert_eq!(posted(dir.path()), vec![me.lease_marker()], "the lease was written");
    let patched = patched(dir.path());
    assert!(patched.contains("repos/acme/widgets/issues/comments/500"), "{patched}");
    // Released plainly: a refused step never ran, so no no-verdict record.
    assert!(patched.contains(&format!("body={}\n", me.released_marker())), "{patched}");
    // Read-back: initial READ_ATTEMPTS, then one per backoff pause.
    let reads: u32 = fs::read_to_string(dir.path().join("reads"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(reads, 1 + READ_ATTEMPTS + 2, "bounded: no unbounded retry");
    // Once reads recover, a peer finds the PR free at once, not after a TTL.
    fs::remove_file(dir.path().join("fail_reads")).unwrap();
    assert_eq!(ctx(dir.path(), stepped_judge("sweep-peer")).claim(), EXIT_HELD);
}

/// #17616: the capped-hold routing block writes under this claim, so it names
/// the step. The same read-back failure lets a role-only claim through.
#[test]
fn only_a_stepped_champion_claim_refuses_an_unverified_order() {
    for (step, exit) in [
        (None, EXIT_HELD),
        (Some(StepRole::ChampionMerge), EXIT_UNVERIFIED),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fail_read_back(dir.path());
        let me = who(Role::Champion, "sweep-c");
        let mut claim = ctx(dir.path(), me);
        claim.common.step = step;
        assert_eq!(claim.claim(), exit, "{step:?}");
        assert_eq!(dir.path().join("patched").exists(), step.is_some(), "withdrawn");
    }
}

#[test]
fn a_step_claim_whose_withdrawal_also_fails_still_refuses() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fail_read_back(dir.path());
    fs::write(dir.path().join("fail_patch"), "").unwrap();
    assert_eq!(ctx(dir.path(), stepped_judge("s")).claim(), EXIT_UNVERIFIED);
    assert_eq!(patched(dir.path()).matches(" PATCH ").count(), 1, "one PATCH, no retry loop");
}

#[test]
fn a_step_claim_survives_a_throttle_burst_that_clears_within_the_backoff() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    // Every quick read-back fails; the first backoff read succeeds.
    fs::write(dir.path().join("fail_reads"), format!("1 {READ_ATTEMPTS}\n")).unwrap();
    let me = stepped_judge("sweep-step");
    assert_eq!(ctx(dir.path(), me.clone()).claim(), EXIT_HELD);
    assert!(!dir.path().join("patched").exists(), "a held claim is not withdrawn");
    assert_eq!(ctx(dir.path(), me).fence(), EXIT_HELD);
}

#[test]
fn a_step_claim_that_loses_after_the_backoff_still_yields() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail_reads"), format!("1 {READ_ATTEMPTS}\n")).unwrap();
    // A peer's earlier lease, visible from the second read on.
    let peer = stepped_judge("sweep-peer");
    fs::write(dir.path().join("late"), live_row(100, &peer)).unwrap();
    let me = stepped_judge("sweep-me");
    assert_eq!(ctx(dir.path(), me.clone()).claim(), EXIT_PEER);
    assert_eq!(posted(dir.path()), vec![me.lease_marker(), me.yield_marker(&peer)]);
}

#[test]
fn a_step_claim_with_a_clean_read_back_is_held_without_extra_reads() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let me = stepped_judge("sweep-step");
    assert_eq!(ctx(dir.path(), me).claim(), EXIT_HELD);
    let reads: u32 = fs::read_to_string(dir.path().join("reads"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The pre-check, one read-back, and the confirmation re-reads.
    assert_eq!(reads, 2 + CONFIRM_ATTEMPTS);
    assert!(!dir.path().join("patched").exists());
}

#[test]
fn a_stepless_claim_whose_read_back_fails_still_proceeds() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fail_read_back(dir.path());
    // A role prompt's own claim: #6287's fail-open, its fence catches a loss.
    assert_eq!(ctx(dir.path(), who(Role::Judge, "s")).claim(), EXIT_HELD);
    assert!(!dir.path().join("patched").exists());
    let reads: u32 = fs::read_to_string(dir.path().join("reads"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(reads, 1 + READ_ATTEMPTS, "no step backoff without --step");
}

#[test]
fn a_judge_claims_while_a_doctor_holds_the_pr() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("rows"), live_row(100, &who(Role::Doctor, "sweep-d"))).unwrap();
    assert_eq!(ctx(dir.path(), who(Role::Judge, "sweep-j")).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), who(Role::Doctor, "sweep-x")).check(), EXIT_PEER);
}

#[test]
fn release_rewrites_the_marker_so_the_claim_frees_at_once() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let a = who(Role::Doctor, "sweep-a");
    fs::write(dir.path().join("rows"), live_row(100, &a)).unwrap();
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    let patched = fs::read_to_string(dir.path().join("patched")).unwrap();
    assert!(patched.contains("repos/acme/widgets/issues/comments/100"), "{patched}");
    assert!(patched.contains(&a.released_marker()), "{patched}");
}

/// #14392: a second release, after the verdict step already released, patches
/// nothing, keeps the exit code, and is worded "already released" rather than
/// "released 0"; with no own row at all the plain zero count is kept.
#[test]
fn a_second_release_reports_already_released_not_zero() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let a = who(Role::Doctor, "sweep-a");
    fs::write(dir.path().join("rows"), live_row(100, &a)).unwrap();
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("issues/comments/100"));

    // The row now carries the released marker; release again.
    fs::remove_file(dir.path().join("patched")).unwrap();
    fs::write(dir.path().join("rows"), row_at(100, Utc::now(), &a.released_marker())).unwrap();
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).is_empty(), "an already-released row is not rewritten");

    assert_eq!(
        release_summary("released", 0, 1, 1),
        "already released (1 lease comment(s)); stopped 1 renewer(s)"
    );
    assert_eq!(
        release_summary("released", 0, 0, 1),
        "released 0 lease comment(s); stopped 1 renewer(s)"
    );
    assert_eq!(
        release_summary("released", 1, 2, 0),
        "released 1 lease comment(s); stopped 0 renewer(s)"
    );
    assert_eq!(
        release_summary("reaped", 0, 0, 0),
        "reaped 0 lease comment(s); stopped 0 renewer(s)"
    );
}

/// #14807: after the verdict step's release and the role's own second
/// release, no row keeps the live prefix, `check` reports the claim free,
/// and the released row's visible prose no longer says the claim "is held
/// by" — a human reading the PR must not see a live-looking claim behind a
/// released marker.
#[test]
fn a_released_row_no_longer_reads_as_a_held_claim() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let a = who(Role::Judge, "sweep-j");
    assert_eq!(ctx(dir.path(), a.clone()).claim(), EXIT_HELD);

    // The fake `gh` keeps only a row's first line; restore the full body
    // the real forge holds (claim prose plus a renewal line) so the release
    // is observed against a live-shaped row. The claim's post took id 500.
    let live = lease_body(&a, 77, Some(Utc::now()), None);
    let json = live
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    fs::write(
        dir.path().join("rows"),
        format!(
            r#"{{"id":500,"updated_at":"{}","body":"{json}",{AUTHOR}}}"#,
            Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ) + "\n",
    )
    .unwrap();

    // The verdict step's release rewrites the row it posted…
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    let first_patch = patched(dir.path());
    assert!(first_patch.contains(&a.released_marker()), "{first_patch}");
    assert!(first_patch.contains("was released"), "{first_patch}");
    assert!(!first_patch.contains("is held by"), "{first_patch}");

    // …and the role's own second release patches nothing (#14392).
    fs::remove_file(dir.path().join("patched")).unwrap();
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).is_empty(), "an already-released row is not rewritten");

    // No row keeps the live prefix; with no live lease at all, the exit 0
    // from `check` is the free state, not held-self.
    let rows = fs::read_to_string(dir.path().join("rows")).unwrap();
    assert!(!rows.contains(LEASE_PREFIX), "{rows}");
    assert_eq!(ctx(dir.path(), a).check(), EXIT_HELD);
}

/// #14807: release and reap only change their own lease record.
#[test]
fn release_and_reap_describe_only_the_departing_lease() {
    for reaped in [false, true] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let departing = on("host-a", "sweep-j");
        let peer = on("host-b", "sweep-peer");
        fs::write(dir.path().join("rows"), live_row(100, &departing) + &live_row(101, &peer))
            .unwrap();
        let departing_ctx = ctx(dir.path(), departing.clone());
        let result = if reaped {
            departing_ctx.reap("timeout", None, None)
        } else {
            departing_ctx.release(None, None, None)
        };
        assert_eq!(result, EXIT_HELD);

        let text = patched(dir.path());
        assert!(text.contains("issues/comments/100"), "{text}");
        assert!(text.contains(&departing.released_marker()), "{text}");
        assert!(!text.contains("issues/comments/101"), "{text}");
        assert_eq!(departing_ctx.check(), EXIT_PEER);
        let verb = if reaped { "reaped" } else { "released" };
        assert!(text.contains(&format!("was {verb}.")), "{text}");
        assert!(text.contains("This **PR lease record** (#9401) is no longer live."), "{text}");
        assert!(!text.contains("is held by"), "{text}");
        assert!(!text.contains("the claim is free"), "{text}");
        assert!(!text.contains("finished with it"), "{text}");
    }
}

/// #13132: a release missing the claim's identity names the claimant and
/// exits nonzero, leaving the lease untouched; the right identity releases.
#[test]
fn a_release_under_the_wrong_identity_names_the_claimant_and_exits_nonzero() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let claimant = who(Role::Doctor, "sweep-pid-1");
    fs::write(dir.path().join("rows"), live_row(100, &claimant)).unwrap();
    let wrong = who(Role::Doctor, "pr-lease-unknown");
    assert_eq!(ctx(dir.path(), wrong).release(None, None, None), EXIT_MISMATCH);
    assert!(patched(dir.path()).is_empty(), "the lease is untouched");
    assert_eq!(ctx(dir.path(), claimant).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("issues/comments/100"));
}

#[test]
fn a_release_with_no_matching_same_host_lease_of_the_role_still_exits_zero() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let me = who(Role::Doctor, "sweep-b");
    // nothing at all
    assert_eq!(ctx(dir.path(), me.clone()).release(None, None, None), EXIT_HELD);
    // another host's lease, another role's lease, an expired lease
    let mut other_host = who(Role::Doctor, "sweep-a");
    other_host.host = "elsewhere".into();
    let rows = live_row(100, &other_host)
        + &live_row(101, &who(Role::Judge, "sweep-j"))
        + &row_at(
            102,
            Utc::now() - chrono::Duration::days(1),
            &who(Role::Doctor, "old").lease_marker(),
        );
    fs::write(dir.path().join("rows"), rows).unwrap();
    assert_eq!(ctx(dir.path(), me).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).is_empty());
}

#[test]
fn claim_refuses_without_writing_when_write_scope_denies_the_repo() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let mut c = ctx(dir.path(), who(Role::Doctor, "s"));
    c.gh.write_repo = Err("not a managed repository".to_string());
    assert_eq!(c.claim(), EXIT_UNVERIFIED);
    assert!(posted(dir.path()).is_empty(), "#9548: no write to an unvetted repo");
}

/// #12616: a Champion's released lease records its step outcome, `none` when
/// it wrote no `CHAMPION-STEP` line, and nothing for a merge.
#[test]
fn a_champion_release_records_its_step_outcome() {
    let release = |outcome: Option<&str>| {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let a = who(Role::Champion, "sweep-c");
        fs::write(dir.path().join("rows"), live_row(100, &a)).unwrap();
        assert_eq!(ctx(dir.path(), a.clone()).release(None, outcome, None), EXIT_HELD);
        (a, fs::read_to_string(dir.path().join("patched")).unwrap())
    };
    let (a, patched) = release(Some("head-moved"));
    assert!(patched.contains(&a.released_marker_with(" outcome=head-moved")), "{patched}");
    let (a, patched) = release(None);
    assert!(patched.contains(&a.released_marker_with(" outcome=none")), "{patched}");
    let (a, patched) = release(Some("merged"));
    assert!(patched.contains(&a.released_marker()), "{patched}");
    let (a, patched) = release(Some("a b-->"));
    assert!(patched.contains(&a.released_marker_with(" outcome=ab--")), "{patched}");
}

/// #12715: a requeued or skipped Champion release names the gate it stopped
/// at; a stop that names none is `unspecified`, never a guess.
#[test]
fn a_champion_stop_release_records_its_gate() {
    let release = |outcome: &str, reason: Option<&str>| {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let a = who(Role::Champion, "sweep-c");
        fs::write(dir.path().join("rows"), live_row(100, &a)).unwrap();
        assert_eq!(ctx(dir.path(), a.clone()).release(None, Some(outcome), reason), EXIT_HELD);
        (a, fs::read_to_string(dir.path().join("patched")).unwrap())
    };
    for (outcome, reason, want) in [
        ("skipped", Some("facts_unread"), " outcome=skipped reason=facts_unread"),
        ("requeued", Some("merge_rc7"), " outcome=requeued reason=merge_rc7"),
        ("requeued", None, " outcome=requeued reason=unspecified"),
        ("skipped", Some("a b-->"), " outcome=skipped reason=ab--"),
        ("held", Some("facts_unread"), " outcome=held"),
    ] {
        let (a, patched) = release(outcome, reason);
        assert!(patched.contains(&a.released_marker_with(want)), "{want}: {patched}");
    }
}

/// #12616, #17033: the daemon's reap of a Champion step that wrote no
/// `CHAMPION-STEP` line records `outcome=none` — and now says why the daemon
/// released the lease (`reaped=<reason>`), where it used to leave a bare
/// `outcome=none` with no trace of why the merge did not happen.
#[test]
fn a_champion_that_only_read_a_previous_report_reaps_with_no_outcome() {
    use crate::sweep_registry::step_spawn::capture::section_report;
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let dead = who(Role::Champion, "sweep-c");
    let log = dir.path().join("step.log");
    fs::write(
        &log,
        concat!(
            "==== loom-daemon dispatch: t sweep_id=sweep-c item=77 step=champion_merge ====\n",
            r#"{"type":"tool_result","tool":"loom_read","output":"CHAMPION-STEP mode=pr item=77 outcome=skipped reason=guard_refused"}"#,
            "\n",
        ),
    )
    .unwrap();
    let typed =
        section_report(&log, &dead.sweep, StepRole::ChampionMerge, 77).and_then(|report| report.1);
    fs::write(dir.path().join("rows"), live_row(100, &dead)).unwrap();
    assert_eq!(
        ctx(dir.path(), dead.clone()).reap(
            "exited",
            typed.as_ref().map(|t| t.word.as_str()),
            typed.as_ref().and_then(|t| t.gate.as_deref()),
        ),
        EXIT_HELD
    );
    let patched = patched(dir.path());
    assert!(
        patched.contains(&dead.released_marker_with(" outcome=none reaped=exited")),
        "{patched}"
    );
    let (_, visible) = patched.split_once('\n').unwrap();
    assert!(visible.contains("The step supplied no outcome."), "{visible}");
    assert!(visible.contains("The daemon's reap reason was `exited`."), "{visible}");
    assert!(!patched.contains("guard_refused"), "{patched}");
}

/// #17033: a Champion merge step can write its `CHAMPION-STEP` line and end
/// without releasing its lease. The daemon's reap then records the outcome it
/// read in the step's log — the word and, for a stop, the gate — so the PR
/// shows why the merge did not happen instead of `outcome=none`. Every stop
/// gate of the closed set, and `merge_rc<N>`, survive the reap verbatim.
#[test]
fn a_reaped_champion_stop_records_its_outcome_and_gate() {
    use crate::observability::step_verdict::champion::STOP_REASONS;
    let reap = |outcome: Option<&str>, gate: Option<&str>| {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let dead = who(Role::Champion, "sweep-c");
        fs::write(dir.path().join("rows"), live_row(100, &dead)).unwrap();
        assert_eq!(ctx(dir.path(), dead.clone()).reap("exited", outcome, gate), EXIT_HELD);
        (dead.clone(), fs::read_to_string(dir.path().join("patched")).unwrap())
    };
    let mut gates: Vec<&str> = STOP_REASONS.to_vec();
    gates.extend(["merge_rc3", "merge_rc12"]);
    for (outcome, gate) in gates
        .iter()
        .flat_map(|gate| [("skipped", *gate), ("requeued", *gate)])
    {
        let (dead, patched) = reap(Some(outcome), Some(gate));
        assert!(
            patched.contains(
                &dead.released_marker_with(&format!(
                    " outcome={outcome} reason={gate} reaped=exited"
                ))
            ),
            "{outcome} {gate}: {patched}"
        );
        let (_, visible) = patched.split_once('\n').unwrap();
        assert!(
            visible.contains(&format!("reported `{outcome}` with reason `{gate}`.")),
            "{visible}"
        );
        assert!(visible.contains("The daemon's reap reason was `exited`."), "{visible}");
        assert!(!patched.contains("outcome=none"), "{patched}");
    }
    // A stop that named no gate is `unspecified`, as the session's own
    // release would record it.
    let (dead, patched) = reap(Some("skipped"), None);
    assert!(
        patched.contains(
            &dead.released_marker_with(" outcome=skipped reason=unspecified reaped=exited")
        ),
        "{patched}"
    );
    // A word that is not a stop records no gate.
    for word in ["held", "rejected", "not-eligible", "head-moved", "triaged"] {
        let (dead, patched) = reap(Some(word), Some("guard_refused"));
        let expected = format!(" outcome={word} reaped=exited");
        assert!(patched.contains(&dead.released_marker_with(&expected)), "{word}: {patched}");
    }
    // A merge keeps only its identity, as a session's own release does.
    let (dead, patched) = reap(Some("merged"), None);
    assert!(patched.contains(&dead.released_marker_with("")), "{patched}");
    assert!(!patched.contains("outcome="), "{patched}");
    // The reap reason is bounded to the marker's token charset.
    let (_, patched) = reap(None, None);
    assert!(patched.contains("outcome=none reaped=exited"), "{patched}");
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let dead = who(Role::Champion, "sweep-c");
    fs::write(dir.path().join("rows"), live_row(100, &dead)).unwrap();
    assert_eq!(ctx(dir.path(), dead.clone()).reap("a b-->x", None, None), EXIT_HELD);
    let patched = fs::read_to_string(dir.path().join("patched")).unwrap();
    assert!(
        patched.contains(&dead.released_marker_with(" outcome=none reaped=ab--x")),
        "{patched}"
    );
    // The reap of another role's lease is unchanged: no outcome, no reap field.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let judge = who(Role::Judge, "sweep-j");
    fs::write(dir.path().join("rows"), live_row(100, &judge)).unwrap();
    assert_eq!(
        ctx(dir.path(), judge.clone()).reap("exited", Some("skipped"), Some("guard_refused")),
        EXIT_HELD
    );
    let patched = fs::read_to_string(dir.path().join("patched")).unwrap();
    assert!(patched.contains(&judge.released_marker_with("")), "{patched}");
    assert!(!patched.contains("outcome="), "{patched}");
}

#[test]
fn champion_reap_comment_records_the_gate_and_the_sandbox_failure() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let dead = who(Role::Champion, "sweep-c");
    fs::write(dir.path().join("rows"), live_row(100, &dead)).unwrap();
    assert_eq!(
        ctx(dir.path(), dead.clone()).reap(
            crate::pr_lease_reap::REASON_SANDBOX_UNAVAILABLE,
            Some("skipped"),
            Some("facts_unread"),
        ),
        EXIT_HELD
    );
    let patched = patched(dir.path());
    assert!(
        patched.contains(&dead.released_marker_with(
            " outcome=skipped reason=facts_unread reaped=sandbox_unavailable"
        )),
        "{patched}"
    );
    let (_, visible) = patched.split_once('\n').unwrap();
    assert!(visible.contains("reported `skipped` with reason `facts_unread`."), "{visible}");
    assert!(
        visible.contains("The daemon's reap reason was `sandbox_unavailable`."),
        "{visible}"
    );
}

#[test]
fn adjacent_workspaces_with_the_same_step_id_drain_only_their_own_journal() {
    use crate::observability::pick_journal::{adopt, set_test_journal, step_path, take};
    use crate::observability::step_verdict::{
        self, refusals::RefusalStore, Context, Source, StepSource,
    };

    let writer = TempDir::new().unwrap();
    let other = TempDir::new().unwrap();
    let journals = TempDir::new().unwrap();
    let sweep = "step-champion_merge-77-1795104600";
    let path_for = |root: &Path| {
        journals
            .path()
            .join(step_path(root, sweep).file_name().unwrap())
    };
    let writer_path = path_for(writer.path());
    let other_path = path_for(other.path());

    fake_gh(writer.path());
    let owner = Identity::new(Role::Champion, "host-a1b2c3d4".into(), sweep.into(), None).unwrap();
    fs::write(writer.path().join("rows"), live_row(100, &owner)).unwrap();
    set_test_journal(Some(writer_path.clone()));
    let result =
        ctx(writer.path(), owner.clone()).release(None, Some("skipped"), Some("guard_refused"));
    set_test_journal(None);
    assert_eq!(result, EXIT_HELD);
    let rows = fs::read_to_string(writer.path().join("rows")).unwrap();
    assert!(
        rows.contains(RELEASED_PREFIX) && rows.contains("outcome=skipped reason=guard_refused")
    );
    assert!(writer_path.is_file());

    // A release from the other checkout can succeed without writing to the
    // journal it inherited from the first checkout.
    fake_gh(other.path());
    fs::write(other.path().join("rows"), live_row(101, &owner)).unwrap();
    let mut foreign = ctx(other.path(), owner);
    foreign.gh.write_repo = Ok("acme/other".to_string());
    let owned_entries = fs::read(&writer_path).unwrap();
    set_test_journal(Some(writer_path.clone()));
    let result = foreign.release(None, Some("skipped"), Some("facts_unread"));
    set_test_journal(None);
    assert_eq!(result, EXIT_HELD);
    let rows = fs::read_to_string(other.path().join("rows")).unwrap();
    assert!(rows.contains(RELEASED_PREFIX) && rows.contains("outcome=skipped reason=facts_unread"));
    assert_eq!(fs::read(&writer_path).unwrap(), owned_entries);

    let legacy_path = journals.path().join(format!("step-{sweep}.jsonl"));
    fs::write(&legacy_path, &owned_entries).unwrap();

    let step = Source::Step(StepSource {
        sweep_id: sweep.to_string(),
        step: StepRole::ChampionMerge,
        item: 77,
        end: crate::sweep_registry::step_spawn::capture::StepEnd::Exited(Some(0)),
        log_text: None,
        hold_auth_before: None,
    });
    let reason = |root: &Path, path, repo| {
        adopt(root, path);
        let journal = take(root).unwrap();
        let cx = Context {
            role: "champion",
            repo,
            host: "host-a1b2c3d4",
            now: Utc::now(),
        };
        step_verdict::records_for(&cx, &step, Some(&journal), &mut RefusalStore::default())
            .into_iter()
            .next()
            .unwrap()
            .reason
    };
    assert_eq!(reason(other.path(), other_path, "acme/other").as_deref(), Some("unclassified"));
    assert!(writer_path.is_file(), "the other workspace consumed the writer's journal");
    assert_eq!(
        reason(writer.path(), writer_path.clone(), "acme/widgets").as_deref(),
        Some("guard_refused")
    );
    assert!(!writer_path.exists());
    assert_eq!(fs::read(legacy_path).unwrap(), owned_entries);
}

/// #14639: the step's own successful release journals its typed outcome —
/// the trusted fallback evidence the step's projection reads when its log
/// has no `CHAMPION-STEP` line. A reap (not the step's own word) and a
/// failed patch journal nothing, and neither does a release that records
/// no typed outcome (another role, a merge).
#[test]
fn a_successful_release_journals_its_typed_outcome_and_a_reap_does_not() {
    use crate::observability::pick_journal::{parse, set_test_journal, step_path, JournalEntry};
    use StepRole::{ChampionMerge, ChampionPromote};

    const SWEEP: &str = "step-champion_merge-77-1";
    let journal_for = |dir: &Path| dir.join(step_path(dir, SWEEP).file_name().unwrap());
    let journal_after =
        |dir: &Path, holder: &Identity, run: &dyn Fn(Ctx) -> i32| -> Vec<JournalEntry> {
            let journal = journal_for(dir);
            set_test_journal(Some(journal.clone()));
            let code = run(ctx(dir, holder.clone()));
            set_test_journal(None);
            assert_eq!(code, EXIT_HELD);
            parse(&fs::read_to_string(journal).unwrap_or_default())
        };
    let stage = |rows_holder: &Identity| -> TempDir {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fs::write(dir.path().join("rows"), live_row(100, rows_holder)).unwrap();
        dir
    };
    let typed = |entries: &[JournalEntry]| -> Vec<(String, Option<String>)> {
        entries
            .iter()
            .filter_map(|e| match e {
                JournalEntry::Released {
                    outcome, reason, ..
                } => Some((outcome.clone(), reason.clone())),
                _ => None,
            })
            .collect()
    };

    // The typed release journals its outcome and its gate.
    let me = Identity::new(Role::Champion, "host-a1b2c3d4".into(), SWEEP.into(), None).unwrap();
    let entries = journal_after(stage(&me).path(), &me, &|c| {
        c.release(None, Some("skipped"), Some("guard_refused"))
    });
    assert_eq!(typed(&entries), vec![("skipped".into(), Some("guard_refused".into()))]);

    // No outcome passed: the release records `none`, and journals that.
    let entries = journal_after(stage(&me).path(), &me, &|c| c.release(None, None, None));
    assert_eq!(typed(&entries), vec![("none".into(), None)]);

    // A merge records no typed outcome, so it journals nothing.
    let entries = journal_after(stage(&me).path(), &me, &|c| c.release(None, Some("merged"), None));
    assert_eq!(typed(&entries), vec![]);

    // A Judge release journals nothing (its record is the backstop's, not a
    // typed outcome).
    let judge = who(Role::Judge, "sweep-j");
    let entries = journal_after(stage(&judge).path(), &judge, &|c| {
        c.release(None, Some("skipped"), Some("guard_refused"))
    });
    assert_eq!(typed(&entries), vec![]);

    // The lease still releases when its sweep, item or step does not belong
    // to this merge journal. Only the telemetry attribution is withheld.
    for (sweep, holder_step, caller_step) in [
        ("step-champion_merge-77-2", Some(ChampionMerge), ChampionMerge),
        (SWEEP, Some(ChampionPromote), ChampionMerge),
        (SWEEP, Some(ChampionMerge), ChampionPromote),
        (SWEEP, None, ChampionMerge),
    ] {
        let holder = Identity {
            sweep: sweep.into(),
            step: holder_step,
            ..me.clone()
        };
        let caller = Identity {
            step: Some(caller_step),
            ..holder.clone()
        };
        let dir = stage(&holder);
        let entries = journal_after(dir.path(), &caller, &|c| {
            c.release(None, Some("skipped"), Some("guard_refused"))
        });
        assert!(fs::read_to_string(dir.path().join("patched"))
            .unwrap()
            .contains(RELEASED_PREFIX));
        assert!(entries.is_empty(), "{sweep} {holder_step:?} {caller_step}: {entries:?}");
    }

    // Even when the journal and lease name the same sweep, its item must
    // be the PR that was released.
    let entries = journal_after(stage(&me).path(), &me, &|mut c| {
        c.common.pr = 78;
        c.release(None, Some("skipped"), Some("guard_refused"))
    });
    assert!(entries.is_empty());

    // The daemon's reap of a dead step journals nothing.
    let dir = stage(&me);
    let journal = journal_for(dir.path());
    set_test_journal(Some(journal.clone()));
    assert_eq!(ctx(dir.path(), me.clone()).reap("timeout", None, None), EXIT_HELD);
    set_test_journal(None);
    assert!(fs::read_to_string(journal).unwrap_or_default().is_empty());

    // A patch that fails journals nothing.
    let dir = stage(&me);
    fs::write(dir.path().join("fail_patch"), "").unwrap();
    let journal = journal_for(dir.path());
    set_test_journal(Some(journal.clone()));
    assert_eq!(
        ctx(dir.path(), me).release(None, Some("skipped"), Some("guard_refused")),
        EXIT_HELD
    );
    set_test_journal(None);
    assert!(fs::read_to_string(journal).unwrap_or_default().is_empty());
}

// ---- a timed-out Judge, reaped by the daemon (#11931) ---------------------

const HEAD: &str = "3333333333333333333333333333333333333333";

fn on(host: &str, sweep: &str) -> Identity {
    Identity {
        role: Role::Judge,
        host: host.into(),
        sweep: sweep.into(),
        step: None,
        runtime: None,
    }
}

/// The PR read the fake answers: open, waiting for review, claimed.
fn waiting_pr(dir: &Path) {
    let pull = format!(
        r#"{{"state":"open","head":"{HEAD}","labels":["loom:review-requested","loom:reviewing"]}}"#
    );
    fs::write(dir.join("pull"), pull).unwrap();
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn row_at(id: u64, at: DateTime<Utc>, first_line: &str) -> String {
    format!(r#"{{"id":{id},"updated_at":"{}","body":"{first_line}",{AUTHOR}}}"#, stamp(at)) + "\n"
}

fn patched(dir: &Path) -> String {
    fs::read_to_string(dir.join("patched")).unwrap_or_default()
}

#[test]
fn a_timed_out_judge_is_reaped_into_a_record_that_holds_the_pr_on_every_host() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    // The head's CI is still running, young: a release by the Judge itself
    // would not be recorded, a reap after a timeout is.
    let young = stamp(Utc::now() - chrono::Duration::minutes(10));
    fs::write(
        dir.path().join("checks"),
        format!(r#"{{"total_count":1,"check_runs":[{{"status":"in_progress","started_at":"{young}"}}]}}"#),
    )
    .unwrap();
    let dead = on("host-a", "run-1");
    let lease_file = dir.path().join("run-1.leases");
    let mut claimant = ctx(dir.path(), dead.clone());
    claimant.lease_file = Some(lease_file.clone());
    assert_eq!(claimant.claim(), EXIT_HELD);
    // The won lease is listed for the daemon.
    let listed = crate::pr_lease_reap::parse_file(&fs::read_to_string(&lease_file).unwrap());
    assert_eq!(listed, vec![claimant.held()]);
    // The run times out; the role runner reaps on the claimant's behalf.
    assert_eq!(ctx(dir.path(), dead.clone()).reap("timeout", None, None), EXIT_HELD);
    let patch = patched(dir.path());
    assert!(
        patch.contains(&dead.released_marker_with(&format!(
            " head={HEAD} verdict=none labels=review-requested reaped=timeout"
        ))),
        "{patch}"
    );
    // Every other host's Judge is now refused before writing anything.
    for host in ["host-b", "host-c"] {
        assert_eq!(ctx(dir.path(), on(host, "run-2")).claim(), backstop::EXIT_BACKSTOP);
    }
    assert_eq!(
        posted(dir.path()),
        vec![dead.lease_marker_at(Some(HEAD))],
        "no peer wrote a lease"
    );
    // A Doctor's claim is untouched by the Judge backstop.
    let doctor = Identity {
        role: Role::Doctor,
        ..on("host-b", "run-3")
    };
    assert_eq!(ctx(dir.path(), doctor).claim(), EXIT_HELD);
}

/// #16163: a Judge whose seat's sandbox refused every tool call exited 0
/// having reviewed nothing. Its lease is reaped as `sandbox_unavailable`,
/// which writes no no-verdict record, so a peer host's Judge claims the same
/// head at once — where the timed-out pass above (the control) holds every
/// host off for an hour. The lease itself is released either way.
#[test]
fn a_sandbox_unavailable_judge_is_reaped_without_a_record_and_a_peer_claims_at_once() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    let dead = on("host-a", "run-1");
    let lease_file = dir.path().join("run-1.leases");
    let mut claimant = ctx(dir.path(), dead.clone());
    claimant.lease_file = Some(lease_file.clone());
    assert_eq!(claimant.claim(), EXIT_HELD);
    assert_eq!(
        crate::pr_lease_reap::parse_file(&fs::read_to_string(&lease_file).unwrap()),
        vec![claimant.held()]
    );
    assert_eq!(
        ctx(dir.path(), dead.clone()).reap(
            crate::pr_lease_reap::REASON_SANDBOX_UNAVAILABLE,
            None,
            None
        ),
        EXIT_HELD
    );
    let patch = patched(dir.path());
    assert!(
        patch.contains(&format!("body={}", dead.released_marker())),
        "the lease is released, its marker carrying no record: {patch}"
    );
    assert!(patch.contains("was reaped."), "{patch}");
    assert!(!patch.contains("verdict=none"), "a sandbox refusal is no pass: {patch}");
    // No record, no hold: a second host's Judge claims the same head at once.
    assert_eq!(ctx(dir.path(), on("host-b", "run-2")).claim(), EXIT_HELD);
}

#[test]
fn a_failed_champion_release_stays_listed_until_the_daemon_recovers_it() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let mut owner = who(Role::Champion, "step-champion_merge-77-1");
    owner.step = Some(StepRole::ChampionMerge);
    let reaper = crate::pr_lease_reap::Reaper::plan(dir.path(), &owner.sweep);
    let mut claimant = ctx(dir.path(), owner.clone());
    claimant.lease_file = Some(reaper.path().to_owned());
    assert_eq!(claimant.claim(), EXIT_HELD);

    let fail_patch = dir.path().join("fail_patch");
    fs::write(&fail_patch, "").unwrap();
    assert_eq!(claimant.release(None, Some("skipped"), Some("ci_pending")), EXIT_HELD);
    assert!(patched(dir.path()).contains(" PATCH "));
    assert_eq!(reaper.held(), [claimant.held()]);
    assert!(fs::read_to_string(dir.path().join("rows"))
        .unwrap()
        .contains(&owner.lease_marker()));

    fs::remove_file(fail_patch).unwrap();
    assert_eq!(
        ctx(dir.path(), owner.clone()).reap("exited", Some("skipped"), Some("ci_pending")),
        EXIT_HELD
    );
    let recovered = owner.released_marker_with(" outcome=skipped reason=ci_pending reaped=exited");
    assert!(fs::read_to_string(dir.path().join("rows"))
        .unwrap()
        .contains(&recovered));
    assert!(patched(dir.path()).contains("The daemon's reap reason was `exited`."));

    // A retry that finds the confirmed release can now drop the local row.
    assert_eq!(claimant.release(None, None, None), EXIT_HELD);
    assert!(reaper.held().is_empty());
    assert_eq!(patched(dir.path()).matches(" PATCH ").count(), 2);
}

#[test]
fn release_drops_the_lease_from_the_runs_list_and_a_verdict_is_never_recorded() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let lease_file = dir.path().join("run.leases");
    let mut c = ctx(dir.path(), on("host-a", "run-1"));
    c.lease_file = Some(lease_file.clone());
    assert_eq!(c.claim(), EXIT_HELD);
    assert_eq!(c.release(None, None, None), EXIT_HELD);
    assert_eq!(fs::read_to_string(&lease_file).unwrap(), "", "nothing left to reap");
    // A reap after a verdict landed frees the lease and records nothing.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(
        dir.path().join("pull"),
        format!(r#"{{"state":"open","head":"{HEAD}","labels":["loom:pr","loom:reviewing"]}}"#),
    )
    .unwrap();
    let a = on("host-a", "run-1");
    assert_eq!(ctx(dir.path(), a.clone()).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), a.clone()).reap("timeout", None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains(&format!("body={}", a.released_marker())));
    assert!(!patched(dir.path()).contains("verdict=none"));
}

/// #13135: a pass a verdict gate refused is recorded as such, holds the PR
/// only briefly, and a fresh Judge claims it once the cool-down is over.
#[test]
fn a_gate_refused_judge_pass_cools_down_briefly_then_a_fresh_judge_claims() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    let a = on("host-a", "run-1");
    assert_eq!(ctx(dir.path(), a.clone()).claim(), EXIT_HELD);
    let released = ctx(dir.path(), a.clone()).release(Some("gate-refused:stale-read"), None, None);
    assert_eq!(released, EXIT_HELD);
    assert!(
        patched(dir.path()).contains(&a.released_marker_with(&format!(
            " head={HEAD} verdict=none labels=review-requested refused=stale-read"
        ))),
        "{}",
        patched(dir.path())
    );
    let fields = format!(" head={HEAD} verdict=none labels=review-requested refused=stale-read");
    let marker = on("host-a", "run-1").released_marker_with(&fields);
    // Inside the cool-down: refused, and the message names the gate.
    let recent = Utc::now() - chrono::Duration::minutes(5);
    fs::write(dir.path().join("rows"), row_at(10, recent, &marker)).unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    assert_eq!(c.claim(), backstop::EXIT_BACKSTOP);
    let rows = c.gh.read_rows(77, &c.policy).unwrap();
    let (until, why) = backstop::hold_with_reason(&rows, c.gh.pr_head(77), Utc::now()).unwrap();
    assert_eq!(why.as_deref(), Some("stale-read"));
    assert!(until > Utc::now());
    // After it: a fresh Judge claims. Three such records never escalate.
    let old = Utc::now() - chrono::Duration::minutes(30);
    let rows = row_at(10, old, &marker)
        + &row_at(11, old, &marker.replace("run-1", "run-0"))
        + &row_at(12, old, &marker.replace("run-1", "run-9"));
    fs::write(dir.path().join("rows"), rows).unwrap();
    assert_eq!(ctx(dir.path(), on("host-c", "run-3")).claim(), EXIT_HELD);
}

/// Acceptance (#11931): a timed-out run counts toward the three Judge runs an
/// unchanged PR gets per 24 h.
#[test]
fn a_timed_out_judge_run_counts_toward_the_three_per_day_cap() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    // Exercise the windowed daily cap before the separate operator hold trips.
    fs::create_dir_all(dir.path().join(".loom")).unwrap();
    fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"hyperparameters":{"rework":{"noChangePassesPerHead":4}}}"#,
    )
    .unwrap();
    // Two earlier passes at this head ended without a verdict, 23 h and 6 h
    // ago: the 4 h cool-off after the second is over, so a third Judge runs.
    let fields = format!(" head={HEAD} verdict=none labels=review-requested");
    let first = DateTime::parse_from_rfc3339(&stamp(Utc::now() - chrono::Duration::hours(23)))
        .unwrap()
        .with_timezone(&Utc);
    let second = Utc::now() - chrono::Duration::hours(6);
    let rows = row_at(10, first, &on("host-x", "s1").released_marker_with(&fields))
        + &row_at(20, second, &on("host-y", "s2").released_marker_with(&fields));
    fs::write(dir.path().join("rows"), rows).unwrap();
    let third = on("host-a", "run-3");
    assert_eq!(ctx(dir.path(), third.clone()).claim(), EXIT_HELD);
    // It times out and is reaped: the third record.
    assert_eq!(ctx(dir.path(), third).reap("timeout", None, None), EXIT_HELD);
    // No host gets a fourth run until the first record leaves the window.
    let c = ctx(dir.path(), on("host-b", "run-4"));
    assert_eq!(c.claim(), backstop::EXIT_BACKSTOP);
    let rows = c.gh.read_rows(77, &c.policy).unwrap();
    assert_eq!(
        backstop::hold(&rows, c.gh.pr_head(77), Utc::now()),
        Some(first + chrono::Duration::hours(crate::judge_backstop::WINDOW_HOURS))
    );
}

/// Acceptance (#11931): two hosts reclaiming the same stale claim at once
/// produce exactly one winner. The dead claimant's lease has aged out; both
/// claimants pass the pre-check concurrently, and claim-then-verify-order
/// on comment id leaves one holder.
#[test]
fn two_hosts_reclaiming_one_stale_judge_claim_produce_one_winner() {
    for _ in 0..3 {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        waiting_pr(dir.path());
        let dead = on("host-c", "run-dead");
        let aged = Utc::now() - chrono::Duration::minutes(20);
        fs::write(dir.path().join("rows"), row_at(50, aged, &dead.lease_marker())).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let racers: Vec<_> = [on("host-a", "run-a"), on("host-b", "run-b")]
            .into_iter()
            .map(|me| {
                let root = dir.path().to_path_buf();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    (me.clone(), ctx(&root, me).claim())
                })
            })
            .collect();
        let results: Vec<(Identity, i32)> = racers.into_iter().map(|t| t.join().unwrap()).collect();
        let winners: Vec<&Identity> = results
            .iter()
            .filter(|(_, c)| *c == EXIT_HELD)
            .map(|(w, _)| w)
            .collect();
        assert_eq!(winners.len(), 1, "{results:?}");
        // The fixture state rides along: a stand-down that is neither code
        // says whether the fake allocated, recorded or printed the id (#17280).
        assert!(
            results
                .iter()
                .all(|(_, c)| *c == EXIT_HELD || *c == EXIT_PEER),
            "{results:?}; rows: {:?}; posted: {:?}; next: {:?}",
            fs::read_to_string(dir.path().join("rows")).unwrap_or_default(),
            posted(dir.path()),
            fs::read_to_string(dir.path().join("next")).unwrap_or_default()
        );
        // The fences agree: only the winner may write a verdict.
        for (me, _) in &results {
            let want = if me == winners[0] {
                EXIT_HELD
            } else {
                EXIT_PEER
            };
            assert_eq!(ctx(dir.path(), me.clone()).fence(), want, "{me:?}");
        }
        // A third host arriving later stands down without writing.
        let before = posted(dir.path()).len();
        assert_eq!(ctx(dir.path(), on("host-d", "run-d")).claim(), EXIT_PEER);
        assert_eq!(posted(dir.path()).len(), before);
    }
}

// ---- a rate-limited renewal (#16621) ---------------------------------------

/// `Gh::patch` against the fake `gh` in `dir`, on lease comment 500.
fn patch_lease(dir: &Path) -> Result<(), bool> {
    Gh {
        bin: fake_gh_path(dir),
        root: dir.to_path_buf(),
        write_repo: Ok("acme/widgets".to_string()),
    }
    .patch(500, "<!-- loom:pr-lease role=doctor host=h sweep=s -->")
}

/// A quota outage that refuses every renewal PATCH must not read as a lease
/// that lapsed early, nor buy one extra renewal: the clock waits for a PATCH
/// that landed, so the renewer retries inside the window and stops at the
/// TTL margin exactly as it does after a successful one.
#[test]
fn a_rate_limited_renewal_is_retried_without_moving_the_clock_until_the_margin() {
    let open = (true, vec!["loom:treating".to_string()]);
    let ok = lease_renewer_exit_renew();
    let mut m = 0;
    let last_renewed = now();
    // One cycle in, the forge refuses the PATCH: as a 403 and as a 429.
    let attempt = last_renewed + chrono::Duration::minutes(5);
    for flag in ["fail_patch", "fail_patch_429"] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fs::write(dir.path().join(flag), "").unwrap();
        let refused = patch_lease(dir.path());
        // Refused is not gone: only a 404 is.
        assert_eq!(refused, Err(false), "{flag}");
        assert_eq!(patched(dir.path()).lines().count(), 1, "{flag}: the PATCH was attempted");
        let (clock, seen) = after_patch(refused, last_renewed, attempt);
        assert_eq!(seen, Patched::Retry, "{flag}");
        assert_eq!(clock, last_renewed, "{flag}: a refused PATCH is no renewal");
        // The clock kept: the next cycles retry, inside the window…
        let since = wall_secs(attempt, clock);
        assert_eq!(
            decide(
                true,
                Clocks {
                    since_renewal_secs: since,
                    ..fresh(10, 14_400)
                },
                ok,
                Some(&open),
                Some("loom:treating"),
                &mut m
            ),
            Step::Renew,
            "{flag}"
        );
        // …and the lease ages from the last PATCH that landed, so the loop
        // stops at the margin without a PATCH that could revive it.
        let limit = i64::try_from(900 - RENEW_MARGIN_SECS).unwrap();
        let at_margin = last_renewed + chrono::Duration::seconds(limit);
        let aged = Clocks {
            since_renewal_secs: wall_secs(at_margin, clock),
            ..fresh(20 * 60, 14_400)
        };
        assert!(
            matches!(
                decide(true, aged, ok, Some(&open), Some("loom:treating"), &mut m),
                Step::Stop(_)
            ),
            "{flag}"
        );
        assert!(matches!(pre_patch_guard(at_margin, clock, 900), Step::Stop(_)), "{flag}");
    }
    // A PATCH that landed moves the clock; a vanished comment still stops.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    assert_eq!(
        after_patch(patch_lease(dir.path()), last_renewed, attempt),
        (attempt, Patched::Renewed)
    );
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail_patch_404"), "").unwrap();
    assert_eq!(patch_lease(dir.path()), Err(true));
    assert_eq!(after_patch(Err(true), last_renewed, attempt), (last_renewed, Patched::Gone));
}

// ---- prompt gates ---------------------------------------------------------

/// The role prompts gate on `lease pr claim` / `fence` exit codes. Only 0
/// (held) and 2 (an older `loom-daemon` without the verb: label-only) may
/// proceed; `[ $? -le 2 ]` also let exit 1 (`EXIT_STARTUP_FAILURE`, a new
/// binary that failed before dispatch) through, failing open (#9401 review).
#[test]
fn prompt_lease_gates_proceed_only_on_exit_0_or_2() {
    const GATE: &str = "[[ $? =~ ^[02]$ ]]";
    // #13957 split judge.md into an always-read core plus on-demand
    // sub-skills, so its seven gates are counted where each now lives. The
    // total is unchanged: 2 (core) + 2 (claims) + 2 (merge conflicts) + 1
    // (trivial fixes).
    let prompts: [(&str, &str, usize); 10] = [
        (
            "doctor.md",
            include_str!("../../../../defaults/.claude/commands/loom/doctor.md"),
            6, // Targeted Doctor uses the same guarded claim as the primary workflow; the
               // completion write's own fence is the sixth (#16621).
        ),
        (
            "judge.md",
            include_str!("../../../../defaults/.claude/commands/loom/judge.md"),
            2,
        ),
        (
            "judge-claims.md",
            include_str!("../../../../defaults/.claude/commands/loom/judge-claims.md"),
            2,
        ),
        (
            "judge-merge-conflicts.md",
            include_str!("../../../../defaults/.claude/commands/loom/judge-merge-conflicts.md"),
            2, // the BEHIND push and its fence are gone (#12063 D6)
        ),
        (
            "judge-trivial-fixes.md",
            include_str!("../../../../defaults/.claude/commands/loom/judge-trivial-fixes.md"),
            1,
        ),
        (
            "loom-doctor/SKILL.md",
            include_str!("../../../../defaults/.agents/skills/loom-doctor/SKILL.md"),
            6, // Targeted Doctor uses the same guarded claim as the primary workflow; the
               // completion write's own fence is the sixth (#16621).
        ),
        (
            "loom-judge/SKILL.md",
            include_str!("../../../../defaults/.agents/skills/loom-judge/SKILL.md"),
            2,
        ),
        (
            "loom-judge/references/judge-claims.md",
            include_str!("../../../../defaults/.agents/skills/loom-judge/references/judge-claims.md"),
            2,
        ),
        (
            "loom-judge/references/judge-merge-conflicts.md",
            include_str!("../../../../defaults/.agents/skills/loom-judge/references/judge-merge-conflicts.md"),
            2, // the BEHIND push and its fence are gone (#12063 D6)
        ),
        (
            "loom-judge/references/judge-trivial-fixes.md",
            include_str!("../../../../defaults/.agents/skills/loom-judge/references/judge-trivial-fixes.md"),
            1,
        ),
    ];
    for (name, text, gates) in prompts {
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            assert!(
                !(line.contains("$?") && line.contains("-le ")),
                "{name}:{}: a `-le` exit gate lets exit 1 through: {line}",
                i + 1
            );
            // Every claim/fence whose exit is tested (on its line or the
            // next) uses the 0-or-2 gate.
            if line.contains("loom-daemon lease pr claim")
                || line.contains("loom-daemon lease pr fence")
            {
                let tested = std::iter::once(*line)
                    .chain(lines.get(i + 1).copied())
                    .find(|l| l.contains("$?"));
                if let Some(t) = tested {
                    assert!(t.contains(GATE), "{name}:{}: gate must be `{GATE}`: {t}", i + 1);
                }
            }
        }
        assert_eq!(text.matches(GATE).count(), gates, "{name}: gate count");
    }
}

// ---- the completion gate (#16621) -----------------------------------------

use crate::doctor_handback as hb;

/// The head Doctor A pushed.
const PUSHED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// The head A's lease recorded at claim, before that push.
const CLAIMED: &str = "1111111111111111111111111111111111111111";

/// Which `changes-requested` verdict sits at the head a completion write
/// names.
#[derive(Clone, Copy)]
enum Verdict {
    /// None: the Doctor pushed past the rejection it answers. The ordinary fix.
    Pushed,
    /// One that predates the claim: the fix needed no commit, so the
    /// hand-back is at the claim-time SHA (#13936).
    SameSha,
}

/// Every completion write: at a pushed head, and at the claim-time head.
const EVERY_COMPLETION: [(&str, Verdict); 2] =
    [(PUSHED, Verdict::Pushed), (CLAIMED, Verdict::SameSha)];

/// A recording [`hb::Forge`]: the PR's labels and head, every label write in
/// order, and the heads the completion write reported as pushed (#16102).
struct Pr {
    labels: Vec<String>,
    head: &'static str,
    verdict: Verdict,
    writes: Vec<String>,
    reported: Vec<String>,
}

impl Pr {
    /// The PR as a Doctor leaves a repair: rejected, claimed, not re-queued.
    fn after_fix(head: &'static str, verdict: Verdict) -> Self {
        Self {
            labels: vec![hb::CHANGES.to_string(), hb::CLAIM.to_string()],
            head,
            verdict,
            writes: Vec::new(),
            reported: Vec::new(),
        }
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

impl hb::Forge for Pr {
    fn read(&mut self) -> Option<hb::Snapshot> {
        Some(hb::Snapshot {
            labels: self.labels.clone(),
            head_sha: self.head.to_string(),
        })
    }
    fn add(&mut self, label: &str) -> bool {
        self.writes.push(format!("add {label}"));
        if !self.has(label) {
            self.labels.push(label.to_string());
        }
        true
    }
    fn remove(&mut self, label: &str) -> bool {
        self.writes.push(format!("remove {label}"));
        self.labels.retain(|l| l != label);
        true
    }
    fn rejected_at(&mut self, _head: &str) -> Option<bool> {
        Some(!matches!(self.verdict, Verdict::Pushed))
    }
    fn rejected_precedes_claim(&mut self, _head: &str) -> Option<bool> {
        Some(matches!(self.verdict, Verdict::SameSha))
    }
    fn pushed_head(&mut self, head: &str) {
        self.reported.push(head.to_string());
    }
}

/// Doctor A, on one host.
fn doctor_a() -> Identity {
    who(Role::Doctor, "sweep-a")
}

/// Doctor B, on another.
fn doctor_b() -> Identity {
    Identity {
        role: Role::Doctor,
        host: "host-b".into(),
        sweep: "sweep-b".into(),
        step: None,
        runtime: None,
    }
}

/// The PR read the fake answers while a Doctor holds it: open, at `head`,
/// rejected and claimed.
fn claimed_pr(dir: &Path, head: &str) {
    fs::write(
        dir.join("pull"),
        format!(
            r#"{{"state":"open","head":"{head}","labels":["loom:changes-requested","loom:treating"]}}"#
        ),
    )
    .unwrap();
}

/// A's lease (comment 100 — claimed before anything the fake allocates, so
/// its id is the smaller, as on a forge), `age_min` old, recorded at
/// [`CLAIMED`] the way its `claim` wrote it (#15967).
fn a_lease_row(a: &Identity, age_min: i64) -> String {
    row_at(
        100,
        Utc::now() - chrono::Duration::minutes(age_min),
        &a.lease_marker_at(Some(CLAIMED)),
    )
}

/// Step 11 as the Doctor prompt writes it: the completion fence decides
/// whether the completion write runs at all. Only 0 (held) and 2 (an older
/// `loom-daemon` without `lease pr`) reach it.
fn step_11(fence_exit: i32, pr: &mut Pr) -> Option<hb::Outcome> {
    let head = pr.head;
    matches!(fence_exit, EXIT_HELD | 2).then(|| hb::run(pr, head))
}

/// #16621. A pushed a fix, a quota outage aged its lease out, and its
/// completion fence read `EXPIRED` (3) — or a successor had claimed first and
/// it read `SUPERSEDED` (4). Either way it never reaches the completion
/// write: the successor holds the very SHA A pushed, and the ordinary
/// hand-back (same head, the shared `loom:treating` still on) would requeue
/// the PR and clear that claim. B keeps its lease and label, and completes.
#[test]
fn an_expired_or_superseded_doctor_never_reaches_the_completion_write_over_a_successor() {
    let (a, b) = (doctor_a(), doctor_b());
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    claimed_pr(dir.path(), PUSHED);
    // A claimed at CLAIMED and pushed PUSHED; then the host's REST quota ran
    // out, no renewal landed, and the lease aged past the TTL.
    fs::write(dir.path().join("rows"), a_lease_row(&a, 20)).unwrap();
    let expired = ctx(dir.path(), a.clone()).fence();
    assert_eq!(expired, EXIT_EXPIRED);
    // B claims the pushed head before A can attempt the hand-back.
    assert_eq!(ctx(dir.path(), b.clone()).claim(), EXIT_HELD);
    // Read again: B's is the earliest live lease.
    let superseded = ctx(dir.path(), a.clone()).fence();
    assert_eq!(superseded, EXIT_PEER);

    // A's Step 11 under either verdict, or a `loom-daemon` that failed to
    // start: no completion write, no label edit, no success handoff, no
    // hand-back recorded — at a pushed head and at the claim-time head alike.
    let stopped = [expired, superseded, crate::ipc::EXIT_STARTUP_FAILURE];
    for fence_exit in stopped {
        for (head, verdict) in EVERY_COMPLETION {
            let mut pr = Pr::after_fix(head, verdict);
            assert_eq!(step_11(fence_exit, &mut pr), None, "fence {fence_exit} at {head}");
            assert!(pr.writes.is_empty(), "fence {fence_exit} at {head}: A edited shared labels");
            assert!(pr.reported.is_empty(), "fence {fence_exit} at {head}: A recorded a hand-back");
            assert!(
                pr.has(hb::CLAIM) && pr.has(hb::CHANGES),
                "fence {fence_exit} at {head}: the PR is as B holds it"
            );
        }
    }
    // A releases only its own lease record: one PATCH, on its own comment
    // (100), never on B's (500). B's lease and the label stay.
    assert_eq!(ctx(dir.path(), a.clone()).release(None, None, None), EXIT_HELD);
    let patches = patched(dir.path());
    assert!(patches.contains("/issues/comments/100 "), "{patches}");
    assert!(!patches.contains("/issues/comments/500 "), "{patches}");
    let rows = fs::read_to_string(dir.path().join("rows")).unwrap();
    assert!(rows.contains(&a.released_marker()), "{rows}");
    assert!(!rows.contains(&a.lease_marker_at(Some(CLAIMED))), "{rows}");
    assert!(rows.contains(&b.lease_marker_at(Some(PUSHED))), "{rows}");
    // B retains the claim and can continue: its fence passes, and its own
    // completion write is the one that hands the PR back.
    assert_eq!(ctx(dir.path(), b.clone()).fence(), EXIT_HELD);
    let mut pr = Pr::after_fix(PUSHED, Verdict::Pushed);
    assert_eq!(step_11(EXIT_HELD, &mut pr), Some(hb::Outcome::HandedBack));
    assert!(pr.has(hb::QUEUE) && !pr.has(hb::CLAIM));

    // What the gate closes: at that same moment, ungated, A's completion
    // write would have handed the PR back over B's claim — clearing its
    // `loom:treating` — and recorded a success for A.
    let mut pr = Pr::after_fix(PUSHED, Verdict::Pushed);
    assert_eq!(hb::run(&mut pr, PUSHED), hb::Outcome::HandedBack);
    assert!(!pr.has(hb::CLAIM), "ungated, A cleared B's claim");
    assert_eq!(pr.reported, [PUSHED.to_string()], "and recorded a hand-back at the pushed head");
    let mut pr = Pr::after_fix(CLAIMED, Verdict::SameSha);
    assert_eq!(hb::run(&mut pr, CLAIMED), hb::Outcome::HandedBack);
    assert!(!pr.has(hb::CLAIM), "ungated, a same-SHA hand-back cleared it too");
}

/// The ```bash blocks of a prompt.
fn bash_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("```bash\n") {
        let after = &rest[i + "```bash\n".len()..];
        let Some(j) = after.find("```") else { break };
        blocks.push(&after[..j]);
        rest = &after[j + 3..];
    }
    blocks
}

/// The completion gate as the prompt carries it (#16621). `fence` describes
/// one read: between A's `EXPIRED` and its next command a successor can claim
/// the pushed head, and the completion write — unlike its fence — checks
/// only the head and the shared `loom:treating`. So the write is never a
/// command of its own: in the Doctor prompt and its generated skill it sits
/// in exactly one block, behind its own `lease pr fence` and the 0-or-2 gate,
/// which is what keeps 3 (`EXPIRED`), 4 (`SUPERSEDED`) and 1 (a tool failure)
/// from reaching it.
#[test]
fn the_completion_write_is_fenced_in_the_only_block_that_runs_it() {
    const FENCE: &str = "loom-daemon lease pr fence";
    const GATE: &str = "[[ $? =~ ^[02]$ ]] || exit 1";
    const WRITE: &str = "loom-daemon forge doctor-handback";
    for (name, text) in [
        (
            "doctor.md",
            include_str!("../../../../defaults/.claude/commands/loom/doctor.md"),
        ),
        (
            "loom-doctor/SKILL.md",
            include_str!("../../../../defaults/.agents/skills/loom-doctor/SKILL.md"),
        ),
    ] {
        let blocks: Vec<&str> = bash_blocks(text)
            .into_iter()
            .filter(|b| b.contains(WRITE))
            .collect();
        assert_eq!(blocks.len(), 1, "{name}: the completion write runs from exactly one block");
        let line_of = |needle: &str| {
            blocks[0]
                .lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{name}: the block lacks `{needle}`"))
        };
        let (fence, gate, write) = (line_of(FENCE), line_of(GATE), line_of(WRITE));
        assert!(
            fence < gate && gate < write,
            "{name}: fence {fence}, gate {gate}, write {write}"
        );
    }
}

// ---- step claims (#11898) -------------------------------------------------

#[test]
fn a_champion_lease_defaults_to_the_merge_step_and_carries_no_label() {
    let me = Identity::new(Role::Champion, "host-a".into(), "s".into(), None).unwrap();
    assert_eq!(me.step, Some(StepRole::ChampionMerge));
    assert_eq!(me.claim_label(), None);
    let marker = me.lease_marker();
    assert!(marker.ends_with("step=champion_merge -->"), "{marker}");
    assert_eq!(parse_record(&marker), Some(Record::Lease(me.clone())));
    // The yield record keeps the step inside the identity's fields.
    assert_eq!(parse_record(&me.yield_marker(&me)), Some(Record::Yield(me)));
}

#[test]
fn step_leases_name_their_claim_label() {
    let promote =
        Identity::new(Role::Champion, "h".into(), "s".into(), Some(StepRole::ChampionPromote))
            .unwrap();
    assert_eq!(promote.claim_label(), Some("loom:evaluating"));
    let curator = Identity::new(Role::Curator, "h".into(), "s".into(), None).unwrap();
    assert_eq!(curator.claim_label(), Some("loom:curating"));
    assert!(curator
        .lease_marker()
        .starts_with("<!-- loom:pr-lease role=curator host=h"));
    assert!(Identity::new(Role::Judge, "h".into(), "s".into(), Some(StepRole::Curator)).is_err());
}

/// An older binary's three-token marker still parses (no step), and a step
/// lease keys apart from a stepless one of the same identity.
#[test]
fn the_step_token_is_additive() {
    let old = who(Role::Judge, "s");
    assert_eq!(parse_record(&old.lease_marker()), Some(Record::Lease(old.clone())));
    let stepped =
        Identity::new(Role::Judge, old.host.clone(), "s".into(), Some(StepRole::Judge)).unwrap();
    // Ownership is (role, host, sweep): the step is metadata (#11950 review).
    assert_eq!(stepped, old);
    assert_ne!(stepped.step, old.step);
    let marker = stepped.lease_marker();
    let tokens: Vec<&str> = marker.split_whitespace().collect();
    assert_eq!(tokens[2..5], ["role=judge", "host=host-a1b2c3d4", "sweep=s"]);
}

#[test]
fn a_labelless_claim_renews_without_a_label_check() {
    let open = (true, Vec::<String>::new());
    let mut m = 0;
    assert_eq!(
        decide(true, fresh(10, 100), lease_renewer_exit_renew(), Some(&open), None, &mut m),
        Step::Renew
    );
    let closed = (false, Vec::<String>::new());
    assert!(matches!(
        decide(true, fresh(10, 100), lease_renewer_exit_renew(), Some(&closed), None, &mut m),
        Step::Stop(_)
    ));
}

/// The daemon's lib-side reader of this family (a dead step's lease holder,
/// #11898) agrees with this module's parser on every record shape.
#[test]
fn the_lib_role_lease_reader_agrees_with_parse_record() {
    use crate::sweep_registry::step_lease_owner::{parse_role_lease, RoleLeaseKind};
    let me = Identity::new(Role::Champion, "host-a".into(), "s1".into(), None).unwrap();
    let peer = who(Role::Judge, "s2");
    let bodies = [
        me.lease_marker(),
        me.yield_marker(&peer),
        me.released_marker(),
        peer.lease_marker(),
        peer.released_marker_with(" head=abc verdict=none"),
    ];
    for body in bodies {
        let (kind, holder) = match parse_record(&body).unwrap() {
            Record::Lease(h) => (RoleLeaseKind::Lease, h),
            Record::Yield(h) => (RoleLeaseKind::Yield, h),
            Record::Released(h) => (RoleLeaseKind::Released, h),
        };
        let lib = parse_role_lease(&body).unwrap();
        assert_eq!(lib.kind, kind, "{body}");
        assert_eq!(
            (lib.role.as_str(), lib.host.as_str(), lib.sweep.as_str()),
            (holder.role.as_str(), holder.host.as_str(), holder.sweep.as_str()),
            "{body}"
        );
    }
}

/// #16540: both readers share one marker recognizer and differ exactly where
/// they always did. The registry takes any role token and ignores what
/// follows `sweep=`; this parser insists on a known role and reads the
/// optional `step=`. Every other input is accepted or rejected by both.
#[test]
fn the_two_readers_differ_only_on_the_role_token() {
    use crate::sweep_registry::step_lease_owner::{parse_role_lease, RoleLeaseKind};
    let host = "host-a1b2c3d4";
    let plain = who(Role::Judge, "s1");
    let stepped =
        Identity::new(Role::Judge, host.into(), "s1".into(), Some(StepRole::Judge)).unwrap();
    let peer = who(Role::Champion, "s2");
    let read = |r: &Record| match r {
        Record::Lease(h) => (RoleLeaseKind::Lease, h.step),
        Record::Yield(h) => (RoleLeaseKind::Yield, h.step),
        Record::Released(h) => (RoleLeaseKind::Released, h.step),
    };
    for (body, kind, step) in [
        (plain.lease_marker(), RoleLeaseKind::Lease, None),
        (stepped.lease_marker(), RoleLeaseKind::Lease, Some(StepRole::Judge)),
        (plain.yield_marker(&peer), RoleLeaseKind::Yield, None),
        (stepped.yield_marker(&peer), RoleLeaseKind::Yield, Some(StepRole::Judge)),
        (plain.released_marker(), RoleLeaseKind::Released, None),
        (stepped.released_marker(), RoleLeaseKind::Released, Some(StepRole::Judge)),
    ] {
        let lib = parse_role_lease(&body).unwrap();
        assert_eq!(
            (lib.kind, lib.role.as_str(), lib.host.as_str(), lib.sweep.as_str()),
            (kind, "judge", host, "s1"),
            "{body}"
        );
        assert_eq!(read(&parse_record(&body).unwrap()), (kind, step), "{body}");
    }

    // The one difference: an unfamiliar role is the registry's record (it
    // names no roles of its own) and never this module's.
    let stranger = "<!-- loom:pr-lease role=builder host=h sweep=s -->";
    assert_eq!(parse_role_lease(stranger).map(|r| r.role), Some("builder".into()));
    assert_eq!(parse_record(stranger), None);

    // A missing or empty required token rejects on both sides.
    for body in [
        "<!-- loom:pr-lease role=judge sweep=s -->",
        "<!-- loom:pr-lease role=judge host=h -->",
        "<!-- loom:pr-lease role=judge host= sweep=s -->",
        "<!-- loom:pr-lease role=judge host=h sweep= -->",
        "<!-- loom:pr-lease judge host=h sweep=s -->",
    ] {
        assert_eq!(parse_record(body), None, "{body}");
        assert_eq!(parse_role_lease(body), None, "{body}");
    }
}

// ---- a daemon step's pre-taken lease (#11906) ---------------------------

#[path = "step_claim_tests.rs"]
mod step_claim;

// ---- the operator's release of a backstop hold (#15096) -------------------

/// A trusted no-verdict record row at `at` (the fake's own NDJSON shape).
fn no_verdict_row(id: u64, at: DateTime<Utc>, fields: &str) -> String {
    row_at(
        id,
        at,
        &format!("<!-- loom:pr-lease-released role=judge host=old sweep=prior{fields} -->"),
    )
}

/// A no-verdict record row written by an untrusted author.
fn untrusted_no_verdict_row(id: u64, at: DateTime<Utc>, fields: &str) -> String {
    format!(
        r#"{{"id":{id},"updated_at":"{}","body":"<!-- loom:pr-lease-released role=judge host=evil sweep=e{fields} -->","user":{{"login":"rjwalters","type":"User"}},"author_association":"NONE"}}"#,
        stamp(at)
    ) + "\n"
}

#[test]
fn backstop_clear_releases_the_hold_and_a_judge_claims_without_a_push() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    // Three in-window no-verdict records at the head: every host's Judge is
    // held for the rest of the window.
    let now = Utc::now();
    let mut rows = String::new();
    for (id, min) in [(301, 40), (302, 200), (303, 700)] {
        rows.push_str(&no_verdict_row(
            id,
            now - chrono::Duration::minutes(min),
            &format!(" head={HEAD} verdict=none labels=review-requested"),
        ));
    }
    fs::write(dir.path().join("rows"), rows).unwrap();
    let judge = on("host-b", "run-2");
    assert_eq!(ctx(dir.path(), judge.clone()).check(), backstop::EXIT_BACKSTOP);
    assert_eq!(ctx(dir.path(), judge.clone()).claim(), backstop::EXIT_BACKSTOP);

    let c = ctx(dir.path(), judge.clone());
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl),
        EXIT_HELD
    );
    let patch = patched(dir.path());
    for id in [301, 302, 303] {
        assert!(patch.contains(&format!("comments/{id}")), "{patch}");
    }
    assert!(patch.contains("verdict=cleared"), "{patch}");
    assert!(!patch.contains("verdict=none"), "{patch}");
    // No new comment, no push, no label change: only rewrites.
    assert!(posted(dir.path()).is_empty(), "nothing was posted");
    // The hold is gone: check answers free and a Judge claims at once.
    assert_eq!(ctx(dir.path(), judge.clone()).check(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), judge).claim(), EXIT_HELD);
}

#[test]
fn backstop_clear_rewrites_only_trusted_in_window_records_at_the_head() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    let now = Utc::now();
    let fields = |head: &str| format!(" head={head} verdict=none labels=review-requested");
    let mut rows = String::new();
    // Clearable: at the head, in window, plain and reaped alike.
    rows.push_str(&no_verdict_row(401, now - chrono::Duration::minutes(30), &fields(HEAD)));
    rows.push_str(&no_verdict_row(
        402,
        now - chrono::Duration::minutes(60),
        &format!("{} reaped=timeout", fields(HEAD)),
    ));
    // Not clearable: another head, out of window, already cleared, or an
    // untrusted author's. A record at another label digest still clears
    // (the labels could revert and hold the PR again).
    rows.push_str(&no_verdict_row(411, now - chrono::Duration::minutes(30), &fields("4444")));
    rows.push_str(&no_verdict_row(412, now - chrono::Duration::hours(25), &fields(HEAD)));
    rows.push_str(&no_verdict_row(
        413,
        now - chrono::Duration::minutes(30),
        &format!(" head={HEAD} verdict=cleared labels=review-requested"),
    ));
    rows.push_str(&no_verdict_row(
        414,
        now - chrono::Duration::minutes(30),
        &format!(" head={HEAD} verdict=none labels=important,review-requested refused=stale-read"),
    ));
    rows.push_str(&untrusted_no_verdict_row(
        415,
        now - chrono::Duration::minutes(30),
        &fields(HEAD),
    ));
    fs::write(dir.path().join("rows"), rows).unwrap();
    // The read itself drops the untrusted row before any rewrite is decided.
    let c = ctx(dir.path(), on("host-b", "run-2"));
    let read = c.gh.read_rows(77, &c.policy).unwrap();
    assert_eq!(read.len(), 6, "the untrusted author's row is not even read");
    let mut ids = backstop::clearable(&read, HEAD, now);
    ids.sort_unstable();
    assert_eq!(ids, vec![401, 402, 414]);
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl),
        EXIT_HELD
    );
    let patch = patched(dir.path());
    for id in [401, 402, 414] {
        assert!(patch.contains(&format!("comments/{id}")), "{patch}");
    }
    for id in [411, 412, 413, 415] {
        assert!(!patch.contains(&format!("comments/{id}")), "{patch}");
    }
}

#[test]
fn a_failed_rewrite_fails_backstop_clear() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    fs::write(
        dir.path().join("rows"),
        no_verdict_row(
            501,
            Utc::now(),
            &format!(" head={HEAD} verdict=none labels=review-requested"),
        ),
    )
    .unwrap();
    fs::write(dir.path().join("fail_patch"), "").unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl),
        backstop::EXIT_CLEAR_FAILED
    );
    // The rewrite was attempted (and recorded) before failing.
    assert!(patched(dir.path()).contains("verdict=cleared"));
}

#[test]
fn all_clears_only_what_check_would_answer_held_backstop() {
    // Held: three in-window records, no live Judge lease — --all rewrites.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    let now = Utc::now();
    let mut rows = String::new();
    for id in [601, 602, 603] {
        rows.push_str(&no_verdict_row(
            id,
            now - chrono::Duration::minutes(30),
            &format!(" head={HEAD} verdict=none labels=review-requested"),
        ));
    }
    fs::write(dir.path().join("rows"), rows).unwrap();
    fs::write(dir.path().join("prs"), "77\n").unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    let read = c.gh.read_rows(77, &c.policy).unwrap();
    let state = c.gh.pr_head(77);
    assert!(backstop::held_backstop(&read, state, now, c.ttl));
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::All, c.ttl),
        EXIT_HELD
    );
    let patch = patched(dir.path());
    assert!(patch.contains("comments/601"), "{patch}");
    assert!(patch.contains("comments/603"), "{patch}");

    // A live Judge lease takes the PR out of the held-backstop answer, the
    // same precedence `check` applies — so --all leaves it alone.
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    waiting_pr(dir.path());
    let mut rows = String::new();
    for id in [611, 612] {
        rows.push_str(&no_verdict_row(
            id,
            now - chrono::Duration::minutes(30),
            &format!(" head={HEAD} verdict=none labels=review-requested"),
        ));
    }
    rows.push_str(&live_row(700, &on("host-z", "run-9")));
    fs::write(dir.path().join("rows"), rows).unwrap();
    fs::write(dir.path().join("prs"), "77\n").unwrap();
    let c = ctx(dir.path(), on("host-b", "run-2"));
    let read = c.gh.read_rows(77, &c.policy).unwrap();
    let state = c.gh.pr_head(77);
    assert!(!backstop::held_backstop(&read, state, now, c.ttl));
    assert_eq!(
        backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::All, c.ttl),
        EXIT_HELD
    );
    assert!(patched(dir.path()).is_empty(), "a live lease keeps --all away");
}

// ---- the pass's own skip reason on release (#11972) ---------------------

#[path = "release_skip_tests.rs"]
mod release_skip;

// ---- the per-head bound: the operator hold (#15967) ----------------------

#[path = "no_change_hold_tests.rs"]
mod no_change_hold;

// ---- unreplaced cancellations: one rerun per head, then a park (#17037) --

#[path = "cancelled_ci_tests.rs"]
mod cancelled_ci;

// ---- the protected second review's record (#17488) ----------------------

#[path = "second_review_tests.rs"]
mod second_review;
/// #11950 review: a Champion that claimed with `--step champion_promote`
/// fences and releases its own lease with plain `--role champion` (default
/// step `champion_merge`) from the same host and sweep.
#[test]
fn a_step_less_fence_and_release_find_the_sessions_stepped_lease() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let claimed = Identity::new(
        Role::Champion,
        "host-a".into(),
        "run-1".into(),
        Some(StepRole::ChampionPromote),
    )
    .unwrap();
    assert_eq!(ctx(dir.path(), claimed.clone()).claim(), EXIT_HELD);
    let plain = Identity::new(Role::Champion, "host-a".into(), "run-1".into(), None).unwrap();
    assert_eq!(plain.step, Some(StepRole::ChampionMerge), "the default step differs");
    assert_eq!(ctx(dir.path(), plain.clone()).fence(), EXIT_HELD, "own lease, not a peer's");
    assert_eq!(ctx(dir.path(), plain.clone()).check(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), plain).release(None, None, None), EXIT_HELD);
    // The released marker keeps the lease's own step.
    assert!(
        patched(dir.path()).contains(&claimed.released_marker()),
        "{}",
        patched(dir.path())
    );
    // And the claim is free at once for a peer Champion.
    let peer = Identity::new(Role::Champion, "host-b".into(), "run-2".into(), None).unwrap();
    assert_eq!(ctx(dir.path(), peer).check(), EXIT_HELD);
}

/// #11950 review: a reap with no step (the role runner's) reaps a stepped lease.
#[test]
fn a_step_less_reap_reaps_a_stepped_lease() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let stepped =
        Identity::new(Role::Judge, "host-a".into(), "run-1".into(), Some(StepRole::Judge)).unwrap();
    fs::write(dir.path().join("rows"), live_row(100, &stepped)).unwrap();
    let plain = Identity::new(Role::Judge, "host-a".into(), "run-1".into(), None).unwrap();
    assert_eq!(ctx(dir.path(), plain).reap("timeout", None, None), EXIT_HELD);
    let patch = patched(dir.path());
    assert!(patch.contains("repos/acme/widgets/issues/comments/100"), "{patch}");
    assert!(
        patch.contains("loom:pr-lease-released role=judge host=host-a sweep=run-1 step=judge"),
        "{patch}"
    );
}

/// The issue-scoped leases never read a PR head on release (it would 404).
#[test]
fn an_issue_scoped_release_reads_no_pr_head() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let curator = Identity::new(Role::Curator, "host-a".into(), "run-1".into(), None).unwrap();
    fs::write(dir.path().join("rows"), live_row(100, &curator)).unwrap();
    assert_eq!(ctx(dir.path(), curator.clone()).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains(&curator.released_marker()));
    assert!(!dir.path().join("pulled").exists(), "no PR read for a Curator lease");
}

/// #11950 review: the lib-side holder reader (a dead step's restore) and this
/// module agree that ownership ignores the step: a stepped lease yielded by a
/// step-less record of the same session holds nothing on either side, and the
/// next lease is the holder on both.
#[test]
fn the_lib_and_bin_lease_holders_agree_when_steps_differ() {
    use crate::sweep_registry::step_lease_owner::earliest_live_holder;
    let stepped =
        Identity::new(Role::Judge, "host-a".into(), "run-1".into(), Some(StepRole::Judge)).unwrap();
    let plain = Identity::new(Role::Judge, "host-a".into(), "run-1".into(), None).unwrap();
    let next = Identity::new(Role::Judge, "host-b".into(), "run-2".into(), None).unwrap();
    let rows = vec![
        row(1, 1, stepped.lease_marker()),
        row(2, 1, next.lease_marker()),
        row(3, 1, plain.yield_marker(&next)),
    ];
    let bin = live_leases(&rows, Role::Judge, now(), ttl());
    assert_eq!(bin.first().map(|l| l.holder.sweep.as_str()), Some("run-2"));
    assert_eq!(earliest_live_holder(&rows, "judge", now(), ttl()).as_deref(), Some("run-2"));
}

// ---- pruning dead records (#13245) --------------------------------------

fn released(id: u64, age_min: i64, holder: &Identity) -> RoleLeaseRow {
    row(id, age_min, format!("{}\nprose", holder.released_marker()))
}

#[test]
fn prune_keeps_live_leases_peers_and_the_newest_dead() {
    let me = who(Role::Doctor, "s-me");
    let mut peer = who(Role::Doctor, "s-peer");
    peer.host = "host-other".into();
    let mut rows: Vec<RoleLeaseRow> = (1..=6)
        .map(|i| released(i, 5, &who(Role::Doctor, &format!("s{i}"))))
        .collect();
    rows.push(lease(7, 60, &who(Role::Doctor, "expired")));
    rows.push(lease(8, 1, &who(Role::Judge, "live")));
    rows.push(released(9, 5, &peer));
    rows.push(lease(10, 90, &peer));
    let ids = prune_candidates(&rows, &me, now(), ttl(), 3, || unreachable!());
    assert_eq!(ids, vec![1, 2, 3, 4], "7 dead own records, newest 3 kept");
    assert!(prune_candidates(&rows, &me, now(), ttl(), 50, || unreachable!()).is_empty());
}

#[test]
fn pruning_preserves_uncertain_bindings_and_the_reacquiring_dispatch() {
    let judge =
        Identity::new(Role::Judge, "host-a".into(), "step-judge-7-1".into(), Some(StepRole::Judge))
            .unwrap()
            .with_runtime(Some("codex"));
    let earlier = Identity {
        sweep: "step-judge-7-0".into(),
        ..judge.clone()
    };
    let rows = vec![
        lease(1, 90, &judge),
        released(2, 60, &earlier),
        released(3, 40, &on("host-a", "attended")),
    ];
    assert_eq!(prune_candidates(&rows, &judge, now(), ttl(), 0, || None), vec![3]);
    assert_eq!(
        prune_candidates(&rows, &judge, now(), ttl(), 0, || Some(Default::default())),
        vec![2, 3]
    );
}

#[test]
fn prune_spares_a_yield_whose_lease_is_still_live() {
    let a = who(Role::Doctor, "s-a");
    let peer = who(Role::Doctor, "s-peer");
    let rows = vec![
        lease(1, 1, &a),
        row(2, 1, a.yield_marker(&peer)),
        row(3, 1, who(Role::Doctor, "gone").yield_marker(&peer)),
    ];
    assert_eq!(prune_candidates(&rows, &a, now(), ttl(), 0, || unreachable!()), vec![3]);
}

#[test]
fn repeated_claim_release_cycles_keep_the_comment_count_bounded() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    for i in 0..20 {
        let me = who(Role::Doctor, &format!("sweep-{i}"));
        let c = ctx(dir.path(), me);
        assert_eq!(c.claim(), EXIT_HELD);
        c.release(None, None, None);
    }
    let rows = fs::read_to_string(dir.path().join("rows")).unwrap();
    assert!(rows.lines().count() <= KEEP_DEAD_RECORDS + 1, "{rows}");
}

#[test]
fn a_failed_prune_delete_does_not_fail_the_claim() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(dir.path().join("fail_delete"), "").unwrap();
    for i in 0..6 {
        let c = ctx(dir.path(), who(Role::Doctor, &format!("s{i}")));
        assert_eq!(c.claim(), EXIT_HELD);
        c.release(None, None, None);
    }
    assert!(dir.path().join("deleted").exists());
}

#[test]
fn judge_claim_without_identity_warns_about_watch_pid() {
    let w = unknown_identity_warning(Role::Judge, "pr-lease-unknown").unwrap();
    assert!(w.contains("--watch-pid") && w.contains("post-verdict.sh"));
    assert!(unknown_identity_warning(Role::Judge, "sweep-x").is_none());
    assert!(unknown_identity_warning(Role::Doctor, "pr-lease-unknown").is_none());
}

/// #16721: a Judge pass that stood down for pending CI on a head whose CI
/// reads settled is exempt from the no-verdict record (the #11972 race) —
/// unless the base branch requires a context that never registered there
/// and CI began past the 6 h cap: the pass's `wait-checks` snapshot waited
/// on that context, nothing will register it, and exempting every such pass
/// redrew sky130-ble-baseband PR #301 46 times in a day. The control: the
/// same release with the context present stays exempt.
#[test]
fn a_ci_pending_release_on_a_required_context_that_never_registered_is_recorded() {
    for (why, present, recorded) in [
        ("required context missing, CI began 20 h ago", false, true),
        ("required context present", true, false),
    ] {
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        fs::write(
            dir.path().join("pull"),
            format!(
                r#"{{"state":"open","head":"{HEAD}","base":"main","labels":["loom:review-requested","loom:reviewing"]}}"#
            ),
        )
        .unwrap();
        let old = stamp(Utc::now() - chrono::Duration::hours(20));
        let name = if present { "sim" } else { "CodeQL" };
        fs::write(
            dir.path().join("checks"),
            format!(
                r#"{{"total_count":1,"check_runs":[{{"name":"{name}","status":"completed","conclusion":"success","started_at":"{old}"}}]}}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("rules"),
            r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"sim"}]}}]"#,
        )
        .unwrap();
        let judge = on("host-a", "run-1");
        assert_eq!(ctx(dir.path(), judge.clone()).claim(), EXIT_HELD);
        assert_eq!(
            ctx(dir.path(), judge).release(
                Some(crate::judge_backstop::SKIP_CI_PENDING),
                None,
                None
            ),
            EXIT_HELD
        );
        let patch = patched(dir.path());
        assert_eq!(patch.contains("verdict=none"), recorded, "{why}: {patch}");
        assert!(
            fs::read_to_string(dir.path().join("ruled"))
                .is_ok_and(|r| r.contains("rules/branches/main")),
            "{why}: the base's rules were read"
        );
    }
}

#[test]
fn antigravity_judge_claim_check_and_release_match_across_direct_and_child_script_pids() {
    use crate::cli::lease_ensure::session::{resolve_optional_watch_pid_with, ProcInfo};

    let agy_pid = std::process::id();
    let zsh_pid = agy_pid + 100_000;
    let fake_tree = |pid: u32| -> Option<ProcInfo> {
        if pid == zsh_pid {
            Some(ProcInfo {
                ppid: agy_pid,
                comm: "zsh".into(),
            })
        } else if pid == agy_pid {
            Some(ProcInfo {
                ppid: 1,
                comm: "agy".into(),
            })
        } else {
            None
        }
    };
    let conv_a = "11111111-2222-3333-4444-555555555555";
    let conv_b = "99999999-2222-3333-4444-555555555555";
    let env_a = |k: &str| match k {
        "ANTIGRAVITY_AGENT" => Some("1".into()),
        "ANTIGRAVITY_CONVERSATION_ID" => Some(conv_a.into()),
        _ => None,
    };
    let env_b = |k: &str| match k {
        "ANTIGRAVITY_AGENT" => Some("1".into()),
        "ANTIGRAVITY_CONVERSATION_ID" => Some(conv_b.into()),
        _ => None,
    };

    // Judge claims directly in `run_command` (`$PPID == agy_pid`).
    let claim_pid = resolve_optional_watch_pid_with(Some(agy_pid), agy_pid, true, env_a, fake_tree);
    let claim_sweep = resolve_sweep(None, claim_pid, env_a);

    // `post-verdict.sh` checks & releases from inside a child bash script (`$PPID == zsh_pid`).
    let check_pid = resolve_optional_watch_pid_with(Some(zsh_pid), zsh_pid, true, env_a, fake_tree);
    let check_sweep = resolve_sweep(None, check_pid, env_a);
    assert_eq!(claim_pid, Some(agy_pid));
    assert_eq!(check_pid, Some(agy_pid));
    assert_eq!(claim_sweep, check_sweep);

    // Parallel subagent sharing `agy_pid` has a distinct sweep ID and sees HeldByPeer.
    let peer_pid = resolve_optional_watch_pid_with(Some(agy_pid), agy_pid, true, env_b, fake_tree);
    let peer_sweep = resolve_sweep(None, peer_pid, env_b);
    assert_ne!(claim_sweep, peer_sweep);

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let judge_claim = on(&published_host(), &claim_sweep);
    let judge_check = on(&published_host(), &check_sweep);
    let judge_peer = on(&published_host(), &peer_sweep);

    assert_eq!(ctx(dir.path(), judge_claim).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), judge_check.clone()).check(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), judge_peer).claim(), EXIT_PEER);
    assert_eq!(ctx(dir.path(), judge_check).release(None, None, None), EXIT_HELD);
}
