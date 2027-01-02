//! The step tick end to end: forge rows through the gather's builders, the
//! classifier and the weighing, into the tick with a fake spawner.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};

use super::*;
use crate::forge_listing::RestIssue;
use crate::observability::ops::dispatch::tick_result;
use crate::step_dispatch::gather::{build_inputs, draw_inputs, pull_from_row, IssueFacts};
use crate::step_dispatch::item_draw::{replay_record, weigh, ItemWeights, PoolKnobs, WeighContext};
use crate::step_dispatch::outcome_ledger::{
    classify, parse_outcome_line, Effect, LedgerConfig, OutcomeClass, OutcomeLedger, PostState,
    DEFAULT_NOOP_COOLDOWN,
};
use crate::work_finder::step_item::{self, HostInput, PullMarkers, RepoInput};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-14T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn row(number: u32, labels: &[&str], body: &str, pr: bool) -> RestIssue {
    RestIssue {
        number,
        title: None,
        labels: labels.iter().map(|l| (*l).to_string()).collect(),
        created_at: Some("2026-10-01T00:00:00Z".to_string()),
        updated_at: None,
        closed_at: None,
        state: "open".to_string(),
        body: Some(body.to_string()),
        author: None,
        author_association: None,
        is_pull_request: pr,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

/// One repo with an item at every stage, plus a claimed, a parked and an
/// operator-held one.
pub(crate) fn forge() -> Vec<RestIssue> {
    vec![
        row(1, &["loom:triage"], "", false),
        row(2, &["loom:curated"], "", false),
        row(3, &["loom:issue"], "", false),
        row(4, &["loom:building"], "", false),
        row(40, &["loom:review-requested"], "Closes #4", true),
        row(5, &["loom:building"], "", false),
        row(50, &["loom:changes-requested"], "Closes #5", true),
        row(6, &["loom:building"], "", false),
        row(60, &["loom:pr"], "Closes #6", true),
        row(7, &["loom:issue", "loom:building"], "", false),
        row(8, &["loom:issue", "loom:blocked"], "", false),
        row(9, &["loom:issue", "loom:operator"], "", false),
        row(10, &["loom:issue"], "", false),
        row(100, &["loom:review-requested", "loom:reviewing"], "Closes #10", true),
    ]
}

pub(crate) fn workspace(idx: usize, repo: &str, rows: &[RestIssue]) -> StepWorkspace {
    workspace_cooling(idx, repo, rows, Default::default(), "host-a")
}

/// [`workspace`] weighed on `host_id` (#7456).
fn workspace_on(idx: usize, repo: &str, rows: &[RestIssue], host_id: &str) -> StepWorkspace {
    workspace_cooling(idx, repo, rows, Default::default(), host_id)
}

/// [`workspace`] weighed against `cooldowns` on `host_id`, as the draw's
/// query returns them.
fn workspace_cooling(
    idx: usize,
    repo: &str,
    rows: &[RestIssue],
    cooldowns: crate::step_dispatch::outcome_ledger::StepCooldowns,
    host_id: &str,
) -> StepWorkspace {
    workspace_weighed(
        idx,
        repo,
        rows,
        cooldowns,
        host_id,
        (RepoInput::default(), IssueFacts::default()),
        false,
    )
}

/// [`workspace_cooling`] on `facts` in the repo `RepoInput` describes, with
/// the build back-off `engaged`.
fn workspace_weighed(
    idx: usize,
    repo: &str,
    rows: &[RestIssue],
    cooldowns: crate::step_dispatch::outcome_ledger::StepCooldowns,
    host_id: &str,
    facts: (RepoInput, IssueFacts),
    build_backoff_engaged: bool,
) -> StepWorkspace {
    let pulls = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| pull_from_row(r, PullMarkers::default()))
        .collect();
    let inputs = build_inputs(rows, pulls, &facts.1, facts.0, HostInput::default());
    let items = draw_inputs(step_item::classify(&inputs), rows, |_, _| None);
    let ctx = WeighContext {
        now: now(),
        build_backoff_engaged,
        pool_exhausted_roles: BTreeSet::new(),
        parked_roles: BTreeSet::new(),
        host_id: host_id.to_string(),
        workspace_idx: idx,
        cooldowns,
    };
    StepWorkspace {
        idx,
        repo: repo.to_string(),
        weight: 1,
        in_flight: 0,
        weighing: weigh(&items, &ctx, &ItemWeights::default()),
        halted: false,
        created_at: HashMap::new(),
        merge_slots: 1,
        merge_concurrency: 1,
        merge_eligible: 0,
        merges_in_flight: 0,
        writer_hold: None,
        spawn_pending: false,
        halt_cause: None,
        surfaces: Default::default(),
    }
}

/// Spawns everything except the items it is told to refuse, once each.
#[derive(Default)]
struct FakeSpawner {
    refuse: Vec<(u32, &'static str)>,
    refuse_all: Option<&'static str>,
    asked: Vec<(usize, u32, StepRole, u32)>,
    terms: Vec<Option<StepDrawTerms>>,
    /// Each request's `(item, story_points)` (#12957).
    points: Vec<(u32, Option<u32>)>,
    /// Each round's batch, as `(workspace, item)` (#12298).
    batches: Vec<Vec<(usize, u32)>>,
    /// Hold the spawns once this many batches ran (#12298).
    hold_after: Option<usize>,
    /// The hold [`Self::held`] names: the breaker's unless a test says else.
    hold_reason: Option<&'static str>,
    /// Refuse the first `.0` spawn calls, whatever their item, with `.1`.
    refuse_first: Option<(usize, &'static str)>,
}

impl StepSpawner for FakeSpawner {
    fn spawn(&mut self, idx: usize, request: &StepSpawnRequest) -> SpawnResult {
        self.asked
            .push((idx, request.item, request.role, request.draw_attempt));
        self.terms.push(request.draw);
        self.points.push((request.item, request.story_points));
        if let Some(reason) = self.refuse_all {
            return SpawnResult::Refused(reason.to_string());
        }
        if let Some((n, reason)) = self.refuse_first {
            if self.asked.len() <= n {
                return SpawnResult::Refused(reason.to_string());
            }
        }
        if let Some(i) = self.refuse.iter().position(|(n, _)| *n == request.item) {
            let (_, reason) = self.refuse.remove(i);
            return SpawnResult::Refused(reason.to_string());
        }
        SpawnResult::Spawned
    }

    fn held(&mut self) -> Option<&'static str> {
        self.hold_after
            .is_some_and(|n| self.batches.len() >= n)
            .then_some(self.hold_reason.unwrap_or(HOLD_RATE_LIMIT_BREAKER))
    }

    fn spawn_batch(&mut self, batch: &[(usize, StepSpawnRequest)]) -> Vec<SpawnResult> {
        self.batches
            .push(batch.iter().map(|(idx, r)| (*idx, r.item)).collect());
        // Answer in batch order, as the trait requires, after "running"
        // them back to front: the order the work finished in is not the
        // order the tick sees.
        let mut answers: Vec<(usize, SpawnResult)> = batch
            .iter()
            .enumerate()
            .rev()
            .map(|(pos, (idx, r))| (pos, self.spawn(*idx, r)))
            .collect();
        answers.sort_by_key(|(pos, _)| *pos);
        answers.into_iter().map(|(_, r)| r).collect()
    }
}

fn seed() -> SeedBase {
    SeedBase {
        minute: 29_340_000,
        host: "host-a".to_string(),
        tick_counter: 3,
    }
}

fn limits(free_slots: usize) -> StepTickLimits {
    StepTickLimits {
        free_slots,
        spawn_concurrency: 1,
        fallback: false,
    }
}

fn run_with(
    workspaces: Vec<StepWorkspace>,
    limits: StepTickLimits,
    spawner: &mut FakeSpawner,
) -> StepTick {
    run_knobs(workspaces, limits, PoolKnobs::default(), spawner)
}

fn run_knobs(
    workspaces: Vec<StepWorkspace>,
    limits: StepTickLimits,
    knobs: PoolKnobs,
    spawner: &mut FakeSpawner,
) -> StepTick {
    run(workspaces, limits, &seed(), &knobs, spawner)
}

#[test]
fn incompatible_builder_helper_leaves_the_slot_for_a_curator_until_repaired() {
    use crate::step_dispatch::driver::exclude_incompatible_builders;
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};

    let dir = tempfile::tempdir().unwrap();
    let scripts = dir.path().join(".loom/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let helper = scripts.join("worktree.sh");
    let registry = SweepRegistry::shared(SweepRegistryConfig::new(dir.path().to_path_buf()));
    let mut rows = vec![row(1, &["loom:triage"], "", false)];
    rows.extend((2..=65).map(|n| row(n, &["loom:issue"], "", false)));

    let draw = |rows: &[RestIssue]| {
        let mut ws = workspace(0, "acme/one", rows);
        exclude_incompatible_builders(&mut ws.weighing, &registry);
        let mut spawner = FakeSpawner::default();
        let tick = run_with(vec![ws], limits(1), &mut spawner);
        assert_eq!(tick.draws, 1);
        assert_eq!(tick.report.dispatched, 1);
        assert!(tick.passes.is_empty());
        (tick.report, spawner.asked)
    };

    std::fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
    let (report, asked) = draw(&rows);
    assert_eq!(asked, [(0, 1, StepRole::Curator, 1)]);
    assert_eq!(report.depth[0].excluded["install_incompatible"], 64);
    assert_eq!(report.skipped_host_constraint, 64);
    assert_eq!(report.errors, 0);
    // A helper changed after selection has the same scheduling reason at spawn.
    assert_eq!(disposition_of("install_incompatible"), Qd::HostConstraint);
    assert_eq!(refusal_skip("install_incompatible"), PickSkipReason::HostConstraint);

    std::fs::write(helper, crate::install_compat::STRICT_BUILDER_CAPABILITY).unwrap();
    let (report, asked) = draw(&rows[1..]); // The Curator already ran.
    assert_eq!(report.depth[0].pool["builder"], 64);
    assert_eq!(asked[0].2, StepRole::Builder);
}

#[test]
fn every_stage_gets_its_step_and_claimed_and_parked_items_are_skipped() {
    let mut spawner = FakeSpawner {
        refuse: vec![(3, "claimed")],
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &forge())], limits(10), &mut spawner);
    let asked: BTreeSet<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(
        asked,
        BTreeSet::from([
            (1, StepRole::Curator),
            (2, StepRole::ChampionPromote),
            (3, StepRole::Builder),
            (40, StepRole::Judge),
            (50, StepRole::Doctor),
            (60, StepRole::ChampionMerge),
        ])
    );
    // 3's claim was refused: a pass, counted, and its row says so.
    assert_eq!(tick.report.dispatched, 5);
    assert_eq!(tick.passes.get("claimed"), Some(&1));
    let row3 = tick
        .report
        .queue
        .iter()
        .find(|r| r.key.number == 3)
        .unwrap();
    assert_eq!(row3.disposition, Some(Qd::LeaseHeld));
    // Claimed (7, 100), parked (8) and operator-held (9) items never reach
    // the spawner and are counted by reason; every pooled row names its step.
    assert!(tick.report.skipped_in_flight >= 2);
    assert!(tick.report.skipped_labeled >= 2);
    assert!(tick.report.queue.iter().all(|r| r.step.is_some()));
    // The record names the repo it seeded with, and replays.
    let record = tick.report.item_draw.as_ref().unwrap();
    assert!(record.draws.iter().all(|d| d.repo == "acme/one"));
    assert_eq!(record.repos.len(), 1);
    let replayed = replay_record(record).unwrap();
    assert_eq!(replayed.len(), 6);
}

/// #16248: an issue pinned to other hosts (#7456) never enters a tick's draw
/// on this host — the spawner is never asked, so there is no claim flip, no
/// lease record and no cooldown — and the skip is counted and on the record.
/// A captain's offer cannot take it past the gate. On a host it names, it
/// draws like any other issue.
#[test]
fn a_host_pinned_issue_is_never_drawn_on_another_host_and_drawn_on_a_named_one() {
    let rows = vec![
        row(1, &["loom:issue"], "<!-- loom:requires-host=loom-worker-2 -->", false),
        row(2, &["loom:issue"], "", false),
    ];
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![workspace_on(0, "acme/one", &rows, "loom-crew-7")],
        limits(10),
        &mut spawner,
    );
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.report.skipped_host_constraint, 1);
    let asked: Vec<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(asked, vec![(2, StepRole::Builder)]);
    assert!(tick.report.queue.iter().all(|r| r.key.number != 1));
    let record = tick.report.item_draw.as_ref().unwrap();
    let skipped: Vec<_> = record
        .excluded
        .iter()
        .filter(|e| e.reason == "host_constraint")
        .map(|e| (e.repo.as_str(), e.skip_reason, e.count))
        .collect();
    assert_eq!(skipped, vec![("acme/one", PickSkipReason::HostConstraint, 1)]);
    let depth = tick
        .report
        .depth
        .iter()
        .find(|d| d.repo == "acme/one")
        .unwrap();
    assert_eq!(depth.excluded.get("host_constraint"), Some(&1));

    // An offer is taken from the pool, which the pinned issue never entered.
    let mut spawner = FakeSpawner::default();
    let tick = run_with_offers(
        vec![workspace_on(0, "acme/one", &rows, "loom-crew-7")],
        limits(10),
        &seed(),
        &PoolKnobs::default(),
        &mut spawner,
        &[Offer {
            repo: "acme/one".into(),
            item: 1,
            role: StepRole::Builder,
        }],
    );
    assert!(!spawner.asked.iter().any(|a| a.1 == 1), "an offer cannot skip the gate");
    assert_eq!(tick.report.dispatched, 1);

    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![workspace_on(0, "acme/one", &rows, "loom-worker-2")],
        limits(10),
        &mut spawner,
    );
    assert_eq!(tick.report.skipped_host_constraint, 0);
    let asked: BTreeSet<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(asked, BTreeSet::from([(1, StepRole::Builder), (2, StepRole::Builder)]));
}

#[test]
fn a_refused_claim_redraws_within_the_slot() {
    let rows = vec![
        row(1, &["loom:triage"], "", false),
        row(2, &["loom:triage"], "", false),
        row(3, &["loom:triage"], "", false),
    ];
    let mut spawner = FakeSpawner::default();
    // Find the draw order, then refuse the first two picks.
    run_with(vec![workspace(0, "acme/one", &rows)], limits(3), &mut spawner);
    let order: Vec<u32> = spawner.asked.iter().map(|a| a.1).collect();
    let mut spawner = FakeSpawner {
        refuse: vec![(order[0], "claimed"), (order[1], "claim_lost")],
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    let attempts: Vec<(u32, u32)> = spawner.asked.iter().map(|a| (a.1, a.3)).collect();
    assert_eq!(attempts, vec![(order[0], 1), (order[1], 2), (order[2], 3)]);
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.passes.values().sum::<usize>(), 2);
}

#[test]
fn a_slot_gives_up_after_eight_draws_and_a_tick_after_thirty_two_passes() {
    let rows: Vec<RestIssue> = (1..=60)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_all: Some("pool_exhausted"),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(spawner.asked.len(), MAX_DRAWS_PER_SLOT as usize);
    assert_eq!(tick.report.dispatched, 0);

    let mut spawner = FakeSpawner {
        refuse_all: Some("claimed"),
        ..FakeSpawner::default()
    };
    run_with(vec![workspace(0, "acme/one", &rows)], limits(10), &mut spawner);
    assert_eq!(spawner.asked.len(), MAX_PASSES_PER_TICK as usize);
}

#[test]
fn a_halted_workspace_is_never_drawn() {
    let mut spawner = FakeSpawner::default();
    let mut ws = workspace(0, "acme/one", &forge());
    ws.halted = true;
    let tick = run_with(vec![ws], limits(4), &mut spawner);
    assert!(spawner.asked.is_empty());
    assert!(tick
        .report
        .queue
        .iter()
        .all(|r| r.disposition == Some(Qd::WorkspaceHalted)));
}

/// #14560: the pre-draw report reaches `on_listed` exactly once, before
/// the first spawn, with every pooled row unresolved and the holds the draw
/// knows before it (a halted workspace) already on its rows; the completion
/// report is the one that carries the draws' answers.
#[test]
fn the_listed_report_precedes_the_first_spawn_with_the_pool_undrawn() {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Refuses every spawn as a lost claim, so the slot redraws and the
    /// tick makes several attempts, each recorded after the hook's call.
    struct Recording {
        events: Rc<RefCell<Vec<&'static str>>>,
    }
    impl StepSpawner for Recording {
        fn spawn(&mut self, _: usize, _: &StepSpawnRequest) -> SpawnResult {
            self.events.borrow_mut().push("spawn");
            SpawnResult::Refused("claim_lost".to_string())
        }
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let mut spawner = Recording {
        events: Rc::clone(&events),
    };
    let halted = workspace(1, "acme/held", &forge());
    let halted_rows = halted.weighing.pool.len();
    let mut halted = halted;
    halted.halted = true;
    let open = workspace(0, "acme/one", &forge());
    let open_rows = open.weighing.pool.len();
    let mut listed = None;
    let tick = run_with_role_holds(
        vec![open, halted],
        limits(4),
        &seed(),
        &PoolKnobs::default(),
        &mut spawner,
        &[],
        &BTreeSet::new(),
        &mut |report| {
            events.borrow_mut().push("listed");
            assert!(listed.is_none(), "the hook runs once");
            listed = Some(report.clone());
        },
    );
    let events = events.borrow();
    assert_eq!(events.first(), Some(&"listed"), "{events:?}");
    assert_eq!(events.iter().filter(|e| **e == "listed").count(), 1);
    assert!(
        events.iter().filter(|e| **e == "spawn").count() >= 2,
        "the draws ran after it: {events:?}"
    );

    let listed = listed.expect("the hook ran");
    assert_eq!(listed.queue.len(), open_rows + halted_rows);
    assert!(listed
        .queue
        .iter()
        .filter(|r| r.key.workspace_idx == 0)
        .all(|r| r.disposition.is_none()));
    assert!(listed
        .queue
        .iter()
        .filter(|r| r.key.workspace_idx == 1)
        .all(|r| r.disposition == Some(Qd::WorkspaceHalted)));
    assert_eq!(listed.dispatched, 0);
    assert!(
        tick.report.queue.iter().all(|r| r.disposition.is_some()),
        "the completion report resolves every row"
    );
}

#[test]
fn live_claims_leave_the_pool_as_claimed_and_a_peer_merge_as_merge_in_flight() {
    let mut ws = workspace(0, "acme/one", &forge());
    let before = ws.weighing.pool.len();
    let claims = DrawClaims {
        items: std::collections::HashSet::from([1, 40]),
        merges_in_flight: vec![(61, "peer".to_string())],
        ..DrawClaims::default()
    };
    let claimed_before = ws
        .weighing
        .excluded
        .get(&crate::step_dispatch::item_draw::Exclusion::Pass(PassReason::Claimed))
        .copied()
        .unwrap_or(0);
    exclude_claimed(&mut ws.weighing, &claims);
    let left: BTreeSet<u32> = ws.weighing.pool.iter().map(Candidate::target).collect();
    // 1 (this host or a peer runs it), 40 (likewise) and the merge of 60
    // (a peer merges #61 in this repo) are out; the rest stay.
    assert_eq!(left, BTreeSet::from([2, 3, 50]));
    assert_eq!(ws.weighing.pool.len(), before - 3);
    let claimed_after = ws.weighing.excluded
        [&crate::step_dispatch::item_draw::Exclusion::Pass(PassReason::Claimed)];
    assert_eq!(claimed_after, claimed_before + 2);
    // #12494: the merge is counted on its own, so the tick can report it.
    assert_eq!(
        ws.weighing.excluded[&crate::step_dispatch::item_draw::Exclusion::MergeInFlight],
        1
    );
}

/// `n` approved PRs (Champion merges) and one triage issue.
fn merges_and_a_curator(n: u32) -> Vec<RestIssue> {
    let mut rows = vec![row(1, &["loom:triage"], "", false)];
    for i in 0..n {
        let issue = 10 + i;
        rows.push(row(issue, &["loom:building"], "", false));
        rows.push(row(100 + i, &["loom:pr"], &format!("Closes #{issue}"), true));
    }
    rows
}

fn merge_steps(w: &StepWorkspace) -> usize {
    w.weighing
        .pool
        .iter()
        .filter(|c| is_merge_step(c.step))
        .count()
}

#[test]
fn a_repo_with_a_merge_in_flight_spends_no_draw_or_pass_on_its_merges() {
    // #12494: repo 0 has a merge in flight (this host's or a peer's) and six
    // more approved PRs; repo 1 has none. Repo 0's merges leave the pool
    // before the draw: no draw, no pass, counted as deferred. Repo 1's
    // items, and repo 0's other steps, are drawn as usual.
    let mut busy = workspace(0, "acme/busy", &merges_and_a_curator(6));
    assert_eq!(merge_steps(&busy), 6);
    let claims = DrawClaims {
        items: std::collections::HashSet::new(),
        merges_in_flight: vec![(999, "peer".to_string())],
        ..DrawClaims::default()
    };
    exclude_claimed(&mut busy.weighing, &claims);
    assert_eq!(merge_steps(&busy), 0);
    let idle = workspace(1, "acme/idle", &merges_and_a_curator(2));

    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![busy, idle], limits(10), &mut spawner);
    assert!(
        !spawner
            .asked
            .iter()
            .any(|a| a.0 == 0 && a.2 == StepRole::ChampionMerge),
        "a merge-blocked item reached the spawner: {:?}",
        spawner.asked
    );
    // Repo 0's curator, and one of repo 1's merges and its curator: repo 1
    // spawned a merge, so its second merge is deferred too.
    assert_eq!(tick.report.dispatched, 3, "{:?}", spawner.asked);
    assert!(spawner
        .asked
        .iter()
        .any(|a| a.0 == 1 && a.2 == StepRole::ChampionMerge));
    assert!(spawner
        .asked
        .iter()
        .any(|a| a.0 == 1 && a.2 == StepRole::Curator));
    assert!(spawner
        .asked
        .iter()
        .any(|a| a.0 == 0 && a.2 == StepRole::Curator));
    // No pass at all, and no draw beyond the spawns.
    assert!(tick.passes.is_empty(), "{:?}", tick.passes);
    assert_eq!(tick.draws, 3);
    assert_eq!(tick.merge_deferred, 6 + 1);
    assert_eq!(tick.draws_unspawned, 0);
    assert_eq!(tick.stop, TickStop::PoolDrained);
    // Every merge row of repo 0 reads as someone else's work, not capacity.
    let record = tick.report.item_draw.as_ref().unwrap();
    let excluded = |reason: &str| {
        record
            .excluded
            .iter()
            .find(|e| e.repo == "acme/busy" && e.reason == reason)
            .map(|e| e.count)
    };
    assert_eq!(excluded("merge_in_flight"), Some(6));
    assert!(record
        .excluded
        .iter()
        .all(|e| e.reason != format!("refused_{PASS_MERGE}")));
    replay_record(record).unwrap();
}

#[test]
fn a_merge_spawned_mid_tick_defers_the_repos_other_merges() {
    // #12494: a serial tick over one repo with five approved PRs and a
    // curator item. The first merge spawned takes the other four out of the
    // pool at once: they are never drawn, spend no pass, and are reported.
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![workspace(0, "acme/one", &merges_and_a_curator(5))],
        limits(10),
        &mut spawner,
    );
    let merges = spawner
        .asked
        .iter()
        .filter(|a| a.2 == StepRole::ChampionMerge)
        .count();
    assert_eq!(merges, 1, "{:?}", spawner.asked);
    assert_eq!(tick.report.dispatched, 2);
    assert_eq!(tick.draws, 2);
    assert!(tick.passes.is_empty(), "{:?}", tick.passes);
    assert_eq!(tick.merge_deferred, 4);
    assert_eq!(tick.stop, TickStop::PoolDrained);
    // The deferred rows say why, rather than waiting on capacity.
    let deferred_rows = tick
        .report
        .queue
        .iter()
        .filter(|r| r.detail.as_deref() == Some(PASS_MERGE))
        .count();
    assert_eq!(deferred_rows, 4);
    assert!(tick
        .report
        .queue
        .iter()
        .filter(|r| r.detail.as_deref() == Some(PASS_MERGE))
        .all(|r| r.disposition == Some(Qd::LeaseHeld)));
    // The record names the partial closure and still replays.
    let record = tick.report.item_draw.as_ref().unwrap();
    assert_eq!(record.closures.len(), 1);
    assert_eq!(
        record.closures[0].steps,
        vec![
            "champion_merge".to_string(),
            "champion_hold_reevaluate".to_string()
        ]
    );
    let deferred = record
        .excluded
        .iter()
        .find(|e| e.reason == format!("deferred_{PASS_MERGE}"))
        .unwrap();
    assert_eq!(deferred.count, 4);
    assert_eq!(replay_record(record).unwrap().len(), 2);
}

/// `ws` allowed `n` merges at once with `in_flight` already running.
fn merge_lane(mut ws: StepWorkspace, n: usize, in_flight: usize) -> StepWorkspace {
    ws.merge_concurrency = n;
    ws.merges_in_flight = in_flight;
    ws.merge_slots = n.saturating_sub(in_flight);
    ws
}

#[test]
fn a_merge_concurrency_of_two_spawns_two_merges_then_defers_the_rest() {
    // #13026: with `champion.mergeConcurrencyPerRepo = 2` the repo's merge
    // steps close only once the second merge is spawned.
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![merge_lane(
            workspace(0, "acme/one", &merges_and_a_curator(5)),
            2,
            0,
        )],
        limits(10),
        &mut spawner,
    );
    let merges = spawner
        .asked
        .iter()
        .filter(|a| a.2 == StepRole::ChampionMerge)
        .count();
    assert_eq!(merges, 2, "{:?}", spawner.asked);
    assert_eq!(tick.report.dispatched, 3);
    assert_eq!(tick.merge_deferred, 3);
    assert_eq!(tick.merge_concurrency, 2);
    assert_eq!(tick.merges_in_flight, 2);
    assert!(tick.passes.is_empty(), "{:?}", tick.passes);
}

#[test]
fn a_merge_already_in_flight_leaves_one_slot_at_a_concurrency_of_two() {
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![merge_lane(
            workspace(0, "acme/one", &merges_and_a_curator(5)),
            2,
            1,
        )],
        limits(10),
        &mut spawner,
    );
    let merges = spawner
        .asked
        .iter()
        .filter(|a| a.2 == StepRole::ChampionMerge)
        .count();
    assert_eq!(merges, 1, "{:?}", spawner.asked);
    assert_eq!(tick.merges_in_flight, 2);
}

#[test]
fn exclude_claimed_defers_merges_only_when_the_lane_is_full() {
    let in_flight = |n: usize, limit: usize| DrawClaims {
        items: std::collections::HashSet::new(),
        merges_in_flight: (0..n)
            .map(|i| (900 + i as u32, "peer".to_string()))
            .collect(),
        merge_concurrency: limit,
    };
    let merges_left = |claims: DrawClaims| {
        let mut ws = workspace(0, "acme/one", &merges_and_a_curator(3));
        exclude_claimed(&mut ws.weighing, &claims);
        merge_steps(&ws)
    };
    // Unset (0) reads as 1: one merge in flight fills the lane.
    assert_eq!(merges_left(in_flight(1, 0)), 0);
    assert_eq!(merges_left(in_flight(1, 1)), 0);
    // Two allowed: one in flight leaves the lane open, two fill it.
    assert_eq!(merges_left(in_flight(1, 2)), 3);
    assert_eq!(merges_left(in_flight(2, 2)), 0);
    assert_eq!(merges_left(in_flight(0, 1)), 3);
}

#[test]
fn a_hold_reevaluation_stays_serialised_behind_the_repos_merge() {
    // #12494 asked whether `champion_hold_reevaluate` needs the repo's merge
    // lock. It does: it runs the Champion merge role and can merge the PR
    // (see `MERGE_STEPS`). So a merge in flight defers it, before the draw
    // and after a merge this tick spawned, like any other merge step.
    use crate::work_finder::step_item::Step;
    assert!(is_merge_step(Step::ChampionHoldReevaluate));
    assert_eq!(StepRole::from(Step::ChampionHoldReevaluate), StepRole::ChampionMerge);
    let as_hold = |mut w: StepWorkspace, pr: u32| {
        for c in &mut w.weighing.pool {
            if c.target() == pr {
                c.step = Step::ChampionHoldReevaluate;
            }
        }
        w
    };
    // Before the draw: a peer's merge in flight takes it out.
    let mut ws = as_hold(workspace(0, "acme/one", &merges_and_a_curator(2)), 100);
    exclude_claimed(
        &mut ws.weighing,
        &DrawClaims {
            items: std::collections::HashSet::new(),
            merges_in_flight: vec![(101, "peer".to_string())],
            ..DrawClaims::default()
        },
    );
    assert!(ws
        .weighing
        .pool
        .iter()
        .all(|c| c.step != Step::ChampionHoldReevaluate));
    // Mid-tick: the ordinary merge goes first and the recheck is deferred.
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![as_hold(
            workspace(0, "acme/one", &merges_and_a_curator(2)),
            100,
        )],
        limits(10),
        &mut spawner,
    );
    let merges = spawner
        .asked
        .iter()
        .filter(|a| a.2 == StepRole::ChampionMerge)
        .count();
    assert_eq!(merges, 1, "{:?}", spawner.asked);
    assert!(spawner.asked.iter().any(|a| a.1 == 101));
    assert_eq!(tick.merge_deferred, 1);
    assert!(tick.passes.is_empty());
}

#[test]
fn a_refused_ordinary_merge_leaves_the_slot_for_a_recheck_in_the_same_tick() {
    let mut ws = workspace(
        0,
        "acme/one",
        &[
            row(1, &["loom:pr"], "", true),
            row(2, &["loom:pr"], "", true),
        ],
    );
    let hold = &mut ws.weighing.pool[0];
    hold.step = Step::ChampionHoldReevaluate;
    hold.item.verdict = step_item::Verdict::Step(hold.step);
    // Even without fingerprints the queue knows which step it requested.
    let mut spawner = FakeSpawner {
        refuse: vec![(2, REFUSAL_CAPTAIN_COOLDOWN)],
        ..Default::default()
    };
    let tick = run_with(vec![ws], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.merge_deferred, 0);
    let record = tick.report.item_draw.unwrap();
    let picks = replay_record(&record).unwrap();
    assert_eq!(picks.iter().map(|p| p.pr).collect::<Vec<_>>(), [Some(2), Some(1)]);
}

#[test]
fn a_refused_draw_is_counted_on_the_record() {
    let mut spawner = FakeSpawner {
        refuse: vec![(3, "claim_lost")],
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &forge())], limits(10), &mut spawner);
    let record = tick.report.item_draw.unwrap();
    let refused = record
        .excluded
        .iter()
        .find(|e| e.reason == "refused_claim_lost")
        .unwrap();
    assert_eq!((refused.repo.as_str(), refused.count), ("acme/one", 1));
    assert_eq!(refused.skip_reason, PickSkipReason::InFlight);
}

/// #12410: a `claim_lost` refusal is a counted pass, and the draw behind it
/// is a draw taken: the tick span reads both from the tick.
#[test]
fn claim_lost_refusals_are_counted_as_passes_and_draws() {
    let mut spawner = FakeSpawner {
        refuse: vec![(3, "claim_lost")],
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &forge())], limits(10), &mut spawner);
    assert_eq!(tick.passes.get("claim_lost"), Some(&1));
    assert!(tick.draws > 1, "{} draws", tick.draws);
}

/// #12410: a lost claim is cheap. Forty lost claims in a row spend neither the
/// tick's passes nor (for the first sixteen) a slot's draws, so the tick
/// still spawns; forty real refusals (`claimed`) spend the pass budget and
/// spawn nothing.
#[test]
fn claim_lost_refusals_do_not_exhaust_the_tick_passes() {
    let rows: Vec<RestIssue> = (1..=60)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((40, "claim_lost")),
        ..FakeSpawner::default()
    };
    let lost = run_with(vec![workspace(0, "acme/one", &rows)], limits(10), &mut spawner);
    // Slot 1: 16 free losses + 8 charged; slots 2 and 3: 8 charged each (the
    // free ones are spent); slots 4..10 spawn.
    assert_eq!(lost.passes.get("claim_lost"), Some(&40), "every loss is still counted");
    assert_eq!(lost.report.dispatched, 7);
    assert_eq!(lost.stop, TickStop::SlotDraws);
    assert_eq!(lost.draws, 47);

    let mut spawner = FakeSpawner {
        refuse_first: Some((40, "claimed")),
        ..FakeSpawner::default()
    };
    let claimed = run_with(vec![workspace(0, "acme/one", &rows)], limits(10), &mut spawner);
    assert_eq!(spawner.asked.len(), MAX_PASSES_PER_TICK as usize);
    assert_eq!(claimed.report.dispatched, 0);
    assert_eq!(claimed.stop, TickStop::PassLimit);
}

/// #12410: a few lost claims cost the slot nothing: it redraws at once and
/// keeps its numbering, and the lost item never comes back in the tick.
#[test]
fn a_lost_claim_redraws_without_spending_the_slot() {
    let rows: Vec<RestIssue> = (1..=20)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((10, "claim_lost")),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    // Ten losses exceed the slot's eight draws, but none is charged.
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.stop, TickStop::Filled);
    let attempts: Vec<u32> = spawner.asked.iter().map(|a| a.3).collect();
    assert_eq!(attempts, (1..=11).collect::<Vec<u32>>());
    let items: BTreeSet<u32> = spawner.asked.iter().map(|a| a.1).collect();
    assert_eq!(items.len(), 11, "a lost item is never redrawn in the tick");
}

/// #12410: the tick names why its draw loop stopped and how many slots it
/// could fill.
#[test]
fn the_tick_names_its_stop_and_budget() {
    let rows: Vec<RestIssue> = (1..=12)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let ws = || vec![workspace(0, "acme/one", &rows)];
    let tick_of = |limits: StepTickLimits| run_with(ws(), limits, &mut FakeSpawner::default());
    let filled = tick_of(limits(4));
    assert_eq!((filled.stop, filled.budget, filled.report.dispatched), (TickStop::Filled, 4, 4));
    let drained = tick_of(limits(30));
    assert_eq!((drained.stop, drained.budget), (TickStop::PoolDrained, 30));
    assert_eq!(drained.report.dispatched, 12);
    assert_eq!(tick_of(limits(0)).stop, TickStop::NoSlots);
    assert_eq!(TickStop::PassLimit.as_str(), "pass_limit");
}

/// #12048: a workspace missing the role's command reads as blocked in the
/// pick decision, not as a dispatch error.
#[test]
fn a_missing_role_command_reads_as_workspace_commands_missing() {
    assert_eq!(disposition_of("workspace_commands_missing"), Qd::WorkspaceCommandsMissing);
}

/// #16709: a second-review Judge step refused because the draw admitted an
/// excluded runtime (`runtime_excluded`) is a host constraint, like
/// `runtime_rejected`: on a single-runtime host it waits for another runtime
/// or host, and never counts as a dispatch error.
#[test]
fn a_runtime_excluded_refusal_is_a_host_constraint_not_an_error() {
    assert_eq!(disposition_of("runtime_excluded"), Qd::HostConstraint);
    assert_eq!(disposition_of("runtime_excluded"), disposition_of("runtime_rejected"));
    assert_eq!(refusal_skip("runtime_excluded"), PickSkipReason::Quota);
    let rows: Vec<RestIssue> = (1..=4)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((1, "runtime_excluded")),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.report.errors, 0, "an excluded runtime is not a dispatch error");
    assert!(tick
        .report
        .queue
        .iter()
        .any(|r| r.disposition == Some(Qd::HostConstraint)
            && r.detail.as_deref() == Some("runtime_excluded")));
}

fn many(n: u32) -> Vec<RestIssue> {
    (1..=n)
        .map(|i| row(i, &["loom:triage"], "", false))
        .collect()
}

/// #12185: one pool across the workspaces. Each draw names its item's repo,
/// carries the repo terms (`n_items`, `in_flight_repo`) to the spawn request,
/// and the whole record replays.
#[test]
fn one_pool_spans_the_workspaces_and_the_record_replays() {
    let mut spawner = FakeSpawner::default();
    let mut busy = workspace(1, "acme/two", &many(3));
    busy.in_flight = 4;
    busy.weight = 16;
    let tick = run_knobs(
        vec![workspace(0, "acme/one", &many(30)), busy],
        limits(12),
        PoolKnobs {
            backlog_exponent: 0.5,
            busy_exponent: 1.0,
        },
        &mut spawner,
    );
    let repos: BTreeSet<usize> = spawner.asked.iter().map(|a| a.0).collect();
    assert_eq!(repos, BTreeSet::from([0, 1]), "both repos drew from the one pool");
    let record = tick.report.item_draw.as_ref().unwrap();
    assert_eq!(record.seed_scheme, "loom-draw/v3");
    assert_eq!(
        record
            .repos
            .iter()
            .map(|r| (r.repo.as_str(), r.weight, r.in_flight, r.items))
            .collect::<Vec<_>>(),
        vec![("acme/one", 1, 0, 30), ("acme/two", 16, 4, 3)]
    );
    // The spawn request, and so the step span, carries the weight terms.
    for (asked, terms) in spawner.asked.iter().zip(&spawner.terms) {
        let terms = terms.expect("a drawn step carries its terms");
        let (items, in_flight) = if asked.0 == 0 { (30, 0) } else { (3, 4) };
        assert!(terms.weight > 0 && terms.weight <= terms.total_weight);
        assert_eq!(terms.in_flight_repo, in_flight);
        assert!(terms.repo_items <= items, "the repo's pool shrinks as it is drawn");
    }
    assert_eq!(replay_record(record).unwrap().len(), tick.draws);
    // The old workspace draw is gone.
    assert!(tick.report.workspace_draw.is_none());
}

#[test]
fn a_zero_weight_workspace_is_never_drawn() {
    let mut spawner = FakeSpawner::default();
    let mut off = workspace(0, "acme/off", &many(5));
    off.weight = 0;
    let tick = run_with(vec![off, workspace(1, "acme/on", &many(5))], limits(8), &mut spawner);
    assert!(spawner.asked.iter().all(|a| a.0 == 1), "{:?}", spawner.asked);
    assert_eq!(tick.report.dispatched, 5, "the repo that is on drains, no more");
    // Off is held, not waiting: neither starved nor idle with work.
    let off: Vec<_> = tick
        .report
        .queue
        .iter()
        .filter(|r| r.key.workspace_idx == 0)
        .collect();
    assert_eq!(off.len(), 5);
    for row in off {
        assert_eq!(row.disposition, Some(Qd::WorkspaceHalted));
        assert_eq!(row.detail.as_deref(), Some(HaltCause::WeightZero.as_str()));
    }
    assert_eq!((tick.report.deferred_capacity, tick.report.skipped_labeled), (0, 0));
    assert_eq!(crate::observability::ops::turnaround::waiting_ready(&tick.report), 0);
}

/// A hold charges no wait to a weight-0 repo's rows: neither its own writer
/// hold nor a fleet write refusal another repo met.
#[test]
fn a_hold_leaves_a_zero_weight_workspace_halted() {
    let weight_zero = |tick: &StepTick| {
        tick.report
            .queue
            .iter()
            .filter(|r| r.key.workspace_idx == 0)
            .filter(|r| r.disposition == Some(Qd::WorkspaceHalted))
            .filter(|r| r.detail.as_deref() == Some(HaltCause::WeightZero.as_str()))
            .count()
    };
    let off = || {
        let mut off = workspace(0, "acme/off", &many(5));
        off.weight = 0;
        off
    };

    let mut held = off();
    held.writer_hold =
        Some(WriterHold::from_reset(now().timestamp() + 600, now().timestamp()).unwrap());
    let tick = run_with(vec![held], limits(8), &mut FakeSpawner::default());
    assert_eq!((weight_zero(&tick), tick.report.deferred_capacity), (5, 0));
    assert_eq!(crate::observability::ops::turnaround::waiting_ready(&tick.report), 0);

    let mut spawner = FakeSpawner {
        refuse_first: Some((1, REFUSAL_CONTENT_BLOCKED)),
        ..FakeSpawner::default()
    };
    let on = workspace(1, "other/on", &many(1));
    let tick = run_with(vec![off(), on], limits(8), &mut spawner);
    assert_eq!(spawner.asked.len(), 1);
    assert_eq!((weight_zero(&tick), tick.report.deferred_capacity), (5, 0));
}

/// A captain's offer still spawns a weight-0 repo's item, and its row says so.
#[test]
fn an_offered_item_of_a_zero_weight_workspace_reads_dispatched() {
    let mut off = workspace(0, "acme/off", &many(2));
    off.weight = 0;
    let number = off.weighing.pool[0].target();
    let role = StepRole::from(off.weighing.pool[0].step);
    let offers = [Offer {
        repo: "acme/off".to_string(),
        item: number,
        role,
    }];
    let tick = run_with_offers(
        vec![off],
        limits(8),
        &seed(),
        &PoolKnobs::default(),
        &mut FakeSpawner::default(),
        &offers,
    );
    for row in &tick.report.queue {
        let want = if row.key.number == number {
            Qd::Dispatched
        } else {
            Qd::WorkspaceHalted
        };
        assert_eq!(row.disposition, Some(want), "{}", row.key.number);
    }
    assert_eq!(tick.report.dispatched, 1);
}

/// An offered merge fills a weight-0 repo's merge slot: its other PRs stay
/// halted, and none of them counts as deferred by the merge.
#[test]
fn an_offered_merge_defers_none_of_a_zero_weight_workspaces_halted_rows() {
    let mut off = workspace(0, "acme/off", &merges_and_a_curator(5));
    off.weight = 0;
    let offers = [Offer {
        repo: "acme/off".to_string(),
        item: 100,
        role: StepRole::ChampionMerge,
    }];
    let tick = run_with_offers(
        vec![off, workspace(1, "acme/on", &many(1))],
        limits(8),
        &seed(),
        &PoolKnobs::default(),
        &mut FakeSpawner::default(),
        &offers,
    );
    assert_eq!(tick.report.dispatched, 2);
    for number in 101..105 {
        let row = tick.report.queue.iter().find(|r| r.key.number == number);
        let row = row.expect("a row per PR");
        assert_eq!(row.disposition, Some(Qd::WorkspaceHalted), "{number}");
        assert_eq!(row.detail.as_deref(), Some(HaltCause::WeightZero.as_str()));
    }
    assert_eq!(tick.merge_deferred, 0);
    let record = tick.report.item_draw.as_ref().unwrap();
    assert!(!record
        .excluded
        .iter()
        .any(|e| e.reason == format!("deferred_{PASS_MERGE}")));
}

/// #12251: a Builder step refused on a landed issue reads as
/// `already_landed`, not as a dispatch error.
#[test]
fn a_landed_refusal_reads_as_already_landed() {
    assert_eq!(disposition_of("already_landed"), Qd::AlreadyLanded);
    assert_eq!(refusal_skip("already_landed"), PickSkipReason::AlreadyLanded);
}

/// #12105: a Doctor that stands down because another actor is working the PR
/// (`peer_active`), and a step the Judge backstop holds (`backstop_hold`),
/// report a held lease and count as in-flight skips.
#[test]
fn peer_active_and_backstop_hold_report_lease_held() {
    for reason in ["peer_active", "backstop_hold"] {
        assert_eq!(disposition_of(reason), Qd::LeaseHeld, "{reason}");
    }
    let mut spawner = FakeSpawner {
        refuse: vec![(3, "peer_active")],
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &forge())], limits(10), &mut spawner);
    assert_eq!(tick.report.errors, 0, "a stand-down is not a dispatch error");
    let record = tick.report.item_draw.unwrap();
    let refused = record
        .excluded
        .iter()
        .find(|e| e.reason == "refused_peer_active")
        .unwrap();
    assert_eq!(refused.skip_reason, PickSkipReason::InFlight);
}

// ---- #12298: concurrent spawns -------------------------------------------

fn concurrent(free_slots: usize, spawn_concurrency: usize) -> StepTickLimits {
    StepTickLimits {
        spawn_concurrency,
        ..limits(free_slots)
    }
}

fn repos(n: usize) -> Vec<StepWorkspace> {
    (0..n)
        .map(|i| workspace(i, &format!("acme/r{i}"), &forge()))
        .collect()
}

/// The items the spawner was asked for and did not refuse, by workspace.
fn spawned(spawner: &FakeSpawner, refused: &[u32]) -> Vec<(usize, u32, StepRole)> {
    spawner
        .asked
        .iter()
        .filter(|a| !refused.contains(&a.1))
        .map(|a| (a.0, a.1, a.2))
        .collect()
}

#[test]
fn a_round_spawns_at_most_one_step_per_repo_and_never_an_item_twice() {
    let mut spawner = FakeSpawner::default();
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    assert!(spawner.batches.iter().any(|b| b.len() > 1), "{:?}", spawner.batches);
    for batch in &spawner.batches {
        assert!(batch.len() <= 4);
        let repos: BTreeSet<usize> = batch.iter().map(|(ws, _)| *ws).collect();
        assert_eq!(repos.len(), batch.len(), "two spawns in one repo: {batch:?}");
    }
    let asked: Vec<(usize, u32)> = spawner.asked.iter().map(|a| (a.0, a.1)).collect();
    let unique: BTreeSet<(usize, u32)> = asked.iter().copied().collect();
    assert_eq!(unique.len(), asked.len(), "an item was asked twice: {asked:?}");
    assert_eq!(tick.report.dispatched, 12);
    assert_eq!(
        tick.report
            .queue
            .iter()
            .filter(|r| r.disposition == Some(Qd::Dispatched))
            .count(),
        12
    );
}

#[test]
fn a_concurrent_tick_fills_every_free_slot() {
    for free in [3, 10, 5] {
        let mut spawner = FakeSpawner::default();
        let tick = run_with(repos(4), concurrent(free, 4), &mut spawner);
        // Four repos of six actionable items each: more than any `free`.
        let want = free;
        assert_eq!(tick.report.dispatched, want, "free {free}");
        assert_eq!(spawner.asked.len(), want, "free {free}");
    }
}

#[test]
fn one_champion_merge_per_repo_holds_across_rounds() {
    let rows = vec![
        row(6, &["loom:building"], "", false),
        row(60, &["loom:pr"], "Closes #6", true),
        row(7, &["loom:building"], "", false),
        row(70, &["loom:pr"], "Closes #7", true),
        row(8, &["loom:building"], "", false),
        row(80, &["loom:pr"], "Closes #8", true),
    ];
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "acme/two", &rows),
        ],
        concurrent(10, 4),
        &mut spawner,
    );
    for ws in 0..2 {
        let merges = spawned(&spawner, &[])
            .iter()
            .filter(|a| a.0 == ws && a.2 == StepRole::ChampionMerge)
            .count();
        assert_eq!(merges, 1, "repo {ws}: {:?}", spawner.asked);
    }
    assert_eq!(tick.report.dispatched, 2);
    // #12494: the other four merges are deferred, not passed. One drawn in
    // a round before its repo's merge spawned can still be met, carried
    // into the next round; it is deferred like the rest, never spawned.
    assert_eq!(tick.passes.get(PASS_MERGE), None);
    assert_eq!(tick.merge_deferred, 4);
    assert_eq!(tick.draws, 2 + tick.draws_unspawned);
    replay_record(tick.report.item_draw.as_ref().unwrap()).unwrap();
}

#[test]
fn one_merge_per_repo_holds_whatever_the_concurrency_and_seed() {
    // The invariant of design §6 under the #12494 deferral: across seeds,
    // concurrencies and repos, no repo spawns two merge steps in one tick,
    // no merge step is ever a pass, and every one not spawned is deferred.
    for counter in 0..24 {
        for conc in [1, 2, 4] {
            let mut spawner = FakeSpawner::default();
            let ws: Vec<StepWorkspace> = (0..3)
                .map(|i| workspace(i, &format!("acme/r{i}"), &merges_and_a_curator(4)))
                .collect();
            let tick = run(
                ws,
                concurrent(16, conc),
                &SeedBase {
                    tick_counter: counter,
                    ..seed()
                },
                &PoolKnobs::default(),
                &mut spawner,
            );
            for repo in 0..3 {
                let merges = spawner
                    .asked
                    .iter()
                    .filter(|a| a.0 == repo && a.2 == StepRole::ChampionMerge)
                    .count();
                assert_eq!(merges, 1, "seed {counter} conc {conc}: {:?}", spawner.asked);
            }
            assert_eq!(tick.passes.get(PASS_MERGE), None);
            assert_eq!(tick.merge_deferred, 3 * 3, "seed {counter} conc {conc}");
            assert_eq!(tick.report.dispatched, 6);
            replay_record(tick.report.item_draw.as_ref().unwrap()).unwrap();
        }
    }
}

#[test]
fn refusals_in_a_round_are_counted_in_draw_order() {
    // Every spawn refused: each attempt is one pass, the tick stops at the
    // pass cap, and nothing is dispatched.
    let mut spawner = FakeSpawner {
        refuse_all: Some("claimed"),
        ..FakeSpawner::default()
    };
    let rows: Vec<RestIssue> = (1..=40)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let ws: Vec<StepWorkspace> = (0..4)
        .map(|i| workspace(i, &format!("acme/r{i}"), &rows))
        .collect();
    let tick = run_with(ws, concurrent(4, 4), &mut spawner);
    assert_eq!(tick.report.dispatched, 0);
    assert_eq!(tick.passes.get("claimed"), Some(&spawner.asked.len()));
    assert!(spawner.asked.len() <= MAX_PASSES_PER_TICK as usize);
    assert!(tick
        .report
        .queue
        .iter()
        .filter(|r| r.disposition == Some(Qd::LeaseHeld))
        .all(|r| r.detail.as_deref() == Some("claimed")));

    // Some refused: the dispatched count, the passes and the rows agree with
    // what the spawner answered.
    let mut spawner = FakeSpawner {
        refuse: vec![(1, "claimed"), (3, "pool_exhausted"), (40, "claim_lost")],
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    let refused = spawner.asked.len() - tick.report.dispatched;
    assert_eq!(tick.passes.values().sum::<usize>(), refused);
    let dispatched_rows = tick
        .report
        .queue
        .iter()
        .filter(|r| r.disposition == Some(Qd::Dispatched))
        .count();
    assert_eq!(dispatched_rows, tick.report.dispatched);
}

#[test]
fn a_concurrency_of_one_or_one_repo_is_the_serial_tick() {
    let order = |conc: usize, n: usize| {
        let mut spawner = FakeSpawner {
            refuse: vec![(3, "claimed")],
            ..FakeSpawner::default()
        };
        let tick = run_with(repos(n), concurrent(6, conc), &mut spawner);
        (spawner.asked, tick.report.dispatched, tick.passes)
    };
    // One repo: every round is one draw, whatever the concurrency.
    assert_eq!(order(4, 1), order(1, 1));
    // Several repos at a concurrency of 1: one spawn per round.
    let mut spawner = FakeSpawner::default();
    run_with(repos(3), concurrent(6, 1), &mut spawner);
    assert!(spawner.batches.iter().all(|b| b.len() == 1));
}

#[test]
fn a_breaker_tripped_mid_tick_stops_the_next_round() {
    let mut spawner = FakeSpawner {
        hold_after: Some(1),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    // One round ran; the second was drawn but never spawned.
    assert_eq!(spawner.batches.len(), 1);
    assert_eq!(tick.report.dispatched, spawner.batches[0].len());
    assert_eq!(tick.report.spawn_hold.as_deref(), Some("rate_limit_breaker"));
    let held = tick
        .report
        .queue
        .iter()
        .filter(|r| r.detail.as_deref() == Some("rate_limit_breaker"))
        .count();
    assert!(held > 0);
    assert!(tick
        .report
        .queue
        .iter()
        .filter(|r| r.detail.as_deref() == Some("rate_limit_breaker"))
        .all(|r| r.disposition == Some(Qd::DeferredCapacity)));
    // Held before the first round: nothing is spawned at all.
    let mut spawner = FakeSpawner {
        hold_after: Some(0),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    assert!(spawner.asked.is_empty());
    assert_eq!(tick.report.dispatched, 0);
}

/// #12260: an unverifiable claim means the owner's writer cannot claim
/// anything this tick, so no other workspace of that owner is drawn; another
/// owner's workspaces still are.
#[test]
fn an_unverified_claim_ends_the_owners_draws_for_the_tick() {
    let rows: Vec<RestIssue> = (1..=10)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_all: Some(REFUSAL_CLAIM_UNVERIFIED),
        ..FakeSpawner::default()
    };
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "ACME/two", &rows),
        ],
        limits(10),
        &mut spawner,
    );
    // One draw, not MAX_PASSES_PER_TICK: both repos share the owner.
    assert_eq!(spawner.asked.len(), 1, "{:?}", spawner.asked);
    assert_eq!(tick.passes.get(REFUSAL_CLAIM_UNVERIFIED), Some(&1));
    assert_eq!(tick.report.dispatched, 0);

    // A second owner keeps drawing after the first owner's refusal.
    // Find the first acme draw, then refuse it.
    let mut spawner = FakeSpawner::default();
    run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "acme/two", &rows),
            workspace(2, "other/three", &rows),
        ],
        limits(4),
        &mut spawner,
    );
    let first_acme = spawner.asked.iter().find(|a| a.0 != 2).copied().unwrap();
    let mut spawner = FakeSpawner {
        refuse: vec![(first_acme.1, REFUSAL_CLAIM_UNVERIFIED)],
        ..FakeSpawner::default()
    };
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "acme/two", &rows),
            workspace(2, "other/three", &rows),
        ],
        limits(4),
        &mut spawner,
    );
    // The refused acme draw is the only acme draw that follows it.
    let refused_at = spawner
        .asked
        .iter()
        .position(|a| a.0 == first_acme.0 && a.1 == first_acme.1)
        .unwrap();
    assert!(spawner.asked[refused_at + 1..].iter().all(|a| a.0 == 2), "{:?}", spawner.asked);
    // `other/three` fills every slot the refusal left.
    assert_eq!(tick.report.dispatched, 4);
}

/// #14560: an attempt the tick stopped waiting for still has its slot, and
/// its item still waits; it is neither a dispatch, a pass nor an error.
#[test]
fn a_pending_spawn_keeps_its_slot_and_its_item_waits() {
    struct Slow(usize);
    impl StepSpawner for Slow {
        fn spawn(&mut self, _: usize, _: &StepSpawnRequest) -> SpawnResult {
            self.0 += 1;
            SpawnResult::Pending
        }
    }
    let mut spawner = Slow(0);
    let tick = run(repos(4), concurrent(2, 2), &seed(), &PoolKnobs::default(), &mut spawner);
    assert_eq!(spawner.0, 2, "neither slot was drawn for again");
    assert_eq!((tick.report.dispatched, tick.report.errors), (0, 0));
    assert!(tick.passes.is_empty(), "{:?}", tick.passes);
    let waiting: Vec<_> = tick
        .report
        .queue
        .iter()
        .filter(|r| r.detail.as_deref() == Some(SPAWN_PENDING))
        .map(|r| r.disposition)
        .collect();
    assert_eq!(waiting, [Some(Qd::DeferredCapacity); 2]);
    // Every waiting row is counted once, drawn or not.
    assert_eq!(tick.report.deferred_capacity, tick.report.queue.len());
}

/// #13746: a workspace whose writer route is confirmed exhausted waits
/// before the draw — no claim attempt, no slot, no refusal span — its rows
/// name the wait and the reset, and a captain's offer for it is not taken.
#[test]
fn a_pre_held_writer_route_waits_before_the_draw() {
    let rows: Vec<RestIssue> = (1..=10)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut held = workspace(0, "acme/one", &rows);
    let reset = now().timestamp() + 600;
    held.writer_hold = Some(WriterHold::from_reset(reset, now().timestamp()).unwrap());
    let healthy = workspace(1, "other/two", &rows);
    let mut spawner = FakeSpawner::default();
    // A captain's offer for the held workspace is not taken; the healthy
    // one is.
    let offers = vec![
        Offer {
            repo: "acme/one".to_string(),
            item: 1,
            role: StepRole::Curator,
        },
        Offer {
            repo: "other/two".to_string(),
            item: 1,
            role: StepRole::Curator,
        },
    ];
    let tick = run_with_offers(
        vec![held, healthy],
        limits(4),
        &seed(),
        &PoolKnobs::default(),
        &mut spawner,
        &offers,
    );
    // Only the healthy workspace was ever asked to spawn.
    assert!(spawner.asked.iter().all(|a| a.0 == 1), "{:?}", spawner.asked);
    assert!(spawner.asked.iter().any(|a| a.1 == 1), "the healthy offer spawned");
    // Every held candidate's row waits, with the reason and the reset.
    let held_rows: Vec<_> = tick
        .report
        .queue
        .iter()
        .filter(|r| r.key.workspace_idx == 0)
        .collect();
    assert!(!held_rows.is_empty());
    for r in &held_rows {
        assert_eq!(r.disposition, Some(Qd::DeferredCapacity), "{}", r.key.number);
        assert_eq!(
            r.detail.as_deref(),
            Some("writer_rate_limited until 2026-10-14T12:10:00Z"),
            "{}",
            r.key.number
        );
        assert_eq!(r.held_until, Some(chrono::DateTime::from_timestamp(reset, 0).unwrap()));
    }
    // The held candidates count as capacity-waiting, not as draws or passes.
    assert!(!tick.passes.contains_key(REFUSAL_WRITER_LIMITED));
    assert_eq!(held_rows.len(), 10);
    assert!(
        tick.report.deferred_capacity >= held_rows.len(),
        "{}",
        tick.report.deferred_capacity
    );
    // The held workspace never entered the draw at all: absent from the
    // record's repos and pools, so it has no draw or refusal span (#13746).
    let record = tick.report.item_draw.as_ref().unwrap();
    let held_repo = record.repos.iter().any(|r| r.repo == "acme/one");
    let held_pool = record.pools.iter().any(|p| p.repo == "acme/one");
    assert!(!held_repo, "acme/one in the draw: {:?}", record.repos);
    assert!(!held_pool, "acme/one in the pool: {:?}", record.pools);
}

/// #13746: the first `writer_rate_limited` refusal in a tick closes the
/// owner's other workspaces for the rest of the tick — no further claim or
/// write attempt on that route — while another owner's work proceeds; the
/// closed rows carry the reason.
#[test]
fn a_writer_limited_refusal_closes_the_owner_for_the_tick() {
    let rows: Vec<RestIssue> = (1..=10)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((1, REFUSAL_WRITER_LIMITED)),
        ..FakeSpawner::default()
    };
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "ACME/two", &rows),
            workspace(2, "other/three", &rows),
        ],
        limits(6),
        &mut spawner,
    );
    // Exactly one acme spawn attempt (the refused one); other/three fills
    // the rest.
    let acme_attempts = spawner.asked.iter().filter(|a| a.0 != 2).count();
    assert_eq!(acme_attempts, 1, "{:?}", spawner.asked);
    assert_eq!(tick.passes.get(REFUSAL_WRITER_LIMITED), Some(&1));
    assert_eq!(tick.report.dispatched, 6, "every slot filled by other/three");
    // The still-open acme rows name the reason (resolved mid-tick).
    let closed: Vec<_> = tick
        .report
        .queue
        .iter()
        .filter(|r| r.key.workspace_idx != 2 && r.key.number != 1)
        .collect();
    assert!(!closed.is_empty());
    for r in closed {
        assert_eq!(r.disposition, Some(Qd::DeferredCapacity), "{}", r.key.number);
        assert_eq!(r.detail.as_deref(), Some(REFUSAL_WRITER_LIMITED), "{}", r.key.number);
    }
}

/// #13746: the waiting disposition of a writer rate limit is a capacity
/// wait, not a dispatch error.
#[test]
fn a_writer_limited_refusal_is_a_capacity_wait() {
    assert_eq!(disposition_of(REFUSAL_WRITER_LIMITED), Qd::DeferredCapacity);
    let skipped = refusal_skip(REFUSAL_WRITER_LIMITED);
    assert_eq!(skipped, PickSkipReason::Cap);
    // The reset-bound hold names itself.
    let hold = WriterHold::from_reset(now().timestamp() + 600, now().timestamp()).unwrap();
    assert!(hold.detail.starts_with("writer_rate_limited until "));
    assert!(
        WriterHold::from_reset(now().timestamp() - 1, now().timestamp()).is_none(),
        "a past reset is no hold"
    );
    assert!(WriterHold::from_reset(now().timestamp() + 600, now().timestamp()).is_some(),);
}

/// #17575: a content-creation block (this host's lease comment was refused)
/// or the captain's `write_held` for it is the fleet's, not one owner's: the
/// first such refusal in a tick closes every workspace for the rest of the
/// tick, so nothing else asks for a lease comment, and the closed rows carry
/// the reason.
#[test]
fn a_content_block_or_a_write_hold_closes_the_fleet_for_the_tick() {
    for reason in [
        REFUSAL_CONTENT_BLOCKED,
        REFUSAL_CAPTAIN_WRITE_HELD,
        REFUSAL_CAPTAIN_WRITE_QUEUED,
    ] {
        let rows: Vec<RestIssue> = (1..=10)
            .map(|n| row(n, &["loom:triage"], "", false))
            .collect();
        let mut spawner = FakeSpawner {
            refuse_first: Some((1, reason)),
            ..FakeSpawner::default()
        };
        let tick = run_with(
            vec![
                workspace(0, "acme/one", &rows),
                workspace(1, "ACME/two", &rows),
                workspace(2, "other/three", &rows),
            ],
            limits(6),
            &mut spawner,
        );
        assert_eq!(spawner.asked.len(), 1, "{reason}: {:?}", spawner.asked);
        assert_eq!(tick.passes.get(reason), Some(&1), "{reason}");
        assert_eq!(tick.report.dispatched, 0, "{reason}");
        let closed: Vec<_> = tick
            .report
            .queue
            .iter()
            .filter(|r| r.key.number != 1)
            .collect();
        assert!(!closed.is_empty());
        for r in closed {
            assert_eq!(r.disposition, Some(Qd::DeferredCapacity), "{reason}: {}", r.key.number);
            assert_eq!(r.detail.as_deref(), Some(reason), "{reason}: {}", r.key.number);
        }
    }
}

/// #17575: both are a wait for the block to lift — a capacity wait, never a
/// dispatch error. So is #17578's wait for a content-creation permit.
#[test]
fn a_content_block_and_a_write_hold_are_capacity_waits() {
    for reason in [
        REFUSAL_CONTENT_BLOCKED,
        REFUSAL_CAPTAIN_WRITE_HELD,
        REFUSAL_CAPTAIN_WRITE_QUEUED,
    ] {
        assert_eq!(disposition_of(reason), Qd::DeferredCapacity, "{reason}");
        assert_eq!(refusal_skip(reason), PickSkipReason::Cap, "{reason}");
    }
    assert_eq!(
        crate::fleet_dispatch::worker::refusal_token(
            crate::fleet_dispatch::proto::RefusalReason::WriteHeld
        ),
        REFUSAL_CAPTAIN_WRITE_HELD
    );
}

#[test]
fn other_refusals_still_redraw_in_the_same_owner() {
    let rows: Vec<RestIssue> = (1..=10)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_all: Some("claim_lost"),
        ..FakeSpawner::default()
    };
    run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "acme/two", &rows),
        ],
        limits(1),
        &mut spawner,
    );
    // Neither owner's repo leaves the draw, and (#12410) a lost claim spends
    // no slot draw while the free ones last: all 20 items are tried.
    let repos: BTreeSet<usize> = spawner.asked.iter().map(|a| a.0).collect();
    assert_eq!(repos.len(), 2);
    assert_eq!(spawner.asked.len(), 20);
}

#[test]
fn forge_owner_is_the_lowercased_slug_prefix() {
    assert_eq!(forge_owner("AcMe/one"), "acme");
    assert_eq!(forge_owner("bare"), "bare");
}

// ---- #12450: fleet dispatch ------------------------------------------------

/// A `captain_held` refusal is a cheap pass like a lost claim; in fallback
/// neither is free, so the same refusals spend the slot's draws.
#[test]
fn a_captain_held_refusal_is_free_and_fallback_makes_no_loss_free() {
    let rows: Vec<RestIssue> = (1..=20)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((10, "captain_held")),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1, "ten holds cost the slot nothing");
    assert_eq!(tick.passes.get("captain_held"), Some(&10));
    let row = tick
        .report
        .queue
        .iter()
        .find(|r| r.disposition == Some(Qd::LeaseHeld));
    assert!(row.is_some(), "a held item reads as a peer's claim");

    for reason in ["claim_lost", "captain_held", REFUSAL_CAPTAIN_NOT_ELIGIBLE] {
        let mut spawner = FakeSpawner {
            refuse_first: Some((10, reason)),
            ..FakeSpawner::default()
        };
        let fallback = StepTickLimits {
            fallback: true,
            ..limits(1)
        };
        let tick = run_with(vec![workspace(0, "acme/one", &rows)], fallback, &mut spawner);
        assert_eq!(tick.report.dispatched, 0, "{reason}: the slot gives up after its draws");
        assert_eq!(tick.stop, TickStop::SlotDraws, "{reason}");
        assert_eq!(spawner.asked.len(), MAX_DRAWS_PER_SLOT as usize, "{reason}");
    }
}

/// #12700: `captain_cooldown` (the no-progress hold) is a cheap pass like
/// `captain_held`, on the captain bound, so a tick whose heaviest items are
/// all cooled down still fills its slot past `MAX_PASSES_PER_TICK`.
#[test]
fn a_captain_cooldown_refusal_is_free_and_does_not_end_the_tick() {
    let n = MAX_PASSES_PER_TICK + 8;
    let rows: Vec<RestIssue> = (1..=n + 5)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((n as usize, "captain_cooldown")),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1, "the cooled-down draws cost no pass");
    assert_ne!(tick.stop, TickStop::PassLimit);
    assert_eq!(tick.passes.get("captain_cooldown"), Some(&(n as usize)));
    assert_eq!(tick.report.errors, 0, "a cooldown is not a dispatch error");
    assert!(tick
        .report
        .queue
        .iter()
        .any(|r| r.disposition == Some(Qd::LeaseHeld)));
}

/// #15972: a Judge step refused at spawn for CI still running at its head is
/// a cheap pass on its own bound, so a repo whose every PR is in CI does not
/// end the tick at `pass_limit` with its slots empty; the wait is a capacity
/// wait, not a dispatch error.
#[test]
fn a_ci_pending_refusal_is_free_and_is_a_capacity_wait() {
    assert_eq!(disposition_of(REFUSAL_CI_PENDING), Qd::DeferredCapacity);
    assert_eq!(refusal_skip(REFUSAL_CI_PENDING), PickSkipReason::Cap);
    let n = MAX_PASSES_PER_TICK + 8;
    let rows: Vec<RestIssue> = (1..=n + 5)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((n as usize, REFUSAL_CI_PENDING)),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1, "the running-CI draws cost no pass");
    assert_ne!(tick.stop, TickStop::PassLimit);
    assert_eq!(tick.passes.get(REFUSAL_CI_PENDING), Some(&(n as usize)));
    assert_eq!(tick.report.errors, 0, "running CI is not a dispatch error");
    assert!(tick
        .report
        .queue
        .iter()
        .any(|r| r.disposition == Some(Qd::DeferredCapacity)
            && r.detail.as_deref() == Some(REFUSAL_CI_PENDING)));
}

/// #17336: an independent-review Judge step refused `runtime_excluded` (every
/// other runtime out of quota) is a cheap pass on its own bound, so more of
/// them than `MAX_PASSES_PER_TICK` at the top of the draw do not end the tick
/// at `pass_limit` before the eligible item behind them. It is still counted
/// in the tick's passes and reads as a host constraint, not a dispatch error.
#[test]
fn a_runtime_excluded_refusal_is_free_and_does_not_end_the_tick() {
    assert_eq!(disposition_of(REFUSAL_RUNTIME_EXCLUDED), Qd::HostConstraint);
    assert_eq!(refusal_skip(REFUSAL_RUNTIME_EXCLUDED), PickSkipReason::Quota);
    let n = MAX_PASSES_PER_TICK + 8;
    let rows: Vec<RestIssue> = (1..=n + 5)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((n as usize, REFUSAL_RUNTIME_EXCLUDED)),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 1, "the excluded-runtime draws cost no pass");
    assert_ne!(tick.stop, TickStop::PassLimit);
    assert_eq!(tick.passes.get(REFUSAL_RUNTIME_EXCLUDED), Some(&(n as usize)));
    assert_eq!(tick.report.errors, 0, "an excluded runtime is not a dispatch error");
    assert!(tick
        .report
        .queue
        .iter()
        .any(|r| r.disposition == Some(Qd::HostConstraint)
            && r.detail.as_deref() == Some(REFUSAL_RUNTIME_EXCLUDED)));
}

/// #17336: the free bound is a bound. Past it a refusal is an ordinary draw
/// again, so a tick whose every draw is excluded still ends (the slot gives up
/// after its draws); and in fleet-dispatch fallback none is free, as for the
/// other free passes.
#[test]
fn a_runtime_excluded_refusal_is_bounded_and_not_free_in_fallback() {
    let n = MAX_FREE_RUNTIME_EXCLUDED_PER_TICK + MAX_PASSES_PER_TICK + 8;
    let rows: Vec<RestIssue> = (1..=n + 5)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_first: Some((n as usize, REFUSAL_RUNTIME_EXCLUDED)),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 0);
    assert_eq!(tick.stop, TickStop::SlotDraws);
    assert_eq!(
        tick.passes.get(REFUSAL_RUNTIME_EXCLUDED),
        Some(&((MAX_FREE_RUNTIME_EXCLUDED_PER_TICK + MAX_DRAWS_PER_SLOT) as usize)),
        "the free bound, then the slot's own draws"
    );

    let mut spawner = FakeSpawner {
        refuse_first: Some((10, REFUSAL_RUNTIME_EXCLUDED)),
        ..FakeSpawner::default()
    };
    let fallback = StepTickLimits {
        fallback: true,
        ..limits(1)
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], fallback, &mut spawner);
    assert_eq!(tick.report.dispatched, 0, "the slot gives up after its draws");
    assert_eq!(tick.stop, TickStop::SlotDraws);
    assert_eq!(spawner.asked.len(), MAX_DRAWS_PER_SLOT as usize);
}

#[test]
fn captain_not_eligible_draws_do_not_starve_builders() {
    let n = MAX_PASSES_PER_TICK + 5;
    let builders = [n + 1, n + 2];
    let rows: Vec<_> = (1..=n)
        .map(|item| row(item, &["loom:curated"], "", false))
        .chain(builders.map(|item| row(item, &["loom:issue"], "", false)))
        .collect();
    let mut ws = workspace(0, "acme/one", &rows);
    for candidate in &mut ws.weighing.pool {
        // Weight Champions ahead of Builders with this fixture's fixed seed.
        candidate.terms.weight = if candidate.target() <= n {
            1_000_000
        } else {
            1
        };
    }
    let mut spawner = FakeSpawner {
        refuse: (1..=n).map(|item| (item, "captain_not_eligible")).collect(),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![ws], limits(builders.len()), &mut spawner);
    assert!(spawner
        .asked
        .iter()
        .take(n as usize)
        .all(|(_, item, role, _)| { *item <= n && *role == StepRole::ChampionPromote }));
    assert_eq!(tick.report.dispatched, 2, "other work fills both slots");
    assert_eq!(tick.passes.get("captain_not_eligible"), Some(&(n as usize)));
    assert_eq!(tick.report.errors, 0);
    let spawned: BTreeSet<_> = tick
        .report
        .queue
        .iter()
        .filter(|row| row.disposition == Some(Qd::Dispatched))
        .map(|row| row.key.number)
        .collect();
    assert_eq!(spawned, BTreeSet::from(builders));
    assert_eq!(
        tick.report
            .queue
            .iter()
            .filter(|row| {
                row.disposition == Some(Qd::HostConstraint)
                    && row.detail.as_deref() == Some("captain_not_eligible")
            })
            .count(),
        n as usize
    );
}

/// #12704: the pairs a tick's captain refused as cooling down are armed on
/// the host (`arm_captain_hold`), so the next tick's draw drops them before
/// any captain call, and counts them.
#[test]
fn a_tick_after_captain_cooldown_refusals_does_not_ask_about_them_again() {
    let rows: Vec<RestIssue> = (1..=6)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut first = FakeSpawner {
        refuse_first: Some((5, "captain_cooldown")),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut first);
    let refused: Vec<(u32, StepRole)> = first
        .asked
        .iter()
        .take(5)
        .map(|(_, item, role, _)| (*item, *role))
        .collect();
    assert_eq!(refused.len(), 5, "tick 1 asked about five cooled-down items");
    assert_eq!(tick.report.dispatched, 1);

    // What `arm_captain_hold` leaves for the next draw's query.
    let mut cooldowns = crate::step_dispatch::outcome_ledger::StepCooldowns::default();
    for (item, role) in &refused {
        cooldowns.insert(*item, *role, now() + chrono::Duration::seconds(300));
    }
    let mut second = FakeSpawner::default();
    let ws = workspace_cooling(0, "acme/one", &rows, cooldowns, "host-a");
    let tick = run_with(vec![ws], limits(1), &mut second);
    assert!(
        second
            .asked
            .iter()
            .all(|(_, item, role, _)| !refused.contains(&(*item, *role))),
        "no captain call for a cooled-down item: {:?}",
        second.asked
    );
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.report.skipped_noop_cooldown, 5, "counted as cooling down");
}

/// #12700: captain refusals have their own bound; past it they spend passes,
/// and the lost-claim bound is untouched by them.
#[test]
fn captain_refusals_are_bounded_separately_from_lost_claims() {
    assert_eq!(MAX_FREE_CLAIM_LOST_PER_TICK, 16, "the writer-read bound is unchanged");
    let cap = MAX_FREE_CAPTAIN_REFUSALS_PER_TICK as usize;
    let rows: Vec<RestIssue> = (1..=MAX_FREE_CAPTAIN_REFUSALS_PER_TICK + 200)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let reasons = [
        REFUSAL_CAPTAIN_HELD,
        REFUSAL_CAPTAIN_COOLDOWN,
        REFUSAL_CAPTAIN_NOT_ELIGIBLE,
    ];
    let mut spawner = FakeSpawner {
        refuse: rows
            .iter()
            .zip(reasons.into_iter().cycle())
            .map(|(row, reason)| (row.number, reason))
            .collect(),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(1), &mut spawner);
    assert_eq!(tick.report.dispatched, 0);
    // The free ones, then the slot's own draws, then it gives up.
    assert_eq!(spawner.asked.len(), cap + MAX_DRAWS_PER_SLOT as usize);
    assert!(reasons
        .iter()
        .all(|reason| tick.passes.contains_key(*reason)));
    assert_eq!(tick.report.errors, 0);

    // In fallback no captain refusal is free.
    let mut spawner = FakeSpawner {
        refuse_first: Some((10, "captain_cooldown")),
        ..FakeSpawner::default()
    };
    let fallback = StepTickLimits {
        fallback: true,
        ..limits(1)
    };
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], fallback, &mut spawner);
    assert_eq!(tick.report.dispatched, 0);
    assert_eq!(spawner.asked.len(), MAX_DRAWS_PER_SLOT as usize);
}

/// `captain_cap` ends every repo's draws for the tick: the captain would
/// refuse each later claim the same way.
#[test]
fn a_captain_cap_refusal_ends_the_ticks_draws() {
    let rows: Vec<RestIssue> = (1..=10)
        .map(|n| row(n, &["loom:triage"], "", false))
        .collect();
    let mut spawner = FakeSpawner {
        refuse_all: Some("captain_cap"),
        ..FakeSpawner::default()
    };
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "other/two", &rows),
        ],
        limits(4),
        &mut spawner,
    );
    assert_eq!(spawner.asked.len(), 1, "{:?}", spawner.asked);
    assert_eq!(tick.report.dispatched, 0);
    assert_eq!(tick.stop, TickStop::CaptainCap, "its own stop, not pool_drained");
    assert_eq!(TickStop::CaptainCap.as_str(), "captain_cap");
    assert_eq!(disposition_of("captain_cap"), Qd::DeferredCapacity);
    assert_eq!(disposition_of("captain_not_eligible"), Qd::HostConstraint);
}

/// The draw works on a Gitea forge (#12312): rows listed through the direct
/// backend from recorded Gitea shapes (no `labels_at`, sub-issue counts,
/// `author_association` or check summary) classify and draw a Curator, a
/// Champion, a Builder, a Judge and a merge step.
#[test]
fn a_gitea_listing_classifies_and_draws_every_stage() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicU64;

    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
printf 'HTTP/1.1 200 OK\r\nETag: "g"\r\n\r\n'
case "$*" in
  *'/pulls?'*)
    echo '[{"number": 40, "state": "open", "labels": [{"name": "loom:review-requested"}], "head": {"ref": "feature/issue-30", "sha": "abc"}, "base": {"ref": "main"}}, {"number": 60, "state": "open", "labels": [{"name": "loom:pr"}], "head": {"ref": "feature/issue-60", "sha": "def"}, "base": {"ref": "main"}}]' ;;
  *'type=pulls'*)
    echo '[{"number": 40, "state": "open", "body": "Closes #30", "labels": [{"name": "loom:review-requested"}], "pull_request": {}}, {"number": 60, "state": "open", "body": "Closes #60", "labels": [{"name": "loom:pr"}], "pull_request": {}}]' ;;
  *)
    echo '[{"number": 1, "state": "open", "labels": [{"name": "loom:triage"}]}, {"number": 2, "state": "open", "labels": [{"name": "loom:curated"}]}, {"number": 3, "state": "open", "labels": [{"name": "loom:issue"}]}]' ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let target = crate::discovery::Target {
        slug: format!("acme/gitea-tick-{}", std::process::id()),
        gh_bin: gh,
        root_dir: dir.path().to_path_buf(),
    };
    let snap = crate::discovery::direct::list_repo(
        crate::forge_cmd::ForgeType::Gitea,
        &target,
        &AtomicU64::new(0),
        crate::discovery::Tier::Gh,
    )
    .unwrap();
    assert!(snap.rows.iter().all(|r| r.labels_at.is_none()));

    let mut spawner = FakeSpawner::default();
    run_with(vec![workspace(0, "acme/gitea", &snap.rows)], limits(10), &mut spawner);
    let asked: BTreeSet<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(
        asked,
        BTreeSet::from([
            (1, StepRole::Curator),
            (2, StepRole::ChampionPromote),
            (3, StepRole::Builder),
            (40, StepRole::Judge),
            (60, StepRole::ChampionMerge),
        ])
    );
}

/// An events source that records every read (#12312).
#[derive(Default)]
struct RecordingEvents {
    reads: Vec<u32>,
}

impl crate::step_dispatch::stage_entry::EventsSource for RecordingEvents {
    fn label_times(
        &mut self,
        _root: &std::path::Path,
        _slug: &str,
        number: u32,
        _label: &str,
        _max_pages: usize,
    ) -> crate::observability::ops::stage_events::LabelTimes {
        self.reads.push(number);
        crate::observability::ops::stage_events::LabelTimes {
            times: Some(Default::default()),
            pages: 1,
        }
    }
}

/// The stage-entry sources a tick's lookups reach (#12312): a mirror
/// snapshot (every labelled row carries `labels_at`) answers every stepped
/// item from the mirror and makes no events read; the same rows without
/// `labels_at` (the direct shape) read events; a mixed snapshot reads events
/// only for the rows lacking `labels_at`.
#[test]
fn only_the_direct_backend_reaches_the_events_and_created_sources() {
    use crate::step_dispatch::stage_entry::{Source, StageEntryProvider};

    fn lookups(rows: &[RestIssue]) -> (Vec<u32>, Vec<Source>) {
        let pulls = rows
            .iter()
            .filter(|r| r.is_pull_request)
            .map(|r| pull_from_row(r, PullMarkers::default()))
            .collect();
        let inputs = build_inputs(
            rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let items = step_item::classify(&inputs);
        let mut events = RecordingEvents::default();
        let mut provider = StageEntryProvider::load(None, 100);
        let mut sources = Vec::new();
        let drawn = draw_inputs(items, rows, |r, label| {
            let e = provider.entry(
                &mut events,
                std::path::Path::new("/nonexistent"),
                "acme/widgets",
                r,
                label,
                now(),
            );
            sources.extend(e.map(|e| e.source));
            e
        });
        assert!(drawn.iter().any(|d| d.stage_entry.is_some()));
        (events.reads, sources)
    }

    fn mirrored(mut r: RestIssue) -> RestIssue {
        r.labels_at = Some(
            r.labels
                .iter()
                .map(|l| (l.clone(), "2026-10-05T00:00:00Z".to_string()))
                .collect(),
        );
        r
    }

    let direct = forge();
    let mirror: Vec<RestIssue> = direct.iter().cloned().map(mirrored).collect();

    let (reads, sources) = lookups(&mirror);
    assert!(reads.is_empty(), "a mirror snapshot reads no events: {reads:?}");
    assert!(!sources.is_empty() && sources.iter().all(|s| *s == Source::Mirror));

    let (reads, sources) = lookups(&direct);
    assert!(!reads.is_empty(), "the direct shape reads events");
    assert!(sources.iter().all(|s| *s != Source::Mirror));

    // Mixed: only rows without `labels_at` are read.
    let mixed: Vec<RestIssue> = direct
        .iter()
        .cloned()
        .map(|r| if r.number % 2 == 0 { mirrored(r) } else { r })
        .collect();
    let (reads, _) = lookups(&mixed);
    assert!(!reads.is_empty());
    assert!(reads.iter().all(|n| n % 2 == 1), "even rows are mirrored: {reads:?}");
}

// ---- #12817: items the captain offered ----------------------------------

fn offer(repo: &str, item: u32, role: StepRole) -> Offer {
    Offer {
        repo: repo.to_string(),
        item,
        role,
    }
}

fn run_offered(
    workspaces: Vec<StepWorkspace>,
    free_slots: usize,
    spawner: &mut FakeSpawner,
    offers: &[Offer],
) -> StepTick {
    run_with_offers(workspaces, limits(free_slots), &seed(), &PoolKnobs::default(), spawner, offers)
}

/// An offer in the gated pool spawns first, holds its slot and is not a draw.
#[test]
fn an_offer_in_the_pool_spawns_first_and_holds_its_slot() {
    let mut spawner = FakeSpawner::default();
    let tick = run_offered(
        vec![workspace(0, "acme/one", &forge())],
        1,
        &mut spawner,
        &[offer("ACME/one", 3, StepRole::Builder)],
    );
    assert_eq!(spawner.asked.len(), 1);
    assert_eq!((spawner.asked[0].1, spawner.asked[0].2), (3, StepRole::Builder));
    assert_eq!(tick.report.dispatched, 1);
    // No draw was spent on it, and no slot is left for one.
    assert_eq!(tick.draws, 0);
    assert_eq!(tick.stop, TickStop::NoSlots);
    assert_eq!(spawner.terms, vec![None]);
}

/// The rest of the slots draw as before, never drawing the offered item twice.
#[test]
fn the_slots_an_offer_leaves_still_draw() {
    let mut spawner = FakeSpawner::default();
    let tick = run_offered(
        vec![workspace(0, "acme/one", &forge())],
        3,
        &mut spawner,
        &[offer("acme/one", 3, StepRole::Builder)],
    );
    assert_eq!(tick.report.dispatched, 3);
    assert_eq!(tick.draws, 2);
    let threes = spawner.asked.iter().filter(|a| a.1 == 3).count();
    assert_eq!(threes, 1);
}

/// An offer for an item the gates left out never reaches the spawner: the
/// captain's queue is not authority to skip a gate.
#[test]
fn an_offer_cannot_skip_a_gate() {
    let mut spawner = FakeSpawner::default();
    // 7 is claimed (`loom:building`), 8 blocked, 9 operator-held; 999 is
    // unknown; item 3 is a Builder item, not a Judge one; the repo differs.
    let offers = [
        offer("acme/one", 7, StepRole::Builder),
        offer("acme/one", 8, StepRole::Builder),
        offer("acme/one", 9, StepRole::Builder),
        offer("acme/one", 999, StepRole::Builder),
        offer("acme/one", 3, StepRole::Judge),
        offer("acme/other", 3, StepRole::Builder),
    ];
    run_offered(vec![workspace(0, "acme/one", &forge())], 0, &mut spawner, &offers);
    assert!(spawner.asked.is_empty());
    let mut spawner = FakeSpawner::default();
    run_offered(vec![workspace(0, "acme/one", &forge())], 10, &mut spawner, &offers);
    let asked: BTreeSet<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert!(!asked.contains(&(7, StepRole::Builder)));
    assert!(!asked.contains(&(8, StepRole::Builder)));
    assert!(!asked.contains(&(9, StepRole::Builder)));
    assert!(!asked.contains(&(999, StepRole::Builder)));
}

/// A held workspace offers nothing.
#[test]
fn an_offer_in_a_held_workspace_is_not_spawned() {
    let mut ws = workspace(0, "acme/one", &forge());
    ws.halted = true;
    let mut spawner = FakeSpawner::default();
    run_offered(vec![ws], 5, &mut spawner, &[offer("acme/one", 3, StepRole::Builder)]);
    assert!(spawner.asked.is_empty());
}

/// A refused offer is counted by reason like a draw's, and spends no pass.
#[test]
fn a_refused_offer_is_counted_and_spends_no_pass() {
    let mut spawner = FakeSpawner {
        refuse: vec![(3, "captain_not_eligible")],
        ..FakeSpawner::default()
    };
    let tick = run_offered(
        vec![workspace(0, "acme/one", &forge())],
        1,
        &mut spawner,
        &[offer("acme/one", 3, StepRole::Builder)],
    );
    assert_eq!(tick.passes.get("captain_not_eligible"), Some(&1));
    assert_eq!(tick.passes.values().sum::<usize>(), 1);
    // The slot it did not fill is drawn for, and that draw spawned.
    assert_eq!(spawner.asked.len(), 2);
    assert_eq!(tick.report.dispatched, 1);
}

/// #12957: the tick's queue rows and spawn requests carry each item's story
/// points from the labels the listing already returned (no forge call); a PR
/// step carries its closing issue's, an unsized item none.
#[test]
fn queue_rows_and_spawn_requests_carry_story_points() {
    let rows = vec![
        row(3, &["loom:issue", "points:8"], "", false),
        row(4, &["loom:building", "points:3"], "", false),
        row(40, &["loom:review-requested"], "Closes #4", true),
        row(10, &["loom:issue"], "", false),
    ];
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(10), &mut spawner);
    let row_points: BTreeMap<u32, Option<u32>> = tick
        .report
        .queue
        .iter()
        .map(|r| (r.key.number, r.story_points))
        .collect();
    let expected = BTreeMap::from([(3, Some(8)), (40, Some(3)), (10, None)]);
    assert_eq!(row_points, expected);
    let asked: BTreeMap<u32, Option<u32>> = spawner.points.into_iter().collect();
    assert_eq!(asked, expected);
}

// #14888's queue: 15 eligible Doctor PRs in one repo — issues 20..=34
// (`loom:building`), each joined to a `loom:changes-requested` PR
// 120..=134. PR #130 has failing CI inherited from main. The remaining
// PRs have actionable review feedback.
fn doctor_rows() -> Vec<RestIssue> {
    let mut rows = Vec::new();
    for n in 20u32..=34 {
        rows.push(row(n, &["loom:building"], "", false));
        let labels: &[&str] = if n == 30 {
            &["loom:changes-requested", "loom:ci-failure"]
        } else {
            &["loom:changes-requested"]
        };
        rows.push(row(100 + n, labels, &format!("Closes #{n}"), true));
    }
    rows
}

/// Main is red and every PR is ordinary work in the normal lane.
/// The second tick receives the cooldown recorded by the first Doctor.
fn doctor_workspace(
    idx: usize,
    repo: &str,
    rows: &[RestIssue],
    cooldowns: crate::step_dispatch::outcome_ledger::StepCooldowns,
) -> StepWorkspace {
    let pulls = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| pull_from_row(r, PullMarkers::default()))
        .collect();
    let inputs = build_inputs(
        rows,
        pulls,
        &IssueFacts::default(),
        RepoInput {
            main_red: true,
            ..RepoInput::default()
        },
        HostInput::default(),
    );
    let items = draw_inputs(step_item::classify(&inputs), rows, |_, _| None);
    let ctx = WeighContext {
        now: now(),
        build_backoff_engaged: false,
        pool_exhausted_roles: BTreeSet::new(),
        parked_roles: BTreeSet::new(),
        host_id: "host-a".into(),
        workspace_idx: idx,
        cooldowns,
    };
    StepWorkspace {
        idx,
        repo: repo.to_string(),
        weight: 1,
        in_flight: 0,
        weighing: weigh(&items, &ctx, &ItemWeights::default()),
        halted: false,
        created_at: HashMap::new(),
        merge_slots: 1,
        merge_concurrency: 1,
        merge_eligible: 0,
        merges_in_flight: 0,
        writer_hold: None,
        spawn_pending: false,
        halt_cause: None,
        surfaces: Default::default(),
    }
}

/// The regression's fixed draw seed (#14888): the first `loom-draw/v3` roll
/// over the 15-row pool lands on the inherited-red row, so the tick's first
/// actual draw is that PR. `tick_counter` advances per tick, as the daemon's
/// does.
fn doctor_seed(tick_counter: u64) -> SeedBase {
    SeedBase {
        minute: 29_340_000,
        host: "host-a".to_string(),
        tick_counter,
    }
}

/// #14888: one complete dispatch tick over a 15-row Doctor queue whose first
/// actual draw is the inherited-main-red PR reaches fixable work in the same
/// tick, and the completed inherited-red step's no-op cooldown — armed by the
/// normal completion path, with the row's head and blocker unchanged — keeps
/// that PR from taking the next tick's slot again.
#[test]
fn a_tick_walks_past_an_inherited_red_doctor_row_and_the_cooldown_keeps_it_out() {
    let rows = doctor_rows();
    let ws = doctor_workspace(0, "acme/one", &rows, Default::default());
    // All 15 PRs reach the eligible pool before the first draw. A CI
    // failure inherited from main still leaves PR #130 in the normal lane.
    let doctor_steps = ws
        .weighing
        .pool
        .iter()
        .filter(|c| c.step == step_item::Step::Doctor)
        .count();
    assert_eq!(doctor_steps, 15);
    let red = ws
        .weighing
        .pool
        .iter()
        .find(|c| c.target() == 130)
        .expect("the inherited-red PR is pooled");
    assert_eq!(red.item.lane, step_item::Lane::Normal);

    // Tick 1: capacity for the inherited-red and a fixable step. Available
    // slots, budget, ordered dispatches, stop reason.
    let mut spawner = FakeSpawner::default();
    let tick = run(vec![ws], limits(2), &doctor_seed(0), &PoolKnobs::default(), &mut spawner);
    assert_eq!(tick.budget, 2);
    assert_eq!(tick.report.dispatched, 2);
    assert_eq!(tick.stop, TickStop::Filled);
    let order: Vec<_> = spawner
        .asked
        .iter()
        .map(|&(_, pr, role, _)| (pr, role))
        .collect();
    assert_eq!(order, [(130, StepRole::Doctor), (134, StepRole::Doctor)]);
    // The first draw sees the full pool. The second sees the 14 rows left.
    assert_eq!(spawner.terms[0].as_ref().unwrap().repo_items, 15);
    assert_eq!(spawner.terms[1].as_ref().unwrap().repo_items, 14);

    // The inherited-red step completes: Doctor found the CI failure
    // inherited from main, posted its comment and stood down — head, labels
    // and blocker unchanged, no park, claim released. Its own outcome line,
    // read through the completion path's parser, and the forge post-state
    // classify it.
    let line = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=doctor target=130 class=noop reason=no_fix_needed",
        StepRole::Doctor,
        130,
    )
    .expect("the outcome line parses");
    let post = PostState {
        moved: false,
        closed: false,
        claim_held: false,
        noop_marker: false,
    };
    let outcome = classify(Some(&line), Some(post));
    assert_eq!(outcome.class, OutcomeClass::Noop);
    assert_eq!(outcome.reason, "no_fix_needed");

    // Normal completion: the outcome ledger records it and arms the no-op
    // cooldown for the pair. The step ran six minutes.
    let ran_for = std::time::Duration::from_secs(6 * 60);
    let ended = now() + chrono::Duration::minutes(6);
    let mut ledger = OutcomeLedger::new(LedgerConfig::default());
    let recorded = ledger.record(130, StepRole::Doctor, &outcome, ran_for, ended);
    assert_eq!(recorded.effect, Effect::Cooldown(DEFAULT_NOOP_COOLDOWN));
    let until = recorded.cooling_until.expect("the cooldown is in force");
    assert_eq!(until, ended + chrono::Duration::hours(1));

    // Tick 2, immediately (same minute, next tick counter), one free slot,
    // every row unchanged: the queue is rebuilt through the ledger's
    // cooldown query before the draw.
    let cooldowns = ledger.snapshot(ended);
    assert!(cooldowns.is_cooling(130, StepRole::Doctor, ended));
    let ws2 = doctor_workspace(0, "acme/one", &rows, cooldowns);
    // What made the inherited-red PR ineligible: the draw's cooldown
    // exclusion with the ledger's window — not a park, claim or label, none
    // of which the fixture carries.
    assert_eq!(
        ws2.weighing
            .excluded
            .get(&crate::step_dispatch::item_draw::Exclusion::CoolingDown),
        Some(&1)
    );
    let excluded = ws2
        .weighing
        .excluded_items
        .iter()
        .find(|e| e.item.target() == Some(130))
        .expect("the inherited-red row is excluded");
    assert_eq!(excluded.gate.map(|g| g.until), Some(until));
    assert_eq!(ws2.weighing.pool.len(), 14);

    let mut spawner2 = FakeSpawner::default();
    let tick2 = run(vec![ws2], limits(1), &doctor_seed(1), &PoolKnobs::default(), &mut spawner2);
    assert_eq!(tick2.report.dispatched, 1);
    assert_eq!(tick2.budget, 1);
    assert_eq!(tick2.stop, TickStop::Filled);
    assert_eq!(tick2.report.skipped_noop_cooldown, 1);
    let order: Vec<_> = spawner2
        .asked
        .iter()
        .map(|&(_, pr, role, _)| (pr, role))
        .collect();
    assert_eq!(order, [(121, StepRole::Doctor)]);
}

/// The one-slot boundary of #14888: with capacity for exactly one step, the
/// tick's single draw is the inherited-red PR and it stops `filled` — the
/// fixable row waits on capacity, which the two-slot regression above
/// distinguishes from a no-progress row monopolizing an available slot.
#[test]
fn a_one_slot_tick_draws_only_the_inherited_red_row() {
    let rows = doctor_rows();
    let mut spawner = FakeSpawner::default();
    let tick = run(
        vec![doctor_workspace(0, "acme/one", &rows, Default::default())],
        limits(1),
        &doctor_seed(0),
        &PoolKnobs::default(),
        &mut spawner,
    );
    let order: Vec<_> = spawner
        .asked
        .iter()
        .map(|&(_, pr, role, _)| (pr, role))
        .collect();
    assert_eq!(order, [(130, StepRole::Doctor)]);
    assert_eq!(tick.budget, 1);
    assert_eq!(tick.report.dispatched, 1);
    assert_eq!(tick.stop, TickStop::Filled);
}

#[test]
#[serial_test::serial]
fn live_queue_entries_gate_the_listing_to_spawn_path() {
    use crate::discovery::{Chain, Discovery};
    use crate::step_dispatch::{gather, stage_entry::StageEntryProvider};
    use crate::sweep_registry::test_support::{forge_probing_registry, write_config};
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Mutex};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let slug = format!("acme/queue-{}", root.file_name().unwrap().to_string_lossy());
    let _env = crate::env_test_support::EnvGuard::set("LOOM_REPO", &slug)
        .and_set("LOOM_GH_BIN", None)
        .and_set("LOOM_MERGE_MODE", None);
    write_config(root, r#"{"champion":{"mergeMode":"queue"}}"#);
    let prs = [7935, 7900, 7948].map(|n| json!({
        "number": n, "state": "open", "labels": [{"name":"loom:pr"}], "pull_request": {},
        "body":format!("Closes #{}", n - 100), "head": {"ref":"feature", "sha":"abc"}, "base": {"ref":"main"}
    }));
    let mut rows = prs.to_vec();
    // Only the full pull identifies 7935 as approved. Falling back for
    // every row would send it to Champion triage and fail this test.
    rows[0]["labels"] = json!([]);
    rows.extend(
        [7835, 7800, 7848]
            .map(|n| json!({"number":n,"state":"open","labels":[{"name":"loom:building"}]})),
    );
    rows.push(json!({"number":1,"state":"open","labels":[{"name":"loom:triage"}]}));
    fs::write(root.join("issues"), json!(rows).to_string()).unwrap();
    // PR 7900 deliberately has only an issues-listing row.
    fs::write(root.join("pulls"), json!([prs[0], prs[2]]).to_string()).unwrap();
    let registry = Arc::new(Mutex::new(forge_probing_registry(
        root,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$*" in
  *'/issues?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat issues ;;
  *'/pulls?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat pulls ;;
  *'mergeQueueEntry'*) echo read >> queue-reads; cat queue ;;
  *) exit 1 ;;
esac
"#,
    )));
    let dispatch =
        |response: Option<&serde_json::Value>, queued: &[u32], unknown: &[u32], merges: &[u32]| {
            if let Some(response) = response {
                fs::write(root.join("queue"), response.to_string()).unwrap();
            } else {
                fs::remove_file(root.join("queue")).unwrap();
            }
            let snapshot = Discovery::default().begin_tick(Chain::standalone(), now());
            let gathered = gather::gather(
                root,
                &registry,
                &snapshot,
                |_| false,
                &Default::default(),
                &mut StageEntryProvider::load(None, 0),
                now(),
            )
            .unwrap()
            .unwrap();
            let mut ws = workspace(0, &slug, &[]);
            ws.merge_slots = prs.len();
            ws.weighing = weigh(
                &gathered.inputs,
                &WeighContext {
                    now: now(),
                    workspace_idx: 0,
                    build_backoff_engaged: false,
                    pool_exhausted_roles: BTreeSet::new(),
                    parked_roles: BTreeSet::new(),
                    host_id: "host-a".into(),
                    cooldowns: Default::default(),
                },
                &ItemWeights::default(),
            );
            let mut spawner = FakeSpawner::default();
            run_with(vec![ws], limits(rows.len()), &mut spawner);
            let asked: BTreeSet<_> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
            let expected = merges
                .iter()
                .map(|&n| (n, StepRole::ChampionMerge))
                .chain([(1, StepRole::Curator)])
                .collect();
            assert_eq!(asked, expected);
            for (numbers, reason) in [(queued, "queued"), (unknown, "queue_membership_unknown")] {
                for &n in numbers {
                    let item = &gathered
                        .inputs
                        .iter()
                        .find(|i| i.item.pr == Some(n))
                        .unwrap()
                        .item;
                    assert!(
                        matches!(item.verdict, step_item::Verdict::Pass(p) if p.as_str() == reason),
                        "#{n}: {:?}",
                        item.verdict
                    );
                }
            }
        };

    // GitHub response captured from 2AMLogic/klayout-tools on 2026-11-26.
    let mut entries = json!({"data":{"repository":{
        "pr7935":{"number":7935,"state":"OPEN","mergeQueueEntry":{"position":1,"headCommit":{"oid":"7d6a95a00ccbb3c4388c4ed402fe4ad8e50cab39"}}},
        "pr7900":{"number":7900,"state":"OPEN","mergeQueueEntry":{"position":2,"headCommit":null}},
        "pr7948":{"number":7948,"state":"OPEN","mergeQueueEntry":null}
    }}});
    dispatch(Some(&entries), &[7935, 7900], &[], &[7948]);
    let reads = || {
        fs::read_to_string(root.join("queue-reads"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(reads(), 1);
    entries["data"]["repository"]
        .as_object_mut()
        .unwrap()
        .remove("pr7948");
    dispatch(Some(&entries), &[7935, 7900], &[7948], &[]);
    dispatch(None, &[], &[7935, 7900, 7948], &[]);

    // The next complete response vouches for the removals.
    for n in [7935, 7900, 7948] {
        entries["data"]["repository"][format!("pr{n}")] =
            json!({"number":n,"state":"OPEN","mergeQueueEntry":null});
    }
    dispatch(Some(&entries), &[], &[], &[7935, 7900, 7948]);
    assert_eq!(reads(), 4);
    write_config(root, r#"{"champion":{"mergeMode":"direct"}}"#);
    dispatch(None, &[], &[], &[7935, 7900, 7948]);
    assert_eq!(reads(), 4, "direct mode must skip queue discovery");
}

/// #17748: the build back-off's debt comes from the step tick's own listing.
/// Review and changes PRs reach the work finder's ledger through the gather,
/// with no role-runner tick anywhere, and the parked and held PRs their roles
/// will not drain are left out.
#[test]
#[serial_test::serial]
fn the_step_gather_records_review_and_changes_debt_for_the_build_backoff() {
    use crate::discovery::{Chain, Discovery};
    use crate::step_dispatch::{gather, stage_entry::StageEntryProvider};
    use crate::sweep_registry::test_support::{forge_probing_registry, write_config};
    use crate::work_finder::build_backoff::{self, BuildBackoffs, DebtReading};
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let slug = format!("acme/debt-{}", root.file_name().unwrap().to_string_lossy());
    let _env = crate::env_test_support::EnvGuard::set("LOOM_REPO", &slug)
        .and_set("LOOM_GH_BIN", None)
        .and_set("LOOM_MERGE_MODE", None);
    write_config(
        root,
        r#"{"champion":{"mergeMode":"direct"},"autonomous":{"workFinder":{"buildBackoff":{
            "high":30,"low":20}}}}"#,
    );
    let pr = |n: u64, labels: &[&str]| {
        json!({
            "number": n, "state": "open", "pull_request": {},
            "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
            "body": format!("Closes #{}", n + 100),
            "head": {"ref":"feature", "sha":"abc"}, "base": {"ref":"main"}
        })
    };
    let mut rows: Vec<_> = (1..=20)
        .map(|n| pr(n, &["loom:review-requested"]))
        .collect();
    rows.extend((21..=35).map(|n| pr(n, &["loom:changes-requested"])));
    // Left out: what Judge and Doctor will not drain, and a held merge.
    rows.extend((36..=40).map(|n| pr(n, &["loom:changes-requested", "loom:blocked"])));
    rows.extend((41..=45).map(|n| pr(n, &["loom:review-requested", "loom:operator"])));
    rows.extend((46..=48).map(|n| pr(n, &["loom:pr", "loom:operator"])));
    fs::write(root.join("issues"), json!(rows).to_string()).unwrap();
    fs::write(root.join("pulls"), "[]").unwrap();
    let registry = Arc::new(Mutex::new(forge_probing_registry(
        root,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$*" in
  *'/issues?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat issues ;;
  *'/pulls?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat pulls ;;
  *) exit 1 ;;
esac
"#,
    )));
    let snapshot = Discovery::default().begin_tick(Chain::standalone(), now());
    gather::gather(
        root,
        &registry,
        &snapshot,
        |_| false,
        &Default::default(),
        &mut StageEntryProvider::load(None, 0),
        now(),
    )
    .unwrap()
    .unwrap();

    let expected = DebtReading {
        review: 20,
        changes: 15,
        merge: 0,
    };
    assert_eq!(
        build_backoff::ledger().repo_debt_at(root, Instant::now()),
        Some(expected),
        "the gather's listing is the back-off's debt, parks and holds left out"
    );

    // The work finder's next tick: engaged on review + changes alone.
    let mut backoffs = BuildBackoffs::default();
    let roots = [root.to_path_buf()];
    let holds = backoffs.step(root, &roots, build_backoff::ledger());
    assert_eq!(holds.per_workspace, vec![true], "35 = 20 + 15 + 0 > high=30");
    assert!(backoffs.repo_held(root));
}

/// #11901: the step gather lifts a landed cooldown whose landing no longer
/// holds — the issue was reopened after the merge — on the tick that lists
/// it, and leaves a landing that still holds and a failure-ladder window
/// alone (#17750).
#[test]
#[serial_test::serial]
fn the_step_gather_lifts_a_landed_cooldown_on_a_reopened_issue() {
    use crate::discovery::{Chain, Discovery};
    use crate::step_dispatch::{gather, stage_entry::StageEntryProvider};
    use crate::sweep_registry::test_support::{forge_probing_registry, write_config};
    use crate::sweep_registry::LANDED_COOLDOWN;
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Mutex};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let slug = format!("acme/relift-{}", root.file_name().unwrap().to_string_lossy());
    let _env = crate::env_test_support::EnvGuard::set("LOOM_REPO", &slug)
        .and_set("LOOM_GH_BIN", None)
        .and_set("LOOM_MERGE_MODE", None);
    write_config(
        root,
        r#"{"champion":{"mergeMode":"direct"},"autonomous":{"workFinder":{"landedPrefilter":true}}}"#,
    );
    // A trusted empty body: these issues declare no capability (#17963).
    let issue = |n: u64| {
        json!({"number": n, "state": "open", "labels": [{"name": "loom:issue"}],
               "body": "", "author_association": "OWNER"})
    };
    fs::write(root.join("issues"), json!([issue(5), issue(6), issue(7)]).to_string()).unwrap();
    fs::write(root.join("pulls"), "[]").unwrap();
    // The closes-graph answers: #5's merge predates its reopen (not landed),
    // #6's is its landing, #7 never landed.
    let repo = slug.as_str();
    fs::write(
        root.join("graph"),
        json!({"data":{"repository":{"defaultBranchRef":{"name":"main"},
            "i5":{"state":"OPEN","timelineItems":{"nodes":[{"createdAt":"2026-10-10T10:00:00Z"}]},
                  "closedByPullRequestsReferences":{"totalCount":1,"nodes":[{"number":50,"state":"MERGED",
                  "mergedAt":"2026-10-01T10:00:00Z","repository":{"nameWithOwner":repo}}]}},
            "b5":{"nodes":[]},
            "i6":{"state":"OPEN","timelineItems":{"nodes":[]},
                 "closedByPullRequestsReferences":{"totalCount":1,"nodes":[{"number":60,"state":"MERGED",
                 "mergedAt":"2026-10-11T10:00:00Z","repository":{"nameWithOwner":repo}}]}},
            "b6":{"nodes":[]},
            "i7":{"state":"OPEN","timelineItems":{"nodes":[]},"closedByPullRequestsReferences":{"totalCount":0,"nodes":[]}},
            "b7":{"nodes":[]}
        }}})
        .to_string(),
    )
    .unwrap();
    let mut registry = forge_probing_registry(
        root,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$*" in
  *'/issues?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat issues ;;
  *'/pulls?state=open'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat pulls ;;
  *'api graphql'*) cat graph ;;
  *) exit 1 ;;
esac
"#,
    );
    registry.arm_landed_cooldown(5, LANDED_COOLDOWN);
    registry.arm_landed_cooldown(6, LANDED_COOLDOWN);
    registry.record_dispatch_failure(7);
    let registry = Arc::new(Mutex::new(registry));

    let snapshot = Discovery::default().begin_tick(Chain::standalone(), now());
    let gathered = gather::gather(
        root,
        &registry,
        &snapshot,
        |_| false,
        &Default::default(),
        &mut StageEntryProvider::load(None, 0),
        now(),
    )
    .unwrap()
    .unwrap();
    let verdict = |n: u32| {
        gathered
            .inputs
            .iter()
            .find(|i| i.item.issue == Some(n))
            .map(|i| i.item.verdict)
    };
    assert_eq!(verdict(5), Some(step_item::Verdict::Step(Step::Builder)), "reopened: buildable");
    assert_eq!(verdict(6), Some(step_item::Verdict::Step(Step::CuratorKeepOrClose)));

    let registry = registry.lock().unwrap();
    assert!(!registry.landed_cooldown_active(5), "the reopened issue's window is lifted");
    assert!(
        registry.landed_cooldown_active(6),
        "a landing that still holds keeps its window"
    );
    assert!(
        registry.dispatch_backoff_remaining(7, Utc::now()).is_some(),
        "a failure-ladder window is never lifted"
    );
}

// ---- #17721: the capacity waits -------------------------------------------

/// Every capacity wait the tick counted, as the `loom.dispatch.decisions`
/// reason it is exported as, zeros left out.
fn waits(report: &TickReport) -> BTreeMap<&'static str, usize> {
    CapacityWait::ALL
        .into_iter()
        .map(|wait| (wait.as_str(), report.waits(wait)))
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// The waits are exactly `expected`, and they sum to the total the tick line
/// and `health` report as `deferred-capacity`.
fn assert_waits(report: &TickReport, expected: &[(&'static str, usize)]) {
    assert_eq!(waits(report), expected.iter().copied().collect(), "{report:#?}");
    assert_eq!(
        expected.iter().map(|(_, n)| n).sum::<usize>(),
        report.deferred_capacity,
        "the waits are the whole of `deferred_capacity`"
    );
    let exported: BTreeMap<&str, usize> =
        crate::observability::ops::dispatch::decision_counts(report)
            .into_iter()
            .filter(|(reason, n)| *n > 0 && expected.iter().any(|(r, _)| *r == *reason))
            .collect();
    assert_eq!(exported, expected.iter().copied().collect(), "as exported");
}

/// #17721: full slots are the `capacity` wait, and only they are. The slots
/// fill and every undrawn candidate waits on the cap; with no free slot the
/// whole backlog does, and nothing is drawn.
#[test]
fn full_slots_are_the_capacity_wait_alone() {
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![workspace(0, "acme/one", &many(10))], limits(3), &mut spawner);
    assert_eq!((tick.stop, tick.report.dispatched), (TickStop::Filled, 3));
    assert_waits(&tick.report, &[("capacity", 7)]);
    assert_eq!(tick_result(&tick.report), "dispatched");

    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![workspace(0, "acme/one", &many(10))], limits(0), &mut spawner);
    assert_eq!(tick.stop, TickStop::NoSlots);
    assert!(spawner.asked.is_empty());
    assert_waits(&tick.report, &[("capacity", 10)]);
    assert_eq!(tick_result(&tick.report), "capacity_full");
}

/// #17721: a workspace whose writer route is confirmed rate-limited waits on
/// the rate limit, not on a slot, and an undispatched tick names the rate
/// limit with the token a breaker-skipped tick reads.
#[test]
fn a_rate_limited_writer_route_is_not_a_full_slot() {
    let rows = many(10);
    let mut held = workspace(0, "acme/one", &rows);
    held.writer_hold =
        Some(WriterHold::from_reset(now().timestamp() + 600, now().timestamp()).unwrap());
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![held, workspace(1, "other/two", &rows)], limits(4), &mut spawner);
    assert!(spawner.asked.iter().all(|a| a.0 == 1));
    assert_waits(&tick.report, &[("capacity", 6), ("rate_limited", 10)]);

    let mut held = workspace(0, "acme/one", &rows);
    held.writer_hold =
        Some(WriterHold::from_reset(now().timestamp() + 600, now().timestamp()).unwrap());
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![held], limits(4), &mut spawner);
    assert!(spawner.asked.is_empty());
    assert_waits(&tick.report, &[("rate_limited", 10)]);
    assert!(tick.report.rate_limited());
    assert_eq!(tick_result(&tick.report), "rate_limit_held");
}

/// #17721: the owner a `writer_rate_limited` refusal closed waits on the rate
/// limit; the other owner's undrawn remainder alone waits on a slot.
#[test]
fn a_writer_limited_refusal_waits_its_owner_on_the_rate_limit() {
    let rows = many(10);
    let mut spawner = FakeSpawner {
        refuse_first: Some((1, REFUSAL_WRITER_LIMITED)),
        ..FakeSpawner::default()
    };
    let tick = run_with(
        vec![
            workspace(0, "acme/one", &rows),
            workspace(1, "ACME/two", &rows),
            workspace(2, "other/three", &rows),
        ],
        limits(6),
        &mut spawner,
    );
    assert_eq!(tick.report.dispatched, 6, "every slot filled by other/three");
    // The refused row itself is a pass; the 19 it closed are the wait.
    assert_waits(&tick.report, &[("capacity", 4), ("rate_limited", 19)]);
}

#[test]
fn a_disk_refusal_during_launch_stops_redraws() {
    let mut spawner = FakeSpawner {
        refuse_first: Some((1, HOLD_DISK_FLOOR)),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 1), &mut spawner);
    assert_eq!(spawner.asked.len(), 1);
    assert_eq!(tick.report.errors, 0);
    assert_eq!(tick.report.spawn_hold.as_deref(), Some(HOLD_DISK_FLOOR));
    assert_eq!(tick.report.dispatched, 0);
}

/// #17721: a breaker that tripped mid-tick holds the drawn batch and the
/// undrawn rest on the rate limit — none of them on a slot, however many
/// stayed free — and the tick reads `rate_limit_held`.
#[test]
fn a_mid_tick_breaker_hold_is_a_rate_limit_wait() {
    let mut spawner = FakeSpawner {
        hold_after: Some(1),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    assert_eq!(tick.report.spawn_hold.as_deref(), Some(HOLD_RATE_LIMIT_BREAKER));
    assert_eq!(tick.report.dispatched, spawner.batches[0].len());
    assert_waits(
        &tick.report,
        &[("rate_limited", tick.report.queue.len() - tick.report.dispatched)],
    );
    assert!(tick.report.rate_limited());
    // Something started before the breaker tripped: the tick still dispatched.
    assert_eq!(tick_result(&tick.report), "dispatched");

    // Held before the first round: nothing spawned, everything rate-limited,
    // and the tick reads `rate_limit_held`.
    let mut spawner = FakeSpawner {
        hold_after: Some(0),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    assert!(spawner.asked.is_empty());
    assert_waits(&tick.report, &[("rate_limited", tick.report.queue.len())]);
    assert_eq!(tick_result(&tick.report), "rate_limit_held");
}

/// #17721: a tick whose wait on its spawns ended holds the rest on the
/// spawn, not on a slot and not on the rate limit.
#[test]
fn an_ended_spawn_wait_holds_the_rest_on_the_spawn() {
    let mut spawner = FakeSpawner {
        hold_after: Some(0),
        hold_reason: Some(HOLD_SPAWN_WAIT),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(4), concurrent(12, 4), &mut spawner);
    assert_eq!(tick.report.spawn_hold.as_deref(), Some(HOLD_SPAWN_WAIT));
    assert_waits(&tick.report, &[("spawn_wait", tick.report.queue.len())]);
    assert!(!tick.report.rate_limited());
    assert_eq!(tick_result(&tick.report), "spawn_wait");
}

/// #17721: a spawn that outlasted the tick keeps its slot: its own item
/// waits on the spawn, and with every slot so taken the rest wait on the cap.
#[test]
fn a_pending_spawn_waits_on_the_spawn_and_the_taken_slots_on_the_cap() {
    struct Slow;
    impl StepSpawner for Slow {
        fn spawn(&mut self, _: usize, _: &StepSpawnRequest) -> SpawnResult {
            SpawnResult::Pending
        }
    }
    let tick = run(repos(4), concurrent(2, 2), &seed(), &PoolKnobs::default(), &mut Slow);
    let rows = tick.report.queue.len();
    assert_waits(&tick.report, &[("capacity", rows - 2), ("spawn_wait", 2)]);
    assert_eq!(tick_result(&tick.report), "capacity_full");
}

/// #17721: a content-creation block, or the captain's hold for it, waits the
/// fleet on the write, not on a slot.
#[test]
fn a_content_block_waits_the_fleet_on_the_write() {
    for reason in [
        REFUSAL_CONTENT_BLOCKED,
        REFUSAL_CAPTAIN_WRITE_HELD,
        REFUSAL_CAPTAIN_WRITE_QUEUED,
    ] {
        let rows = many(10);
        let mut spawner = FakeSpawner {
            refuse_first: Some((1, reason)),
            ..FakeSpawner::default()
        };
        let tick = run_with(
            vec![
                workspace(0, "acme/one", &rows),
                workspace(1, "other/two", &rows),
            ],
            limits(6),
            &mut spawner,
        );
        assert_eq!(spawner.asked.len(), 1, "{reason}");
        assert_waits(&tick.report, &[("write_held", 19)]);
        assert!(!tick.report.rate_limited(), "{reason}");
        assert_eq!(tick_result(&tick.report), "write_held", "{reason}");
    }
}

/// #17721: a draw that stopped short of candidates while a slot stayed free
/// is `draw_stopped`, never a full slot: a slot's draws ran out, the tick's
/// passes did, or a captain `cap` closed every repo.
#[test]
fn a_draw_that_stopped_short_is_not_a_full_slot() {
    let mut spawner = FakeSpawner {
        refuse_all: Some("pool_exhausted"),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &many(60))], limits(1), &mut spawner);
    assert_eq!((tick.stop, tick.report.dispatched), (TickStop::SlotDraws, 0));
    assert_waits(&tick.report, &[("draw_stopped", 52)]);
    assert_eq!(tick_result(&tick.report), "draw_stopped");

    let mut spawner = FakeSpawner {
        refuse_all: Some("claimed"),
        ..FakeSpawner::default()
    };
    let tick = run_with(vec![workspace(0, "acme/one", &many(60))], limits(10), &mut spawner);
    assert_eq!(tick.stop, TickStop::PassLimit);
    assert_waits(&tick.report, &[("draw_stopped", 28)]);

    let mut spawner = FakeSpawner {
        refuse_all: Some(REFUSAL_CAPTAIN_CAP),
        ..FakeSpawner::default()
    };
    let tick = run_with(repos(2), limits(4), &mut spawner);
    assert_eq!(tick.stop, TickStop::CaptainCap);
    assert_waits(&tick.report, &[("draw_stopped", tick.report.queue.len() - 1)]);
}

/// #17721: the slots the captain's offers hold are taken once, not twice. A
/// draw that stopped short with slots still free beside them is
/// `draw_stopped`, whether the offers spawned or are still pending.
#[test]
fn a_draw_that_stopped_short_beside_offers_is_not_a_full_slot() {
    /// Answers an offer (no draw terms) as told and refuses every draw.
    struct OffersOnly {
        pending: bool,
    }
    impl StepSpawner for OffersOnly {
        fn spawn(&mut self, _: usize, request: &StepSpawnRequest) -> SpawnResult {
            match request.draw {
                Some(_) => SpawnResult::Refused("pool_exhausted".to_string()),
                None if self.pending => SpawnResult::Pending,
                None => SpawnResult::Spawned,
            }
        }
    }
    let offers = [
        offer("acme/one", 1, StepRole::Curator),
        offer("acme/one", 2, StepRole::Curator),
    ];
    for pending in [false, true] {
        let tick = run_with_offers(
            vec![workspace(0, "acme/one", &many(60))],
            limits(4),
            &seed(),
            &PoolKnobs::default(),
            &mut OffersOnly { pending },
            &offers,
        );
        assert_eq!(tick.stop, TickStop::SlotDraws, "pending={pending}");
        // 60 rows, less the 2 offered and the 2 open slots' 8 draws each.
        let waits: &[(&str, usize)] = if pending {
            &[("spawn_wait", 2), ("draw_stopped", 42)]
        } else {
            &[("draw_stopped", 42)]
        };
        assert_waits(&tick.report, waits);
    }
}

/// #17721: the tick's queue carries `loom.dispatch.eligible`. At the listing
/// it is the whole pool (the weighing kept every skipped item out of it); at
/// completion the dispatched rows and the capacity waits, never a row the
/// spawn refused.
#[test]
fn the_queue_counts_the_runnable_backlog_as_eligible() {
    use crate::observability::ops::queue::listed_points;
    use crate::telemetry::ops::{MetricName, MetricValue};
    let eligible = |points: &[crate::telemetry::ops::MetricPoint]| -> i64 {
        match points
            .iter()
            .find(|p| p.name == MetricName::DispatchEligible)
            .map(|p| p.value)
        {
            Some(MetricValue::Int(v)) => v,
            other => panic!("one integer eligible point, got {other:?}"),
        }
    };
    // The first two spawn calls are refused by a free pass (a peer's hold),
    // whatever their items; the next three fill the slots.
    let mut spawner = FakeSpawner {
        refuse_first: Some((2, REFUSAL_CAPTAIN_HELD)),
        ..FakeSpawner::default()
    };
    let mut listed = None;
    let tick = run_with_role_holds(
        vec![workspace(0, "acme/one", &many(10))],
        limits(3),
        &seed(),
        &PoolKnobs::default(),
        &mut spawner,
        &[],
        &BTreeSet::new(),
        &mut |report| listed = Some(eligible(&listed_points(report))),
    );
    assert_eq!(listed, Some(10), "every pooled row is runnable at the listing");
    assert_eq!(tick.report.dispatched, 3);
    assert_eq!(
        tick.report
            .queue
            .iter()
            .filter(|r| r.disposition == Some(Qd::LeaseHeld))
            .count(),
        2
    );
    // 3 dispatched + 5 waiting on a slot; the 2 refused rows are not.
    assert_eq!(eligible(&listed_points(&tick.report)), 8);
    assert_waits(&tick.report, &[("capacity", 5)]);
}

// ---- #9410/#10624: the build back-off in the step tick ---------------------

/// A repo whose build back-off is engaged.
fn held(idx: usize, repo: &str, rows: &[RestIssue]) -> StepWorkspace {
    workspace_weighed(
        idx,
        repo,
        rows,
        Default::default(),
        "host-a",
        (RepoInput::default(), IssueFacts::default()),
        true,
    )
}

fn issues(range: std::ops::RangeInclusive<u32>) -> Vec<RestIssue> {
    range.map(|n| row(n, &["loom:issue"], "", false)).collect()
}

/// A `loom:issue` whose body carries the red-main-fix marker (#9244).
fn fix(n: u32) -> RestIssue {
    row(n, &["loom:issue"], "Fixes red main.\n\n<!-- loom:main-red-fix -->\n", false)
}

/// How many of `repo`'s steps the tick's report counts out on the back-off.
fn kept_out(tick: &StepTick, repo: &str) -> Option<usize> {
    tick.report
        .depth
        .iter()
        .find(|d| d.repo == repo)?
        .excluded
        .get("build_backoff")
        .copied()
}

/// An engaged back-off keeps every Builder step of its repo out of the pool,
/// whatever the item's priority (#11508): none is drawn or gets a queue row,
/// and the repo's depth names the count. The same rows in a repo with no debt
/// of its own are all dispatched.
#[test]
fn an_engaged_build_back_off_defers_every_builder_step_whatever_its_priority() {
    let rows = vec![
        row(5, &["loom:issue", "loom:very-important"], "", false),
        row(6, &["loom:issue", "loom:important"], "", false),
        row(1, &["loom:issue"], "", false),
    ];
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![held(0, "acme/one", &rows)], limits(10), &mut spawner);
    assert!(spawner.asked.is_empty(), "{:?}", spawner.asked);
    assert_eq!((tick.report.dispatched, tick.report.deferred_build_backoff), (0, 3));
    assert_eq!(kept_out(&tick, "acme/one"), Some(3));
    assert!(tick.report.queue.is_empty(), "a deferred step never enters the pool");

    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![workspace(0, "acme/one", &rows)], limits(10), &mut spawner);
    assert_eq!((tick.report.dispatched, tick.report.deferred_build_backoff), (3, 0));
}

/// #10624: the hold is per repo. A held repo defers only its own Builder
/// steps; a sibling with no debt of its own dispatches from the same pool.
#[test]
fn a_held_repo_defers_only_its_own_builder_steps() {
    let mut spawner = FakeSpawner::default();
    let tick = run_with(
        vec![
            held(0, "acme/held", &issues(1..=3)),
            workspace(1, "acme/free", &issues(10..=11)),
        ],
        limits(10),
        &mut spawner,
    );
    assert!(spawner.asked.iter().all(|a| a.0 == 1), "{:?}", spawner.asked);
    assert_eq!((tick.report.dispatched, tick.report.deferred_build_backoff), (2, 3));
    assert_eq!(kept_out(&tick, "acme/held"), Some(3));
    assert_eq!(kept_out(&tick, "acme/free"), None);
}

/// #9244: a red-main fix is not deferred. While `main` is red nothing merges,
/// so holding the fix would deadlock the debt the back-off waits on. The
/// plain issue beside it in the same held repo still waits.
#[test]
fn a_red_main_fix_bypasses_the_back_off_but_a_plain_issue_waits() {
    let rows = vec![row(1, &["loom:issue"], "", false), fix(9)];
    let red = workspace_weighed(
        0,
        "acme/one",
        &rows,
        Default::default(),
        "host-a",
        (
            RepoInput {
                main_red: true,
                ..RepoInput::default()
            },
            IssueFacts {
                red_fix: std::collections::HashSet::from([9]),
                ..IssueFacts::default()
            },
        ),
        true,
    );
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![red], limits(10), &mut spawner);
    let asked: Vec<(usize, u32, StepRole)> =
        spawner.asked.iter().map(|a| (a.0, a.1, a.2)).collect();
    assert_eq!(asked, [(0, 9, StepRole::Builder)]);
    assert_eq!((tick.report.dispatched, tick.report.deferred_build_backoff), (1, 1));
    assert_eq!(kept_out(&tick, "acme/one"), Some(1));
}

// ---- #17750: the behaviors the retired loom:issue tick owned ----------------

/// #6685: a Builder step whose issue is inside its own `loom:recheck-interval`
/// window is not drawn, and is counted `recheck_interval`; once the window
/// elapses it is. The marker binds the Builder step only: a Curator step on a
/// carrying issue draws as before.
#[test]
fn a_builder_inside_its_recheck_interval_is_not_drawn_until_it_elapses() {
    use crate::step_dispatch::item_draw::Exclusion;

    let marker = "<!-- loom:recheck-interval=1h -->";
    let within = "2026-10-14T11:30:00Z"; // + 1h is still ahead of `now()`
    let elapsed = "2026-10-14T10:00:00Z"; // + 1h is past `now()`
    let mut held = row(1, &["loom:issue"], marker, false);
    held.updated_at = Some(within.to_string());
    let mut due = row(2, &["loom:issue"], marker, false);
    due.updated_at = Some(elapsed.to_string());
    let mut curator = row(3, &["loom:triage"], marker, false);
    curator.updated_at = Some(within.to_string());
    let plain = row(4, &["loom:issue"], "", false);
    let ws = workspace(0, "acme/one", &[held, due, curator, plain]);
    assert_eq!(ws.weighing.excluded[&Exclusion::RecheckInterval], 1);
    assert!(
        ws.weighing
            .excluded_items
            .iter()
            .any(|e| e.item.issue == Some(1) && e.exclusion == Exclusion::RecheckInterval),
        "the held step is #1's"
    );

    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![ws], limits(4), &mut spawner);
    let asked: BTreeSet<(u32, StepRole)> = spawner.asked.iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(
        asked,
        BTreeSet::from([
            (2, StepRole::Builder),
            (3, StepRole::Curator),
            (4, StepRole::Builder)
        ])
    );
    assert_eq!(tick.report.skipped_recheck_interval, 1);
    assert!(tick.report.queue.iter().all(|r| r.key.number != 1), "no row for a held step");
    let skipped = crate::observability::ops::dispatch::decision_counts(&tick.report)
        .into_iter()
        .find(|(reason, _)| *reason == "recheck_interval");
    assert_eq!(skipped, Some(("recheck_interval", 1)));

    // The window elapses: the same issue draws.
    let mut lapsed = row(1, &["loom:issue"], marker, false);
    lapsed.updated_at = Some(elapsed.to_string());
    let ws = workspace(0, "acme/one", &[lapsed]);
    assert!(ws.weighing.pool.iter().any(|c| c.item.issue == Some(1)));
}

/// #11483: a `loom:issue` parent with an open native sub-issue gets no Builder
/// step (`tracking_parent`); with every child closed, or no summary, it does.
#[test]
fn a_parent_with_open_sub_issues_gets_no_builder_step() {
    use crate::work_finder::step_item::{ItemState, PassReason};

    let mut parent = row(1, &["loom:issue"], "", false);
    parent.open_sub_issues = Some(2);
    let mut closed = row(2, &["loom:issue"], "", false);
    closed.open_sub_issues = Some(0);
    let unsummarized = row(3, &["loom:issue"], "", false);
    let rows = vec![parent, closed, unsummarized];

    // The gather's builder carries the listing's summary to the classifier.
    let pulls = Vec::new();
    let inputs = build_inputs(
        &rows,
        pulls,
        &IssueFacts::default(),
        RepoInput::default(),
        HostInput::default(),
    );
    let items = step_item::classify(&inputs);
    assert_eq!(
        (items[0].state, &items[0].verdict),
        (ItemState::TrackingParent, &step_item::Verdict::Pass(PassReason::TrackingParent),)
    );
    assert_eq!(items[1].verdict, step_item::Verdict::Step(Step::Builder));
    assert_eq!(items[2].verdict, step_item::Verdict::Step(Step::Builder));
    assert_eq!(items[0].lane, step_item::Lane::Normal);

    let ws = workspace(0, "acme/one", &rows);
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![ws], limits(4), &mut spawner);
    let asked: BTreeSet<u32> = spawner.asked.iter().map(|a| a.1).collect();
    assert_eq!(asked, BTreeSet::from([2, 3]), "only the buildable parents reach the spawner");
    assert!(spawner.asked.iter().all(|a| a.2 == StepRole::Builder));
    assert!(tick.report.skipped_labeled >= 1);
    let record = tick.report.item_draw.as_ref().unwrap();
    let tracking = record
        .excluded
        .iter()
        .find(|e| e.reason == "tracking_parent")
        .expect("the record names the pass");
    assert_eq!(tracking.count, 1);
    assert_eq!(tracking.skip_reason, PickSkipReason::NoStep);
}

/// #9781: two same-repo Builder candidates that edit the same files are not
/// both started in one tick, and neither is a Builder that shares files with
/// an issue under a live claim: the second is `deferred_file_overlap`
/// with the shared paths in its detail, and the slot draws another item.
/// #17938: without the claim, the `loom:building` label alone defers nothing.
#[test]
fn builders_sharing_files_with_this_tick_or_in_flight_work_are_deferred() {
    use crate::step_dispatch::driver::surfaces_of;
    use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;

    let shared = "## Affected Files\n- `src/x.rs`\n- `src/only-a.rs`\n";
    let also = "## Affected Files\n- `src/x.rs`\n- `src/only-b.rs`\n";
    let building = "## Affected Files\n- `lib/y.rs`\n";
    let against = "## Affected Files\n- `lib/y.rs`\n";
    let free = "## Affected Files\n- `docs/z.md`\n";
    let unknown = "## Affected Files\n\nTo be determined\n";
    let rows = vec![
        row(1, &["loom:issue"], shared, false),
        row(2, &["loom:issue"], also, false),
        row(3, &["loom:building"], building, false),
        row(4, &["loom:issue"], against, false),
        row(5, &["loom:issue"], free, false),
        row(6, &["loom:issue"], unknown, false),
    ];
    let pulls = Vec::new();
    let inputs = draw_inputs(
        step_item::classify(&build_inputs(
            &rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        )),
        &rows,
        |_, _| None,
    );
    let mut unclaimed = workspace(0, "acme/one", &rows);
    unclaimed.surfaces = surfaces_of(&inputs, &DrawClaims::default());
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![unclaimed], limits(6), &mut spawner);
    assert!(
        spawner.asked.iter().any(|a| a.1 == 4),
        "#4 overlaps only the unclaimed `loom:building` #3: {:?}",
        spawner.asked
    );
    assert_eq!(tick.report.dispatched, 4, "only one of the #1/#2 pair waits");

    let claims = DrawClaims {
        items: [3].into(),
        ..DrawClaims::default()
    };
    let surfaces = surfaces_of(&inputs, &claims);
    assert_eq!(surfaces.occupied, BTreeSet::from(["lib/y.rs".to_string()]));
    let mut ws = workspace(0, "acme/one", &rows);
    ws.surfaces = surfaces;

    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![ws], limits(6), &mut spawner);
    let started: Vec<u32> = spawner.asked.iter().map(|a| a.1).collect();
    assert_eq!(started.len(), 3, "two of the five candidates wait: {started:?}");
    assert_eq!(
        started.iter().filter(|n| **n == 1 || **n == 2).count(),
        1,
        "never both of the pair: {started:?}"
    );
    for free in [5, 6] {
        assert!(started.contains(&free), "#{free} does not overlap: {started:?}");
    }
    assert!(!started.contains(&4), "#4 shares lib/y.rs with the claimed #3: {started:?}");
    let mut deferred: Vec<(u32, Option<&str>)> = tick
        .report
        .queue
        .iter()
        .filter(|r| r.disposition == Some(Qd::DeferredFileOverlap))
        .map(|r| (r.key.number, r.detail.as_deref()))
        .collect();
    deferred.sort();
    let waited = deferred[0].0;
    assert!(waited == 1 || waited == 2, "the drawn-later of the pair waits: {deferred:?}");
    assert_eq!(
        deferred,
        [
            (waited, Some("file overlap: src/x.rs")),
            (4, Some("file overlap: lib/y.rs"))
        ],
        "each names the path it shares"
    );
    assert_eq!(tick.report.dispatched, 3);
    assert_eq!(tick.draws, 5, "a deferral is a draw that spawned nothing");
    assert_eq!(tick.draws_unspawned, 2);
    assert!(tick.passes.is_empty(), "a deferral is no pass");
    let record = tick.report.item_draw.as_ref().unwrap();
    let overlap = record
        .excluded
        .iter()
        .find(|e| e.reason == "deferred_file_overlap")
        .unwrap();
    assert_eq!((overlap.count, overlap.skip_reason), (2, PickSkipReason::OverlapChain));
    assert_eq!(
        replay_record(record).unwrap().len(),
        5,
        "the draws replay: a deferral changes no pool"
    );

    // A red-main fix is never deferred: it is what lets the repo merge again.
    let rows = vec![
        row(1, &["loom:issue"], shared, false),
        row(2, &["loom:issue"], also, false),
    ];
    let inputs = draw_inputs(
        step_item::classify(&build_inputs(
            &rows,
            Vec::new(),
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        )),
        &rows,
        |_, _| None,
    );
    let mut red = inputs;
    for input in &mut red {
        input.item.lane = step_item::Lane::RedMain;
    }
    let mut ws = workspace(0, "acme/one", &rows);
    ws.surfaces = surfaces_of(&red, &DrawClaims::default());
    for c in &mut ws.weighing.pool {
        c.item.lane = step_item::Lane::RedMain;
    }
    let mut spawner = FakeSpawner::default();
    let tick = run_with(vec![ws], limits(2), &mut spawner);
    assert_eq!(tick.report.dispatched, 2);
}

/// #9017: a held workspace's row names which hold tripped, as the closed
/// `HaltCause` token; an unheld workspace's rows carry none.
#[test]
fn a_halted_workspace_row_names_its_halt_cause() {
    use crate::work_finder::halt_cause::HaltCause;

    let mut spawner = FakeSpawner::default();
    let mut ws = workspace(0, "acme/one", &forge());
    ws.halted = true;
    ws.halt_cause = Some(HaltCause::TokenPool);
    let open = workspace(1, "acme/two", &forge());
    let halted_rows = ws.weighing.pool.len();
    let tick = run_with(vec![ws, open], limits(4), &mut spawner);
    let rows = |idx: usize| {
        tick.report
            .queue
            .iter()
            .filter(|r| r.key.workspace_idx == idx)
            .map(|r| (r.disposition, r.detail.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(0).len(), halted_rows);
    assert!(rows(0)
        .iter()
        .all(|(d, detail)| *d == Some(Qd::WorkspaceHalted)
            && detail.as_deref() == Some("token_pool")));
    assert!(spawner.asked.iter().all(|a| a.0 == 1));
    assert!(rows(1).iter().all(|(_, detail)| detail.is_none()));
}
