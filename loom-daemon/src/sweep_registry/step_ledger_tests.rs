//! #11900: the registry applies the step-outcome ledger's effects. (The
//! windows used to be broadcast to peers over the safehouse claims room; that
//! channel was retired in #13945, so they are this host's own.)

use super::*;
use crate::step_dispatch::outcome_ledger::OutcomeClass;
use crate::sweep_registry::test_support::fixture_registry;
use serial_test::serial;
use std::sync::Arc;
use tempfile::tempdir;

const DAY: u64 = 24 * 3600;

#[derive(Default)]
struct FakeForge {
    body: String,
    writes: usize,
}

impl BodyForge for FakeForge {
    fn body(&mut self, _number: u64) -> Result<String, String> {
        Ok(self.body.clone())
    }
    fn set_body(&mut self, _number: u64, body: &str) -> Result<(), String> {
        self.body = body.to_string();
        self.writes += 1;
        Ok(())
    }
}

/// A forge whose body reads but whose writes fail (#12516): a secondary rate
/// limit on content writes, an oversized body, a permission error.
struct WriteFailingForge {
    body: String,
    attempts: usize,
}

impl BodyForge for WriteFailingForge {
    fn body(&mut self, _number: u64) -> Result<String, String> {
        Ok(self.body.clone())
    }
    fn set_body(&mut self, _number: u64, _body: &str) -> Result<(), String> {
        self.attempts += 1;
        Err("secondary rate limit".into())
    }
}

fn run(item: u32, step: StepRole, class: OutcomeClass, reason: &str, secs: u64) -> StepRun {
    StepRun {
        item,
        step,
        sweep_id: format!("step-{step}-{item}-1"),
        outcome: StepOutcome::new(class, reason),
        ran_for: Duration::from_secs(secs),
        failure_class: None,
        attempt: None,
        inputs: None,
    }
}

fn registry(dir: &std::path::Path) -> SweepRegistry {
    fixture_registry(dir).0
}

#[test]
fn a_noop_cools_locally_per_item_step() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let rec = reg.record_step_outcome(
        &run(9, StepRole::Judge, OutcomeClass::Noop, "no_changes_needed", 600),
        &mut FakeForge::default(),
    );
    assert!(rec.cooling_until.is_some());
    let now = Utc::now();
    assert!(reg.step_cooldowns(now).is_cooling(9, StepRole::Judge, now));
    assert!(!reg.step_cooldowns(now).is_cooling(9, StepRole::Doctor, now));
    let until = reg.step_cooldowns(now).until(9, StepRole::Judge).unwrap();
    let left = (until - now).num_seconds();
    assert!((3590..=3600).contains(&left), "{left}");
}

/// A refusal before spawn leaves the worktree retry intact, including the
/// runtime budget. An ended session on the same pair consumes the retry.
#[test]
#[serial]
fn spawn_refusals_preserve_the_relaunch_and_its_budget() {
    use crate::step_dispatch::{
        rate_limit_retry::SAME_RUNTIME_RELAUNCHES, step_end::record_refusal,
    };
    use crate::sweep_registry::step_spawn::{
        ended::{AttemptEvidence, RateLimitCooldown},
        StepRefusal, StepSpawnRequest,
    };

    let dir = tempdir().unwrap();
    let registry = Arc::new(std::sync::Mutex::new(fixture_registry(dir.path()).0));
    let item = 42;
    let step = StepRole::Judge;
    let mut limited = run(item, step, OutcomeClass::Refused, RATE_LIMITED, 5);
    limited.attempt = Some(AttemptEvidence {
        runtime: Some("claude".to_owned()),
        rate_limit: Some(RateLimitCooldown {
            key: "seat".to_owned(),
            resets_at: Some(0),
        }),
        ..Default::default()
    });
    let record = |run: &StepRun| {
        registry
            .lock()
            .unwrap()
            .record_step_outcome(run, &mut FakeForge::default())
    };
    let refuse = |reason| {
        record_refusal(
            dir.path(),
            &registry,
            &StepSpawnRequest::new(item, step),
            Some(&StepRefusal::new(reason, "contended")),
            false,
        )
    };
    let plan = || registry.lock().unwrap().step_relaunch(item, step);

    record(&limited);
    for _ in 0..SAME_RUNTIME_RELAUNCHES {
        refuse("claimed");
        assert_eq!(
            plan(),
            Some(RelaunchPlan::Pinned {
                runtime: "claude".to_owned()
            })
        );
        record(&limited);
    }
    let wait =
        refuse("spawn_failed").expect("the captain reservation follows the refusal cooldown");
    assert!((590..=600).contains(&wait), "{wait}");
    assert_eq!(
        plan(),
        Some(RelaunchPlan::Fallback {
            excluded: vec!["claude".to_owned()]
        })
    );
    assert!(registry
        .lock()
        .unwrap()
        .step_cooldowns(Utc::now())
        .is_cooling(item, step, Utc::now()));

    let restored = fixture_registry(dir.path()).0;
    assert_eq!(restored.step_relaunch(item, step), plan());
    assert_eq!(
        restored.step_cooldowns(Utc::now()).cause(item, step),
        Some(CooldownCause::Refused)
    );

    let mut cancelled = run(item, step, OutcomeClass::Failed, "cancelled", 0);
    cancelled.attempt = Some(AttemptEvidence::default());
    record(&cancelled);
    assert_eq!(plan(), None, "even a zero-duration session can end the retry");
}

/// #12042: a `ci_pending` no-op waited on CI, not on the item, so it cools
/// for the short refusal window (10 min).
#[test]
fn a_ci_pending_noop_cools_for_the_short_window() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.record_step_outcome(
        &run(9, StepRole::Judge, OutcomeClass::Noop, "ci_pending", 600),
        &mut FakeForge::default(),
    );
    let now = Utc::now();
    let until = reg.step_cooldowns(now).until(9, StepRole::Judge).unwrap();
    let left = (until - now).num_seconds();
    assert!((590..=600).contains(&left), "{left}");
}

/// The refusal cooldown is in the draw's query as soon as the step is
/// recorded, before the next tick.
#[test]
fn a_pool_gate_refusal_is_in_the_query_before_the_next_tick() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.record_step_outcome(
        &run(3, StepRole::Curator, OutcomeClass::Refused, "pool_gate", 5),
        &mut FakeForge::default(),
    );
    let now = Utc::now();
    assert!(reg
        .step_cooldowns(now)
        .is_cooling(3, StepRole::Curator, now));
}

#[test]
#[serial]
fn landed_arms_the_landed_cooldown_and_a_24h_builder_cooldown() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.record_step_outcome(
        &run(12, StepRole::Curator, OutcomeClass::Verdict, "closed", 300),
        &mut FakeForge::default(),
    );
    let now = Utc::now();
    assert!(reg.landed_cooldown_active(12));
    assert!(reg
        .step_cooldowns(now)
        .is_cooling(12, StepRole::Builder, now));
    let until = reg
        .step_cooldowns(now)
        .until(12, StepRole::Builder)
        .unwrap();
    let left = (until - now).num_seconds();
    let day = i64::try_from(DAY).unwrap();
    assert!(left <= day && left > day - 10, "{left}");
}

#[test]
fn a_champion_verdict_clears_the_ladder() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let mut forge = FakeForge {
        body: "Body.".into(),
        ..FakeForge::default()
    };
    reg.record_step_outcome(
        &run(30, StepRole::ChampionMerge, OutcomeClass::Noop, "requeued", 60),
        &mut forge,
    );
    reg.record_step_outcome(
        &run(30, StepRole::ChampionMerge, OutcomeClass::Noop, "held", 60),
        &mut forge,
    );
    assert!(forge.body.contains("loom:reeval"));

    reg.record_step_outcome(
        &run(30, StepRole::ChampionMerge, OutcomeClass::Verdict, "merged", 60),
        &mut forge,
    );
    assert_eq!(forge.body, "Body.", "the ladder is gone");
    let now = Utc::now();
    assert!(!reg
        .step_cooldowns(now)
        .is_cooling(30, StepRole::ChampionMerge, now));
}

/// A push between the hold decision and settlement must not delay the new head.
#[test]
fn settlement_binds_each_mirror_to_its_own_decision() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let mut forge = FakeForge::default();
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let step = StepRole::ChampionMerge;
    let heads = HashMap::from([(7, b.to_owned())]);
    let mut hold = |reg: &mut SweepRegistry, head: &str, moved: bool| {
        let line = format!("CHAMPION-STEP mode=pr item=7 outcome=held head={head}");
        let decision =
            crate::step_dispatch::outcome_ledger::parse_outcome_line(&line, step, 7).unwrap();
        let mut held = run(7, step, OutcomeClass::Noop, "held", 60);
        held.outcome = crate::step_dispatch::outcome_ledger::classify(
            Some(&decision),
            Some(crate::step_dispatch::outcome_ledger::PostState {
                moved,
                ..Default::default()
            }),
        );
        reg.record_step_outcome(&held, &mut forge);
        forge.body.clone()
    };
    let cached_a = hold(&mut reg, a, false);
    let old = reeval_ladder::parse(&cached_a).pop().unwrap();
    assert_eq!(old.head.as_deref(), Some(a));
    assert!(!old.binds_at(Some(b)));
    let now = Utc::now();
    assert!(!reg
        .step_cooldowns_at_heads(now, &heads)
        .is_cooling(7, step, now));

    let current_b = hold(&mut reg, b, true);
    assert_eq!(reeval_ladder::parse(&current_b)[0].head.as_deref(), Some(b));
    // The listing can still carry cached_a. Its lift at B cannot lift B's
    // newer local mirror, even before the listing includes current_b.
    let local = reg.step_cooldowns_at_heads(now, &heads);
    assert_eq!(local.cause(7, step), Some(CooldownCause::ForgeLadder));
    assert!(local.is_cooling(7, step, now));
}

/// The ladder goes on the forge; locally only up to 24 h,
/// even when the rung is two days.
#[test]
fn the_forge_ladder_is_written_and_its_mirror_is_bounded_at_24h() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let mut forge = FakeForge {
        body:
            "Parked.\n\n<!-- loom:reeval step=champion_promote rung=6 next=2026-01-01T00:00:00Z -->"
                .into(),
        ..FakeForge::default()
    };
    reg.record_step_outcome(
        &run(8, StepRole::ChampionPromote, OutcomeClass::Noop, "blocked", 60),
        &mut forge,
    );
    let written = reeval_ladder::parse(&forge.body);
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].rung, 7, "48 h rung (#12513)");
    let now = Utc::now();
    let local = reg
        .step_cooldowns(now)
        .until(8, StepRole::ChampionPromote)
        .unwrap();
    assert!(local <= now + chrono::Duration::hours(24), "{local}");
    assert!(local > now + chrono::Duration::hours(23));
}

#[test]
fn an_issue_step_fast_failure_charges_the_ladder_and_mirrors_its_window() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.record_step_outcome(
        &run(21, StepRole::Builder, OutcomeClass::Failed, "crashed", 30),
        &mut FakeForge::default(),
    );
    let now = Utc::now();
    let ladder = reg
        .dispatch_backoff_until(21, now)
        .expect("the #11854 ladder armed");
    assert_eq!(reg.step_cooldowns(now).until(21, StepRole::Builder), Some(ladder));
}

/// Judge review on #11962: a PR step driven well past the fast-fail park
/// threshold never reaches the issue quarantine. No `gh` call (no label, no
/// park record, no comment), no body write, no quarantine entry, no issue
/// ladder; only the ledger's own window. #11969 widens it to
/// Curator and Champion promotion: the park's release restores `loom:issue`,
/// which would let a curated or revised issue skip promotion.
#[test]
fn a_non_builder_step_past_the_fast_fail_threshold_writes_nothing_to_the_forge() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let gh_log = dir.path().join("gh-calls.log");
    let fake_gh = dir.path().join("fake-gh-recording.sh");
    std::fs::write(
        &fake_gh,
        format!("#!/bin/bash\necho \"$*\" >> '{}'\nexit 0\n", gh_log.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    reg.config.gh_bin = Some(fake_gh);
    let mut forge = FakeForge {
        body: "PR body.".into(),
        ..FakeForge::default()
    };
    let steps = [
        StepRole::Curator,
        StepRole::ChampionPromote,
        StepRole::Judge,
        StepRole::Doctor,
        StepRole::ChampionMerge,
    ];
    for step in steps {
        for _ in 0..6 {
            let rec = reg.record_step_outcome(
                &run(77, step, OutcomeClass::Failed, "crashed", 20),
                &mut forge,
            );
            assert_eq!(rec.effect, Effect::FastFailWindow, "{step}");
        }
    }
    assert!(!gh_log.exists(), "no forge call: {:?}", std::fs::read_to_string(&gh_log));
    assert_eq!(forge.writes, 0, "no body write");
    assert_eq!(forge.body, "PR body.");
    assert!(!reg.is_quarantined(77), "never the issue quarantine");
    assert_eq!(reg.dispatch_backoff_until(77, Utc::now()), None, "never the issue ladder");
    let now = Utc::now();
    for step in steps {
        assert!(reg.step_cooldowns(now).is_cooling(77, step, now), "{step}");
    }
}

#[test]
fn claim_lost_is_counted() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.record_step_outcome(
        &run(5, StepRole::Doctor, OutcomeClass::Refused, "claim_lost", 1),
        &mut FakeForge::default(),
    );
    assert_eq!(reg.step_ledger_counters().claim_lost, 1);
}

/// #11969: a second consecutive lost claim arms the 10-min refusal cooldown,
/// in the draw's query.
#[test]
fn a_second_claim_lost_cools_locally() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let lost = run(5, StepRole::Curator, OutcomeClass::Refused, "claim_lost", 1);
    reg.record_step_outcome(&lost, &mut FakeForge::default());
    let rec = reg.record_step_outcome(&lost, &mut FakeForge::default());
    assert_eq!(rec.effect, Effect::Redraw);
    assert!(rec.cooling_until.is_some());
    let now = Utc::now();
    assert!(reg
        .step_cooldowns(now)
        .is_cooling(5, StepRole::Curator, now));
    assert_eq!(reg.step_ledger_counters().claim_lost, 2);
}

/// #12152: a finished step's terminal bus event carries the ledger's
/// classification and the registry's workspace, on its own topic.
#[test]
fn emit_step_ended_publishes_the_ledger_classification() {
    let dir = tempdir().unwrap();
    let mut registry = registry(dir.path());
    let bus = Arc::new(crate::event_bus::EventBus::new());
    let mut sub = bus.subscribe(["step.item"]);
    registry.set_event_bus(Arc::clone(&bus));
    registry.emit_step_ended(&run(
        42,
        StepRole::ChampionMerge,
        OutcomeClass::Verdict,
        "merged",
        90,
    ));
    let event = sub.try_recv().unwrap();
    assert_eq!(event.topic(), "step.item.42.ended");
    let crate::types::Event::StepEnded {
        item,
        role,
        class,
        reason,
        ran_for_sec,
        repo,
    } = event
    else {
        panic!("expected StepEnded, got {event:?}");
    };
    assert_eq!((item, role), (42, StepRole::ChampionMerge));
    assert_eq!((class.as_str(), reason.as_str(), ran_for_sec), ("verdict", "merged", 90));
    assert_eq!(
        repo.as_deref(),
        Some(
            registry
                .config()
                .workspace_root
                .display()
                .to_string()
                .as_str()
        )
    );
    assert!(sub.try_recv().is_err(), "exactly one event per ended step");
}

/// #12251: the registry mirrors its ledger to the workspace's logs directory
/// and a new registry on the same workspace (a daemon restart or roll)
/// reloads it, so the repeat cap holds across the restart and this host's
/// own windows come back.
#[test]
#[serial]
fn the_repeat_cap_and_windows_survive_a_registry_restart() {
    let dir = tempdir().unwrap();
    {
        let mut reg = registry(dir.path());
        for _ in 0..2 {
            let rec = reg.record_step_outcome(
                &run(31, StepRole::Builder, OutcomeClass::Failed, "crashed", 600),
                &mut FakeForge::default(),
            );
            assert!(!rec.repeat_capped);
        }
        reg.hold_landed_builder(32);
    }
    assert!(dir
        .path()
        .join(".loom/logs")
        .join(STEP_LEDGER_FILE)
        .exists());

    let mut reg = registry(dir.path());
    let now = Utc::now();
    assert!(
        reg.step_cooldowns(now)
            .is_cooling(32, StepRole::Builder, now),
        "the landed Builder hold came back"
    );
    let rec = reg.record_step_outcome(
        &run(31, StepRole::Builder, OutcomeClass::Failed, "crashed", 600),
        &mut FakeForge::default(),
    );
    assert!(rec.repeat_capped, "the third run caps across the restart");
}

/// #12516: a forge write that keeps failing does not loop a held item at the
/// first rung. Each failed write holds the first rung's window, and the runs
/// count toward the repeat cap, so the third held verdict in a row cools the
/// item well past 1 h (#12524: it is the cap, not a climb, that does this).
#[test]
fn a_failing_ladder_write_hits_the_cap_on_the_third_run() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let mut forge = WriteFailingForge {
        body: "Held.".into(),
        attempts: 0,
    };
    let mut windows = Vec::new();
    for _ in 0..3 {
        let rec = reg.record_step_outcome(
            &run(60, StepRole::ChampionMerge, OutcomeClass::Noop, "held", 600),
            &mut forge,
        );
        let now = Utc::now();
        windows.push((rec.repeat_capped, rec.cooling_until.unwrap() - now));
    }
    assert_eq!(forge.attempts, 3);
    assert!(reeval_ladder::parse(&forge.body).is_empty(), "nothing written");
    for (capped, left) in &windows[..2] {
        assert!(!capped);
        assert!(*left <= chrono::Duration::hours(1), "{left}");
        assert!(*left > chrono::Duration::minutes(59), "{left}");
    }
    let (capped, left) = windows[2];
    assert!(capped, "the third failed write counts toward the cap");
    assert!(left > chrono::Duration::hours(23), "{left}");
    assert!(left <= chrono::Duration::hours(24), "{left}");
}

/// #12516: the fallback is the next rung after the stored one, not a flat 1 h.
#[test]
fn a_failing_ladder_write_holds_the_next_rung_after_the_stored_one() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let next = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
    let mut forge = WriteFailingForge {
        body: format!("Held.\n\n<!-- loom:reeval step=champion_merge rung=3 next={next} -->"),
        attempts: 0,
    };
    let rec = reg.record_step_outcome(
        &run(61, StepRole::ChampionMerge, OutcomeClass::Noop, "held", 600),
        &mut forge,
    );
    let left = rec.cooling_until.unwrap() - Utc::now();
    assert!(left > chrono::Duration::minutes(239), "rung 4 = 4 h: {left}");
    assert!(left <= chrono::Duration::hours(4), "{left}");
}

/// #12516: the failed write's window survives a restart (there is no marker
/// to read back), and so do its repeat-cap runs.
#[test]
#[serial]
fn a_failing_ladder_writes_fallback_survives_a_registry_restart() {
    let dir = tempdir().unwrap();
    let mut forge = WriteFailingForge {
        body: "Held.".into(),
        attempts: 0,
    };
    {
        let mut reg = registry(dir.path());
        for _ in 0..2 {
            let rec = reg.record_step_outcome(
                &run(62, StepRole::ChampionMerge, OutcomeClass::Noop, "held", 600),
                &mut forge,
            );
            assert!(!rec.repeat_capped);
        }
    }
    let mut reg = registry(dir.path());
    let now = Utc::now();
    let until = reg
        .step_cooldowns(now)
        .until(62, StepRole::ChampionMerge)
        .expect("the fallback came back");
    assert!(until > now + chrono::Duration::minutes(59), "{until}");
    let rec = reg.record_step_outcome(
        &run(62, StepRole::ChampionMerge, OutcomeClass::Noop, "held", 600),
        &mut forge,
    );
    assert!(rec.repeat_capped, "the third failed write caps across the restart");
}

/// #12251: a Builder refused on a landed issue is held off it for
/// [`LANDED_COOLDOWN`]: Curator's verdict on the item lifts it like any verdict.
#[test]
fn a_landed_builder_hold_is_lifted_by_a_verdict() {
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    reg.hold_landed_builder(40);
    let now = Utc::now();
    assert!(reg
        .step_cooldowns(now)
        .is_cooling(40, StepRole::Builder, now));
    let until = reg
        .step_cooldowns(now)
        .until(40, StepRole::Builder)
        .unwrap();
    let left = u64::try_from((until - now).num_seconds()).unwrap();
    let secs = LANDED_COOLDOWN.as_secs();
    assert!((secs - 10..=secs).contains(&left), "{left}");

    reg.record_step_outcome(
        &run(40, StepRole::Curator, OutcomeClass::Verdict, "kept", 300),
        &mut FakeForge::default(),
    );
    let now = Utc::now();
    assert!(!reg
        .step_cooldowns(now)
        .is_cooling(40, StepRole::Builder, now));
}

/// #12524: one entry this build cannot decode (a cause a newer daemon added)
/// is skipped; every other entry still loads.
#[test]
#[serial]
fn an_unknown_cause_skips_that_entry_and_loads_the_rest() {
    let dir = tempdir().unwrap();
    let logs = dir.path().join(".loom/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let until = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
    let entry = |item: u32, cause: &str| {
        serde_json::json!({
            "item": item, "step": "builder", "runs": [],
            "until": until, "cause": cause,
        })
    };
    let file = serde_json::json!([
        entry(41, "landed"),
        entry(42, "some_future_cause"),
        entry(43, "landed"),
    ]);
    std::fs::write(logs.join(STEP_LEDGER_FILE), file.to_string()).unwrap();

    let reg = registry(dir.path());
    let now = Utc::now();
    let cooling = reg.step_cooldowns(now);
    assert!(cooling.is_cooling(41, StepRole::Builder, now));
    assert!(!cooling.is_cooling(42, StepRole::Builder, now));
    assert!(cooling.is_cooling(43, StepRole::Builder, now));
}

/// #12524: a file that is not a JSON array is still an empty ledger.
#[test]
#[serial]
fn a_non_array_ledger_file_is_an_empty_ledger() {
    let dir = tempdir().unwrap();
    let logs = dir.path().join(".loom/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join(STEP_LEDGER_FILE), "{\"item\": 1}").unwrap();
    let reg = registry(dir.path());
    let now = Utc::now();
    assert!(!reg
        .step_cooldowns(now)
        .is_cooling(1, StepRole::Builder, now));
}

/// #12704: a captain's cooldown refusal arms the pair until the hold ends,
/// extend-only and pruned with the ledger; an absent or zero hold arms nothing.
#[test]
#[serial]
fn a_captain_hold_arms_the_pair_until_it_ends() {
    let dir = tempdir().unwrap();
    let (mut reg, _) = fixture_registry(dir.path());
    let now = Utc::now();
    reg.arm_captain_hold(9, StepRole::Judge, 0, None, None);
    assert!(!reg.step_cooldowns(now).is_cooling(9, StepRole::Judge, now));
    reg.arm_captain_hold(9, StepRole::Judge, 120, None, None);
    let cooling = reg.step_cooldowns(now);
    assert!(cooling.is_cooling(9, StepRole::Judge, now));
    assert!(!cooling.is_cooling(9, StepRole::Doctor, now));
    let later = now + chrono::Duration::seconds(130);
    assert!(!reg
        .step_cooldowns(later)
        .is_cooling(9, StepRole::Judge, later));
}

// ---- #16802: the GLM Builder streak ---------------------------------------

/// A Builder step that ran on `runtime` and ended `class` / `reason`, with
/// the issue inputs `settle` read for it.
fn glm_run(
    item: u32,
    runtime: Option<&str>,
    class: OutcomeClass,
    reason: &str,
    inputs: Option<crate::step_dispatch::glm_escalation::Inputs>,
) -> StepRun {
    let mut run = run(item, StepRole::Builder, class, reason, 5);
    run.attempt =
        runtime.map(|runtime| crate::sweep_registry::step_spawn::ended::AttemptEvidence {
            runtime: Some(runtime.to_owned()),
            ..Default::default()
        });
    run.inputs = inputs;
    run
}

fn same_inputs() -> crate::step_dispatch::glm_escalation::Inputs {
    crate::step_dispatch::glm_escalation::Inputs {
        body: Some("body-a".to_string()),
        pr_head: None,
    }
}

/// A Z.ai quota refusal, then a code failure, on the GLM route: the issue's
/// next Builder draw is pinned to Codex, the pin survives a restart, and the
/// escalated Builder's success resets it.
#[test]
#[serial]
fn two_failed_glm_builder_steps_pin_the_issues_next_draw() {
    use crate::step_dispatch::glm_escalation::Escalation;
    use crate::step_dispatch::outcome_ledger::{PROVIDER_EXHAUSTED, RATE_LIMITED};
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    assert!(!reg.builder_escalation_pending(9));
    reg.record_step_outcome(
        &glm_run(
            9,
            Some("opencode"),
            OutcomeClass::Refused,
            PROVIDER_EXHAUSTED,
            Some(same_inputs()),
        ),
        &mut FakeForge::default(),
    );
    assert!(!reg.builder_escalation_pending(9), "one failure still draws GLM");
    reg.record_step_outcome(
        &glm_run(9, Some("opencode"), OutcomeClass::Failed, "unclassified", Some(same_inputs())),
        &mut FakeForge::default(),
    );
    assert!(reg.builder_escalation_pending(9));
    let escalation = reg.resolve_builder_escalation(9, &same_inputs()).unwrap();
    assert_eq!(
        escalation,
        Escalation {
            from: "opencode".to_string(),
            failures: 2
        }
    );
    // Still pending after the decision: the draw stays pinned until a reset.
    assert!(reg.builder_escalation_pending(9));
    // Another issue is untouched.
    assert!(!reg.builder_escalation_pending(10));

    // The streak is durable: a registry built on the same workspace keeps it.
    let mut restored = registry(dir.path());
    assert!(restored.builder_escalation_pending(9));
    assert_eq!(restored.resolve_builder_escalation(9, &same_inputs()), Some(escalation));

    // The escalated Builder succeeds on Codex: the streak is reset.
    restored.record_step_outcome(
        &glm_run(9, Some("codex"), OutcomeClass::Verdict, "pr_opened", None),
        &mut FakeForge::default(),
    );
    assert!(!restored.builder_escalation_pending(9));
    assert!(restored
        .resolve_builder_escalation(9, &same_inputs())
        .is_none());
    // A rate limit counts like the quota refusal.
    reg.record_step_outcome(
        &glm_run(10, Some("opencode"), OutcomeClass::Refused, RATE_LIMITED, Some(same_inputs())),
        &mut FakeForge::default(),
    );
    reg.record_step_outcome(
        &glm_run(10, Some("opencode"), OutcomeClass::Refused, RATE_LIMITED, Some(same_inputs())),
        &mut FakeForge::default(),
    );
    assert!(reg.builder_escalation_pending(10));
}

/// A spawn-time refusal (no runtime, no inputs), a failure on another route,
/// another role's failure, and a step whose inputs were not read (a Builder
/// whose outcome is not a failure) each add nothing.
#[test]
#[serial]
fn only_a_failed_glm_builder_step_with_its_inputs_counts() {
    use crate::step_dispatch::outcome_ledger::PROVIDER_EXHAUSTED;
    let dir = tempdir().unwrap();
    let mut reg = registry(dir.path());
    let refused = (OutcomeClass::Refused, PROVIDER_EXHAUSTED);
    let mut spawn_refusal = glm_run(9, None, refused.0, refused.1, None);
    spawn_refusal.sweep_id.clear();
    reg.record_step_outcome(&spawn_refusal, &mut FakeForge::default());
    reg.record_step_outcome(
        &glm_run(9, Some("claude"), OutcomeClass::Failed, "unclassified", Some(same_inputs())),
        &mut FakeForge::default(),
    );
    reg.record_step_outcome(
        &glm_run(9, Some("codex"), OutcomeClass::Failed, "unclassified", Some(same_inputs())),
        &mut FakeForge::default(),
    );
    let mut judge =
        glm_run(9, Some("opencode"), OutcomeClass::Failed, "unclassified", Some(same_inputs()));
    judge.step = StepRole::Judge;
    reg.record_step_outcome(&judge, &mut FakeForge::default());
    // A run with a runtime but no inputs read is not a counted failure:
    // `settle` reads them for every failure it records.
    reg.record_step_outcome(
        &glm_run(9, Some("opencode"), OutcomeClass::Failed, "unclassified", None),
        &mut FakeForge::default(),
    );
    // A no-op on the GLM route, inputs read or not.
    reg.record_step_outcome(
        &glm_run(
            9,
            Some("opencode"),
            OutcomeClass::Noop,
            "no_changes_needed",
            Some(same_inputs()),
        ),
        &mut FakeForge::default(),
    );
    assert!(reg
        .step_ledger_counters()
        .by_class
        .contains_key(&OutcomeClass::Failed));
    assert!(!reg.builder_escalation_pending(9));
    assert!(reg.resolve_builder_escalation(9, &same_inputs()).is_none());
}

/// An escalated draw refused for want of a Codex seat cools the pair for the
/// refusal cooldown like a pool gate: a fixed ten minutes, never the doubling
/// admission streak, and not a run for the repeat cap.
#[test]
#[serial]
fn a_refused_escalated_draw_waits_a_fixed_cooldown() {
    use crate::step_dispatch::glm_escalation::WAIT_REASON;
    use crate::step_dispatch::step_end::{ledger_reason, record_refusal};
    use crate::step_dispatch::tick::disposition_of;
    use crate::sweep_registry::step_spawn::{StepRefusal, StepSpawnRequest};
    use crate::types::QueueDisposition;

    assert_eq!(ledger_reason(WAIT_REASON), Some("pool_gate"));
    assert_eq!(
        disposition_of(WAIT_REASON),
        QueueDisposition::DeferredCapacity,
        "a wait for Codex headroom, not a dispatch error"
    );
    assert!(
        crate::fleet_dispatch::proto::REFUSE_REASONS.contains(&WAIT_REASON),
        "the captain counts the refusal by name"
    );

    let dir = tempdir().unwrap();
    let (reg, _) = fixture_registry(dir.path());
    let registry = Arc::new(std::sync::Mutex::new(reg));
    let request = StepSpawnRequest::new(9, StepRole::Builder);
    let refusal = StepRefusal::new(WAIT_REASON, "codex -> unavailable(0/0 spawnable)");
    let minutes = |left: i64| (590..=600).contains(&left);
    for round in 0..3 {
        record_refusal(dir.path(), &registry, &request, Some(&refusal), false);
        let now = Utc::now();
        let until = registry
            .lock()
            .unwrap()
            .step_cooldowns(now)
            .until(9, StepRole::Builder)
            .unwrap();
        let left = (until - now).num_seconds();
        assert!(minutes(left), "round {round}: {left}s, the fixed window never doubles");
    }
    let counters = registry.lock().unwrap().step_ledger_counters().clone();
    assert!(*counters.by_class.get(&OutcomeClass::Refused).unwrap() >= 3);
    assert_eq!(counters.repeat_capped, 0, "a refusal is not a run");
}

#[test]
fn champion_held_settlement_records_forge_ladder_at_evaluated_head_and_preserves_probe_failure() {
    use crate::observability::pick_journal::Journal;
    use crate::observability::step_verdict::{
        self, refusals::RefusalStore, Context, Source, StagedStep,
    };
    use crate::step_dispatch::{outcome_ledger, step_end};
    use crate::sweep_registry::step_spawn::ended::{AttemptEvidence, EndedStep};

    const ITEM: u32 = 17;
    const SWEEP_ID: &str = "step-champion_merge-17-1797148285";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEXT_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let formats = [
        (
            "codex-backtick",
            "codex",
            format!(
                "codex\nPR #{ITEM} remains held for human merge.\n\n\
                 `CHAMPION-STEP mode=pr item={ITEM} outcome=held head={HEAD}`\n\
                 tokens used\n53,715\n"
            ),
        ),
        (
            "codex-json-tab-separated",
            "codex",
            format!(
                "{{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_1\",\"type\":\"agent_message\",\"text\":\"PR #{ITEM} remains held for human merge.\\n\\nCHAMPION-STEP\\tmode=pr\\titem={ITEM}\\toutcome=held\\thead={HEAD}\"}}}}\n"
            ),
        ),
        (
            "opencode-json",
            "opencode",
            serde_json::json!({
                "type": "text", "sessionID": "ses_champion",
                "part": {"type": "text", "text": format!("CHAMPION-STEP mode=pr item={ITEM} outcome=held head={HEAD}")}
            }).to_string(),
        ),
        (
            "antigravity-json",
            "agy",
            serde_json::json!({
                "event": "result",
                "result": {"status": "SUCCESS", "response": format!("CHAMPION-STEP mode=pr item={ITEM} outcome=held head={HEAD}")}
            }).to_string(),
        ),
    ];

    for (fmt_name, runtime, output) in formats {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("step-champion_merge-17.log");
        let log_body = format!(
            "==== loom-daemon dispatch: 2026-12-13T07:00:00Z sweep_id={SWEEP_ID} item={ITEM} step=champion_merge ====\n\
             # LOOM_RUNTIME_RESOLVED runtime={runtime}\n\
             # LOOM_CLI_START runtime={runtime}\n\
             {output}\n"
        );
        std::fs::write(&log_path, log_body).unwrap();

        let ended = EndedStep {
            sweep_id: SWEEP_ID.into(),
            item: ITEM,
            role: StepRole::ChampionMerge,
            log_path: log_path.clone(),
            ran_for: Duration::from_secs(30),
            timed_out: false,
            provider_refusal: None,
            launch_rejection: None,
            sandbox_unavailable: false,
            attempt: AttemptEvidence::default(),
        };

        let parsed = step_end::outcome_line(&ended).expect(fmt_name);
        assert_eq!(parsed.class, OutcomeClass::Noop, "{fmt_name}");
        assert_eq!(parsed.reason, "held", "{fmt_name}");
        assert_eq!(parsed.evaluated_head.as_deref(), Some(HEAD), "{fmt_name}");

        let unchanged = step_end::post_state(
            StepRole::ChampionMerge,
            &["loom:pr".to_string(), "loom:blocked".to_string()],
            false,
        );
        assert!(!unchanged.moved && !unchanged.closed && !unchanged.claim_held);

        let settled = step_end::run_of(&ended, Some(&parsed), Some(unchanged));
        assert_eq!(settled.outcome.class, OutcomeClass::Noop, "{fmt_name}");
        assert_eq!(settled.outcome.reason, "held", "{fmt_name}");
        assert_eq!(settled.outcome.evaluated_head.as_deref(), Some(HEAD), "{fmt_name}");

        let mut reg = registry(dir.path());
        let mut forge = FakeForge::default();
        let rec = reg.record_step_outcome(&settled, &mut forge);
        assert_eq!(rec.effect, Effect::ForgeLadder, "{fmt_name}");
        assert_eq!(forge.writes, 1, "{fmt_name}");
        let rungs = reeval_ladder::parse(&forge.body);
        assert_eq!(rungs.len(), 1, "{fmt_name}");
        assert_eq!(rungs[0].rung, 0, "{fmt_name}");
        assert_eq!(rungs[0].step, StepRole::ChampionMerge, "{fmt_name}");
        assert_eq!(rungs[0].head.as_deref(), Some(HEAD), "{fmt_name}");

        let now = Utc::now();
        let at_head = reg.step_cooldowns_at_heads(now, &HashMap::from([(ITEM, HEAD.to_string())]));
        assert_eq!(at_head.cause(ITEM, StepRole::ChampionMerge), Some(CooldownCause::ForgeLadder));
        assert!(at_head.is_cooling(ITEM, StepRole::ChampionMerge, now));
        let at_next =
            reg.step_cooldowns_at_heads(now, &HashMap::from([(ITEM, NEXT_HEAD.to_string())]));
        assert!(!at_next.is_cooling(ITEM, StepRole::ChampionMerge, now));

        let staged = StagedStep {
            sweep_id: SWEEP_ID.into(),
            step: StepRole::ChampionMerge,
            item: ITEM,
            end: crate::sweep_registry::step_spawn::capture::StepEnd::Exited(Some(0)),
            log: log_path.clone(),
            hold_auth_before: None,
        };
        let ctx = Context {
            role: "champion",
            repo: "acme/app",
            host: "host-a",
            now,
        };
        let source = Source::Step(staged.read());
        let missing_journal =
            step_verdict::records_for(&ctx, &source, None, &mut RefusalStore::default()).remove(0);
        assert_eq!(missing_journal.verdict, "noop", "{fmt_name}");
        assert_eq!(missing_journal.reason.as_deref(), Some("held"), "{fmt_name}");
        assert_eq!(missing_journal.detail, None, "{fmt_name}");
        assert_eq!(missing_journal.step.ledger_class.as_deref(), Some("failed"), "{fmt_name}");
        assert_eq!(
            missing_journal.step.ledger_reason.as_deref(),
            Some(outcome_ledger::PROBE_FAILED),
            "{fmt_name}"
        );
        let readable_unchanged = Journal {
            entries: Vec::new(),
            front_expected: true,
            read: true,
        };
        let with_journal = step_verdict::records_for(
            &ctx,
            &source,
            Some(&readable_unchanged),
            &mut RefusalStore::default(),
        )
        .remove(0);
        assert_eq!(with_journal.step.ledger_class.as_deref(), Some("noop"), "{fmt_name}");
        assert_eq!(with_journal.step.ledger_reason.as_deref(), Some("held"), "{fmt_name}");

        let probe_failed_fast = step_end::run_of(&ended, Some(&parsed), None);
        assert_eq!(probe_failed_fast.outcome.class, OutcomeClass::Failed, "{fmt_name}");
        assert_eq!(probe_failed_fast.outcome.reason, outcome_ledger::PROBE_FAILED, "{fmt_name}");
        let mut fast_reg = registry(dir.path());
        let mut fast_forge = FakeForge::default();
        let fast_rec = fast_reg.record_step_outcome(&probe_failed_fast, &mut fast_forge);
        assert_eq!(fast_rec.effect, Effect::FastFailWindow, "{fmt_name}");
        assert_eq!(fast_forge.writes, 0, "{fmt_name}");
        assert_eq!(
            fast_reg
                .step_cooldowns(now)
                .cause(ITEM, StepRole::ChampionMerge),
            Some(CooldownCause::FastFail),
            "{fmt_name}"
        );

        let slow_ended = EndedStep {
            ran_for: Duration::from_secs(600),
            ..ended
        };
        let probe_failed_slow = step_end::run_of(&slow_ended, Some(&parsed), None);
        assert_eq!(probe_failed_slow.outcome.class, OutcomeClass::Failed, "{fmt_name}");
        assert_eq!(probe_failed_slow.outcome.reason, outcome_ledger::PROBE_FAILED, "{fmt_name}");
        let mut slow_reg = registry(dir.path());
        let mut slow_forge = FakeForge::default();
        let slow_rec = slow_reg.record_step_outcome(&probe_failed_slow, &mut slow_forge);
        assert_eq!(slow_rec.effect, Effect::Failed, "{fmt_name}");
        assert_eq!(slow_forge.writes, 0, "{fmt_name}");
    }
}
