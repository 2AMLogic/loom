//! `eta.dispatch_state` rows (#12918): every classified item, pooled or
//! weight-0, with its exclusion, gate and ladder marker.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};

use super::*;
use crate::step_dispatch::item_draw::{weigh, DrawInput, Exclusion, ItemWeights, WeighContext};
use crate::step_dispatch::outcome_ledger::StepCooldowns;
use crate::step_dispatch::tick::{exclude_builders, exclude_claimed};
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;
use crate::work_finder::step_item::{ItemState, Lane, PassReason, Step, Verdict};

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    t("2026-10-20T12:00:00Z")
}

fn input(issue: Option<u32>, pr: Option<u32>, verdict: Verdict) -> DrawInput {
    DrawInput {
        item: Item {
            closes_issue: None,
            issue,
            pr,
            state: ItemState::Ready,
            verdict,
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
        labels: Vec::new(),
        host_constraint: crate::host_affinity::HostConstraint::default(),
        created_at: Some(t("2026-10-01T00:00:00Z")),
        recheck_until: None,
        surface: None,
        stage_entry: None,
    }
}

fn workspace(idx: usize, inputs: &[DrawInput], cooldowns: StepCooldowns) -> StepWorkspace {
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
        repo: format!("o/r{idx}"),
        weight: 1,
        in_flight: 0,
        weighing: weigh(inputs, &ctx, &ItemWeights::default()),
        halted: false,
        created_at: Default::default(),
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

fn find(rows: &[StateRow], number: u32) -> &StateRow {
    rows.iter().find(|r| r.number == number).unwrap()
}

#[test]
fn pooled_and_weight_zero_items_each_get_a_row_with_their_gate() {
    let next = t("2026-10-20T14:00:00Z");
    let mut cooldowns = StepCooldowns::default();
    cooldowns.insert(40, StepRole::ChampionMerge, next);
    let ws = workspace(
        0,
        &[
            // Pooled: a Builder step on issue 1.
            input(Some(1), None, Verdict::Step(Step::Builder)),
            // Cooling down: a not-yet-due merge, keyed on its PR.
            input(Some(4), Some(40), Verdict::Step(Step::ChampionMerge)),
            // A pass.
            input(Some(9), None, Verdict::Pass(PassReason::Frozen)),
        ],
        cooldowns,
    );
    let mut reevals = HashMap::new();
    reevals.insert(
        0,
        HashMap::from([(
            40,
            Reeval {
                step: StepRole::ChampionMerge,
                rung: 2,
                next,
                observation: None,
                head: None,
            },
        )]),
    );
    let rows = state_rows(&[ws], &reevals, &PoolKnobs::default());
    assert_eq!(rows.len(), 3, "{rows:#?}");

    let pooled = find(&rows, 1);
    assert!(pooled.in_pool);
    assert_eq!((pooled.artifact, pooled.step.as_deref()), (Artifact::Issue, Some("builder")));
    assert!(pooled.exclusion.is_none() && pooled.gate_until.is_none());
    assert!(pooled.iw.is_some() && pooled.weight.is_some());
    assert!(pooled.reeval_rung.is_none() && pooled.reeval_next.is_none());

    // Cooling: a PR row with the cooldown's end and the marker's rung/next.
    let cooling = find(&rows, 40);
    assert!(!cooling.in_pool);
    assert_eq!(
        (cooling.artifact, cooling.step.as_deref()),
        (Artifact::Pr, Some("champion_merge"))
    );
    assert_eq!(cooling.exclusion.as_deref(), Some("cooling_down"));
    assert_eq!(cooling.gate_until, Some(next));
    // #17408: a window nothing named the cause of still names a source.
    assert_eq!(cooling.gate_source.as_deref(), Some("unknown"));
    assert!(rows
        .iter()
        .all(|r| (r.exclusion.as_deref() == Some("cooling_down")) == r.gate_source.is_some()));
    assert_eq!((cooling.reeval_rung, cooling.reeval_next), (Some(2), Some(next)));
    assert!(cooling.iw.is_none() && cooling.weight.is_none());

    // A pass has no step and no gate end: absent, never 0.
    let pass = find(&rows, 9);
    assert!(!pass.in_pool);
    assert_eq!((pass.step.as_deref(), pass.exclusion.as_deref()), (None, Some("frozen")));
    assert!(pass.gate_until.is_none());
}

#[test]
fn an_issue_promote_marker_is_read_for_the_issue_row() {
    let next = t("2026-10-20T18:00:00Z");
    let mut cooldowns = StepCooldowns::default();
    cooldowns.insert(2, StepRole::ChampionPromote, next);
    let ws = workspace(
        3,
        &[input(
            Some(2),
            None,
            Verdict::Step(Step::ChampionReevaluate),
        )],
        cooldowns,
    );
    let reevals = HashMap::from([(
        3,
        HashMap::from([(
            2,
            Reeval {
                step: StepRole::ChampionPromote,
                rung: 4,
                next,
                observation: None,
                head: None,
            },
        )]),
    )]);
    let rows = state_rows(&[ws], &reevals, &PoolKnobs::default());
    let row = find(&rows, 2);
    assert_eq!(row.artifact, Artifact::Issue);
    assert_eq!(row.ws_idx, 3);
    assert_eq!(row.exclusion.as_deref(), Some("cooling_down"));
    assert_eq!(
        (row.gate_until, row.reeval_rung, row.reeval_next),
        (Some(next), Some(4), Some(next))
    );
}

#[test]
fn items_the_shaping_took_out_of_the_pool_keep_their_exclusion() {
    let mut ws = workspace(
        0,
        &[
            input(Some(1), None, Verdict::Step(Step::Builder)),
            input(Some(2), None, Verdict::Step(Step::Curator)),
            input(Some(3), Some(30), Verdict::Step(Step::ChampionMerge)),
            input(Some(5), Some(50), Verdict::Step(Step::ChampionMerge)),
        ],
        StepCooldowns::default(),
    );
    exclude_claimed(
        &mut ws.weighing,
        &DrawClaims {
            items: [2].into_iter().collect(),
            merges_in_flight: vec![(50, "peer".into())],
            ..DrawClaims::default()
        },
    );
    exclude_builders(&mut ws.weighing);
    let rows = state_rows(&[ws], &HashMap::new(), &PoolKnobs::default());
    let exclusion = |n| find(&rows, n).exclusion.as_deref().map(str::to_string);
    assert_eq!(exclusion(2).as_deref(), Some("claimed"));
    assert_eq!(exclusion(30).as_deref(), Some("merge_in_flight"));
    assert_eq!(exclusion(1).as_deref(), Some("shared_pr"));
    assert!(find(&rows, 50).in_pool, "the merge in flight is not deferred by itself");
    assert_eq!(Exclusion::MergeInFlight.as_str(), "merge_in_flight");
}

#[test]
fn a_halted_workspace_contributes_no_rows_and_there_is_no_row_cap() {
    let many: Vec<DrawInput> = (1..=600)
        .map(|n| input(Some(n), None, Verdict::Step(Step::Builder)))
        .collect();
    let live = workspace(0, &many, StepCooldowns::default());
    let mut halted = workspace(1, &many, StepCooldowns::default());
    halted.halted = true;
    let rows = state_rows(&[live, halted], &HashMap::new(), &PoolKnobs::default());
    assert_eq!(rows.len(), 600);
    assert!(rows.iter().all(|r| r.ws_idx == 0));
}

#[test]
fn held_review_pr_names_its_gate_and_actual_holding_issue_in_telemetry() {
    use crate::observability::dispatch_state::{build_record, ResolvedRow};
    use crate::telemetry::kinds::dispatch_state::StateTransition;
    use crate::work_finder::step_item::{classify, Inputs, IssueInput, PullInput};

    let issues = vec![
        IssueInput {
            number: 7,
            labels: vec!["loom:operator".into()],
            ..IssueInput::default()
        },
        IssueInput {
            number: 8,
            labels: vec!["loom:operator".into()],
            ..IssueInput::default()
        },
        IssueInput {
            number: 9,
            ..IssueInput::default()
        },
    ];
    let pulls = vec![
        // An approved PR on a held issue's Builder branch (#18005): passed,
        // and the row is the waiting PR's, not its issue's.
        PullInput {
            number: 40,
            body: Some("Part of #7".into()),
            head_ref: Some("feature/issue-8".into()),
            same_repo: true,
            labels: vec!["loom:pr".into()],
            ..PullInput::default()
        },
        PullInput {
            number: 41,
            labels: vec!["loom:review-requested".into(), "loom:operator".into()],
            ..PullInput::default()
        },
        // A second PR on the same branch is its own item: its review is drawn.
        PullInput {
            number: 42,
            head_ref: Some("feature/issue-8".into()),
            same_repo: true,
            labels: vec!["loom:changes-requested".into()],
            ..PullInput::default()
        },
        // A row-only merge a hidden link could refuse: no issue supplied the
        // hold, and the row is still the waiting PR's.
        PullInput {
            number: 43,
            body: Some("Closes #9".into()),
            head_repo_unknown: true,
            labels: vec!["loom:pr".into()],
            ..PullInput::default()
        },
    ];
    let items = classify(&Inputs {
        issues,
        pulls,
        ..Inputs::default()
    });
    let inputs: Vec<_> = items
        .into_iter()
        .map(|item| DrawInput {
            item,
            labels: Vec::new(),
            host_constraint: crate::host_affinity::HostConstraint::default(),
            created_at: None,
            recheck_until: None,
            surface: None,
            stage_entry: None,
        })
        .collect();
    let workspace = workspace(0, &inputs, StepCooldowns::default());
    let rows = state_rows(&[workspace], &HashMap::new(), &PoolKnobs::default());
    for (number, hold) in [(40, Some(8)), (41, None)] {
        let row = find(&rows, number).clone();
        assert_eq!(row.artifact, Artifact::Pr);
        assert_eq!(row.step, None);
        let record = build_record(
            &ResolvedRow {
                slug: "o/r".to_string(),
                visibility: crate::telemetry::RepoVisibility::Public,
                row,
            },
            StateTransition::Changed,
            "host",
            now(),
            None,
        );
        let wire = serde_json::to_value(record).unwrap();
        assert_eq!(wire["exclusion"], "operator");
        assert_eq!(wire["in_pool"], false);
        assert_eq!(wire.get("operator_hold_issue"), hold.map(serde_json::Value::from).as_ref());
    }
    let unverified = find(&rows, 43);
    assert_eq!(unverified.artifact, Artifact::Pr);
    assert!(rows.iter().all(|r| r.number != 9), "{rows:?}");
    // No issue row hides the waiting PR: #8's item is PR 40's row.
    assert!(rows.iter().all(|r| r.number != 8), "{rows:?}");
    // The review the linked hold admits is pooled with no hold on its row.
    let drawn = find(&rows, 42);
    assert_eq!((drawn.artifact, drawn.step.as_deref()), (Artifact::Pr, Some("doctor")));
    assert!(drawn.in_pool && drawn.exclusion.is_none());
    assert_eq!(drawn.operator_hold_issue, None);
    // An issue with a held mention of its own remains an issue-only pass row.
    assert_eq!(find(&rows, 7).artifact, Artifact::Issue);
}
