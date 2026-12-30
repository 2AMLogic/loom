//! The worker client against a real loopback server (#12450).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::test_server::{RegistryEnv, TestServer};
use super::*;
use crate::step_dispatch::input_fingerprint::CiSeen;
use serde_json::json;
use serial_test::serial;
use tempfile::tempdir;

fn enable(root: &Path, url: &str, enabled: bool) {
    crate::sweep_registry::test_support::write_config(
        root,
        &json!({"fleetDispatch": {"enabled": enabled, "url": url}}).to_string(),
    );
}

/// A step's start time, fixed so a heartbeat's `started_at` is checkable.
fn started() -> chrono::DateTime<chrono::Utc> {
    "2026-10-20T01:00:00Z".parse().unwrap()
}

fn granting() -> TestServer {
    TestServer::start(|path, _| match path {
        proto::CLAIM_PATH => (
            200,
            json!({"server_epoch":"e1","granted":true,"assignment_id":"a-1","ttl_s":1200}),
        ),
        proto::HEARTBEAT_PATH => (200, json!({"server_epoch":"e1","grace":false})),
        _ => (200, json!({"server_epoch":"e1"})),
    })
}

fn refusing(reason: &'static str) -> TestServer {
    TestServer::start(move |_, _| {
        (
            200,
            json!({"server_epoch":"e1","granted":false,"reason":reason,"retry_after_s":30}),
        )
    })
}

#[test]
fn the_flag_reads_enabled_and_url_together() {
    assert_eq!(endpoint_in(&json!({})), None);
    assert_eq!(endpoint_in(&json!({"fleetDispatch":{"url":"http://c:1"}})), None);
    assert_eq!(endpoint_in(&json!({"fleetDispatch":{"enabled":true}})), None);
    assert_eq!(endpoint_in(&json!({"fleetDispatch":{"enabled":true,"url":"  "}})), None);
    assert_eq!(
        endpoint_in(&json!({"fleetDispatch":{"enabled":true,"url":"http://c:1/"}})).as_deref(),
        Some("http://c:1")
    );
}

/// Flag off: no call, no budget change, no heartbeat, whatever the server.
#[test]
#[serial]
fn with_the_flag_off_nothing_is_asked_or_sent() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), false);
    assert_eq!(claim(dir.path(), 7, StepRole::Judge, None, false), Ask::Off);
    assert_eq!(tick_budget(dir.path(), 9, 2), (9, false));
    note_capacity(9, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(dir.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    release("step-judge-7-1", "verdict", None);
    std::thread::sleep(Duration::from_millis(100));
    assert!(server.requests().is_empty(), "{:?}", server.requests());
}

#[test]
#[serial]
fn a_grant_carries_its_assignment_and_a_refusal_its_reason() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::ChampionMerge, None, false) else {
        panic!("granted");
    };
    assert_eq!(grant.assignment_id, "a-1");
    let sent = &server.requests_to(proto::CLAIM_PATH)[0];
    assert_eq!(sent["item"], 7);
    assert_eq!(sent["step"], "champion_merge");
    assert_eq!(sent["host_id"], crate::host_identity::host_identity());

    for (wire, reason) in [
        ("held", RefusalReason::Held),
        ("not_eligible", RefusalReason::NotEligible),
        ("cap", RefusalReason::Cap),
        ("cooldown", RefusalReason::Cooldown),
    ] {
        let server = refusing(wire);
        enable(dir.path(), &server.url(), true);
        let refusal = Refusal {
            held_by: None,
            retry_after_s: Some(30),
            hold_kind: None,
            hold_daemon_version: None,
        };
        assert_eq!(
            claim(dir.path(), 7, StepRole::Judge, None, false),
            Ask::Refused(reason, refusal)
        );
    }
    assert_eq!(refusal_token(RefusalReason::Held), "captain_held");
    assert_eq!(refusal_token(RefusalReason::Cooldown), "captain_cooldown");
}

/// A cooldown refusal keeps the hold's length for the step tick (#12704); an
/// answer without one reads as `None`.
#[test]
#[serial]
fn a_cooldown_refusal_keeps_retry_after_and_tolerates_its_absence() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let bare = TestServer::start(|_, _| {
        (200, json!({"server_epoch":"e1","granted":false,"reason":"cooldown"}))
    });
    enable(dir.path(), &bare.url(), true);
    assert_eq!(
        claim(dir.path(), 7, StepRole::Judge, None, false),
        Ask::Refused(RefusalReason::Cooldown, Refusal::default())
    );
    let timed = refusing("cooldown");
    enable(dir.path(), &timed.url(), true);
    assert_eq!(
        claim(dir.path(), 7, StepRole::Judge, None, false),
        Ask::Refused(
            RefusalReason::Cooldown,
            Refusal {
                held_by: None,
                retry_after_s: Some(30),
                hold_kind: None,
                hold_daemon_version: None,
            }
        )
    );
}

/// `grace` claims as today and leaves the failure run alone: two failures,
/// any number of graces, then one more failure enters fallback.
/// #17408: a refusal says which step armed its hold, when the captain names
/// one this worker knows. An older captain names none, and a newer one's
/// unknown step reads as none rather than as a failed answer.
#[test]
fn a_refusal_names_the_step_that_armed_its_hold() {
    let refusal = |kind: Option<&str>| {
        let mut wire = json!({"server_epoch": "e1", "granted": false, "reason": "cooldown",
                              "retry_after_s": 30});
        if let Some(kind) = kind {
            wire["hold_kind"] = json!(kind);
        }
        match decide(&serde_json::from_value(wire).unwrap()) {
            Some(Decision::Refused(RefusalReason::Cooldown, refusal)) => refusal,
            other => panic!("a cooldown refusal, not {other:?}"),
        }
    };
    for (wire, step) in [
        (Some("champion_hold_reevaluate"), Some(Step::ChampionHoldReevaluate)),
        (Some("champion_merge"), Some(Step::ChampionMerge)),
        (Some("a_step_from_a_newer_captain"), None),
        (None, None),
    ] {
        let refusal = refusal(wire);
        assert_eq!((refusal.hold_kind, refusal.retry_after_s), (step, Some(30)), "{wire:?}");
    }
}

#[test]
fn a_refusal_parses_a_worker_hold_version_from_the_captain() {
    use crate::install_compat::Version;

    for (version, expected) in [
        (Some("0.20.99"), Version::parse("0.20.99")),
        (Some("0.20-dev"), None),
        (None, None),
    ] {
        let mut wire = json!({"server_epoch": "e1", "granted": false, "reason": "cooldown"});
        if let Some(version) = version {
            wire["hold_daemon_version"] = json!(version);
        }
        let Some(Decision::Refused(RefusalReason::Cooldown, refusal)) =
            decide(&serde_json::from_value(wire).unwrap())
        else {
            panic!("a cooldown refusal");
        };
        assert_eq!(refusal.hold_daemon_version, expected);
    }
}

#[test]
#[serial]
fn grace_fails_open_without_touching_the_hysteresis() {
    reset_for_test();
    let dir = tempdir().unwrap();
    // Keep the failing endpoint bound so the grace server cannot reuse its port.
    let unavailable = TestServer::start(|_, _| (503, json!({})));
    enable(dir.path(), &unavailable.url(), true);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    let grace = refusing("grace");
    enable(dir.path(), &grace.url(), true);
    for _ in 0..5 {
        assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    }
    assert_eq!(mode(), Mode::Normal);
    enable(dir.path(), &unavailable.url(), true);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    assert_eq!(unavailable.requests_to(proto::CLAIM_PATH).len(), 3);
    assert_eq!(grace.requests_to(proto::CLAIM_PATH).len(), 5);
    assert_eq!(mode(), Mode::Fallback, "the graces neither failed nor reset the run");
}

/// Three failures (a 5xx and a 403 included) enter fallback; in fallback
/// a claim does not call the server and the tick draws one round.
#[test]
#[serial]
fn three_failures_enter_fallback_and_fallback_stops_asking() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let five = TestServer::start(|_, _| (503, json!({})));
    let forbidden = TestServer::start(|_, _| (403, json!({})));
    enable(dir.path(), &five.url(), true);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    enable(dir.path(), &forbidden.url(), true);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    assert_eq!(mode(), Mode::Normal);
    assert_eq!(tick_budget(dir.path(), 9, 2), (9, false));
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    assert_eq!(mode(), Mode::Fallback);

    let server = granting();
    enable(dir.path(), &server.url(), true);
    assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    assert!(server.requests_to(proto::CLAIM_PATH).is_empty(), "fallback asks nobody");
    let (budget, signals) =
        crate::observability::ops::capture::capture(|| tick_budget(dir.path(), 9, 2));
    assert_eq!(budget, (2, true));
    let ticks: Vec<_> = signals
        .metrics
        .iter()
        .filter(|p| p.name == crate::telemetry::ops::MetricName::FleetDispatchFallbackTicks)
        .collect();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].labels["reason"], "status_4xx", "the failure that entered it");
}

/// The heartbeat carries every repo's live steps, the granted one with its
/// assignment, at most once per gap; a release names the outcome.
#[test]
#[serial]
fn the_heartbeat_and_the_release_reach_the_server() {
    reset_for_test();
    let (a, b) = (tempdir().unwrap(), tempdir().unwrap());
    let server = granting();
    enable(a.path(), &server.url(), true);
    enable(b.path(), &server.url(), true);
    on_reaper_tick(a.path(), &[]);
    assert!(server.requests().is_empty(), "no heartbeat before the tick noted capacity");

    let Ask::Granted(grant) = claim(a.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    note_spawned(a.path(), "step-judge-7-1", grant);
    note_capacity(5, &roles_ok(&BTreeSet::from(["builder".to_string()])));
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    on_reaper_tick(a.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 1);
    assert_eq!(beats.len(), 1, "one heartbeat per gap for the whole host");
    let beat = &beats[0];
    assert_eq!(beat["free_slots"], 5);
    assert!(!beat["roles_ok"]
        .as_array()
        .unwrap()
        .contains(&json!("builder")));
    assert!(beat["roles_ok"]
        .as_array()
        .unwrap()
        .contains(&json!("judge")));
    assert_eq!(beat["live"].as_array().unwrap().len(), 1, "a's steps were not yet recorded");
    assert_eq!(beat["live"][0]["item"], 9);
    assert!(beat["live"][0].get("assignment_id").is_none());
    assert_eq!(
        beat["live"][0]["started_at"], "2026-10-20T01:00:00Z",
        "the step's start time rides the heartbeat (#12873)"
    );

    // The next due heartbeat lists both repos, with the assignment.
    state().last_heartbeat = None;
    on_reaper_tick(a.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 2);
    let live = beats[1]["live"].as_array().unwrap();
    assert_eq!(live.len(), 2);
    assert!(live
        .iter()
        .any(|s| s["assignment_id"] == "a-1" && s["step"] == "judge"));

    release("step-judge-7-1", "verdict", None);
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    assert_eq!(released[0]["assignment_id"], "a-1");
    assert_eq!(released[0]["outcome"], "verdict");
    release("step-judge-7-1", "verdict", None);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests_to(proto::RELEASE_PATH).len(), 1, "released once");
}

/// #16601: a rate-limited step's release carries the relaunch wait, so the
/// captain keeps the item for this host. The hold is no assignment: no
/// heartbeat lists it and a stale live set never releases it as a vanished
/// step; the relaunch's own grant ends it; and a lost host frees it with
/// everything else, so a dead host cannot hold the item for good.
#[test]
#[serial]
fn a_rate_limited_release_carries_the_relaunch_and_a_lost_host_frees_it() {
    use crate::fleet_dispatch::table::{HOST_LOST_OUTCOME, RATE_LIMITED_OUTCOME};
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let granted = |sweep: &str| {
        let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Builder, None, false) else {
            panic!("granted")
        };
        note_spawned(dir.path(), sweep, grant);
    };
    granted("step-builder-7-1");
    release("step-builder-7-1", "verdict", None);
    server.wait_for(proto::RELEASE_PATH, 1);
    assert!(
        server.requests_to(proto::RELEASE_PATH)[0]
            .get("relaunch_in_s")
            .is_none(),
        "an ordinary release carries no relaunch wait"
    );

    granted("step-builder-7-2");
    release_with_relaunch("step-builder-7-2", RATE_LIMITED_OUTCOME, None, None, Some(600));
    let released = server.wait_for(proto::RELEASE_PATH, 2);
    assert_eq!(released[1]["outcome"], RATE_LIMITED_OUTCOME);
    assert_eq!(
        released[1]["relaunch_in_s"], 600,
        "the captain is told how long to keep the item"
    );
    assert!(state().assignments.is_empty(), "no step runs under the hold");
    // A reaper tick whose live set no longer lists the step: an assignment
    // would be released `failed`; the hold is not one.
    state().last_heartbeat = None;
    on_reaper_tick(dir.path(), &[]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        server.requests_to(proto::RELEASE_PATH).len(),
        2,
        "the hold is never released as a vanished step"
    );

    // The relaunch: the captain re-grants the held row (the same assignment
    // id), and the grant ends the hold.
    granted("step-builder-7-3");
    assert!(state().relaunch_holds.is_empty(), "the relaunch's own grant ends the hold");
    assert_eq!(release_all(HOST_LOST_OUTCOME), 1, "only the running step is the host's");

    // A host lost while the item waits for its relaunch frees it.
    granted("step-builder-7-4");
    release_with_relaunch("step-builder-7-4", RATE_LIMITED_OUTCOME, None, None, Some(600));
    server.wait_for(proto::RELEASE_PATH, 4);
    assert_eq!(release_all(HOST_LOST_OUTCOME), 1, "the hold goes with the lost host");
    let released = server.wait_for(proto::RELEASE_PATH, 5);
    assert_eq!(released[4]["outcome"], HOST_LOST_OUTCOME);
    assert!(state().relaunch_holds.is_empty());
}

/// A refusal can renew a worktree reservation without spawning a step. If
/// the owner never reclaims it, the reaper forgets it at its deadline.
#[test]
#[serial]
fn an_unclaimed_relaunch_is_pruned_before_shutdown() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Builder, None, false) else {
        panic!("expected a grant");
    };
    refuse_for_relaunch(&grant, "claimed", None, Some(600));
    let refused = server.wait_for(proto::REFUSE_PATH, 1);
    assert_eq!(refused[0]["relaunch_in_s"], 600);
    let mut s = state();
    let (until, _) = s.relaunch_holds.get_mut(&grant.assignment_id).unwrap();
    assert!(*until > Instant::now());
    *until = Instant::now();
    drop(s);
    on_reaper_tick(dir.path(), &[]);
    assert!(state().relaunch_holds.is_empty());
    assert_eq!(release_all(super::super::table::HOST_LOST_OUTCOME), 0);
}

/// #17691: a deferred release says nothing until it is settled, is sent once,
/// and is no assignment: no reaper tick takes it for a vanished step. One that
/// nobody settles goes out as a wait, and a lost host frees one with the rest.
#[test]
#[serial]
fn a_deferred_release_is_sent_once_when_settled_overdue_or_lost() {
    use crate::fleet_dispatch::table::{CI_WAIT_OUTCOME, HOST_LOST_OUTCOME};
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let ended = |sweep: &str| {
        let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::ChampionMerge, None, false) else {
            panic!("granted")
        };
        note_spawned(dir.path(), sweep, grant);
        defer_release(sweep);
        assert!(state().assignments.is_empty(), "no step runs under it");
    };
    ended("merge-1");
    on_reaper_tick(dir.path(), &[]);
    std::thread::sleep(Duration::from_millis(100));
    assert!(server.requests_to(proto::RELEASE_PATH).is_empty(), "kept back");
    release_deferred("merge-1", "verdict");
    release_deferred("merge-1", "verdict");
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    assert_eq!(released[0]["assignment_id"], "a-1");
    assert_eq!(released[0]["outcome"], "verdict");

    ended("merge-2");
    state().deferred.get_mut("merge-2").unwrap().since =
        ago(DEFERRED_RELEASE_MAX + Duration::from_secs(1));
    on_reaper_tick(dir.path(), &[]);
    let released = server.wait_for(proto::RELEASE_PATH, 2);
    assert_eq!(released.len(), 2, "the first was sent once: {released:?}");
    assert_eq!(released[1]["outcome"], CI_WAIT_OUTCOME);

    ended("merge-3");
    assert_eq!(release_all(HOST_LOST_OUTCOME), 1);
    let released = server.wait_for(proto::RELEASE_PATH, 3);
    assert_eq!(released[2]["outcome"], HOST_LOST_OUTCOME);

    // A step now running under the same assignment owns its row.
    ended("merge-4");
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::ChampionMerge, None, false) else {
        panic!("granted")
    };
    note_spawned(dir.path(), "merge-5", grant);
    release_deferred("merge-4", "verdict");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests_to(proto::RELEASE_PATH).len(), 3);
    assert_eq!(state().assignments.len(), 1);
}

/// A granted step that vanished from its registry without an end is
/// released; a refuse names its reason.
#[test]
#[serial]
fn a_vanished_step_is_released_and_a_refuse_names_its_reason() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    refuse(&grant, proto::REFUSE_CLAIM_LOST);
    let refused = server.wait_for(proto::REFUSE_PATH, 1);
    assert_eq!(refused[0]["reason"], "claim_lost");
    assert_eq!(refused[0]["assignment_id"], "a-1");

    note_spawned(dir.path(), "step-judge-7-1", grant);
    on_reaper_tick(dir.path(), &[]);
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    assert_eq!(released[0]["outcome"], "failed");
    assert!(state().assignments.is_empty());
}

/// #17575: a content-creation block rides `/v1/refuse` as its own token with
/// the refusal's `Retry-After`, and the captain's `write_held` answer comes
/// back as the closed `captain_write_held` token with the hold's seconds.
#[test]
#[serial]
fn a_content_block_report_carries_its_retry_after_and_a_hold_refusal_reads_back() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    refuse_with_retry(&grant, crate::writer_limit::CONTENT_BLOCK_OUTCOME, Some(120));
    let refused = server.wait_for(proto::REFUSE_PATH, 1);
    assert_eq!(refused[0]["reason"], "content_creation_blocked");
    assert_eq!(refused[0]["retry_after_s"], 120);
    // Any other refusal carries no retry.
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    refuse_with_retry(&grant, proto::REFUSE_CLAIM_LOST, None);
    let refused = server.wait_for(proto::REFUSE_PATH, 2);
    assert_eq!(refused[1]["reason"], "claim_lost");
    assert!(refused[1].get("retry_after_s").is_none());

    assert_eq!(refusal_token(RefusalReason::WriteHeld), "captain_write_held");
    // #17578: the budget's refusal reads back the same way.
    assert_eq!(refusal_token(RefusalReason::WriteQueued), "captain_write_queued");
    reset_for_test();
    let queued = TestServer::start(|path, _| {
        assert_eq!(path, proto::CLAIM_PATH);
        (
            200,
            json!({"server_epoch": "e1", "granted": false, "reason": "write_queued",
                   "retry_after_s": 15}),
        )
    });
    let dir = tempdir().unwrap();
    enable(dir.path(), &queued.url(), true);
    assert_eq!(
        claim(dir.path(), 7, StepRole::Judge, None, false),
        Ask::Refused(
            RefusalReason::WriteQueued,
            crate::fleet_dispatch::worker::Refusal {
                held_by: None,
                retry_after_s: Some(15),
                hold_kind: None,
                hold_daemon_version: None,
            }
        )
    );
    reset_for_test();
    let holding = TestServer::start(|path, _| {
        assert_eq!(path, proto::CLAIM_PATH);
        (
            200,
            json!({"server_epoch": "e1", "granted": false, "reason": "write_held",
                   "retry_after_s": 45}),
        )
    });
    let dir = tempdir().unwrap();
    enable(dir.path(), &holding.url(), true);
    assert_eq!(
        claim(dir.path(), 7, StepRole::Judge, None, false),
        Ask::Refused(
            RefusalReason::WriteHeld,
            crate::fleet_dispatch::worker::Refusal {
                held_by: None,
                retry_after_s: Some(45),
                hold_kind: None,
                hold_daemon_version: None,
            }
        )
    );
}

/// `by` before now (machine uptime is far longer than `by`).
fn ago(by: Duration) -> Instant {
    Instant::now()
        .checked_sub(by)
        .expect("uptime exceeds the test's backdating")
}

/// If a workspace's reaper stops ticking and its live set becomes
/// older than `LIVE_STALE_AFTER`, the next tick of another repo drops it
/// from the heartbeat and releases its grant `failed`, so the captain stops
/// renewing a row nobody runs.
#[test]
#[serial]
fn a_repo_whose_reaper_stopped_ages_out_and_its_grants_are_released() {
    reset_for_test();
    let (a, b) = (tempdir().unwrap(), tempdir().unwrap());
    let server = granting();
    enable(a.path(), &server.url(), true);
    enable(b.path(), &server.url(), true);
    note_capacity(5, &roles_ok(&BTreeSet::new()));
    let Ask::Granted(grant) = claim(a.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    note_spawned(a.path(), "step-judge-7-1", grant);
    on_reaper_tick(a.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 1);
    assert_eq!(beats[0]["live"][0]["assignment_id"], "a-1");

    // Still within the window: b's tick keeps a's step listed.
    state().live_by_root.get_mut(a.path()).unwrap().refreshed =
        ago(LIVE_STALE_AFTER - Duration::from_secs(5));
    state().last_heartbeat = None;
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 2);
    assert_eq!(beats[1]["live"].as_array().unwrap().len(), 2);
    assert!(server.requests_to(proto::RELEASE_PATH).is_empty());

    // a's reaper has stopped refreshing its live set, and it ages out.
    state().live_by_root.get_mut(a.path()).unwrap().refreshed =
        ago(LIVE_STALE_AFTER + Duration::from_secs(1));
    state().last_heartbeat = None;
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 3);
    let live = beats[2]["live"].as_array().unwrap();
    assert_eq!(live.len(), 1, "a's step left the heartbeat: {live:?}");
    assert_eq!(live[0]["item"], 9);
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    assert_eq!(released[0]["assignment_id"], "a-1");
    assert_eq!(released[0]["outcome"], "failed");
    {
        let s = state();
        assert!(!s.live_by_root.contains_key(a.path()));
        assert!(s.live_by_root.contains_key(b.path()), "the ticking repo stays");
        assert!(s.assignments.is_empty());
    }

    // A grant whose repo never recorded a live set ages out from its spawn.
    let Ask::Granted(grant) = claim(a.path(), 8, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    note_spawned(a.path(), "step-judge-8-1", grant);
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    assert_eq!(state().assignments.len(), 1, "a fresh grant is not orphaned");
    state().assignments.get_mut("step-judge-8-1").unwrap().since =
        ago(LIVE_STALE_AFTER + Duration::from_secs(1));
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    assert_eq!(server.wait_for(proto::RELEASE_PATH, 2).len(), 2);
    assert!(state().assignments.is_empty());
}

/// The age-out is three reaper periods with a 90 s floor, so a long
/// `LOOM_SWEEP_REAPER_INTERVAL_SECS` does not age out a live repo.
#[test]
fn live_stale_after_is_three_reaper_periods_with_a_floor() {
    assert_eq!(live_stale_after_for(Duration::from_secs(30)), LIVE_STALE_AFTER);
    assert_eq!(live_stale_after_for(Duration::from_secs(5)), LIVE_STALE_AFTER);
    assert_eq!(live_stale_after_for(Duration::from_secs(120)), Duration::from_secs(360));
}

/// With a reaper interval above 90 s, a repo last refreshed one interval ago
/// is still live: it stays in the heartbeat and its grant is not released.
#[test]
#[serial]
fn a_long_reaper_interval_does_not_age_out_a_live_repo() {
    reset_for_test();
    std::env::set_var(crate::sweep_registry::reaper::REAPER_INTERVAL_ENV, "120");
    let (a, b) = (tempdir().unwrap(), tempdir().unwrap());
    let server = granting();
    enable(a.path(), &server.url(), true);
    enable(b.path(), &server.url(), true);
    note_capacity(5, &roles_ok(&BTreeSet::new()));
    let Ask::Granted(grant) = claim(a.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    note_spawned(a.path(), "step-judge-7-1", grant);
    on_reaper_tick(a.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);

    // One 120 s interval since a's last tick: past the old fixed 90 s.
    state().live_by_root.get_mut(a.path()).unwrap().refreshed = ago(Duration::from_secs(120));
    state().last_heartbeat = None;
    on_reaper_tick(b.path(), &[("step-doctor-9-1".into(), 9, StepRole::Doctor, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 2);
    std::env::remove_var(crate::sweep_registry::reaper::REAPER_INTERVAL_ENV);
    assert_eq!(beats[1]["live"].as_array().unwrap().len(), 2);
    assert!(server.requests_to(proto::RELEASE_PATH).is_empty());
    assert!(state().live_by_root.contains_key(a.path()));
}

/// Each role is listed once in `roles_ok`, though three steps share
/// `champion`.
#[test]
#[serial]
fn roles_ok_names_each_role_once() {
    reset_for_test();
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    let roles = state().capacity.clone().unwrap().1;
    let unique: BTreeSet<&String> = roles.iter().collect();
    assert_eq!(unique.len(), roles.len(), "{roles:?}");
    assert!(roles.contains(&"champion".to_string()));
}

// ---- #12817: a `next` grant stands in for the claim ----------------------

fn offered_grant(url: &str, id: &str, item: u64, step: &str) -> Candidate {
    Candidate {
        repo: repo_of(Path::new("/nonexistent")),
        item,
        step: step.parse().unwrap(),
        grant: Grant {
            assignment_id: id.to_string(),
            url: url.to_string(),
            repo: repo_of(Path::new("/nonexistent")),
            item,
            step: step.to_string(),
            lineage: None,
            inputs: None,
            lease_deferred: false,
        },
    }
}

/// The claim of an offered item takes the captain's grant and asks nothing;
/// an item never offered asks as before.
#[test]
#[serial]
fn a_claim_of_an_offered_item_uses_the_grant_and_asks_nothing() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let mut c = offered_grant(&server.url(), "n-1", 7, "judge");
    c.grant.repo = repo_of(dir.path());
    offer(&[c]);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    assert_eq!(grant.assignment_id, "n-1");
    assert!(server.requests_to(proto::CLAIM_PATH).is_empty());
    // Taken once: the same claim again asks the captain.
    let Ask::Granted(again) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    assert_eq!(again.assignment_id, "a-1");
    assert_eq!(server.requests_to(proto::CLAIM_PATH).len(), 1);
}

/// An offer no claim took is refused back, once, and not kept.
#[test]
#[serial]
fn an_offer_no_claim_took_is_declined_once() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    offer(&[
        offered_grant(&server.url(), "n-1", 7, "judge"),
        offered_grant(&server.url(), "n-2", 8, "doctor"),
    ]);
    // Offering the same item again replaces it.
    offer(&[offered_grant(&server.url(), "n-3", 7, "judge")]);
    assert_eq!(decline_offered("not_eligible"), 2);
    assert_eq!(decline_offered("not_eligible"), 0);
    std::thread::sleep(Duration::from_millis(200));
    let sent = server.requests_to(proto::REFUSE_PATH);
    let ids: BTreeSet<String> = sent
        .iter()
        .map(|r| r["assignment_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, BTreeSet::from(["n-2".to_string(), "n-3".to_string()]));
    assert!(sent.iter().all(|r| r["reason"] == "not_eligible"));
}

// ---- #12493: the flag is the host's, read from the daemon workspace ------

/// Write `fleetDispatch` into `host`'s host-local tier only.
fn enable_host_tier(host: &Path, url: &str, enabled: bool) {
    let path = host.join(crate::config_resolver::LOCAL_CONFIG_REL);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, json!({"fleetDispatch": {"enabled": enabled, "url": url}}).to_string())
        .unwrap();
}

/// The A/B trial's shape: the flag set only in the daemon workspace's
/// host-local tier, the step in another repo whose root has no
/// `fleetDispatch` at all. The claim, the heartbeat and the budget all
/// follow the host's flag.
#[test]
#[serial]
fn a_flag_in_the_host_tier_reaches_a_step_in_another_repo() {
    reset_for_test();
    let (host, repo) = (tempdir().unwrap(), tempdir().unwrap());
    let server = granting();
    enable_host_tier(host.path(), &server.url(), true);
    set_host_root(host.path());
    assert_eq!(host_endpoint(repo.path()).as_deref(), Some(server.url().as_str()));

    let Ask::Granted(grant) = claim(repo.path(), 7, StepRole::Judge, None, false) else {
        panic!("the host's flag must reach a repo with none of its own");
    };
    assert_eq!(grant.assignment_id, "a-1");
    let claims = server.requests_to(proto::CLAIM_PATH);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["item"], 7);

    note_spawned(repo.path(), "step-judge-7-1", grant);
    note_capacity(3, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(repo.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 1);
    assert_eq!(beats[0]["live"][0]["assignment_id"], "a-1");
    release("step-judge-7-1", "verdict", None);
    assert_eq!(server.wait_for(proto::RELEASE_PATH, 1)[0]["assignment_id"], "a-1");
}

/// The host's flag off: nothing is asked, even of a repo whose own config
/// turns fleet dispatch on. A host property is not overridden per repo.
#[test]
#[serial]
fn the_host_tier_flag_off_asks_nothing_whatever_the_repo_says() {
    reset_for_test();
    let (host, repo) = (tempdir().unwrap(), tempdir().unwrap());
    let server = granting();
    enable_host_tier(host.path(), &server.url(), false);
    enable(repo.path(), &server.url(), true);
    set_host_root(host.path());
    assert_eq!(claim(repo.path(), 7, StepRole::Judge, None, false), Ask::Off);
    assert_eq!(tick_budget(repo.path(), 9, 2), (9, false));
    note_capacity(9, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(repo.path(), &[("step-judge-7-1".into(), 7, StepRole::Judge, started())]);
    std::thread::sleep(Duration::from_millis(100));
    assert!(server.requests().is_empty(), "{:?}", server.requests());
}

/// `tick_budget` reads the host's flag: in fallback, a repo with no flag of
/// its own draws the reduced budget while the host tier is on, and its full
/// budget once the host tier turns it off (live, no restart).
#[test]
#[serial]
fn tick_budget_follows_the_host_tier_live() {
    reset_for_test();
    let (host, repo) = (tempdir().unwrap(), tempdir().unwrap());
    set_host_root(host.path());
    enable_host_tier(host.path(), &TestServer::dead_url(), true);
    for _ in 0..fallback::ENTER_AFTER_FAILURES {
        assert_eq!(claim(repo.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    }
    assert_eq!(mode(), Mode::Fallback);
    assert_eq!(tick_budget(repo.path(), 9, 2), (2, true));

    enable_host_tier(host.path(), &TestServer::dead_url(), false);
    assert_eq!(tick_budget(repo.path(), 9, 2), (9, false));
    assert_eq!(claim(repo.path(), 1, StepRole::Judge, None, false), Ask::Off);
}

/// The INFO announcement tracks the resolved answer: it changes when the
/// host tier does.
#[test]
#[serial]
fn the_resolved_mode_is_announced_on_each_change() {
    reset_for_test();
    let (host, repo) = (tempdir().unwrap(), tempdir().unwrap());
    set_host_root(host.path());
    assert_eq!(host_endpoint(repo.path()), None);
    assert_eq!(state().announced, None);
    enable_host_tier(host.path(), "http://captain:1/", true);
    assert_eq!(host_endpoint(repo.path()).as_deref(), Some("http://captain:1"));
    assert_eq!(state().announced.as_deref(), Some("http://captain:1"));
    enable_host_tier(host.path(), "http://captain:1/", false);
    assert_eq!(host_endpoint(repo.path()), None);
    assert_eq!(state().announced, None);
}

// -----------------------------------------------------------------
// #13942: the heartbeat answer's token-probe snapshot lands as the
// worker's fleet sidecar.
// -----------------------------------------------------------------

/// How long a heartbeat answer's asynchronous apply gets to land. The
/// apply runs on a blocking-pool thread and fsyncs twice, which a loaded
/// runner can hold past any round-trip-sized budget (#16263); the poll
/// below still returns the instant the file appears.
const APPLY_LANDING_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll `probe` every 20 ms until it yields, for at most `timeout`.
fn wait_until<T>(timeout: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A captain that publishes one snapshot row on every heartbeat answer.
fn probing() -> TestServer {
    TestServer::start(|path, _| match path {
        proto::HEARTBEAT_PATH => (
            200,
            json!({
                "server_epoch": "e1",
                "grace": false,
                "token_probe": {
                    "probed_at": "2026-11-18T12:00:00Z",
                    "accounts": [
                        {"name": "agent-1", "status": "exhausted",
                         "limit_reset": "2026-11-20T03:00:00Z"}
                    ]
                }
            }),
        ),
        _ => (200, json!({"server_epoch": "e1"})),
    })
}

/// A root whose per-repo pool holds a token, so the snapshot resolves and
/// lands beside it deterministically (never the host's real shared pool).
fn rooted_pool() -> tempfile::TempDir {
    let root = tempdir().unwrap();
    let pool = root.path().join(".loom").join("tokens");
    std::fs::create_dir_all(&pool).unwrap();
    std::fs::write(pool.join("seed.token"), "sk-ant-oat01-fake").unwrap();
    root
}

#[test]
#[serial]
fn a_snapshot_on_the_heartbeat_answer_becomes_the_fleet_sidecar() {
    reset_for_test();
    let root = rooted_pool();
    let server = probing();
    enable(root.path(), &server.url(), true);
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);

    let sidecar = root
        .path()
        .join(".loom")
        .join("tokens")
        .join(".fleet_probe.json");
    let snapshot = wait_until(APPLY_LANDING_TIMEOUT, || {
        crate::tokens_pool::fleet_probe::read_sidecar(
            root.path().join(".loom").join("tokens").as_path(),
        )
    })
    .unwrap_or_else(|| {
        panic!("the fleet sidecar never landed at {}", sidecar.display());
    });
    assert_eq!(
        snapshot.probed_at,
        "2026-11-18T12:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );
    assert_eq!(snapshot.account("agent-1").map(|a| a.status.as_str()), Some("exhausted"));
}

/// An old captain's answer (no `token_probe` field) writes nothing: worker
/// behaviour with the field absent is byte-for-byte today's.
#[test]
#[serial]
fn an_answer_without_the_snapshot_writes_nothing() {
    reset_for_test();
    let root = rooted_pool();
    let server = granting(); // answers carry no token_probe field
    enable(root.path(), &server.url(), true);
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !root
            .path()
            .join(".loom")
            .join("tokens")
            .join(".fleet_probe.json")
            .exists(),
        "no snapshot on the wire, no sidecar on disk"
    );
}

// -----------------------------------------------------------------
// #15091: the heartbeat's Codex-hold round trip — the worker reports
// its holds upward and merges the fleet's back.
// -----------------------------------------------------------------

/// A captain that answers with one live Codex hold. The deadline is pinned
/// past the wall now at answer time, the clock the merge weighs.
fn hold_answering() -> TestServer {
    TestServer::start(|path, _| match path {
        proto::HEARTBEAT_PATH => {
            let until = chrono::Utc::now().timestamp() + 3600;
            (
                200,
                json!({
                    "server_epoch": "e1",
                    "grace": false,
                    "codex_holds": [
                        {"name": "agent-9", "reason": "plan_exhausted",
                         "cooldown_until": until}
                    ]
                }),
            )
        }
        _ => (200, json!({"server_epoch": "e1"})),
    })
}

/// Poll `account-health.json` for `name`'s record, the client-side
/// application's landing point.
fn held_record(root: &Path, name: &str) -> Option<crate::tokens_pool::health::AccountHealth> {
    crate::tokens_pool::health::account_health(
        root,
        &crate::tokens_pool::account_registry::AccountId {
            provider: crate::tokens_pool::AccountProvider::Codex,
            name: name.to_string(),
        },
    )
    .unwrap()
}

/// A hold on the heartbeat answer lands in the worker's account-health
/// within one round trip and blocks the account until its deadline
/// (#15091 AC1).
#[test]
#[serial]
fn a_hold_on_the_heartbeat_answer_lands_in_account_health() {
    reset_for_test();
    let root = rooted_pool();
    let _registry = RegistryEnv::empty(root.path());
    let server = hold_answering();
    enable(root.path(), &server.url(), true);
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);

    let entry = wait_until(APPLY_LANDING_TIMEOUT, || held_record(root.path(), "agent-9"))
        .expect("the fleet hold never landed in account-health.json");
    assert_eq!(entry.reason, crate::tokens_pool::health::HealthReason::PlanExhausted);
    assert!(entry
        .cooldown_until
        .is_some_and(|until| until > now_epoch()));
    assert_eq!(entry.signal_provenance, "fleet-heartbeat");
    // The account-wide question every gate asks: blocked until the deadline.
    assert!(!entry.is_eligible_at(now_epoch()));
    assert!(entry.is_eligible_at(entry.cooldown_until.unwrap()));
}

/// A captain answer with release evidence lifts the worker's own held record
/// before its holds merge, and a hold the evidence supersedes is not applied
/// to a root with no record of the release (#16472 AC2/AC3).
#[test]
#[serial]
fn a_release_on_the_heartbeat_answer_lifts_the_workers_hold() {
    reset_for_test();
    let root = rooted_pool();
    let _registry = RegistryEnv::empty(root.path());
    let learned = now_epoch() - 600;
    let id = crate::tokens_pool::account_registry::AccountId {
        provider: crate::tokens_pool::AccountProvider::Codex,
        name: "agent-9".to_string(),
    };
    crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
        root.path(),
        &id,
        crate::tokens_pool::health::TerminalClassification::TokenExhausted,
        None,
        Some(now_epoch() + 90_000),
        "adapter_v1",
        learned,
    )
    .unwrap();
    assert!(!held_record(root.path(), "agent-9")
        .unwrap()
        .is_eligible_at(now_epoch()));
    let server = TestServer::start(move |path, _| match path {
        proto::HEARTBEAT_PATH => {
            let until = chrono::Utc::now().timestamp() + 3600;
            (
                200,
                json!({
                    "server_epoch": "e1",
                    "grace": false,
                    "codex_holds": [
                        {"name": "agent-9", "reason": "plan_exhausted",
                         "cooldown_until": until, "learned_at": learned},
                        {"name": "agent-10", "reason": "plan_exhausted",
                         "cooldown_until": until, "learned_at": learned},
                        {"name": "agent-11", "reason": "plan_exhausted",
                         "cooldown_until": until, "learned_at": learned}
                    ],
                    "codex_releases": [
                        {"name": "agent-9", "observed_at": learned + 300},
                        {"name": "agent-10", "observed_at": learned + 300},
                        {"name": "agent-11", "observed_at": until + 300}
                    ]
                }),
            )
        }
        _ => (200, json!({"server_epoch": "e1"})),
    });
    enable(root.path(), &server.url(), true);
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);

    let unrelated = wait_until(APPLY_LANDING_TIMEOUT, || held_record(root.path(), "agent-11"))
        .expect("the unreleased hold still lands");
    assert!(!unrelated.is_eligible_at(now_epoch()));
    let released = held_record(root.path(), "agent-9").unwrap();
    assert!(released.is_eligible_at(now_epoch()), "released before its stored cooldown");
    assert_eq!(released.quota_released_at, Some(learned + 300));
    assert!(
        held_record(root.path(), "agent-10").is_none(),
        "a superseded hold is never armed"
    );
}

/// An old captain's answer (no `codex_holds` field) writes nothing: worker
/// behaviour with the field absent is byte-for-byte today's (#15091 AC3).
#[test]
#[serial]
fn an_answer_without_holds_writes_nothing() {
    reset_for_test();
    let root = rooted_pool();
    let _registry = RegistryEnv::empty(root.path());
    let server = granting(); // answers carry no codex_holds field
    enable(root.path(), &server.url(), true);
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !root
            .path()
            .join(".loom")
            .join("account-health.json")
            .exists(),
        "no holds on the wire, no health entries on disk"
    );
}

/// The wall-clock epoch now, the domain hold deadlines live in.
fn now_epoch() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

/// The worker's own live holds ride the heartbeat upward (#15091): a host
/// that learned an exhaustion tells the captain, an old captain just sees an
/// unknown field.
#[test]
#[serial]
fn the_workers_own_holds_ride_the_heartbeat() {
    reset_for_test();
    let root = rooted_pool();
    let _registry = RegistryEnv::empty(root.path());
    let server = granting();
    enable(root.path(), &server.url(), true);
    let until = now_epoch() + 7200;
    crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
        root.path(),
        &crate::tokens_pool::account_registry::AccountId {
            provider: crate::tokens_pool::AccountProvider::Codex,
            name: "agent-3".to_string(),
        },
        crate::tokens_pool::health::TerminalClassification::TokenExhausted,
        None,
        Some(until),
        "adapter_v1",
        now_epoch() - 60,
    )
    .unwrap();
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root.path(), &[]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 1);
    let holds = beats[0]["codex_holds"]
        .as_array()
        .expect("the holds ride upward");
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0]["name"], "agent-3");
    assert_eq!(holds[0]["reason"], "plan_exhausted");
    assert_eq!(holds[0]["cooldown_until"], json!(until));
}

/// The case production always runs (#15091): `host_root` is the daemon's own
/// workspace — not a registered root — and the roots a draw reads
/// `account-health.json` at are the registered ones. A received hold must
/// reach those, and a hold learned there must ride upward.
#[test]
#[serial]
fn holds_fan_out_over_registered_roots_not_the_host_root() {
    reset_for_test();
    let host = rooted_pool();
    let ws_a = tempdir().unwrap();
    let ws_b = tempdir().unwrap();
    let reg_dir = tempdir().unwrap();
    let reg_file = reg_dir.path().join("workspaces.json");
    let mut registry = crate::workspace_registry::WorkspaceRegistry::default();
    registry.add(ws_a.path(), None).unwrap();
    registry.add(ws_b.path(), None).unwrap();
    registry.save(&reg_file).unwrap();
    let _registry = RegistryEnv::set(&reg_file);
    set_host_root(host.path());

    // Upward: a hold learned at a registered root is reported.
    let until = now_epoch() + 7200;
    crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
        ws_b.path(),
        &crate::tokens_pool::account_registry::AccountId {
            provider: crate::tokens_pool::AccountProvider::Codex,
            name: "agent-3".to_string(),
        },
        crate::tokens_pool::health::TerminalClassification::TokenExhausted,
        None,
        Some(until),
        "adapter_v1",
        now_epoch() - 60,
    )
    .unwrap();

    // Downward: the answer's hold lands in every registered root.
    let server = hold_answering();
    enable(host.path(), &server.url(), true);
    let lock = crate::tokens_pool::locking::MkdirLock::acquire(
        &ws_b.path().join(".loom/account-health.lock"),
    )
    .unwrap();
    note_capacity(1, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(host.path(), &[]);
    let beats = server.wait_for(proto::HEARTBEAT_PATH, 1);
    assert_eq!(beats[0]["codex_holds"][0]["name"], "agent-3");

    let wait_for_hold = |root: &Path| {
        wait_until(APPLY_LANDING_TIMEOUT, || held_record(root, "agent-9"))
            .unwrap_or_else(|| panic!("fleet hold did not reach {}", root.display()));
    };
    wait_for_hold(ws_a.path());
    assert!(held_record(ws_b.path(), "agent-9").is_none());
    let ack: AckResponse =
        client::post_blocking(&server.url(), proto::RELEASE_PATH, &json!({})).unwrap();
    assert_eq!(ack.server_epoch, "e1", "RPCs complete while the second workspace is locked");
    drop(lock);
    wait_for_hold(ws_b.path());
    assert!(
        held_record(host.path(), "agent-9").is_none(),
        "the unregistered host root is not a root any draw reads"
    );
}

#[test]
#[serial]
fn a_moved_registered_workspace_stays_missing_after_a_heartbeat_merge() {
    use crate::tokens_pool::health::{
        codex_health_roots, merge_codex_holds_across, CodexAccountHold,
    };
    use crate::workspace_registry::{filter_missing_roots, WorkspaceRegistry};

    let host = tempdir().unwrap();
    let old = host.path().join("registered");
    std::fs::create_dir(&old).unwrap();
    let mut registry = WorkspaceRegistry::default();
    registry.add(&old, None).unwrap();
    let file = host.path().join("workspaces.json");
    registry.save(&file).unwrap();
    let _env = RegistryEnv::set(&file);

    let before_move = codex_health_roots(host.path());
    std::fs::rename(&old, host.path().join("moved")).unwrap();
    let after_move = codex_health_roots(host.path());
    assert!(after_move.is_empty());
    let holds = [CodexAccountHold {
        name: "agent-9".into(),
        reason: "plan_exhausted".into(),
        cooldown_until: 1000,
        learned_at: Some(100),
    }];
    // Even a tick which enumerated roots just before the move cannot recreate it.
    assert_eq!(merge_codex_holds_across(&before_move, &holds, 101), 0);
    assert!(!old.exists());
    assert!(
        filter_missing_roots(registry.effective_roots(host.path()), &mut Default::default())
            .is_empty()
    );
    assert!(held_record(host.path(), "agent-9").is_none());
}

// ---- #16722: a step's inputs ride its claim and its no-progress release ---

fn judge_inputs() -> Inputs {
    Inputs {
        kind: "judge".into(),
        fingerprint: crate::step_dispatch::input_fingerprint::InputFingerprint {
            head: Some("abc123".into()),
            labels: Some("l1:x".into()),
            checks: Some("s0:y".into()),
            trusted: Some("v2/t0:z/r0:x".into()),
            base: None,
            ci: CiSeen::default(),
            released_hold: false,
            hold_observation: None,
            sequenced: false,
        },
    }
}

/// The claim sends the kind and fingerprint; a no-progress release the
/// kind lists sends the same pair back, anything else sends none.
#[test]
#[serial]
fn a_claims_inputs_ride_its_no_progress_release_only() {
    for (outcome, reason, sent) in [
        ("ci_wait", Some("ci_pending"), true),
        ("noop", Some("already_judged"), true),
        ("noop", Some("fallback-skip"), true),
        ("verdict", Some("approved"), false),
        ("refused", Some("head_moved"), false),
        ("failed", Some("unclassified"), false),
        ("noop", Some("gate_refused"), false),
        ("noop", None, false),
    ] {
        reset_for_test();
        let dir = tempdir().unwrap();
        let server = granting();
        enable(dir.path(), &server.url(), true);
        // The draw read CI still running, the state a `ci_pending` wait needs.
        let mut inputs = judge_inputs();
        inputs.fingerprint.ci = CiSeen::Pending;
        let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, Some(&inputs), false)
        else {
            panic!("granted");
        };
        let asked = server.requests_to(proto::CLAIM_PATH);
        assert!(asked[0]["fingerprint"].get("ci").is_none(), "the note never travels");
        assert_eq!(asked[0]["kind"], "judge");
        assert_eq!(asked[0]["fingerprint"]["head"], "abc123");
        note_spawned(dir.path(), "step-judge-7-1", grant);
        release("step-judge-7-1", outcome, reason);
        let released = server.wait_for(proto::RELEASE_PATH, 1);
        let r = &released[0];
        if sent {
            assert_eq!(r["kind"], "judge", "{outcome} {reason:?}");
            assert_eq!(
                serde_json::from_value::<crate::step_dispatch::input_fingerprint::InputFingerprint>(
                    r["fingerprint"].clone()
                )
                .unwrap(),
                inputs.fingerprint,
                "{outcome} {reason:?}"
            );
        } else {
            assert!(r.get("kind").is_none(), "{outcome} {reason:?}");
            assert!(r.get("fingerprint").is_none(), "{outcome} {reason:?}");
        }
    }
}

/// #17966: a claim and a work request name this daemon's version, and a
/// Champion stop's gate rides its release beside the outcome word, which on
/// its own says only `noop`: the captain reads a `skipped reason=facts_unread`
/// merge as the worker's doing, holds it for the first rung only and ends
/// that hold for a newer daemon. The release sends no inputs at that gate,
/// so nothing else changes on the wire.
#[test]
#[serial]
fn a_release_carries_its_gate_and_every_request_its_daemon_version() {
    use crate::fleet_dispatch::worker::DAEMON_VERSION;
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = TestServer::start(|path, _| match path {
        proto::CLAIM_PATH => (
            200,
            json!({"server_epoch":"e1","granted":true,"assignment_id":"a-1","ttl_s":1200}),
        ),
        proto::NEXT_PATH => (200, json!({"server_epoch":"e1","assignments":[]})),
        _ => (200, json!({"server_epoch":"e1"})),
    });
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 9, StepRole::ChampionMerge, None, false) else {
        panic!("granted");
    };
    assert_eq!(
        server.requests_to(proto::CLAIM_PATH)[0]["daemon_version"],
        json!(DAEMON_VERSION)
    );
    assert_eq!(
        request_next(dir.path(), 2, &["champion".to_string()]),
        NextOutcome::Answered {
            candidates: vec![],
            epoch_changed: false,
            queue_age_s: None
        }
    );
    assert_eq!(server.requests_to(proto::NEXT_PATH)[0]["daemon_version"], json!(DAEMON_VERSION));

    note_spawned(dir.path(), "step-champion_merge-9-1", grant);
    release_with_gate("step-champion_merge-9-1", "noop", Some("skipped"), Some("facts_unread"));
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    let r = &released[0];
    assert_eq!(r["outcome"], json!("noop"), "the outcome word, as before");
    assert_eq!(r["gate"], json!("facts_unread"));
    assert_eq!(r["daemon_version"], json!(DAEMON_VERSION));
    assert!(r.get("kind").is_none(), "time-only: no inputs at that gate");
    assert!(r.get("fingerprint").is_none());
}

#[test]
#[serial]
fn a_champion_hold_sends_only_the_release_it_evaluated_even_without_ci() {
    for released_hold in [None, Some(false), Some(true)] {
        reset_for_test();
        let dir = tempdir().unwrap();
        let server = granting();
        enable(dir.path(), &server.url(), true);
        let mut inputs = judge_inputs();
        inputs.kind = "champion_merge".into();
        if released_hold == Some(true) {
            inputs.fingerprint.released_hold = true;
            inputs.fingerprint.hold_observation =
                Some(crate::step_dispatch::reeval_ladder::HoldObservation {
                    release: 1,
                    reviews: Some(2),
                    inputs: Some(3),
                    thread: Some(4),
                });
        }
        let Ask::Granted(grant) =
            claim(dir.path(), 7, StepRole::ChampionMerge, released_hold.map(|_| &inputs), false)
        else {
            panic!("expected grant");
        };
        note_spawned(dir.path(), "step-champion-7", grant);
        release("step-champion-7", "noop", Some("held"));
        let release = &server.wait_for(proto::RELEASE_PATH, 1)[0];
        assert_eq!(release["outcome"], super::super::table::CHAMPION_HELD);
        if released_hold == Some(true) {
            let fp = &release["fingerprint"];
            assert_eq!(fp["head"], "abc123");
            assert_eq!(fp["hold_observation"]["release"], 1);
            assert_eq!(fp["hold_observation"]["reviews"], 2);
            // #17697: which release it was rides beside the head; what else
            // the run saw does not.
            assert_eq!(fp["hold_observation"]["thread"], 4);
            let hash_key = crate::step_dispatch::reeval_ladder::INPUTS_KEY;
            assert!(fp["hold_observation"][hash_key].is_null());
            assert!(fp.get("checks").is_none());
        } else {
            assert!(release.get("fingerprint").is_none());
        }
    }
}

/// A claim with no inputs sends neither field: an older captain and a step
/// not compared by input see exactly the pre-#16722 request.
#[test]
#[serial]
fn a_claim_without_inputs_sends_neither_field() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    let asked = server.requests_to(proto::CLAIM_PATH);
    assert!(asked[0].get("kind").is_none() && asked[0].get("fingerprint").is_none());
    note_spawned(dir.path(), "step-judge-7-1", grant);
    release("step-judge-7-1", "noop", Some("already_judged"));
    let released = server.wait_for(proto::RELEASE_PATH, 1);
    assert!(released[0].get("fingerprint").is_none());
}

/// A Doctor's no-fix release sends inputs only with a receipt for its proof
/// at the reviewed head, and only when the claim saw the head's CI green: a
/// proof that explains a failure inherited from the base branch observes
/// nothing a re-run there would change (#16722).
#[test]
#[serial]
fn doctor_only_releases_inputs_after_posting_proof_for_the_reviewed_head() {
    use crate::observability::pick_journal as journal;
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD: &str = "abcd456789abcdef0123456789abcdef01234567";
    for (proof, ci, expected) in [
        (None, CiSeen::Green, false),
        (Some((8, HEAD)), CiSeen::Green, false),
        (Some((7, OLD)), CiSeen::Green, false),
        (Some((7, HEAD)), CiSeen::Green, true),
        (Some((7, HEAD)), CiSeen::Other, false),
        (Some((7, HEAD)), CiSeen::Pending, false),
        (Some((7, HEAD)), CiSeen::Unknown, false),
    ] {
        reset_for_test();
        let dir = tempdir().unwrap();
        let root = dir.path();
        let server = granting();
        enable(root, &server.url(), true);
        let mut inputs = judge_inputs();
        inputs.kind = "doctor".into();
        inputs.fingerprint.head = Some(HEAD.into());
        inputs.fingerprint.trusted = Some("v2/d0/r0:x".into());
        inputs.fingerprint.base = Some("base".into());
        inputs.fingerprint.ci = ci;
        let Ask::Granted(grant) = claim(root, 7, StepRole::Doctor, Some(&inputs), false) else {
            panic!("expected grant");
        };
        let sweep = "step-doctor-7-1";
        note_spawned(root, sweep, grant);
        let mut cmd = std::process::Command::new("doctor");
        journal::attach_step(&mut cmd, root, sweep);
        let path = journal::step_path(root, sweep);
        let posted_body =
            |head| format!("<!-- loom:doctor-no-fix head={head} -->\nThe test passed.");
        if let Some((pr, head)) = proof {
            journal::set_test_journal(Some(path.clone()));
            journal::record_doctor_proof(
                &repo_of(root),
                pr,
                &json!({
                    "id": 45, "updated_at": "2026-12-13T01:02:03Z", "body": posted_body(head),
                    "author_association": "MEMBER", "user": {"login": "maintainer"}
                }),
                root,
            );
            journal::set_test_journal(None);
        }
        release(sweep, "noop", Some("no_fix_needed"));
        let released = server.wait_for(proto::RELEASE_PATH, 1);
        assert_eq!(released[0].get("fingerprint").is_some(), expected, "{proof:?} {ci:?}");
        if expected {
            inputs
                .fingerprint
                .append_doctor_proof(
                    45,
                    "2026-12-13T01:02:03Z",
                    &crate::short_hash::short_sha16(&posted_body(HEAD)),
                )
                .unwrap();
            assert_eq!(released[0]["fingerprint"], json!(inputs.fingerprint));
        }
        journal::adopt(root, path);
        journal::discard();
    }
}

/// A `next` offer carries no inputs, so a step that has them still posts
/// its claim: the captain's `unchanged` refusal stands, its grant is used,
/// and with no answer the offer stands in as before (#12817).
#[test]
#[serial]
fn an_offered_item_with_inputs_still_asks_the_captain() {
    // Refused `unchanged`.
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = refusing("unchanged");
    enable(dir.path(), &server.url(), true);
    let mut c = offered_grant(&server.url(), "n-1", 7, "judge");
    c.grant.repo = repo_of(dir.path());
    offer(&[c]);
    let inputs = judge_inputs();
    assert!(matches!(
        claim(dir.path(), 7, StepRole::Judge, Some(&inputs), false),
        Ask::Refused(RefusalReason::Unchanged, _)
    ));
    assert_eq!(server.requests_to(proto::CLAIM_PATH)[0]["kind"], "judge");
    assert_eq!(decline_offered("x"), 0, "the offer was taken");

    // Granted: the captain's answer, with the inputs kept for the release.
    reset_for_test();
    let server = granting();
    enable(dir.path(), &server.url(), true);
    let mut c = offered_grant(&server.url(), "a-1", 7, "judge");
    c.grant.repo = repo_of(dir.path());
    offer(&[c]);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, Some(&inputs), false) else {
        panic!("granted");
    };
    assert_eq!(grant.assignment_id, "a-1");
    assert_eq!(server.requests_to(proto::CLAIM_PATH).len(), 1);
    note_spawned(dir.path(), "step-judge-7-1", grant);
    release("step-judge-7-1", "noop", Some("already_judged"));
    assert_eq!(server.wait_for(proto::RELEASE_PATH, 1)[0]["kind"], "judge");

    // No answer: the offer stands in.
    reset_for_test();
    let dead = TestServer::start(|_, _| (500, json!({})));
    enable(dir.path(), &dead.url(), true);
    let mut c = offered_grant(&dead.url(), "n-9", 7, "judge");
    c.grant.repo = repo_of(dir.path());
    offer(&[c]);
    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, Some(&inputs), false) else {
        panic!("the offer stands in");
    };
    assert_eq!(grant.assignment_id, "n-9");
}

#[test]
fn release_inputs_follow_the_allowlist() {
    let mut inputs = judge_inputs();
    // A `ci_pending` wait sends inputs only when the claim saw CI running.
    for ci in [CiSeen::Unknown, CiSeen::Green, CiSeen::Other] {
        inputs.fingerprint.ci = ci;
        assert_eq!(release_inputs(Some(&inputs), "ci_wait", Some("ci_pending"), None), None);
        // The other Judge endings do not turn on CI.
        assert!(release_inputs(Some(&inputs), "noop", Some("already_judged"), None).is_some());
    }
    inputs.fingerprint.ci = CiSeen::Pending;
    assert_eq!(
        release_inputs(Some(&inputs), "ci_wait", Some("ci_pending"), None),
        Some(inputs.clone())
    );
    assert_eq!(release_inputs(Some(&inputs), "noop", Some("no_fix_needed"), None), None);
    assert_eq!(release_inputs(None, "noop", Some("already_judged"), None), None);
    let of = |kind: &str| Inputs {
        kind: kind.into(),
        ..inputs.clone()
    };
    // A Doctor's no-fix ending carries its inputs beside green CI; other
    // endings do not, and neither does one beside CI in any other state.
    let mut doctor = of("doctor");
    doctor.fingerprint.base = Some("base".into());
    assert_eq!(release_inputs(Some(&doctor), "noop", Some("no_fix_needed"), None), None);
    doctor.fingerprint.ci = CiSeen::Green;
    assert_eq!(
        release_inputs(Some(&doctor), "noop", Some("no_fix_needed"), None),
        Some(doctor.clone())
    );
    assert_eq!(release_inputs(Some(&doctor), "noop", Some("already_judged"), None), None);
    assert_eq!(release_inputs(Some(&doctor), "failed", Some("no_fix_needed"), None), None);
    // A Judge's reasons are its own: no other kind borrows them.
    assert_eq!(
        release_inputs(Some(&of("champion_merge")), "ci_wait", Some("ci_pending"), None),
        None
    );
}

/// A Champion `requeued` carries its inputs only at a gate whose wait ends on
/// an input the fingerprint reads; a hold re-evaluation that kept the hold
/// carries them, and a first hold, a `skipped` stop or a wait at any other
/// gate does not (#16722).
#[test]
fn release_inputs_follow_the_champion_gate() {
    let champion = |kind: &str| {
        let mut input = judge_inputs();
        input.kind = kind.into();
        input.fingerprint.base = Some("base".into());
        if kind == "champion_hold_reevaluate" {
            input.fingerprint.trusted = Some("v2/t0:z/r0:x/auth".into());
        }
        input
    };
    for kind in ["champion_merge", "champion_hold_reevaluate"] {
        let mut inputs = champion(kind);
        // A sequencing label may come and go after the claim. A CI wait
        // needs the claim to have seen CI running.
        for ci in [CiSeen::Unknown, CiSeen::Green, CiSeen::Pending] {
            inputs.fingerprint.ci = ci;
            assert_eq!(
                release_inputs(Some(&inputs), "ci_wait", Some("requeued"), Some("sequenced_hold")),
                None,
                "{kind} {ci:?}"
            );
            assert_eq!(
                release_inputs(Some(&inputs), "ci_wait", Some("requeued"), Some("ci_pending"))
                    .is_some(),
                ci == CiSeen::Pending,
                "{kind} {ci:?}"
            );
        }
        for gate in [
            "merge_rc5",
            "merge_rc7",
            "facts_unread",
            "mergeable_unknown",
            "guard_refused",
            "unspecified",
        ] {
            assert_eq!(
                release_inputs(Some(&inputs), "ci_wait", Some("requeued"), Some(gate)),
                None,
                "{kind} {gate}"
            );
        }
        assert_eq!(release_inputs(Some(&inputs), "ci_wait", Some("requeued"), None), None);
        assert_eq!(release_inputs(Some(&inputs), "noop", Some("skipped"), Some("merge_rc5")), None);
    }
    let held = champion("champion_hold_reevaluate");
    assert_eq!(release_inputs(Some(&held), "noop", Some("held"), None), Some(held.clone()));
    let release_only = Inputs {
        kind: held.kind.clone(),
        fingerprint: crate::step_dispatch::input_fingerprint::InputFingerprint {
            head: held.fingerprint.head.clone(),
            released_hold: true,
            ..Default::default()
        },
    };
    assert_eq!(release_inputs(Some(&release_only), "noop", Some("held"), None), None);
    let first = champion("champion_merge");
    assert_eq!(release_inputs(Some(&first), "noop", Some("held"), None), None);
    // The environment outcome a broker miss releases as stores nothing.
    assert_eq!(
        release_inputs(Some(&held), "broker_unavailable", Some("broker_unavailable"), None),
        None
    );
}

// ===== the burst (#17558) =====

/// The overlay the captain publishes in these tests: a stronger model mix.
fn strong() -> Value {
    json!({"autonomous": {"modelFallback": {"enabled": true}}})
}

/// Wait up to two seconds for `done` (a detached call's callback).
fn settles(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for the worker");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn in_force(root: &Path) -> Option<crate::fleet_burst::overlay::BurstState> {
    crate::fleet_burst::overlay::current_for(root).map(|state| state.as_ref().clone())
}

/// A captain whose heartbeat answers carry the burst the test sets.
fn bursting() -> (TestServer, std::sync::Arc<std::sync::Mutex<Option<Value>>>) {
    let burst: std::sync::Arc<std::sync::Mutex<Option<Value>>> = Default::default();
    let shared = burst.clone();
    let server = TestServer::start(move |path, _| match path {
        proto::HEARTBEAT_PATH => {
            let mut answer = json!({"server_epoch":"e1","grace":false});
            let burst = shared.lock().unwrap().clone();
            if let Some(burst) = burst {
                answer["burst"] = burst;
            }
            (200, answer)
        }
        _ => (200, json!({"server_epoch":"e1","grace":false,"reason":"held"})),
    });
    (server, burst)
}

/// #17558: an idle worker — no claim for any target — has the captain's
/// burst in force by its next heartbeat, and a manual stop reaches it by the
/// next one.
#[test]
#[serial]
fn a_heartbeat_answer_puts_the_captains_burst_in_force_and_one_without_it_ends_it() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let root = dir.path();
    let _scope = crate::fleet_burst::overlay::TestScope::new(root);
    let (server, burst) = bursting();
    enable(root, &server.url(), true);
    note_capacity(5, &roles_ok(&BTreeSet::new()));

    on_reaper_tick(root, &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 1);
    settles(|| server.requests().len() == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(in_force(root), None, "an older captain's answer, or none running, is no burst");

    *burst.lock().unwrap() = Some(json!({
        "interval": "20261221T090000Z-1",
        "until": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        "overlay": strong()
    }));
    state().last_heartbeat = None;
    on_reaper_tick(root, &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 2);
    settles(|| in_force(root).is_some());
    let heard = in_force(root).unwrap();
    assert_eq!(heard.interval, "20261221T090000Z-1");
    assert_eq!(heard.overlay, strong());
    assert!(
        crate::config_resolver::get_path(
            &crate::config_resolver::resolve_effective_config(root),
            "autonomous.modelFallback.enabled"
        ) == Some(&json!(true)),
        "new work resolves under the overlay"
    );

    // The captain ends it: the next answer carries none, and the worker is
    // back to baseline with no restart.
    *burst.lock().unwrap() = None;
    state().last_heartbeat = None;
    on_reaper_tick(root, &[]);
    server.wait_for(proto::HEARTBEAT_PATH, 3);
    settles(|| in_force(root).is_none());
    assert!(
        crate::config_resolver::get_path(
            &crate::config_resolver::resolve_effective_config(root),
            "autonomous.modelFallback.enabled"
        )
        .is_none(),
        "baseline again"
    );
}

/// A claim's answer carries the burst too; a call that gets no answer sets it
/// aside at once, and the dispatch fallback is unchanged by either.
#[test]
#[serial]
fn a_claim_answer_carries_the_burst_and_a_failed_contact_sets_it_aside() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let root = dir.path();
    let _scope = crate::fleet_burst::overlay::TestScope::new(root);

    let older = granting();
    enable(root, &older.url(), true);
    assert!(matches!(claim(root, 7, StepRole::Judge, None, false), Ask::Granted(_)));
    assert_eq!(in_force(root), None, "a captain from before #17558 carries none");

    let captain = TestServer::start(move |path, _| {
        let mut answer = match path {
            proto::CLAIM_PATH => {
                json!({"server_epoch":"e1","granted":true,"assignment_id":"a-1","ttl_s":1200})
            }
            proto::NEXT_PATH => json!({"server_epoch":"e1","assignments":[]}),
            _ => json!({"server_epoch":"e1"}),
        };
        answer["burst"] = json!({
            "interval": "20261221T090000Z-1",
            "until": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            "overlay": strong()
        });
        (200, answer)
    });
    enable(root, &captain.url(), true);
    let Ask::Granted(grant) = claim(root, 7, StepRole::Judge, None, false) else {
        panic!("granted");
    };
    assert_eq!(in_force(root).as_ref().map(|s| s.overlay.clone()), Some(strong()));
    assert_eq!(
        request_next(root, 2, &["builder".to_string()]),
        NextOutcome::Answered {
            candidates: vec![],
            epoch_changed: false,
            queue_age_s: None
        }
    );
    assert!(in_force(root).is_some(), "a work request's answer confirms it");

    // No answer: baseline at once, whatever the hysteresis makes of it.
    enable(root, &TestServer::dead_url(), true);
    assert_eq!(claim(root, 7, StepRole::Judge, None, false), Ask::FailOpen);
    assert_eq!(in_force(root), None, "a missed response never keeps it active");
    assert_eq!(mode(), Mode::Normal, "the dispatch fallback is not this module's");
    drop(grant);
}

/// A host with fleet dispatch off never hears from the captain, so it never
/// applies a burst.
#[test]
#[serial]
fn with_the_flag_off_no_burst_is_heard() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let root = dir.path();
    let _scope = crate::fleet_burst::overlay::TestScope::new(root);
    let (server, burst) = bursting();
    *burst.lock().unwrap() = Some(json!({
        "interval": "20261221T090000Z-1",
        "until": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        "overlay": strong()
    }));
    enable(root, &server.url(), false);
    assert_eq!(claim(root, 7, StepRole::Judge, None, false), Ask::Off);
    assert_eq!(request_next(root, 2, &[]), NextOutcome::Off);
    note_capacity(5, &roles_ok(&BTreeSet::new()));
    on_reaper_tick(root, &[]);
    std::thread::sleep(Duration::from_millis(100));
    assert!(server.requests().is_empty());
    assert_eq!(in_force(root), None);
}

/// Disabling dispatch in the daemon workspace revokes the overlay even if
/// nothing makes another request. A late answer from a replaced captain also
/// cannot reinstall it or clear a newer captain's burst.
#[test]
#[serial]
fn host_dispatch_changes_revoke_a_confirmed_burst() {
    use crate::config_resolver::resolve_effective_config;
    use crate::fleet_burst::overlay::BurstState;
    reset_for_test();
    let host = tempdir().unwrap();
    let root = host.path();
    set_host_root(root);
    let _scope = overlay::TestScope::new(root);
    let captain = "http://captain";
    let other = "http://replacement";
    let burst = BurstState {
        interval: "i-1".into(),
        until: chrono::Utc::now() + chrono::Duration::hours(1),
        overlay: strong(),
    };
    let enabled = || {
        resolve_effective_config(root).pointer("/autonomous/modelFallback/enabled")
            == Some(&json!(true))
    };

    enable_host_tier(root, captain, true);
    assert!(overlay::apply_answer(root, captain, Some(burst.clone())));
    assert!(enabled());
    assert!(enabled(), "warm cache");
    enable_host_tier(root, captain, false);
    assert!(!enabled(), "a config read alone must restore the baseline");
    enable_host_tier(root, captain, true);
    assert!(!enabled(), "turning dispatch back on needs a fresh confirmation");

    assert!(overlay::apply_answer(root, captain, Some(burst.clone())));
    enable_host_tier(root, other, true);
    assert_eq!(host_endpoint(root).as_deref(), Some(other));
    assert!(!enabled());
    assert!(!overlay::apply_answer(root, captain, Some(burst.clone())));
    assert!(overlay::apply_answer(root, other, Some(burst)));
    assert!(!overlay::contact_failed_at(root, captain));
    assert!(!overlay::apply_answer(root, captain, None));
    assert!(enabled(), "the new captain's confirmation stands");
    reset_for_test();
}

/// #17576: a merge, a review or a fix asks the captain to start without its
/// lease comment, and the grant keeps the captain's deferral for the spawn;
/// a caller that does not ask sends no `defer_lease`, and an offer keeps
/// its own deferral.
#[test]
#[serial]
fn a_deferring_claim_carries_the_captains_deferral_on_its_grant() {
    reset_for_test();
    let server = TestServer::start(|path, body| match path {
        proto::CLAIM_PATH if body["defer_lease"] == json!(true) => (
            200,
            json!({"server_epoch":"e1","granted":true,"assignment_id":"a-1","ttl_s":1200,
                   "lease_deferred":true}),
        ),
        proto::CLAIM_PATH => (
            200,
            json!({"server_epoch":"e1","granted":true,"assignment_id":"a-2","ttl_s":1200}),
        ),
        proto::HEARTBEAT_PATH => (200, json!({"server_epoch":"e1","grace":false})),
        _ => (200, json!({"server_epoch":"e1"})),
    });
    let dir = tempdir().unwrap();
    enable(dir.path(), &server.url(), true);

    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Doctor, None, true) else {
        panic!("granted")
    };
    assert!(grant.lease_deferred());
    assert_eq!(grant.assignment_id, "a-1");
    let sent = server.requests_to(proto::CLAIM_PATH);
    assert_eq!(sent[0]["defer_lease"], json!(true), "{sent:?}");
    assert_eq!(sent[0]["step"], json!("doctor"));

    let Ask::Granted(grant) = claim(dir.path(), 7, StepRole::Judge, None, false) else {
        panic!("granted")
    };
    assert!(!grant.lease_deferred());
    let sent = server.requests_to(proto::CLAIM_PATH);
    assert!(sent[1].get("defer_lease").is_none(), "{sent:?}");

    let resp = proto::NextResponse {
        server_epoch: "e1".into(),
        queue_age_s: None,
        burst: None,
        assignments: vec![proto::Assignment {
            assignment_id: "a-3".into(),
            repo: "acme/w".into(),
            item: 9,
            step: "champion_merge".into(),
            ttl_s: 1200,
            lease_deferred: true,
        }],
    };
    let offered = candidates_for_test(&server.url(), &resp).remove(0);
    assert!(offered.grant.lease_deferred());
}

/// #18047: a reader's `held` read carries the captain's answer back — a
/// row with its host, step and state, an outright free, or a captain still
/// rebuilding — and asks nothing else. It feeds no hysteresis: three reads
/// that fail leave the mode alone.
#[test]
#[serial]
fn a_held_read_carries_the_captains_answer_and_nothing_else() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let row = json!({"server_epoch":"e1","held":true,"host":"worker-a","step":"judge",
                     "assignment_id":"a-1","state":"granted","grace":false});
    let server = TestServer::start(move |_, _| (200, row.clone()));
    enable(dir.path(), &server.url(), true);
    assert_eq!(
        held(dir.path(), 7),
        Some(Held::Row {
            host: Some("worker-a".to_string()),
            step: "judge".to_string(),
            state: HeldState::Granted,
        })
    );
    let sent = &server.requests_to(proto::HELD_PATH)[0];
    assert_eq!(
        (sent["item"].as_u64(), sent["repo"].as_str()),
        (Some(7), Some(repo_of(dir.path()).as_str()))
    );
    assert_eq!(sent["host_id"], crate::host_identity::host_identity());
    assert_eq!(server.requests().len(), 1, "a read asks nothing else");

    // A held row for no host (someone outside fleet mode won the forge).
    let server = TestServer::start(|_, _| {
        (
            200,
            json!({"server_epoch":"e1","held":true,"step":"builder","assignment_id":"a-2",
                   "state":"held","grace":false}),
        )
    });
    enable(dir.path(), &server.url(), true);
    assert_eq!(
        held(dir.path(), 8),
        Some(Held::Row {
            host: None,
            step: "builder".to_string(),
            state: HeldState::Held,
        })
    );
    assert!(!held(dir.path(), 8).unwrap().is_free());

    // An outright free, and a captain still rebuilding: two answers.
    let free =
        TestServer::start(|_, _| (200, json!({"server_epoch":"e1","held":false,"grace":false})));
    enable(dir.path(), &free.url(), true);
    assert_eq!(held(dir.path(), 9), Some(Held::Free));
    assert!(held(dir.path(), 9).unwrap().is_free());
    let rebuilding =
        TestServer::start(|_, _| (200, json!({"server_epoch":"e2","held":false,"grace":true})));
    enable(dir.path(), &rebuilding.url(), true);
    assert_eq!(held(dir.path(), 9), Some(Held::Rebuilding));
    assert!(!held(dir.path(), 9).unwrap().is_free());

    // Not in fleet mode: no call at all.
    let asked = free.requests_to(proto::HELD_PATH).len();
    enable(dir.path(), &free.url(), false);
    assert_eq!(held(dir.path(), 9), None);
    assert_eq!(free.requests_to(proto::HELD_PATH).len(), asked);
}

/// #18047: a captain that cannot say — unreachable, from before the read
/// (`404`), or answering a held row with no step or state — is unknown,
/// never an item nobody holds. The read feeds no hysteresis: failures leave
/// the mode alone, and in fallback nothing is asked.
#[test]
#[serial]
fn a_held_read_the_captain_cannot_answer_is_unknown() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let dead = TestServer::dead_url();
    enable(dir.path(), &dead, true);
    assert_eq!(held(dir.path(), 7), None);
    let older = TestServer::start(|_, _| (404, json!({"server_epoch":"e0","error":"not found"})));
    enable(dir.path(), &older.url(), true);
    assert_eq!(held(dir.path(), 7), None);
    let partial = TestServer::start(|_, _| (200, json!({"server_epoch":"e1","held":true})));
    enable(dir.path(), &partial.url(), true);
    assert_eq!(held(dir.path(), 7), None);
    // Three unknowns, one of them a dead captain: not one counts as a failure.
    assert_eq!(mode(), Mode::Normal);

    // In fallback the heartbeat probes the captain; a reader asks nothing.
    let five = TestServer::start(|_, _| (503, json!({})));
    enable(dir.path(), &five.url(), true);
    for _ in 0..3 {
        assert_eq!(claim(dir.path(), 1, StepRole::Judge, None, false), Ask::FailOpen);
    }
    assert_eq!(mode(), Mode::Fallback);
    assert_eq!(held(dir.path(), 7), None);
    assert_eq!(five.requests_to(proto::HELD_PATH).len(), 0);
}
