//! The driver's per-workspace shaping, through the same functions its tick
//! loop calls.

use super::*;
use crate::fleet_dispatch::proto::{HeartbeatRequest, NextRequest};
use crate::step_dispatch::item_draw::Exclusion;
use crate::step_dispatch::tick::tests::{forge, workspace};
use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;
use crate::work_finder::step_item::{PassReason, Step};

fn fresh() -> ListingState {
    ListingState {
        pulls_complete: true,
        stale_listing: false,
        fixes_only: false,
    }
}

fn builders(w: &crate::step_dispatch::item_draw::Weighing) -> usize {
    w.pool.iter().filter(|c| c.step == Step::Builder).count()
}

/// A Builder claim is a blind label flip: a last-good listing, or a failed
/// open-PR listing, draws no Builder step; a fresh listing does (#11909).
#[test]
fn a_stale_or_pr_blind_listing_draws_no_builder_step() {
    let mut fresh_pool = workspace(0, "acme/one", &forge()).weighing;
    assert_eq!(shape_pool(&mut fresh_pool, &DrawClaims::default(), fresh()), 0);
    assert_eq!(builders(&fresh_pool), 1, "#3 is a Builder step");

    for listing in [
        ListingState {
            stale_listing: true,
            ..fresh()
        },
        ListingState {
            pulls_complete: false,
            ..fresh()
        },
    ] {
        let mut w = workspace(0, "acme/one", &forge()).weighing;
        let others = w.pool.len() - builders(&w);
        assert_eq!(shape_pool(&mut w, &DrawClaims::default(), listing), 1, "{listing:?}");
        assert_eq!(builders(&w), 0, "{listing:?}");
        assert_eq!(w.pool.len(), others, "only the Builder step leaves: {listing:?}");
        assert_eq!(w.excluded[&Exclusion::Pass(PassReason::SharedPr)], 1);
    }
}

/// The actionable gauge is the shaped pool's size for a listed repo, and no
/// point at all for one the tick did not list (absent, never a 0).
#[test]
fn an_unlisted_repo_has_no_actionable_point() {
    let mut w = workspace(0, "acme/one", &forge()).weighing;
    let _ = shape_pool(&mut w, &DrawClaims::default(), fresh());
    let point = actionable_point("acme/one", Some(&w)).unwrap();
    assert_eq!(point.name, MetricName::StepActionable);
    let json = serde_json::to_value(&point).unwrap().to_string();
    assert!(json.contains("acme/one"), "{json}");
    assert!(actionable_point("acme/held", None).is_none());
    // A listed repo with nothing drawable is a measured 0, not absent.
    let mut empty = w.clone();
    empty.pool.clear();
    assert!(actionable_point("acme/one", Some(&empty)).is_some());
}

/// #12025: the step path's listing failures reach `loom.dispatch.error_kind`.
/// A failed item listing is a listing failure of its kind; a last-good item
/// listing is an incomplete one; held Builder steps are one `forge_listing`
/// error per repo; a fresh, whole tick records nothing.
#[test]
fn listing_failures_and_held_builders_name_their_error_kind() {
    let mut report = TickReport::default();
    note_listing(&mut report, 0, None, Some(fresh()), 0);
    assert_eq!((report.errors, report.error_kind()), (0, None));
    assert!(report.listing_not_whole().is_empty());

    let down = anyhow::anyhow!("gh: HTTP 502 Bad Gateway");
    note_listing(&mut report, 0, Some(&down), None, 0);
    let stale = ListingState {
        stale_listing: true,
        ..fresh()
    };
    note_listing(&mut report, 1, None, Some(stale), 1);
    let blind = ListingState {
        pulls_complete: false,
        ..fresh()
    };
    note_listing(&mut report, 2, None, Some(blind), 2);
    assert_eq!(report.errors, 3, "one per failed listing, one per repo holding Builders");
    assert_eq!(report.error_kind(), Some("forge_listing"));
    assert_eq!(report.listing_failed, vec![0]);
    assert_eq!(report.listing_incomplete, vec![1]);

    let mut limited = TickReport::default();
    let wall = anyhow::anyhow!("gh: API rate limit exceeded (HTTP 403)");
    note_listing(&mut limited, 0, Some(&wall), None, 0);
    assert_eq!(limited.error_kind(), Some("rate_limited"));
}

/// A red repo held for its fixes keeps every step that adds no code to `main`
/// for a non-fix item, and drops Builder and `ChampionMerge` unless the item
/// is a red-main fix (#12046).
#[test]
fn a_fixes_only_listing_keeps_the_steps_that_add_no_code() {
    let held = ListingState {
        fixes_only: true,
        ..fresh()
    };
    let steps = |w: &crate::step_dispatch::item_draw::Weighing| -> Vec<Step> {
        w.pool.iter().map(|c| c.step).collect()
    };

    let mut open = workspace(0, "acme/one", &forge()).weighing;
    let before = steps(&open);
    for step in [
        Step::Builder,
        Step::ChampionMerge,
        Step::Judge,
        Step::Doctor,
    ] {
        assert!(before.contains(&step), "fixture lacks {step:?}");
    }
    let _ = shape_pool(&mut open, &DrawClaims::default(), fresh());
    assert_eq!(steps(&open), before, "fixes_only: false is unchanged");

    let mut w = workspace(0, "acme/one", &forge()).weighing;
    let _ = shape_pool(&mut w, &DrawClaims::default(), held);
    let kept = steps(&w);
    assert!(!kept.contains(&Step::Builder) && !kept.contains(&Step::ChampionMerge));
    let expected: Vec<Step> = before
        .iter()
        .copied()
        .filter(|s| !matches!(s, Step::Builder | Step::ChampionMerge))
        .collect();
    assert_eq!(kept, expected, "every other step stays");

    let mut fix = workspace(0, "acme/one", &forge()).weighing;
    for c in &mut fix.pool {
        c.item.lane = Lane::RedMain;
    }
    let _ = shape_pool(&mut fix, &DrawClaims::default(), held);
    assert_eq!(steps(&fix), before, "red-main fixes keep every step");
}

#[test]
fn the_final_champion_gate_is_reported_once_per_transition() {
    use super::super::gather::Gathered;
    use super::super::item_draw::ExcludedItem;
    use super::super::outcome_ledger::{CooldownCause, OutcomeLedger};
    use super::super::reeval_ladder::Reeval;
    use crate::step_role::StepRole;
    use crate::work_finder::step_item::Verdict;

    let mut driver = StepDriver::default();
    let repo = "acme/one";
    let now = Utc::now();
    let until = now + chrono::Duration::minutes(10);
    let step = StepRole::ChampionMerge;
    let gathered = Gathered {
        heads: HashMap::from([(60, "bbbbbbb".into())]),
        reevals: HashMap::from([(
            60,
            Reeval {
                step,
                rung: 4,
                next: until,
                observation: None,
                head: Some("aaaaaaa".into()),
            },
        )]),
        ..Gathered::default()
    };
    let mut ledger = OutcomeLedger::default();
    ledger.arm(60, step, until, CooldownCause::CaptainHold, now);
    let windows = ledger.snapshot(now);
    let pool = workspace(0, repo, &forge()).weighing;
    let mut excluded = pool.clone();
    let pos = excluded
        .pool
        .iter()
        .position(|c| c.item.pr == Some(60))
        .unwrap();
    let champion = excluded.pool.remove(pos).item;
    use crate::types::QueueDisposition;
    let mut tick = |w: &super::super::item_draw::Weighing,
                    draw: Option<(QueueDisposition, Option<&str>)>| {
        let mut messages = Vec::new();
        let mut gates = ChampionGates::from_weighing(now, &gathered, w);
        if let Some((disposition, detail)) = draw {
            gates.finish_draw(60, disposition, detail);
        }
        driver.note_champion_gate(repo, gates, |pr, line| {
            if pr == 60 {
                messages.push(line.to_owned());
            }
        });
        messages
    };
    for reason in [
        Exclusion::Pass(PassReason::QueueMembershipUnknown),
        Exclusion::CoolingDown,
    ] {
        let mut item = champion.clone();
        if let Exclusion::Pass(r) = reason {
            item.verdict = Verdict::Pass(r);
        }
        excluded.excluded_items.push(ExcludedItem {
            item,
            exclusion: reason,
            gate: windows
                .gate(60, step)
                .filter(|_| reason == Exclusion::CoolingDown),
        });
        let lines = tick(&excluded, None);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("not drawn at head bbbbbbb"));
        assert!(lines[0].contains(if reason == Exclusion::CoolingDown {
            "captain_hold"
        } else {
            "queue_membership_unknown"
        }));
        assert!(tick(&excluded, None).is_empty());
        excluded.excluded_items.pop();
    }
    let deferred = Some((QueueDisposition::DeferredCapacity, Some("writer_rate_limited")));
    assert!(tick(&pool, deferred)[0].contains("deferred at head bbbbbbb: writer_rate_limited"));
    assert!(tick(&pool, deferred).is_empty());
    let ran = Some((QueueDisposition::Dispatched, None));
    assert!(tick(&pool, ran)[0].contains("dispatched at head bbbbbbb"));
    assert!(tick(&pool, ran).is_empty());
    let mut red = pool;
    shape_pool(
        &mut red,
        &DrawClaims::default(),
        ListingState {
            fixes_only: true,
            ..fresh()
        },
    );
    assert!(tick(&red, None)[0].contains("red_main_only"));
    assert!(tick(&red, None).is_empty());
}

/// #17408: the `(#16798)` line and the item's `eta.dispatch_state` row of one
/// tick name the same gate and the same end, whichever gate it is.
#[test]
fn the_gate_line_and_the_row_name_the_same_gate() {
    use super::super::gather::Gathered;
    use super::super::item_draw::DrawInput;
    use super::super::outcome_ledger::{CooldownCause, OutcomeLedger};
    use super::super::reeval_ladder::Reeval;
    use crate::step_role::StepRole;

    let now: chrono::DateTime<Utc> = "2026-12-23T07:00:00Z".parse().unwrap();
    let step = StepRole::ChampionMerge;
    let at = |mins: i64| now + chrono::Duration::minutes(mins);
    let rung = Reeval {
        step,
        rung: 2,
        next: at(50),
        observation: None,
        head: Some("aaaaaaa".into()),
    };
    let mut item = workspace(0, "acme/one", &forge())
        .weighing
        .pool
        .into_iter()
        .find(|c| c.item.pr == Some(60))
        .unwrap()
        .item;
    item.inputs = None;
    let captain = |l: &mut OutcomeLedger| {
        l.arm_captain(60, step, at(90), None, Some(Step::ChampionHoldReevaluate), now);
    };
    let fast_fail = |l: &mut OutcomeLedger| {
        l.arm(60, step, at(120), CooldownCause::FastFail, now);
    };
    let uncaused = |l: &mut OutcomeLedger| {
        let file = serde_json::json!([{"item": 60, "step": step, "until": at(70)}]);
        l.restore(serde_json::from_value(file).unwrap(), now);
    };
    let mirror = |l: &mut OutcomeLedger| l.mirror_ladder(60, &rung, now);
    let shorter = |l: &mut OutcomeLedger| {
        l.arm_captain(60, step, at(40), None, Some(Step::ChampionMerge), now);
        l.arm(60, step, at(30), CooldownCause::FastFail, now);
    };
    type Arm<'a> = &'a dyn Fn(&mut OutcomeLedger);
    /// What is armed, then the gate's source, arming step, end and log name.
    type Case<'a> = (&'a [Arm<'a>], &'a str, Option<&'a str>, i64, &'a str);
    // The rung is in the body every time; the last window to end wins.
    let cases: [Case; 6] = [
        (&[], "forge_ladder", None, 50, "re-evaluation ladder rung 2"),
        // The rung ties with this host's mirror of it: still the ladder.
        (&[&mirror], "forge_ladder", None, 50, "re-evaluation ladder rung 2"),
        // It outlasts a captain hold and a fast-fail window on this host.
        (&[&shorter], "forge_ladder", None, 50, "re-evaluation ladder rung 2"),
        (&[&mirror, &uncaused], "unknown", None, 70, "unknown cooldown"),
        (
            &[&mirror, &uncaused, &captain],
            "captain_hold",
            Some("champion_hold_reevaluate"),
            90,
            "captain_hold cooldown",
        ),
        (&[&mirror, &captain, &fast_fail], "fast_fail", None, 120, "fast_fail cooldown"),
    ];
    for (arms, source, arming_step, until, named) in cases {
        let mut ledger = OutcomeLedger::default();
        for arm in arms {
            arm(&mut ledger);
        }
        let gathered = Gathered {
            heads: HashMap::from([(60, "aaaaaaa".into())]),
            reevals: HashMap::from([(60, rung.clone())]),
            inputs: vec![DrawInput {
                item: item.clone(),
                labels: Vec::new(),
                host_constraint: Default::default(),
                created_at: None,
                recheck_until: None,
                surface: None,
                stage_entry: None,
            }],
            ..Gathered::default()
        };
        let mut ws = workspace(0, "acme/one", &[]);
        ws.weighing = weigh(
            &gathered.inputs,
            &WeighContext {
                now,
                build_backoff_engaged: false,
                pool_exhausted_roles: BTreeSet::new(),
                parked_roles: BTreeSet::new(),
                host_id: "host-a".into(),
                workspace_idx: 0,
                cooldowns: gathered.cooldowns(&ledger, now),
            },
            &ItemWeights::default(),
        );
        let gates = ChampionGates::from_weighing(now, &gathered, &ws.weighing);
        let reevals = HashMap::from([(0, gathered.reevals.clone())]);
        let rows = super::super::state_rows::state_rows(&[ws], &reevals, &PoolKnobs::default());
        let row = &rows[0];
        assert_eq!(row.exclusion.as_deref(), Some("cooling_down"));
        assert_eq!(
            (row.gate_source.as_deref(), row.gate_arming_step.as_deref(), row.gate_until),
            (Some(source), arming_step, Some(at(until)))
        );
        let end = at(until).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert_eq!(
            gates.messages[&60],
            format!("champion_merge not drawn at head aaaaaaa: {named} holds until {end} (#16798)")
        );
    }
}

/// #17408: the captain's answer reaches the ledger through the tick's own
/// spawn, and the hold and the step that armed it are still there after the
/// daemon restarts.
#[test]
#[serial_test::serial]
fn a_captains_refusal_leaves_its_hold_and_arming_step_for_the_next_draw() {
    use super::super::outcome_ledger::CooldownCause;
    use crate::fleet_dispatch::{test_server::TestServer, worker};
    use crate::step_role::StepRole;

    struct ResetWorker;
    impl Drop for ResetWorker {
        fn drop(&mut self) {
            worker::reset_for_test();
        }
    }
    worker::reset_for_test();
    let _reset = ResetWorker;
    let _overrides = crate::env_test_support::EnvGuard::clear(&["LOOM_REPO", "LOOM_GH_BIN"]);
    for (kind, arming_step) in [
        (Some("champion_hold_reevaluate"), Some(Step::ChampionHoldReevaluate)),
        // An older captain, or a hold that recorded none.
        (None, None),
    ] {
        let captain = TestServer::start(move |_, _| {
            let mut answer = serde_json::json!({
                "server_epoch": "fixture", "granted": false,
                "reason": "cooldown", "retry_after_s": 3600,
            });
            if let Some(kind) = kind {
                answer["hold_kind"] = kind.into();
            }
            (200, answer)
        });
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        crate::sweep_registry::test_support::write_config(
            &root,
            &serde_json::json!({"fleetDispatch": {"enabled": true, "url": captain.url()}})
                .to_string(),
        );
        let registry = Arc::new(Mutex::new(fixture_capacity_registry(&root, "acme/one")));
        let spawns = SpawnContext {
            listed: HashMap::new(),
            registries: vec![Arc::clone(&registry)],
            roots: vec![root.clone()],
            budget: Arc::new(crate::host_budget::HostBudget::fallback()),
            recheck: None,
            writer_holds_before_draw: HashMap::new(),
            retried_roles: HashMap::new(),
        };
        let request = StepSpawnRequest::new(60, StepRole::ChampionMerge);
        let (SpawnResult::Refused(reason), _) = spawns.spawn_one(0, &request, false) else {
            panic!("the captain refused the claim");
        };
        assert_eq!(reason, tick::REFUSAL_CAPTAIN_COOLDOWN);
        let restarted = fixture_capacity_registry(&root, "acme/one");
        let now = Utc::now();
        let live = lock(&registry).step_cooldowns(now);
        for windows in [live, restarted.step_cooldowns(now)] {
            let gate = windows.gate(60, StepRole::ChampionMerge).unwrap();
            assert_eq!((gate.source, gate.arming_step), (CooldownCause::CaptainHold, arming_step));
        }
    }
}

/// #13367: a direct-mode repo keeps its configured merge limit, whatever its
/// eligible debt; only queue mode applies the demand rule.
#[test]
fn a_direct_mode_repo_keeps_the_configured_merge_limit() {
    for eligible in [0, 1, 11, 60] {
        assert_eq!(effective_merge_limit(false, 1, eligible), 1, "{eligible}");
        assert_eq!(effective_merge_limit(false, 3, eligible), 3, "{eligible}");
    }
    assert_eq!(effective_merge_limit(true, 1, 60), DEFAULT_QUEUE_BUILD_CAP);
}

/// #13367: a queue-mode repo's merge limit ramps with its eligible debt
/// (`MERGE_LIMIT_K` 10), is bounded by the queue's build cap, and never
/// drops below the configured floor.
#[test]
fn the_queue_merge_limit_follows_the_eligible_debt() {
    assert_eq!(demand_merge_limit(1, 0), 1);
    assert_eq!(demand_merge_limit(1, 1), 1);
    assert_eq!(demand_merge_limit(1, 10), 1);
    assert_eq!(demand_merge_limit(1, 11), 2);
    assert_eq!(demand_merge_limit(1, 21), 3, "the ramp: one more per 10 eligible");
    assert_eq!(demand_merge_limit(1, 41), 5, "the cap");
    assert_eq!(demand_merge_limit(1, 60), DEFAULT_QUEUE_BUILD_CAP);
    assert_eq!(demand_merge_limit(3, 1), 3, "the configured floor holds");
    assert_eq!(demand_merge_limit(8, 60), 8, "an explicit value above the cap is kept");
    assert_eq!(demand_merge_limit(0, 5), 1, "a zero floor is one");
}

#[derive(Default)]
struct FleetCapacityCase {
    exhausted: [bool; 2],
    halted: [bool; 2],
    /// Each held workspace's cause, parallel to `halted` (#17721).
    causes: [Option<HaltCause>; 2],
    lanes: [RedMainLane; 2],
    truncate: bool,
    offer_exhausted: bool,
    /// The captain offers repo 0's merge to a healthy workspace.
    offered: bool,
}

fn fixture_capacity_registry(root: &std::path::Path, repo: &str) -> SweepRegistry {
    use std::os::unix::fs::PermissionsExt;

    let gh = root.join("fixture-gh");
    let row = serde_json::json!([{
        "number": 7,
        "state": "open",
        "title": "Approved fixture",
        "body": "",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "labels": [{"name": "loom:pr"}],
        "pull_request": {"url": "https://example.invalid/pulls/7"},
        "base": {"ref": "main"},
        "head": {"ref": "fixture", "sha": "fixture-head"},
        "user": {"login": "fixture"}
    }]);
    // An old installation can still serve Champion even with Builder work queued.
    let issues = serde_json::json!([row[0], {
        "number": 8,
        "state": "open",
        "body": "",
        "author_association": "OWNER",
        "labels": [{"name": "loom:issue"}]
    }]);
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.log"
case "$*" in
  'repo view'*)
    if [ -e "$0.fail-view" ]; then rm "$0.fail-view"; exit 1; fi
    printf '%s\n' '{repo}' ;;
  *'/issues?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n%s\n' '{issues}' ;;
  *'/pulls?state=open'*)
    printf 'HTTP/2.0 200 OK\r\n\r\n%s\n' '{row}' ;;
  *) exit 1 ;;
esac
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = crate::sweep_registry::SweepRegistryConfig::new(root.to_path_buf());
    config.gh_bin = Some(gh);
    config.journal_path = Some(root.join("sweeps.json"));
    config.outcomes_journal_path = Some(root.join("outcomes.jsonl"));
    config.outcome_telemetry_path = Some(root.join("outcomes-telemetry.jsonl"));
    SweepRegistry::new(config)
}

fn fleet_capacity_tick(case: FleetCapacityCase) -> (TickReport, HeartbeatRequest, [String; 2]) {
    fleet_capacity_tick_observed(case, Duration::ZERO, None).0
}

/// Two fixture repos behind a fake captain, and the driver that ticks them.
struct CapacityFixture {
    captain: crate::fleet_dispatch::test_server::TestServer,
    roots: [PathBuf; 2],
    repos: [String; 2],
    pool: WorkspacePool,
    driver: StepDriver,
    /// The ceiling each tick publishes on the budget (`maxConcurrent`).
    max_concurrent: usize,
    discovery: crate::discovery::Chain,
    _runtime: tokio::runtime::Runtime,
    _temp: tempfile::TempDir,
    _overrides: crate::env_test_support::EnvGuard,
    _reset_worker: ResetWorker,
}

struct ResetWorker;
impl Drop for ResetWorker {
    fn drop(&mut self) {
        crate::fleet_dispatch::worker::reset_for_test();
    }
}

impl CapacityFixture {
    /// The captain refuses every claim as `held`, once `on_claim` returns
    /// for the claimed repo.
    fn new(case: &FleetCapacityCase, on_claim: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self::with_budget(case, Arc::new(crate::host_budget::HostBudget::new(usize::MAX)), on_claim)
    }

    /// [`Self::new`] on `budget`, the driver's host budget (#17548).
    fn with_budget(
        case: &FleetCapacityCase,
        budget: Arc<crate::host_budget::HostBudget>,
        on_claim: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        use crate::fleet_dispatch::{proto, test_server::TestServer, worker};

        worker::reset_for_test();
        let reset_worker = ResetWorker;
        let overrides = crate::env_test_support::EnvGuard::clear(&["LOOM_REPO", "LOOM_GH_BIN"]);
        let temp = tempfile::tempdir().unwrap();
        let roots = [temp.path().join("one"), temp.path().join("two")];
        let suffix = temp.path().file_name().unwrap().to_string_lossy();
        let repos = [
            format!("acme/capacity-{suffix}-0"),
            format!("acme/capacity-{suffix}-1"),
        ];
        let assignments = if case.offer_exhausted || case.offered {
            vec![serde_json::json!({
                "assignment_id": if case.offered { "fixture-offered" } else { "fixture-exhausted" },
                "repo": repos[0], "item": 7, "step": "champion_merge", "ttl_s": 1200
            })]
        } else {
            Vec::new()
        };
        let captain = TestServer::start(move |path, body| match path {
            proto::HEARTBEAT_PATH => {
                (200, serde_json::json!({"server_epoch": "fixture", "grace": false}))
            }
            proto::NEXT_PATH => {
                (200, serde_json::json!({"server_epoch": "fixture", "assignments": assignments}))
            }
            proto::REFUSE_PATH => {
                (200, serde_json::json!({"server_epoch": "fixture", "known": true}))
            }
            // The worker only sends test traffic. Table decisions are checked
            // on the captured heartbeat without admitting a real step spawn.
            _ => {
                on_claim(body["repo"].as_str().unwrap_or_default());
                (
                    200,
                    serde_json::json!({"server_epoch": "fixture", "granted": false, "reason": "held"}),
                )
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let pool = WorkspacePool::new(
            Arc::new(crate::event_bus::EventBus::new()),
            runtime.handle().clone(),
        );
        for (idx, root) in roots.iter().enumerate() {
            crate::sweep_registry::test_support::write_config(
                root,
                &serde_json::json!({"fleetDispatch": {
                    "enabled": true, "url": captain.url(), "request": {"jitter": 0, "startupSecs": 0}
                }})
                .to_string(),
            );
            let repo = &repos[idx];
            let git = |args: &[&str]| {
                let out = crate::test_git_helpers::git_out(root, args);
                assert!(out.status.success());
            };
            git(&["-c", "init.templateDir=", "init", "-q"]);
            git(&[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{repo}.git"),
            ]);
            let mut registry = fixture_capacity_registry(root, repo);
            if case.exhausted[idx] {
                registry.record_role_tick_pool_exhausted("champion");
            }
            pool.seed(root.clone(), Arc::new(Mutex::new(registry)));
        }
        let driver = StepDriver::new(Arc::clone(&budget));
        Self {
            captain,
            roots,
            repos,
            pool,
            driver,
            max_concurrent: 2,
            discovery: crate::discovery::Chain::standalone(),
            _runtime: runtime,
            _temp: temp,
            _overrides: overrides,
            _reset_worker: reset_worker,
        }
    }

    /// One tick with two slots.
    fn tick(
        &mut self,
        case: &FleetCapacityCase,
        spawn_concurrency: usize,
        on_listed: Option<&(dyn Fn(&TickReport) + Sync)>,
    ) -> TickReport {
        self.driver.tick(&TickInputs {
            pool: &self.pool,
            roots: &self.roots,
            weights: &[1, 1],
            halted: &case.halted,
            halt_causes: &case.causes,
            lanes: &case.lanes,
            build_backoff: &[false, false],
            max_concurrent: self.max_concurrent,
            deadline: case.truncate.then(Instant::now),
            gather_concurrency: 1,
            spawn_concurrency,
            discovery: self.discovery,
            on_listed,
        })
    }

    /// The disposition and detail of each of `idx`'s queue rows.
    fn rows(
        report: &TickReport,
        idx: usize,
    ) -> Vec<(Option<crate::types::QueueDisposition>, Option<&str>)> {
        report
            .queue
            .iter()
            .filter(|row| row.key.workspace_idx == idx)
            .map(|row| (row.disposition, row.detail.as_deref()))
            .collect()
    }
}

/// [`fleet_capacity_tick`] with the spawn phase observed (#14560): the
/// captain delays every claim by `claim_delay` (a spawn's first slow step),
/// `on_listed` is the tick's pre-draw publication hook, and the second
/// return is when the captain first heard a claim.
fn fleet_capacity_tick_observed(
    case: FleetCapacityCase,
    claim_delay: Duration,
    on_listed: Option<&(dyn Fn(&TickReport) + Sync)>,
) -> ((TickReport, HeartbeatRequest, [String; 2]), Option<Instant>) {
    use crate::fleet_dispatch::{proto, worker};

    let first_claim = Arc::new(Mutex::new(None));
    let claim_heard = Arc::clone(&first_claim);
    let mut fixture = CapacityFixture::new(&case, move |_| {
        claim_heard.lock().unwrap().get_or_insert_with(Instant::now);
        std::thread::sleep(claim_delay);
    });
    let report = fixture.tick(&case, 1, on_listed);
    worker::on_reaper_tick(&fixture.roots[0], &[]);
    let captain = &fixture.captain;
    let heartbeats = captain.wait_for(proto::HEARTBEAT_PATH, 1);
    let requests = captain.requests_to(proto::NEXT_PATH);
    assert_eq!(heartbeats.len(), 1, "one heartbeat");
    assert_eq!(requests.len(), 1, "one work request");
    let heartbeat: HeartbeatRequest = serde_json::from_value(heartbeats[0].clone()).unwrap();
    let next: NextRequest = serde_json::from_value(requests[0].clone()).unwrap();
    assert_eq!(heartbeat.roles_ok, next.roles_ok);
    assert_eq!(heartbeat.free_slots, next.free_slots);
    assert_eq!(heartbeat.host_id, next.host_id);
    if case.offer_exhausted {
        let refused = captain.wait_for(proto::REFUSE_PATH, 1);
        assert_eq!(refused.len(), 1, "the explicit offer to the exhausted workspace is refused");
        assert_eq!(refused[0]["assignment_id"], "fixture-exhausted");
        assert_eq!(refused[0]["reason"], "not_eligible");
    }
    let first_claim = *first_claim.lock().unwrap();
    ((report, heartbeat, fixture.repos.clone()), first_claim)
}

/// #14560: one attempt that does not return held the whole tick (605 s on
/// loom-crew-8, tick 47 of 2026-12-22), so nothing was listed or counted
/// meanwhile. The tick now ends with its wait while the claim is still open,
/// applies the other repo's answer, and reports the attempt as pending; the
/// attempt itself runs on and settles.
#[test]
#[serial_test::serial]
fn a_spawn_that_outlasts_the_wait_does_not_hold_the_tick() {
    use crate::types::QueueDisposition as Qd;

    let case = FleetCapacityCase::default();
    // Holding the lock keeps the first repo's claims unanswered.
    let gate = Arc::new(Mutex::new(()));
    let claim_gate = Arc::clone(&gate);
    let mut fixture = CapacityFixture::new(&case, move |repo| {
        if repo.ends_with("-0") {
            drop(claim_gate.lock());
        }
    });
    // Under the captain client's own 2 s timeout, which would end the claim.
    fixture.driver.spawn_wait = SpawnWait {
        phase: Duration::from_secs(1),
        round: Duration::ZERO,
    };
    let blocked = gate.lock().unwrap();
    let report = fixture.tick(&case, 2, None);

    let running = fixture.driver.spawns.running();
    assert_eq!(running.len(), 1, "the tick returned with the attempt still running");
    assert_eq!((&running[0].root, running[0].item), (&fixture.roots[0], 7));
    assert_eq!(
        CapacityFixture::rows(&report, 0),
        [(Some(Qd::DeferredCapacity), Some("spawn_pending"))]
    );
    assert_eq!(
        CapacityFixture::rows(&report, 1),
        [(Some(Qd::LeaseHeld), Some("captain_held"))],
        "the repo that answered is unaffected"
    );
    assert_eq!((report.dispatched, report.errors), (0, 0));
    assert_eq!(report.occupancy, Some(1), "the attempt keeps its slot");

    drop(blocked);
    let settled_by = Instant::now() + Duration::from_secs(10);
    while !fixture.driver.spawns.running().is_empty() {
        assert!(Instant::now() < settled_by, "the attempt settles on its own");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// #14560: an earlier tick's attempt still counts against the cap and holds
/// its workspace, so a repo never has two spawns at once and the host never
/// overfills; the rest of the fleet's work goes on. Settling releases both.
#[test]
#[serial_test::serial]
fn an_attempt_in_flight_holds_its_slot_and_its_workspace_until_it_settles() {
    use crate::fleet_dispatch::proto;
    use crate::types::QueueDisposition as Qd;

    let case = FleetCapacityCase::default();
    let mut fixture = CapacityFixture::new(&case, |_| {});
    let claimed = |fixture: &CapacityFixture, idx: usize| {
        fixture
            .captain
            .requests_to(proto::CLAIM_PATH)
            .iter()
            .filter(|claim| claim["repo"] == fixture.repos[idx].as_str())
            .count()
    };
    let attempt = fixture
        .driver
        .spawns
        .begin(&fixture.roots[0], &StepSpawnRequest::new(9, StepRole::Judge));

    let report = fixture.tick(&case, 2, None);
    assert_eq!(
        CapacityFixture::rows(&report, 0),
        [(Some(Qd::DeferredCapacity), Some("spawn_pending"))]
    );
    assert_eq!((claimed(&fixture, 0), claimed(&fixture, 1)), (0, 1));
    assert_eq!(report.passes.as_ref().unwrap().budget, 1, "one of the two slots is taken");
    assert_eq!(report.occupancy, Some(1));

    attempt.settle(&SpawnResult::Spawned);
    let report = fixture.tick(&case, 2, None);
    assert_eq!(claimed(&fixture, 0), 1, "the workspace draws again");
    assert_eq!(report.passes.as_ref().unwrap().budget, 2);
}

/// #17721: a workspace an exhausted account pool holds is never listed, so
/// its candidates reach no `loom.dispatch.decisions` reason at all. The hold
/// is the signal: `loom.dispatch.held{reason="token_pool"}` on every tick it
/// stands, whether the other workspace dispatches beside it or is held too.
#[test]
#[serial_test::serial]
fn a_pool_held_workspace_is_exported_as_a_hold_not_a_decision() {
    use crate::observability::ops::dispatch::{held_points, tick_points, tick_result};
    use crate::telemetry::ops::{MetricName, MetricValue};

    let held = |report: &TickReport, reason: &str| {
        tick_points(report, 2)
            .into_iter()
            .find(|p| p.name == MetricName::DispatchHeld && p.labels["reason"] == reason)
            .map(|p| p.value)
    };
    let mut case = FleetCapacityCase {
        halted: [true, false],
        causes: [Some(HaltCause::TokenPool), None],
        ..FleetCapacityCase::default()
    };
    let mut fixture = CapacityFixture::new(&case, |_| {});
    let report = fixture.tick(&case, 1, None);

    // Not listed: no row of its own reaches the tick, beside a listed sibling.
    assert!(CapacityFixture::rows(&report, 0).is_empty());
    assert!(report.queue.iter().all(|row| row.key.workspace_idx == 1));
    assert!(report.depth[0].pool.is_empty(), "a held workspace has no pool");
    assert!(CapacityFixture::rows(&report, 1)
        .iter()
        .any(|(d, _)| d.is_some()));
    assert!((report.halted, report.halt_partial, report.held_roots) == (true, true, 1));
    assert_eq!(report.halt_causes, [HaltCause::TokenPool]);
    // A partial hold falls through to the sibling's per-candidate result.
    assert_eq!(held(&report, "token_pool"), Some(MetricValue::Int(1)));
    assert_eq!(held(&report, "main_red"), Some(MetricValue::Int(0)));
    assert_eq!(held(&report, "rate_limited"), Some(MetricValue::Int(0)));
    assert_ne!(tick_result(&report), "halted_token_pool");

    // Every workspace held: the tick reads the pool's hold.
    case.halted = [true, true];
    case.causes = [Some(HaltCause::TokenPool), Some(HaltCause::TokenPool)];
    let report = fixture.tick(&case, 1, None);
    assert!(report.queue.is_empty());
    assert_eq!((report.halt_partial, report.held_roots), (false, 2));
    assert_eq!(held(&report, "token_pool"), Some(MetricValue::Int(1)));
    assert_eq!(tick_result(&report), "halted_token_pool");
    assert_eq!(held_points(false, &[]).len(), 1 + HaltCause::ALL.len());
}

fn capacity_claim(
    heartbeat: &HeartbeatRequest,
    repo: &str,
) -> crate::fleet_dispatch::table::ClaimDecision {
    use crate::fleet_dispatch::table::{Mono, Policy, Table};

    let mut table = Table::new("fixture", Policy::default(), Mono(Duration::ZERO), BTreeSet::new());
    let now = Mono(Duration::from_secs(100));
    table.heartbeat(now, &heartbeat.host_id, heartbeat);
    table.claim(now, &heartbeat.host_id, repo, 7, "champion_merge")
}

#[test]
#[serial_test::serial]
fn a_positive_captain_retry_holds_local_role_draws_across_workspaces_until_expiry() {
    use crate::fleet_dispatch::{
        fallback::{Mode, ENTER_AFTER_FAILURES},
        proto::{self, RefusalReason},
        test_server::TestServer,
        worker::{self, Ask},
    };
    use crate::step_role::StepRole;
    use crate::types::QueueDisposition;

    struct ResetWorker;
    impl Drop for ResetWorker {
        fn drop(&mut self) {
            worker::reset_for_test();
        }
    }
    #[derive(Default)]
    struct Spawns(Vec<(usize, u32, StepRole)>);
    impl StepSpawner for Spawns {
        fn spawn(&mut self, idx: usize, request: &StepSpawnRequest) -> SpawnResult {
            self.0.push((idx, request.item, request.role));
            SpawnResult::Spawned
        }
    }

    worker::reset_for_test();
    let _reset = ResetWorker;
    let _overrides = crate::env_test_support::EnvGuard::clear(&["LOOM_REPO", "LOOM_GH_BIN"]);
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let captain = TestServer::start(|path, body| {
        assert_eq!(path, proto::CLAIM_PATH);
        let item = body["item"].as_u64().unwrap();
        if item >= 100 {
            return (500, serde_json::json!({}));
        }
        let mut response = serde_json::json!({
            "server_epoch": "fixture", "granted": false,
            "reason": if item == 4 { "held" } else { "not_eligible" },
        });
        if item != 1 {
            response["retry_after_s"] = serde_json::json!(if item == 2 { 0 } else { 60 });
        }
        (200, response)
    });
    let enable = |enabled| {
        crate::sweep_registry::test_support::write_config(
            first.path(),
            &serde_json::json!({"fleetDispatch": {"enabled": enabled, "url": captain.url()}})
                .to_string(),
        );
    };
    enable(true);
    worker::set_host_root(first.path());

    for (item, retry) in [(1, None), (2, Some(0))] {
        let answer = worker::claim(first.path(), item, StepRole::ChampionMerge, None, false);
        assert!(
            matches!(answer, Ask::Refused(RefusalReason::NotEligible, r) if r.retry_after_s == retry)
        );
        assert!(worker::local_role_holds(second.path(), Instant::now()).is_empty());
    }
    assert!(matches!(
        worker::claim(first.path(), 4, StepRole::Judge, None, false),
        Ask::Refused(RefusalReason::Held, _)
    ));
    let arm_champion = || {
        assert!(matches!(
            worker::claim(first.path(), 3, StepRole::ChampionMerge, None, false),
            Ask::Refused(RefusalReason::NotEligible, r) if r.retry_after_s == Some(60)
        ));
        worker::role_hold_deadline_for_test(StepRole::ChampionPromote).unwrap()
    };
    let before_claim = Instant::now();
    let expiry = arm_champion();
    assert!(expiry >= before_claim + Duration::from_secs(60));
    assert!(expiry <= Instant::now() + Duration::from_secs(60));
    let before_expiry = expiry - Duration::from_millis(1);
    assert_eq!(
        worker::local_role_holds(second.path(), before_expiry),
        BTreeSet::from(["champion"])
    );
    assert!(worker::roles_ok(&BTreeSet::new())
        .iter()
        .any(|r| r == "champion"));

    let draw = |now, offers: &[tick::Offer]| {
        let mut ws = workspace(1, "acme/second", &forge());
        ws.weighing
            .pool
            .retain(|c| matches!(c.target(), 2 | 3 | 60));
        let (free_slots, fallback) = worker::tick_budget(second.path(), 3, 3);
        let roles = worker::local_role_holds(second.path(), now);
        let mut spawner = Spawns::default();
        let result = tick::run_with_role_holds(
            vec![ws],
            StepTickLimits {
                free_slots,
                spawn_concurrency: 3,
                fallback,
            },
            &SeedBase {
                minute: 29_340_000,
                host: "fixture".into(),
                tick_counter: 3,
            },
            &PoolKnobs::default(),
            &mut spawner,
            offers,
            &roles,
            &mut |_| {},
        );
        (result, spawner.0)
    };
    let (held, spawns) = draw(before_expiry, &[]);
    assert_eq!(spawns, vec![(1, 3, StepRole::Builder)]);
    assert_eq!(held.report.skipped_host_constraint, 2);
    assert!(held.passes.is_empty(), "held roles are never drawn");
    assert_eq!(
        held.report
            .queue
            .iter()
            .filter(|r| {
                r.disposition == Some(QueueDisposition::HostConstraint)
                    && r.detail.as_deref() == Some(tick::REFUSAL_CAPTAIN_NOT_ELIGIBLE)
            })
            .count(),
        2
    );

    let offers = [tick::Offer {
        repo: "acme/second".into(),
        item: 60,
        role: StepRole::ChampionMerge,
    }];
    let (_, spawns) = draw(before_expiry, &offers);
    assert_eq!(spawns, vec![(1, 60, StepRole::ChampionMerge), (1, 3, StepRole::Builder)]);

    enable(false);
    assert_eq!(draw(before_expiry, &[]).1.len(), 3, "fleet-disabled ignores the hold");
    enable(true);
    assert_eq!(draw(expiry, &[]).1.len(), 3, "the role can be drawn at expiry");
    assert!(worker::role_hold_deadline_for_test(StepRole::ChampionMerge).is_none());

    let expiry = arm_champion();
    for item in 100..100 + ENTER_AFTER_FAILURES {
        assert_eq!(worker::claim(first.path(), item, StepRole::Judge, None, false), Ask::FailOpen);
    }
    assert_eq!(worker::mode(), Mode::Fallback);
    assert_eq!(
        draw(expiry - Duration::from_millis(1), &[]).1.len(),
        3,
        "fallback ignores the hold"
    );
    assert_eq!(worker::role_hold_deadline_for_test(StepRole::ChampionMerge), Some(expiry));
}

#[test]
#[serial_test::serial]
fn fleet_role_capacity_advertises_champion_for_a_healthy_workspace() {
    use crate::fleet_dispatch::table::ClaimDecision;

    let (report, heartbeat, repos) = fleet_capacity_tick(FleetCapacityCase {
        exhausted: [true, false],
        offer_exhausted: true,
        ..FleetCapacityCase::default()
    });
    assert_eq!(report.gather.unwrap().repos_gathered, 2);
    assert_eq!(report.listing_failed, Vec::<usize>::new());
    let draw = report
        .item_draw
        .expect("the healthy merge is locally drawable");
    let drawn: Vec<_> = draw
        .draws
        .iter()
        .map(|item| (item.repo.as_str(), item.step.as_str()))
        .collect();
    assert_eq!(drawn, [(repos[1].as_str(), "champion_merge")]);
    assert!(draw
        .excluded
        .iter()
        .any(|item| item.repo == repos[0] && item.reason == "pool_exhausted"));
    for repo in &repos {
        assert!(draw.excluded.iter().any(|item| {
            item.repo == *repo && item.reason == "install_incompatible" && item.count == 1
        }));
    }
    let decision = capacity_claim(&heartbeat, &repos[1]);
    eprintln!("mixed pools: {:?}; {drawn:?}; {decision:?}", heartbeat.roles_ok);
    assert!(matches!(decision, ClaimDecision::Granted { .. }), "{decision:?}");
}

/// #14560: the fleet's same-process count gaps (313–393 s on 2026-11-26)
/// were the spawn phase inside the tick's span (127–271 s), with the listing
/// whole and the count known before a single spawn. The pre-draw report
/// reaches `on_listed` before the first spawn, carrying every pooled row
/// unresolved and the listing notes, so the loop can publish the count
/// while the spawns run; the completion report still carries the draws.
#[test]
#[serial_test::serial]
fn the_queue_snapshot_is_captured_before_the_first_spawn() {
    let listed = std::sync::Mutex::new(None);
    let claim_delay = Duration::from_millis(300);
    let started = Instant::now();
    let ((report, _, _), first_claim) = fleet_capacity_tick_observed(
        FleetCapacityCase::default(),
        claim_delay,
        Some(&|pre_draw: &TickReport| {
            let at = Instant::now();
            *listed.lock().unwrap() = Some((pre_draw.clone(), at));
        }),
    );
    let returned = Instant::now();
    let (pre_draw, listed_at) = listed
        .into_inner()
        .unwrap()
        .expect("the tick published its listings");
    let first_claim = first_claim.expect("the draws asked the captain");

    // The measured behaviour: the spawn phase is the tick's slow part.
    assert!(
        returned >= first_claim + 2 * claim_delay,
        "two serial claims of {claim_delay:?} each ran inside the tick"
    );
    // The captured source time precedes the first claim.
    assert!(
        listed_at < first_claim,
        "listed at +{:?}, first spawn at +{:?}",
        listed_at - started,
        first_claim - started
    );
    // What the pre-draw report says: the pool as listed, nothing drawn yet,
    // with the listing quality and the holds the completion report repeats.
    assert_eq!(pre_draw.dispatched, 0);
    assert_eq!(pre_draw.queue.len(), report.queue.len(), "every pooled row is there");
    assert!(pre_draw.queue.iter().all(|row| row.disposition.is_none()));
    assert_eq!(pre_draw.listing_failed, report.listing_failed);
    assert_eq!(pre_draw.listing_incomplete, report.listing_incomplete);
    assert_eq!((pre_draw.halted, pre_draw.seen), (report.halted, report.seen));
    assert_eq!(pre_draw.queue.len(), 2, "one merge per fixture repo");
    let listed_points = crate::observability::ops::queue::listed_points(&pre_draw);
    for (reason, count) in [("undrawn", 2), ("deferred_capacity", 0)] {
        assert!(
            listed_points.iter().any(|point| {
                point.name == MetricName::QueueIssues
                    && point.labels["reason"] == reason
                    && point.value == crate::telemetry::ops::MetricValue::Int(count)
            }),
            "free slots at listing: {reason}={count}"
        );
    }
    assert!(
        report.queue.iter().all(|row| row.disposition.is_some()),
        "the completion report carries the draws' answers"
    );
}

#[test]
#[serial_test::serial]
fn fleet_role_capacity_uses_all_participating_pool_facts_before_listing() {
    use crate::fleet_dispatch::{proto::RefusalReason, table::ClaimDecision};

    for (case, want_champion, expected_skips) in [
        (FleetCapacityCase::default(), true, 0),
        (
            FleetCapacityCase {
                exhausted: [true, true],
                ..FleetCapacityCase::default()
            },
            false,
            0,
        ),
        (
            FleetCapacityCase {
                exhausted: [true, false],
                truncate: true,
                ..FleetCapacityCase::default()
            },
            true,
            1,
        ),
        (
            FleetCapacityCase {
                exhausted: [true, true],
                truncate: true,
                ..FleetCapacityCase::default()
            },
            false,
            1,
        ),
        (
            FleetCapacityCase {
                exhausted: [true, false],
                halted: [false, true],
                ..FleetCapacityCase::default()
            },
            false,
            0,
        ),
        (
            FleetCapacityCase {
                exhausted: [true, false],
                halted: [false, true],
                lanes: [
                    RedMainLane::default(),
                    RedMainLane {
                        verified_red: true,
                        ..RedMainLane::default()
                    },
                ],
                truncate: true,
                ..FleetCapacityCase::default()
            },
            true,
            1,
        ),
        (
            FleetCapacityCase {
                halted: [true, true],
                ..FleetCapacityCase::default()
            },
            false,
            0,
        ),
    ] {
        let truncate = case.truncate;
        let all_halted = case.halted == [true, true];
        let (report, heartbeat, repos) = fleet_capacity_tick(case);
        assert_eq!(report.gather.unwrap().repos_skipped, expected_skips);
        assert_eq!(
            heartbeat
                .roles_ok
                .iter()
                .filter(|role| *role == "champion")
                .count(),
            usize::from(want_champion)
        );
        if all_halted {
            assert!(heartbeat.roles_ok.is_empty());
        }
        if truncate {
            assert!(report.item_draw.is_none(), "an unlisted root contributes no candidate");
        }
        let decision = capacity_claim(&heartbeat, &repos[1]);
        if want_champion {
            assert!(matches!(decision, ClaimDecision::Granted { .. }), "{decision:?}");
        } else {
            assert!(
                matches!(
                    decision,
                    ClaimDecision::Refused {
                        reason: RefusalReason::NotEligible,
                        ..
                    }
                ),
                "{decision:?}"
            );
        }
    }
}

/// #15182: a repo the gather deadline skipped was never listed — the tick
/// reports its listing incomplete, so consumers that read a missing row as
/// a departure (the disposition tracker, dwell, dispatch eligibility)
/// preserve its rows instead of emitting false `left_queue` spans. A whole
/// tick records nothing.
#[test]
#[serial_test::serial]
fn a_deadline_skipped_repo_reports_an_incomplete_listing() {
    let (report, _, _) = fleet_capacity_tick(FleetCapacityCase {
        truncate: true,
        ..FleetCapacityCase::default()
    });
    assert_eq!(report.gather.unwrap().repos_skipped, 1);
    assert_eq!(
        report.listing_failed,
        Vec::<usize>::new(),
        "the skipped repo's listing did not fail; it never ran"
    );
    assert_eq!(
        report.listing_incomplete,
        vec![1],
        "the deadline-skipped workspace's listing reads incomplete"
    );
    assert_eq!(report.listing_not_whole(), vec![1]);

    let (whole, _, _) = fleet_capacity_tick(FleetCapacityCase::default());
    assert!(whole.listing_not_whole().is_empty(), "a whole tick holds every backlog");
}

/// #17750: the step tick runs the Curator intake reconcile (#10041) once per
/// root, before it gathers, where the retired `loom:issue` tick ran it; a
/// held root is no exception, since the pass labels issues whatever holds
/// the root's dispatch.
#[test]
#[serial_test::serial]
fn the_step_tick_runs_the_intake_reconcile_for_every_root() {
    use crate::work_finder::affected_files::Surfaces;

    static SEEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let seen = &SEEN;
    seen.lock().unwrap().clear();
    let mut case = FleetCapacityCase {
        halted: [true, false],
        causes: [Some(HaltCause::MaintainOnly), None],
        ..FleetCapacityCase::default()
    };
    let mut fixture = CapacityFixture::new(&case, |_| {});
    fixture.driver.intake = |_, root| {
        SEEN.lock().unwrap().push(root.to_path_buf());
        0
    };
    let report = fixture.tick(&case, 1, None);
    // The held workspace carries its cause, and lists no rows of its own.
    assert!(CapacityFixture::rows(&report, 0).is_empty());
    assert_eq!(report.halt_causes, [HaltCause::MaintainOnly]);
    case.halted = [false, false];
    case.causes = [None, None];
    let _ = fixture.tick(&case, 1, None);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        [
            fixture.roots[0].clone(),
            fixture.roots[1].clone(),
            fixture.roots[0].clone(),
            fixture.roots[1].clone()
        ]
    );

    // The overlap gate's view of a workspace (#9781): each item's surface, and
    // the surface the live claims occupy; the label alone does not (#17938).
    let surface = |paths: &[&str]| {
        Some(
            paths
                .iter()
                .map(|p| p.to_string())
                .collect::<BTreeSet<String>>(),
        )
    };
    let input = |issue: u32, label: &str, surface| DrawInput {
        item: crate::work_finder::step_item::Item {
            closes_issue: None,
            issue: Some(issue),
            pr: None,
            state: crate::work_finder::step_item::ItemState::Ready,
            verdict: crate::work_finder::step_item::Verdict::Step(Step::Builder),
            lane: Lane::Normal,
            send_back: false,
            story_points: None,
            hold_auth: None,
            hold_observation: None,
            pr_review: false,
            operator_hold_issue: None,
            inputs: None,
            second_review: None,
            host_checkout: false,
            cycle_grant: None,
            required_capabilities: Vec::new(),
        },
        labels: vec![label.to_string()],
        host_constraint: Default::default(),
        created_at: None,
        recheck_until: None,
        surface,
        stage_entry: None,
    };
    let mut claims = DrawClaims::default();
    claims.items.insert(3);
    let surfaces = surfaces_of(
        &[
            input(1, "loom:issue", None),
            input(2, "loom:building", surface(&["b.rs", "shared.rs"])),
            input(3, "loom:issue", surface(&["c.rs"])),
        ],
        &claims,
    );
    assert_eq!(
        surfaces.surfaces.keys().copied().collect::<Vec<_>>(),
        [2, 3],
        "an unknown surface is absent"
    );
    assert_eq!(
        surfaces.occupied,
        BTreeSet::from(["c.rs".to_string()]),
        "a live claim occupies; a `loom:building` label alone does not"
    );
    assert_eq!(surfaces_of(&[], &claims), Surfaces::default());
}

// -- One host budget (#17548): the step tick shares its slots with the role
//    runner ------------------------------------------------------------------

/// The tick's advertised fleet capacity and its draw both deduct a role run:
/// with a ceiling of 2 and one role in flight, one slot is free, and the
/// tick's occupancy counts the role beside its own steps.
#[test]
#[serial_test::serial]
fn a_role_run_leaves_one_fewer_slot_for_the_tick() {
    use crate::fleet_dispatch::{proto, worker};
    use crate::role_runner::RoleRunGuard;
    use crate::types::QueueDisposition as Qd;

    let case = FleetCapacityCase::default();
    let budget = Arc::new(crate::host_budget::HostBudget::new(2));
    let mut fixture = CapacityFixture::with_budget(&case, Arc::clone(&budget), |_| {});
    let role = RoleRunGuard::try_acquire(
        Arc::clone(&budget),
        PathBuf::from("/elsewhere/a-role-root"),
        "guide",
    )
    .unwrap();

    let report = fixture.tick(&case, 1, None);
    worker::on_reaper_tick(&fixture.roots[0], &[]);
    let heartbeats = fixture.captain.wait_for(proto::HEARTBEAT_PATH, 1);
    let heartbeat: HeartbeatRequest = serde_json::from_value(heartbeats[0].clone()).unwrap();
    assert_eq!(heartbeat.free_slots, 1, "the fleet is offered the one free slot");
    assert_eq!(report.passes.as_ref().unwrap().budget, 1, "the draw got one slot");
    assert_eq!(
        CapacityFixture::rows(&report, 0),
        [(Some(Qd::LeaseHeld), Some("captain_held"))],
        "the free slot was drawn for"
    );
    assert_eq!(report.occupancy, Some(1), "the role run is a slot in use");
    assert_eq!(report.step_occupancy, Some(0), "no step runs: the sweep pool is empty");
    drop(role);
    assert_eq!(budget.role_count(), 0, "the finished run freed its slot");
}

/// The tick's count is a snapshot: a role run admitted after it, before the
/// first spawn, fills a ceiling of 1. No spawn claims; the tick stops on the
/// budget hold, its rows wait, and nothing is an error.
#[test]
#[serial_test::serial]
fn a_role_admitted_after_the_tick_counted_holds_every_spawn() {
    use crate::role_runner::RoleRunGuard;
    use crate::step_dispatch::tick::{TickStop, HOLD_HOST_BUDGET};
    use crate::types::QueueDisposition as Qd;

    let case = FleetCapacityCase::default();
    let budget = Arc::new(crate::host_budget::HostBudget::new(1));
    let late = Arc::clone(&budget);
    // The run's guard, held for the rest of the tick: a dropped guard frees
    // the slot at once.
    let run = Arc::new(std::sync::Mutex::new(None::<RoleRunGuard>));
    let kept = Arc::clone(&run);
    // Between the count (one slot free) and the first spawn: a role takes it.
    let on_listed = move |report: &TickReport| {
        assert!(report.queue.iter().all(|row| row.disposition.is_none()));
        *kept.lock().unwrap() = RoleRunGuard::admit(
            Arc::clone(&late),
            PathBuf::from("/elsewhere/a-late-role-root"),
            "guide",
        )
        .into_guard();
    };
    let mut fixture = CapacityFixture::with_budget(&case, Arc::clone(&budget), |_| {});
    fixture.max_concurrent = 1;
    let report = fixture.tick(&case, 1, Some(&on_listed));
    assert!(run.lock().unwrap().is_some(), "the role had the slot to take and holds it");
    let claims = fixture
        .captain
        .requests_to(crate::fleet_dispatch::proto::CLAIM_PATH)
        .len();
    let passes = report.passes.as_ref().unwrap();
    assert_eq!(claims, 0, "the full budget refused the spawn before any claim");
    assert_eq!(passes.budget, 1, "the tick had counted one free slot");
    assert_eq!((report.dispatched, report.errors), (0, 0));
    assert_eq!(report.spawn_hold.as_deref(), Some(HOLD_HOST_BUDGET));
    assert_eq!(passes.stop, Some(TickStop::SpawnHold.as_str()));
    let rows = &report.queue;
    assert!(
        rows.iter()
            .all(|row| row.disposition == Some(Qd::DeferredCapacity)),
        "every candidate waits for a later tick: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.detail.as_deref() == Some(HOLD_HOST_BUDGET)),
        "the drawn candidate names the hold: {rows:?}"
    );
    assert_eq!(report.occupancy, Some(1), "the role holds the slot");
}

/// The captain's offer holds a slot like a draw (#12817) and meets the same
/// budget: with the role taking the slot after the tick's count, the offer is
/// not claimed, its row waits with the draw's, and it is given back.
///
/// The offered item is proved to be in the gated pool (`on_listed`), so the
/// tick takes it for its offered spawn; that a taken offer spawns first into
/// a free slot is `tick`'s own (#12817). This fixture's captain refuses every
/// claim, and an offer needs none (its grant stands in), so a free slot here
/// would launch the step for real: the full budget is the case it can show.
#[test]
#[serial_test::serial]
fn an_offered_step_waits_for_the_same_budget() {
    use crate::fleet_dispatch::proto;
    use crate::role_runner::RoleRunGuard;
    use crate::step_dispatch::tick::HOLD_HOST_BUDGET;
    use crate::types::QueueDisposition as Qd;

    let case = FleetCapacityCase {
        offered: true,
        ..FleetCapacityCase::default()
    };
    let budget = Arc::new(crate::host_budget::HostBudget::new(1));
    let late = Arc::clone(&budget);
    let run = Arc::new(std::sync::Mutex::new(None::<RoleRunGuard>));
    let kept = Arc::clone(&run);
    let on_listed = move |report: &TickReport| {
        assert!(
            report.queue.iter().any(|row| {
                row.key.workspace_idx == 0
                    && row.key.number == 7
                    && row.step.map(StepRole::from) == Some(StepRole::ChampionMerge)
                    && row.disposition.is_none()
            }),
            "the offered merge is in the gated pool, unresolved: {:?}",
            report.queue
        );
        *kept.lock().unwrap() = RoleRunGuard::admit(
            Arc::clone(&late),
            PathBuf::from("/elsewhere/a-late-role-root"),
            "guide",
        )
        .into_guard();
    };
    let mut fixture = CapacityFixture::with_budget(&case, Arc::clone(&budget), |_| {});
    fixture.max_concurrent = 1;

    let report = fixture.tick(&case, 1, Some(&on_listed));
    assert!(run.lock().unwrap().is_some(), "the role had the slot to take and holds it");
    assert_eq!(
        fixture.captain.requests_to(proto::CLAIM_PATH).len(),
        0,
        "the offered step is refused before its claim, like a drawn one"
    );
    let given_back = fixture.captain.wait_for(proto::REFUSE_PATH, 1);
    assert_eq!(given_back.len(), 1, "an unclaimed offer goes back: {given_back:?}");
    assert_eq!(given_back[0]["assignment_id"], "fixture-offered");
    assert_eq!(given_back[0]["reason"], "not_eligible");
    let rows = &report.queue;
    assert!(
        rows.iter()
            .all(|row| row.disposition == Some(Qd::DeferredCapacity)),
        "the offer and the draws wait for a later tick: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.detail.as_deref() == Some(HOLD_HOST_BUDGET)),
        "the rows name the hold: {rows:?}"
    );
    let offered = report
        .queue
        .iter()
        .find(|row| row.key.workspace_idx == 0 && row.key.number == 7)
        .expect("the offered merge has its row");
    assert_eq!(
        (offered.disposition, offered.detail.as_deref()),
        (Some(Qd::DeferredCapacity), Some(HOLD_HOST_BUDGET)),
        "the offered merge's own spawn was the one the budget held"
    );
    assert_eq!(report.spawn_hold.as_deref(), Some(HOLD_HOST_BUDGET));
    assert_eq!((report.dispatched, report.errors), (0, 0));
    assert_eq!(report.occupancy, Some(1), "the role holds the slot");
}

/// No slot is held back for roles: at a ceiling of one with no role in
/// flight, the step tick has the whole budget, and a role is admitted again
/// once the refused claim has left it free.
#[test]
#[serial_test::serial]
fn steps_may_fill_every_slot_at_a_ceiling_of_one() {
    use crate::fleet_dispatch::{proto, worker};
    use crate::role_runner::RoleRunGuard;

    let case = FleetCapacityCase::default();
    let budget = Arc::new(crate::host_budget::HostBudget::new(1));
    let mut fixture = CapacityFixture::with_budget(&case, Arc::clone(&budget), |_| {});
    fixture.max_concurrent = 1;

    let report = fixture.tick(&case, 1, None);
    worker::on_reaper_tick(&fixture.roots[0], &[]);
    let heartbeats = fixture.captain.wait_for(proto::HEARTBEAT_PATH, 1);
    let heartbeat: HeartbeatRequest = serde_json::from_value(heartbeats[0].clone()).unwrap();
    assert_eq!(heartbeat.free_slots, 1, "the fleet is offered the only slot");
    assert_eq!(report.passes.as_ref().unwrap().budget, 1, "the draw got the only slot");
    assert!(
        !fixture.captain.requests_to(proto::CLAIM_PATH).is_empty(),
        "a step asked for the slot; the fixture's captain holds every claim"
    );
    assert_eq!((report.dispatched, report.errors), (0, 0));
    assert_eq!(report.occupancy, Some(0), "the held claims run nothing");
    let role =
        RoleRunGuard::admit(Arc::clone(&budget), PathBuf::from("/elsewhere/a-role-root"), "guide");
    assert!(role.into_guard().is_some(), "a free slot admits a role");
}

/// An admitted spawn holds its slot while its claim is pending: a role
/// racing it is refused with the reservation counted, and the slot frees
/// when the claim fails.
#[test]
#[serial_test::serial]
fn a_pending_spawn_keeps_its_slot_against_a_role() {
    use crate::role_runner::RoleRunGuard;

    let case = FleetCapacityCase::default();
    let budget = Arc::new(crate::host_budget::HostBudget::new(1));
    let claim_budget = Arc::clone(&budget);
    let raced = Arc::new(std::sync::Mutex::new(None));
    let in_claim = Arc::clone(&raced);
    let mut fixture = CapacityFixture::with_budget(&case, Arc::clone(&budget), move |_| {
        // The captain's thread, while the spawn waits on its claim: the
        // spawn has reserved its slot.
        let admitted = RoleRunGuard::admit(
            Arc::clone(&claim_budget),
            PathBuf::from("/elsewhere/a-racing-role-root"),
            "guide",
        )
        .into_guard()
        .is_some();
        *in_claim.lock().unwrap() = Some((admitted, claim_budget.occupancy()));
    });
    fixture.max_concurrent = 1;

    let report = fixture.tick(&case, 1, None);
    let raced = raced.lock().unwrap().take();
    assert_eq!(
        raced,
        Some((false, 1)),
        "the role was refused: the pending spawn's reservation is a slot in use"
    );
    // The captain held the claim: the attempt ended and released its slot.
    assert_eq!(budget.occupancy(), 0);
    assert!(
        RoleRunGuard::admit(
            Arc::clone(&budget),
            PathBuf::from("/elsewhere/a-free-role-root"),
            "guide"
        )
        .into_guard()
        .is_some(),
        "a failed claim releases its reservation"
    );
    assert_eq!((report.dispatched, report.errors), (0, 0));
}

/// The daemon's step reading is live (#17548): a run a registry adopted from
/// the journal at startup is a slot before any step tick has read it, whichever
/// provisioned registry runs it, and its end frees the slot.
#[test]
fn an_adopted_run_counts_through_the_daemons_step_sampler() {
    use crate::host_budget::HostBudget;
    use crate::role_runner::{RoleAdmission, RoleRunGuard};
    use crate::sweep_registry::test_support::{insert_running_at, insert_terminal_issue};

    let temp = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let pool = Arc::new(WorkspacePool::new(
        Arc::new(crate::event_bus::EventBus::new()),
        runtime.handle().clone(),
    ));
    let mut second = None;
    for name in ["one", "two"] {
        let root = temp.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        let registry = Arc::new(Mutex::new(fixture_capacity_registry(&root, "acme/adopted")));
        if name == "two" {
            second = Some(Arc::clone(&registry));
        }
        pool.seed(root, registry);
    }
    let second = second.unwrap();
    let adopted = insert_running_at(&mut second.lock().unwrap(), 8, 1, chrono::Utc::now());

    let budget = Arc::new(HostBudget::new(1));
    assert!(
        budget.register_steps(crate::step_dispatch::driver::step_sampler(Arc::clone(&pool))),
        "the daemon registers its reading once"
    );
    assert_eq!(budget.step_occupancy(), 1, "the adopted run holds the only slot");
    assert!(
        !budget.register_steps(Arc::new(|| 0)),
        "a second reading never replaces the first"
    );
    let role = PathBuf::from("/elsewhere/a-role-root");
    assert!(
        matches!(
            RoleRunGuard::admit(Arc::clone(&budget), role.clone(), "guide"),
            RoleAdmission::CeilingReached {
                active: 1,
                ceiling: 1
            }
        ),
        "no step tick has run, and the role still sees the run"
    );

    // The reaper marks the run ended: the next reading is empty and a role
    // takes the slot.
    insert_terminal_issue(&mut second.lock().unwrap(), &adopted, 8, None);
    assert_eq!(budget.step_occupancy(), 0, "a finished run frees its slot");
    assert!(RoleRunGuard::admit(Arc::clone(&budget), role, "guide")
        .into_guard()
        .is_some());
}

/// #18139: on the worklist chain a tick names exactly the repos its gather
/// lists. A halted workspace is not listed, so it is not named; a tick that
/// lists nothing sends no request.
#[test]
#[serial_test::serial]
fn a_worklist_tick_names_exactly_the_repos_its_gather_lists() {
    use crate::discovery::{Chain, Mode, Tier};

    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let mut case = FleetCapacityCase::default();
    let mut fixture = CapacityFixture::new(&case, |_| {});
    fixture.discovery = Chain::fleet(Mode::Worklist, Tier::Gateway);
    let named = || -> Vec<Option<Vec<String>>> {
        let mut seen = seen.lock().unwrap();
        seen.drain(..).map(|r| r.repos).collect()
    };

    let report = fixture.tick(&case, 1, None);
    let mut both = fixture
        .repos
        .clone()
        .map(|r| r.to_ascii_lowercase())
        .to_vec();
    both.sort();
    assert_eq!(named(), [Some(both)], "one request for both repos");
    assert!(report.listing_failed.is_empty(), "{:?}", report.listing_failed);
    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.repos, stats.repos_ok, stats.discovery_forge_reads), (2, 2, 0));

    case.halted = [true, false];
    let _ = fixture.tick(&case, 1, None);
    assert_eq!(named(), [Some(vec![fixture.repos[1].to_ascii_lowercase()])]);

    case.halted = [true, true];
    let _ = fixture.tick(&case, 1, None);
    assert!(named().is_empty(), "nothing to list, nothing asked");
}

/// [`CapacityFixture`] on the worklist chain, each resolve of a repo being
/// one `gh repo view` in `fixture-gh.log`, and no repo resolved yet.
fn worklist_fixture(
    case: &FleetCapacityCase,
) -> (CapacityFixture, crate::env_test_support::EnvGuard) {
    use crate::discovery::{Chain, Mode, Tier};
    let env = crate::env_test_support::EnvGuard::clear(&["GH_HOST", "LOOM_FORGE_TYPE"])
        .and_set("LOOM_REPO_FACTS", Some("0".as_ref()));
    let mut fixture = CapacityFixture::new(case, |_| {});
    fixture.discovery = Chain::fleet(Mode::Worklist, Tier::Gateway);
    // A registry's first reap adopts forge holds, which resolves (and caches)
    // its repo. Let that one fail: it is not retried within the test.
    for root in &fixture.roots {
        let fail = root.join("fixture-gh.fail-view");
        std::fs::write(&fail, "").unwrap();
        occupancy(&fixture.pool.get_or_provision(root));
        assert!(!fail.exists());
        std::fs::remove_file(root.join("fixture-gh.log")).unwrap();
    }
    (fixture, env)
}

/// #18139: a worklist tick resolves each job's repo once. One that does not
/// resolve is neither named nor listed that tick, though asking again would
/// have answered.
#[test]
#[serial_test::serial]
fn a_worklist_tick_lists_only_what_it_resolved_for_its_request() {
    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let case = FleetCapacityCase::default();
    let (mut fixture, _env) = worklist_fixture(&case);
    let fail = fixture.roots[0].join("fixture-gh.fail-view");
    std::fs::write(&fail, "").unwrap();

    let report = fixture.tick(&case, 1, None);

    assert!(!fail.exists(), "the first resolve failed");
    let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
    assert_eq!(named, [Some(vec![fixture.repos[1].to_ascii_lowercase()])]);
    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.repos, stats.repos_ok, stats.discovery_forge_reads), (1, 1, 0));
}

/// #18139: with `GH_HOST` naming another forge, every listing goes there, so
/// the tick names nothing to the mirror and serves none of its rows.
#[test]
#[serial_test::serial]
fn a_worklist_tick_names_no_repo_of_another_forge() {
    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let case = FleetCapacityCase::default();
    let (mut fixture, env) = worklist_fixture(&case);
    let _env = env.and_set("GH_HOST", Some("git.enterprise.example".as_ref()));

    let report = fixture.tick(&case, 1, None);

    assert!(seen.lock().unwrap().is_empty(), "another forge's repo was disclosed");
    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.repos, stats.repos_ok), (2, 0));
    let mut own: Vec<String> = fixture
        .repos
        .iter()
        .map(|r| format!("git.enterprise.example/{}", r.to_ascii_lowercase()))
        .collect();
    own.sort();
    let mut listed = stats.fallback_repos.clone();
    listed.sort();
    assert_eq!(listed, own, "each was listed on its own forge");
}

/// A guard can retain a last-known name through a failed refresh. That name
/// must never be paired with a new pin or outlive a contradicted redirect.
#[test]
#[serial_test::serial]
fn a_worklist_tick_does_not_reuse_an_unverified_registry_name() {
    use crate::discovery::tests::{strict_mirror, LiveMirror};
    use crate::forge_repo_facts::{
        self as facts,
        test_support::{Env, Forge},
    };
    use crate::step_dispatch::gather::listing_target;
    use crate::sweep_registry::SweepRegistryConfig;
    let _vars =
        crate::env_test_support::EnvGuard::clear(&["GH_HOST", "LOOM_REPO", "LOOM_FORGE_TYPE"]);
    let (base, seen) = strict_mirror(|_| Duration::ZERO);
    let _mirror = LiveMirror::at(&base);
    for changed_pin in [true, false] {
        let env = Env::new(&[]);
        let (remotes, old, current) = if changed_pin {
            (
                vec![
                    ("origin", "https://github.com/public/app"),
                    ("upstream", "https://git.enterprise.example/corp-only/internal"),
                ],
                "corp-only/internal",
                "public/app",
            )
        } else {
            (
                vec![("origin", "https://github.com/acme/original")],
                "acme/new",
                "acme/original",
            )
        };
        let root = env.repo("checkout", &remotes);
        if changed_pin {
            env.git(&root, &["config", "remote.upstream.gh-resolved", "base"]);
        }
        let forge = Forge::new(env.tmp.path(), old);
        let mut config = SweepRegistryConfig::new(root.clone());
        config.gh_bin = Some(forge.gh.clone());
        let registry = Arc::new(Mutex::new(SweepRegistry::new(config)));
        let resolve = || listing_target(&registry, BackendKind::Mirror);
        let warm = resolve().unwrap();
        assert_eq!(warm.slug, old);
        assert_eq!(warm.host(), changed_pin.then_some("git.enterprise.example"));
        if changed_pin {
            env.git(&root, &["config", "--unset", "remote.upstream.gh-resolved"]);
            env.git(&root, &["config", "remote.origin.gh-resolved", "base"]);
        } else {
            facts::observe("github.com", current, current, chrono::Utc::now().timestamp() + 1);
        }
        forge.set("mode", "fail");
        let chain = crate::discovery::Chain::fleet(
            crate::discovery::Mode::Worklist,
            crate::discovery::Tier::Gateway,
        );
        let mut discovery = crate::discovery::Discovery::default();
        for _ in 0..2 {
            let target = resolve();
            let _tick = discovery.begin_tick(
                chain,
                Utc::now(),
                target.iter().filter_map(|t| t.mirror_slug()),
            );
            assert!(seen.lock().unwrap().is_empty(), "disclosed {old}: {target:?}");
            assert!(target.is_none(), "failed verification must skip {old}");
        }
        assert_eq!(forge.repo_reads(), 2, "the second tick respects the verification backoff");
        forge.set("mode", "ok");
        forge.set("canonical", current);
        facts::advance_test_clock(facts::SUSPECT_BACKOFF_SECS + 1);
        let fresh = resolve().unwrap();
        assert_eq!(fresh.mirror_slug(), Some(current));
    }
}

/// Without repo facts, a successful gh lookup is still scoped to the
/// configuration that selected it. A failed refresh cannot revive it.
#[test]
#[serial_test::serial]
fn a_worklist_tick_refreshes_a_legacy_name_when_the_remote_changes() {
    use crate::step_dispatch::gather::listing_target;
    let (fixture, _env) = worklist_fixture(&FleetCapacityCase::default());
    let root = &fixture.roots[0];
    let registry = fixture.pool.get_or_provision(root);
    let resolve = || listing_target(&registry, BackendKind::Mirror);
    assert_eq!(resolve().unwrap().slug, fixture.repos[0]);
    let fail = root.join("fixture-gh.fail-view");
    std::fs::write(&fail, "").unwrap();
    assert_eq!(resolve().unwrap().slug, fixture.repos[0]);
    assert!(fail.exists(), "a warm lookup made no forge call");
    let new_url = "https://github.com/public/changed";
    let out = crate::test_git_helpers::git_out(root, &["remote", "set-url", "origin", new_url]);
    assert!(out.status.success());
    assert!(resolve().is_none());
    assert!(!fail.exists(), "the changed remote needed a fresh name");
    let gh = root.join("fixture-gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    std::fs::write(&gh, script.replace(&fixture.repos[0], "public/changed")).unwrap();
    assert_eq!(resolve().unwrap().mirror_slug(), Some("public/changed"));
}

/// #18139: a repo `gh` names from a pinned enterprise remote is that forge's,
/// though `origin` is a `github.com` repo of the same name.
#[test]
#[serial_test::serial]
fn a_worklist_tick_keeps_a_pinned_enterprise_upstream_off_the_mirror() {
    const ENTERPRISE: &str = "git.enterprise.example";
    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let case = FleetCapacityCase::default();
    let (mut fixture, _env) = worklist_fixture(&case);
    // A blocked PR's hold comments are read.
    let gh = fixture.roots[0].join("fixture-gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    let blocked = script.replace(r#"{"name":"loom:pr"}"#, r#"{"name":"loom:blocked"}"#);
    assert_ne!(script, blocked);
    std::fs::write(&gh, blocked).unwrap();
    let _gh_bin = crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", &gh);
    let url = format!("https://{ENTERPRISE}/{}", fixture.repos[0]);
    for args in [
        ["remote", "add", "upstream", &url],
        ["config", "--local", "remote.upstream.gh-resolved", "base"],
    ] {
        let out = crate::test_git_helpers::git_out(&fixture.roots[0], &args);
        assert!(out.status.success());
    }

    let report = fixture.tick(&case, 1, None);

    let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
    assert_eq!(named, [Some(vec![fixture.repos[1].to_ascii_lowercase()])]);
    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.repos, stats.repos_ok), (2, 1));
    let key = format!("{ENTERPRISE}/{}", fixture.repos[0].to_ascii_lowercase());
    assert_eq!(stats.fallback_repos, [key]);
    let log = std::fs::read_to_string(fixture.roots[0].join("fixture-gh.log")).unwrap();
    let listings: Vec<&str> = log.lines().filter(|l| l.contains("state=open")).collect();
    assert!(listings.len() >= 2, "{log}");
    assert!(log.contains("/issues/7/comments"), "{log}");
    // Every later read of an item too, and no write: `gh` would send it to
    // the `github.com` repo of the same name.
    let there = format!("--hostname {ENTERPRISE}");
    let calls: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("api ") && l.contains(&fixture.repos[0]))
        .collect();
    assert!(calls.iter().all(|l| l.contains(&there)), "{log}");
}

/// #18139: the transport name is never an API endpoint. A GitHub alias and
/// GitHub's SSH-over-443 host are mirror targets. An enterprise alias uses
/// that API, and an unknown alias keeps the bare-slug fallback.
#[test]
#[serial_test::serial]
fn a_worklist_tick_lists_ssh_remotes_on_their_api_hosts() {
    use crate::discovery::tests::{strict_mirror, LiveMirror};
    use crate::env_test_support::EnvGuard;

    let config = tempfile::tempdir().unwrap();
    let ssh = crate::forge_repo_facts::test_support::ssh_config(config.path());
    let _ssh = EnvGuard::set("LOOM_TEST_SSH_CONFIG", ssh);
    for (prefix, upstream, api) in [
        ("git@gh-work:", false, Some("github.com")),
        ("ssh://git@ssh.github.com:443/", false, Some("github.com")),
        ("git@gh-work:", true, Some("github.com")),
        ("git@corp:", false, Some("git.enterprise.example")),
        ("git@unknown-alias:", false, None),
    ] {
        let (base, seen) = strict_mirror(|_| Duration::ZERO);
        let _mirror = LiveMirror::at(&base);
        let case = FleetCapacityCase {
            halted: [false, true],
            ..Default::default()
        };
        let (mut fixture, _env) = worklist_fixture(&case);
        let root = fixture.roots[0].clone();
        let slug = fixture.repos[0].clone();
        let git = |args: &[&str]| {
            assert!(crate::test_git_helpers::git_out(&root, args)
                .status
                .success());
        };
        git(&[
            "remote",
            "set-url",
            "origin",
            &format!("{prefix}{slug}.git"),
        ]);
        if upstream {
            git(&[
                "remote",
                "add",
                "upstream",
                &format!("https://github.com/{slug}"),
            ]);
        }
        let gh = root.join("fixture-gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        std::fs::write(&gh, script.replace("loom:pr", "loom:review-requested")).unwrap();
        let _gh = EnvGuard::set("LOOM_GH_BIN", gh);

        let report = fixture.tick(&case, 1, None);
        assert!(report.listing_failed.is_empty(), "{prefix}: {:?}", report.listing_failed);
        let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
        if api == Some("github.com") {
            assert_eq!(named, [Some(vec![slug.to_ascii_lowercase()])], "{prefix}");
            assert_eq!(report.discovery.unwrap().discovery_forge_reads, 0);
        } else {
            assert!(named.is_empty(), "{prefix}: {named:?}");
        }

        // Make even a GitHub target fall back. Both listings and the
        // subsequent head check must use the same repo.
        drop(_mirror);
        let _down = LiveMirror::at("http://127.0.0.1:0");
        let _ = fixture.tick(&case, 1, None);
        let log = std::fs::read_to_string(root.join("fixture-gh.log")).unwrap();
        for path in [
            "/issues?state=open",
            "/pulls?state=open",
            "/commits/fixture-head/check-runs",
        ] {
            let call = log
                .lines()
                .find(|l| l.contains(path))
                .unwrap_or_else(|| panic!("{prefix}: missing {path}: {log}"));
            assert!(call.contains(&format!("repos/{slug}/")), "{prefix}: {call}");
            let host = call
                .split_once("--hostname ")
                .and_then(|(_, rest)| rest.split_whitespace().next());
            if path.contains("state=open") {
                assert_eq!(host, api.filter(|h| *h != "github.com"), "{prefix}: {call}");
            } else {
                assert_eq!(
                    host.unwrap_or("github.com"),
                    api.unwrap_or("github.com"),
                    "{prefix}: {call}"
                );
            }
        }
    }
}

/// #18139: on the direct chain a repo is resolved by its own gather, so one
/// the deadline skips costs no resolve.
#[test]
#[serial_test::serial]
fn a_direct_tick_resolves_no_repo_its_deadline_skips() {
    let case = FleetCapacityCase {
        truncate: true,
        ..Default::default()
    };
    let (mut fixture, _env) = worklist_fixture(&case);
    fixture.discovery = crate::discovery::Chain::standalone();

    let _ = fixture.tick(&case, 1, None);

    let resolved = fixture.roots.each_ref().map(|root| {
        std::fs::read_to_string(root.join("fixture-gh.log"))
            .unwrap_or_default()
            .contains("repo view")
    });
    assert_eq!(resolved, [true, false]);
}

/// #18139: past its deadline a worklist tick gathers its first repo only, so
/// it resolves and names no other.
#[test]
#[serial_test::serial]
fn a_worklist_tick_names_no_repo_its_deadline_skips() {
    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let case = FleetCapacityCase {
        truncate: true,
        ..Default::default()
    };
    let (mut fixture, _env) = worklist_fixture(&case);

    let report = fixture.tick(&case, 1, None);

    let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
    assert_eq!(named, [Some(vec![fixture.repos[0].to_ascii_lowercase()])]);
    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.repos, stats.repos_ok), (1, 1));
    let second = std::fs::read_to_string(fixture.roots[1].join("fixture-gh.log"));
    assert!(!second.unwrap_or_default().contains("repo view"));
}

/// #18139: with `GH_HOST` naming the pinned enterprise remote's host, `gh`
/// goes there by itself, but the checkout's own CI read asks `origin`. The
/// head's CI is read from the repo that listed it.
#[test]
#[serial_test::serial]
fn a_worklist_tick_reads_ci_from_the_forge_that_listed_the_head() {
    const ENTERPRISE: &str = "git.enterprise.example";
    let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
    let _mirror = crate::discovery::tests::LiveMirror::at(&base);
    let case = FleetCapacityCase::default();
    let (mut fixture, env) = worklist_fixture(&case);
    let _env = env.and_set("GH_HOST", Some(ENTERPRISE.as_ref()));
    let gh = fixture.roots[0].join("fixture-gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    let review = script.replace(r#"{"name":"loom:pr"}"#, r#"{"name":"loom:review-requested"}"#);
    assert_ne!(script, review);
    std::fs::write(&gh, review).unwrap();
    let _gh_bin = crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", &gh);
    let url = format!("https://{ENTERPRISE}/{}", fixture.repos[0]);
    for args in [
        ["remote", "add", "upstream", &url],
        ["config", "--local", "remote.upstream.gh-resolved", "base"],
    ] {
        let out = crate::test_git_helpers::git_out(&fixture.roots[0], &args);
        assert!(out.status.success());
    }

    let _ = fixture.tick(&case, 1, None);

    assert!(seen.lock().unwrap().is_empty(), "another forge's repo was disclosed");
    let log = std::fs::read_to_string(fixture.roots[0].join("fixture-gh.log")).unwrap();
    for read in [
        "/commits/fixture-head/check-runs",
        "/commits/fixture-head/status",
    ] {
        let calls: Vec<&str> = log.lines().filter(|l| l.contains(read)).collect();
        assert!(!calls.is_empty(), "{read}: {log}");
        let there = format!("--hostname {ENTERPRISE}");
        assert!(calls.iter().all(|l| l.contains(&there)), "{log}");
    }
    assert!(!log.contains("--hostname github.com"), "{log}");
}

/// A mirror whose fresh worklist has one review request, PR 7, per repo.
fn mirror_with_a_review_request() -> String {
    let body = |repos: &[String]| {
        let mut body = crate::discovery::tests::vouched(repos, 7);
        let now = chrono::Utc::now().to_rfc3339();
        for slug in repos {
            let repo = &mut body["repos"][slug];
            repo["watermark"]["served_at"] = now.clone().into();
            repo["watermark"]["last_reconciled_at"] = now.clone().into();
            repo["items"] = serde_json::json!([{
                "number": 7, "type": "pr", "state": "open", "draft": false,
                "labels": ["loom:review-requested"], "author_association": "OWNER",
                "head_ref": "fixture", "head_sha": "fixture-head", "head_repo": slug,
                "base_ref": "main"
            }]);
        }
        body
    };
    crate::discovery::tests::strict_mirror_of(|_| Duration::ZERO, body).0
}

/// A fork checkout must never reserve the fork's PR or let the fork's CI
/// decide admission after gathering a pinned upstream (#18139).
#[test]
#[serial_test::serial]
fn a_worklist_draw_keeps_the_pinned_upstream_through_claim_and_spawn_ci() {
    use crate::fleet_dispatch::proto::CLAIM_PATH;
    for host in ["github.com", "git.enterprise.example"] {
        let base = mirror_with_a_review_request();
        let _mirror = crate::discovery::tests::LiveMirror::at(&base);
        let case = FleetCapacityCase {
            halted: [false, true],
            ..Default::default()
        };
        let (mut fixture, _env) = worklist_fixture(&case);
        let root = fixture.roots[0].clone();
        let upstream = fixture.repos[0].clone();
        let git = |args: &[&str]| {
            assert!(crate::test_git_helpers::git_out(&root, args)
                .status
                .success());
        };
        git(&[
            "remote",
            "set-url",
            "origin",
            "https://github.com/fork-owner/another",
        ]);
        git(&[
            "remote",
            "add",
            "upstream",
            &format!("https://{host}/{upstream}"),
        ]);
        git(&["config", "remote.upstream.gh-resolved", "base"]);
        let gh = root.join("fixture-gh");
        let script = std::fs::read_to_string(&gh).unwrap()
            .replace("loom:pr", "loom:review-requested")
            .replace("  *) exit 1 ;;", r#"  *'/pulls/7'*) printf 'HTTP/2 200 OK\r\n\r\n%s\n' '{"head":{"sha":"spawn-head"},"base":{"ref":"main"}}' ;;
  *) exit 1 ;;"#);
        std::fs::write(&gh, script).unwrap();
        let _gh = crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", &gh);
        let report = fixture.tick(&case, 1, None);
        assert_eq!(report.discovery.unwrap().repos_ok, usize::from(host == "github.com"));
        let claims = fixture.captain.requests_to(CLAIM_PATH);
        if host == "github.com" {
            let judges: Vec<_> = claims.iter().filter(|c| c["step"] == "judge").collect();
            assert_eq!(judges.len(), 1, "{claims:?}");
            assert_eq!(judges[0]["repo"], upstream);
            assert_eq!(judges[0]["item"], 7);
        } else {
            assert!(claims.is_empty(), "a bare captain claim cannot name this host: {claims:?}");
        }
        // The fixture captain refuses claims, so exercise the live spawn gate
        // separately, including the base's protection rules.
        let registry = fixture.pool.get_or_provision(&root);
        let listed =
            crate::step_dispatch::gather::listing_target(&registry, BackendKind::Mirror).unwrap();
        let api = listed.host().unwrap_or("github.com").to_string();
        let target = (listed.gh_bin, listed.root_dir, listed.slug);
        let reading =
            crate::sweep_registry::step_spawn::ci_pending_at_spawn(&target, Some(&api), 7);
        assert_eq!(reading.head.as_deref(), Some("spawn-head"));
        let log = std::fs::read_to_string(root.join("fixture-gh.log")).unwrap();
        for path in [
            "commits/fixture-head/check-runs",
            "pulls/7",
            "rules/branches/main",
            "commits/spawn-head/check-runs",
            "commits/spawn-head/status",
        ] {
            assert!(
                log.lines()
                    .any(|l| l.contains(&format!("repos/{upstream}/{path}"))
                        && l.contains(&format!("--hostname {host}"))),
                "{host} {path}: {log}"
            );
        }
        assert!(!log.contains("repos/fork-owner/another/"), "{log}");
    }
}

/// #18139: after a rename `gh` names the repo by a name its pinned enterprise
/// remote does not have, and `origin` may have. Its rows, and every read of
/// them, still come from the enterprise host.
#[test]
#[serial_test::serial]
fn a_worklist_tick_keeps_a_renamed_enterprise_repo_on_its_host() {
    const ENTERPRISE: &str = "git.enterprise.example";
    for origin in [None, Some("https://github.com/fork-owner/app")] {
        let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
        let _mirror = crate::discovery::tests::LiveMirror::at(&base);
        let case = FleetCapacityCase::default();
        let (mut fixture, _env) = worklist_fixture(&case);
        let gh = fixture.roots[0].join("fixture-gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let review = script.replace(r#"{"name":"loom:pr"}"#, r#"{"name":"loom:review-requested"}"#);
        assert_ne!(script, review);
        std::fs::write(&gh, review).unwrap();
        let _gh_bin = crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", &gh);
        let previous = format!("https://{ENTERPRISE}/previous/app");
        let git = |args: &[&str]| {
            let out = crate::test_git_helpers::git_out(&fixture.roots[0], args);
            assert!(out.status.success());
        };
        git(&["remote", "add", "upstream", &previous]);
        git(&["config", "--local", "remote.upstream.gh-resolved", "base"]);
        if let Some(url) = origin {
            git(&["remote", "set-url", "origin", url]);
        }

        let report = fixture.tick(&case, 1, None);

        let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
        assert_eq!(named, [Some(vec![fixture.repos[1].to_ascii_lowercase()])], "{origin:?}");
        let stats = report.discovery.as_ref().unwrap();
        let key = format!("{ENTERPRISE}/{}", fixture.repos[0].to_ascii_lowercase());
        assert_eq!(stats.fallback_repos, [key], "{origin:?}");
        let log = std::fs::read_to_string(fixture.roots[0].join("fixture-gh.log")).unwrap();
        for read in [
            "/issues?state=open",
            "/pulls?state=open",
            "/commits/fixture-head/check-runs",
        ] {
            assert!(log.contains(read), "{origin:?}: {read}: {log}");
        }
        let there = format!("--hostname {ENTERPRISE}");
        // The stub is `LOOM_GH_BIN`, so the other repo's reads are logged too.
        let own = format!("repos/{}/", fixture.repos[0]);
        let mut reads = log.lines().filter(|l| l.contains(&own));
        assert!(reads.all(|l| l.contains(&there)), "{origin:?}: {log}");
    }
}

/// #18139: when the worklist fails and the fallback lists a repo's items but
/// not its PRs, a PR is what its current issue row says. An earlier worklist's
/// pull does not undo a freeze.
#[test]
#[serial_test::serial]
fn an_earlier_worklists_pull_does_not_override_a_live_freeze() {
    use crate::discovery::tests::LiveMirror;
    let base = mirror_with_a_review_request();
    let mut case = FleetCapacityCase {
        halted: [false, true],
        ..Default::default()
    };
    let (mut fixture, _env) = worklist_fixture(&case);
    // The second repo's PR is not frozen, so its row alone is drawn.
    let rows = [
        r#"{"name":"loom:review-requested"},{"name":"loom:frozen"}"#,
        r#"{"name":"loom:review-requested"}"#,
    ];
    for (root, labels) in fixture.roots.iter().zip(rows) {
        let gh = root.join("fixture-gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let partial = script
            .replace(r#"{"name":"loom:pr"}"#, labels)
            .replace("case \"$*\" in\n", "case \"$*\" in\n  *'/pulls?state=open'*) exit 1 ;;\n");
        assert_ne!(script, partial);
        std::fs::write(&gh, partial).unwrap();
    }
    // The first tick has no slot, so it only reads.
    fixture.max_concurrent = 0;
    {
        let _mirror = LiveMirror::at(&base);
        let report = fixture.tick(&case, 1, None);
        let stats = report.discovery.as_ref().unwrap();
        assert_eq!((stats.repos_ok, stats.items, stats.stale_repos), (1, 1, 0));
    }

    fixture.max_concurrent = 2;
    case.halted = [false, false];
    let (malformed, _seen) = crate::discovery::tests::strict_mirror_of(
        |_| Duration::ZERO,
        |_| serde_json::json!({ "repos": false }),
    );
    let _mirror = LiveMirror::at(&malformed);
    let report = fixture.tick(&case, 1, None);

    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.worklist_outcome, stats.repos_ok), (Some("error"), 0));
    assert!(report.listing_failed.is_empty(), "{:?}", report.listing_failed);
    let claims = fixture
        .captain
        .requests_to(crate::fleet_dispatch::proto::CLAIM_PATH);
    let claimed = |repo: &str| {
        claims
            .iter()
            .any(|c| c["item"] == 7 && c["repo"].as_str() == Some(repo))
    };
    assert!(!claimed(&fixture.repos[0]), "the frozen PR: {claims:?}");
    assert!(claimed(&fixture.repos[1]), "its current row is enough: {claims:?}");
}

/// #18139: when the worklist and the fallback both fail for a repo, the tick
/// draws nothing from it, though an earlier worklist's rows are minutes old.
#[test]
#[serial_test::serial]
fn a_repo_no_tier_answered_for_is_not_drawn_from_an_earlier_worklist() {
    use crate::discovery::tests::LiveMirror;
    let base = mirror_with_a_review_request();
    let mut case = FleetCapacityCase {
        halted: [false, true],
        ..Default::default()
    };
    let (mut fixture, _env) = worklist_fixture(&case);
    for root in &fixture.roots {
        let gh = root.join("fixture-gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let failing =
            script.replace("case \"$*\" in\n", "case \"$*\" in\n  *state=open*) exit 1 ;;\n");
        assert_ne!(script, failing);
        std::fs::write(&gh, failing).unwrap();
    }
    // The first tick has no slot, so it only reads.
    fixture.max_concurrent = 0;
    {
        let _mirror = LiveMirror::at(&base);
        let report = fixture.tick(&case, 1, None);
        let stats = report.discovery.as_ref().unwrap();
        assert_eq!((stats.repos_ok, stats.items, stats.stale_repos), (1, 1, 0));
    }

    fixture.max_concurrent = 2;
    case.halted = [false, false];
    // A port nothing listens on: the listener is dropped with the statement.
    let gone = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap();
    let gone = format!("http://{gone}");
    let _mirror = LiveMirror::at(&gone);
    let report = fixture.tick(&case, 1, None);

    let stats = report.discovery.as_ref().unwrap();
    assert_eq!((stats.worklist_outcome, stats.tier, stats.items), (Some("error"), "none", 0));
    assert_eq!(report.listing_failed.len(), 2, "{:?}", report.listing_failed);
    let claims = fixture
        .captain
        .requests_to(crate::fleet_dispatch::proto::CLAIM_PATH);
    assert!(claims.is_empty(), "{claims:?}");
}
