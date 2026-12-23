//! Pure tracker/builder tests for `dispatch_state` (Issue #12918).

use chrono::{Duration, TimeZone, Utc};

use std::sync::Arc;

use super::*;
use crate::observability::ops::OpsSink;
use crate::observability::queue::DurableQueue;
use crate::telemetry::queue_repo::QueueRepoRef;
use crate::telemetry::{SweepStartedRecord, TelemetryEnvelope};

fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_700_000_000 + secs, 0).unwrap()
}

fn row(ws_idx: usize, number: u32) -> StateRow {
    StateRow {
        ws_idx,
        number,
        artifact: Artifact::Issue,
        step: Some("builder".into()),
        in_pool: true,
        exclusion: None,
        operator_hold_issue: None,
        gate_until: None,
        gate_source: None,
        gate_arming_step: None,
        reeval_rung: None,
        reeval_next: None,
        iw: Some(10),
        weight: Some(100),
        issue: None,
        doctor_rejections: None,
        doctor_escalated: None,
    }
}

fn resolved(slug: &str, row: StateRow) -> ResolvedRow {
    ResolvedRow {
        slug: slug.into(),
        visibility: RepoVisibility::Public,
        row,
    }
}

fn observed(slugs: &[&str]) -> HashSet<String> {
    slugs.iter().map(|s| (*s).to_string()).collect()
}

const REFRESH: i64 = 600;

#[test]
fn first_sight_emits_changed_and_an_unchanged_item_stays_quiet() {
    let mut tracker = StateTracker::default();
    let rows = vec![resolved("o/r", row(0, 1))];
    let first = tracker.diff(&rows, &observed(&["o/r"]), at(0), Duration::seconds(REFRESH));
    assert_eq!(first, vec![(0, StateTransition::Changed)]);
    let second = tracker.diff(&rows, &observed(&["o/r"]), at(60), Duration::seconds(REFRESH));
    assert!(second.is_empty(), "{second:?}");
}

#[test]
fn weight_drift_alone_is_not_a_change() {
    let mut tracker = StateTracker::default();
    let mut a = row(0, 1);
    tracker.diff(
        &[resolved("o/r", a.clone())],
        &observed(&["o/r"]),
        at(0),
        Duration::seconds(REFRESH),
    );
    a.iw = Some(99);
    a.weight = Some(999);
    let out = tracker.diff(
        &[resolved("o/r", a)],
        &observed(&["o/r"]),
        at(60),
        Duration::seconds(REFRESH),
    );
    assert!(out.is_empty(), "{out:?}");
}

#[test]
fn each_signature_field_change_emits() {
    let base = row(0, 1);
    let mut cases = Vec::new();
    let mut c = base.clone();
    c.in_pool = false;
    cases.push(("in_pool", c));
    let mut c = base.clone();
    c.exclusion = Some("cooling_down".into());
    cases.push(("exclusion", c));
    let mut c = base.clone();
    c.gate_until = Some(at(900));
    cases.push(("gate_until", c));
    // #17408: the end is unchanged, only what armed the window.
    let mut c = base.clone();
    c.gate_source = Some("captain_hold".into());
    cases.push(("gate_source", c));
    let mut c = base.clone();
    c.gate_arming_step = Some("champion_merge".into());
    cases.push(("gate_arming_step", c));
    let mut c = base.clone();
    c.reeval_rung = Some(3);
    cases.push(("rung", c));
    for (name, changed) in cases {
        let mut tracker = StateTracker::default();
        tracker.diff(
            &[resolved("o/r", base.clone())],
            &observed(&["o/r"]),
            at(0),
            Duration::seconds(REFRESH),
        );
        let out = tracker.diff(
            &[resolved("o/r", changed)],
            &observed(&["o/r"]),
            at(60),
            Duration::seconds(REFRESH),
        );
        assert_eq!(out, vec![(0, StateTransition::Changed)], "{name}");
    }
}

#[test]
fn unchanged_item_is_re_emitted_by_the_periodic_reconciliation() {
    let mut tracker = StateTracker::default();
    let rows = vec![resolved("o/r", row(0, 1))];
    tracker.diff(&rows, &observed(&["o/r"]), at(0), Duration::seconds(REFRESH));
    let early =
        tracker.diff(&rows, &observed(&["o/r"]), at(REFRESH - 1), Duration::seconds(REFRESH));
    assert!(early.is_empty());
    let due = tracker.diff(&rows, &observed(&["o/r"]), at(REFRESH), Duration::seconds(REFRESH));
    assert_eq!(due, vec![(0, StateTransition::Refresh)]);
    // The window restarts from the refresh.
    let after =
        tracker.diff(&rows, &observed(&["o/r"]), at(REFRESH + 1), Duration::seconds(REFRESH));
    assert!(after.is_empty());
}

#[test]
fn a_tick_emits_at_most_the_cap_and_the_rest_follow_on_later_ticks() {
    let mut tracker = StateTracker::default();
    let rows: Vec<ResolvedRow> = (1..=600).map(|n| resolved("o/r", row(0, n))).collect();
    let seen = observed(&["o/r"]);
    let refresh = Duration::seconds(REFRESH);
    let first = tracker.diff(&rows, &seen, at(0), refresh);
    let second = tracker.diff(&rows, &seen, at(60), refresh);
    let third = tracker.diff(&rows, &seen, at(120), refresh);
    assert_eq!(first.len(), MAX_EMISSIONS_PER_TICK);
    assert_eq!(second.len(), MAX_EMISSIONS_PER_TICK);
    assert_eq!(third.len(), 600 - 2 * MAX_EMISSIONS_PER_TICK);
    let numbers: Vec<u32> = first
        .iter()
        .chain(&second)
        .chain(&third)
        .map(|(i, transition)| {
            assert_eq!(*transition, StateTransition::Changed, "a left-out first sight stays one");
            rows[*i].row.number
        })
        .collect();
    assert_eq!(numbers, (1..=600).collect::<Vec<_>>(), "every item once, in row order");
    // Everything is now stated: quiet until the refresh window elapses.
    assert!(tracker.diff(&rows, &seen, at(180), refresh).is_empty());
}

#[test]
fn changed_rows_go_first_and_a_left_out_refresh_stays_due() {
    let refresh = Duration::seconds(REFRESH);
    let seen = observed(&["o/r"]);
    let last = MAX_EMISSIONS_PER_TICK - 1;
    let mut tracker = StateTracker::default();
    let tracked: Vec<ResolvedRow> = (1..=MAX_EMISSIONS_PER_TICK as u32)
        .map(|n| resolved("o/r", row(0, n)))
        .collect();
    assert_eq!(tracker.diff(&tracked, &seen, at(0), refresh).len(), MAX_EMISSIONS_PER_TICK);
    // One refresh window later every tracked row is due; the last one also
    // flipped, and a new item arrived after it: one row over the cap.
    let mut rows = tracked;
    rows.last_mut().unwrap().row.in_pool = false;
    rows.push(resolved("o/r", row(0, rows.len() as u32 + 1)));
    let out = tracker.diff(&rows, &seen, at(REFRESH), refresh);
    assert_eq!(out.len(), MAX_EMISSIONS_PER_TICK);
    assert_eq!(out[0], (last, StateTransition::Changed), "the flip goes first");
    assert_eq!(out[1], (last + 1, StateTransition::Changed), "then the new item");
    assert!(
        out[2..]
            .iter()
            .all(|(i, t)| *i < last - 1 && *t == StateTransition::Refresh),
        "then the refreshes in row order: {out:?}"
    );
    // The refresh that did not fit is emitted by the next tick.
    assert_eq!(
        tracker.diff(&rows, &seen, at(REFRESH + 60), refresh),
        vec![(last - 1, StateTransition::Refresh)]
    );
}

#[test]
fn a_left_out_change_is_still_a_change_next_tick() {
    let refresh = Duration::seconds(REFRESH);
    let seen = observed(&["o/r"]);
    let cap = MAX_EMISSIONS_PER_TICK;
    let mut tracker = StateTracker::default();
    let tracked: Vec<ResolvedRow> = (1..=cap as u32)
        .map(|n| resolved("o/r", row(0, n)))
        .collect();
    tracker.diff(&tracked, &seen, at(0), refresh);
    // Every tracked item flipped, behind a new item: one more change than
    // the cap, so the last flipped row is left out.
    let mut rows = vec![resolved("o/r", row(0, cap as u32 + 1))];
    for mut r in tracked {
        r.row.in_pool = false;
        rows.push(r);
    }
    let out = tracker.diff(&rows, &seen, at(60), refresh);
    assert_eq!(out.len(), cap);
    assert!(out.iter().all(|(_, t)| *t == StateTransition::Changed));
    // It is emitted as the change it was, not mistaken for a refresh.
    assert_eq!(
        tracker.diff(&rows, &seen, at(120), refresh),
        vec![(cap, StateTransition::Changed)]
    );
}

/// #13538: one tick over 2,000 classified items must not fill the shared
/// 2,000-record export queue, and must still state every item.
#[test]
fn a_tick_over_2000_items_is_bounded_and_never_overflows_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(DurableQueue::open(dir.path().join("q.jsonl"), 2_000));
    let sink = OpsSink::new(queue.clone(), "host-a");
    // Other producers already hold 1,700 of the 2,000 slots.
    for n in 0..1_700 {
        queue.push(bulk(n));
    }
    let rows: Vec<ResolvedRow> = (1..=2_000).map(|n| resolved("o/r", row(0, n))).collect();
    let seen = observed(&["o/r"]);
    let refresh = Duration::seconds(REFRESH);
    let mut tracker = StateTracker::default();
    emit_tick(&sink, &mut tracker, &rows, &seen, at(0), refresh);
    let mut stated = dispatch_states(&queue);
    assert_eq!(stated.len(), MAX_EMISSIONS_PER_TICK, "one tick's enqueue is bounded");
    assert_eq!(queue.len(), 1_700 + MAX_EMISSIONS_PER_TICK);
    assert_eq!(queue.dropped_total(), 0, "the overflow ledger stays at 0");
    queue.ack(queue.len());

    // The exporter drains; the left-out rows follow on later ticks, none
    // over the cap, each exactly once.
    for tick in 1..10 {
        emit_tick(&sink, &mut tracker, &rows, &seen, at(60 * tick), refresh);
        let states = dispatch_states(&queue);
        assert!(states.len() <= MAX_EMISSIONS_PER_TICK, "tick {tick}: {}", states.len());
        stated.extend(states);
        queue.ack(queue.len());
    }
    assert_eq!(stated.len(), 2_000, "every item stated exactly once");
    stated.sort_unstable();
    stated.dedup();
    assert_eq!(stated, (1..=2_000).collect::<Vec<_>>());
    assert_eq!(queue.dropped_total(), 0);
}

fn dispatch_states(queue: &DurableQueue) -> Vec<u32> {
    queue
        .peek_batch(usize::MAX)
        .into_iter()
        .filter_map(|e| match e.record {
            TelemetryRecord::DispatchState(r) => Some(r.number),
            _ => None,
        })
        .collect()
}

/// A bulk record standing in for another producer's output.
fn bulk(n: u32) -> TelemetryEnvelope {
    TelemetryEnvelope::new(
        "host-a",
        TelemetryRecord::SweepStarted(SweepStartedRecord {
            story_points: None,
            repo: "rjwalters/loom".to_string(),
            visibility: RepoVisibility::Public,
            issue: n,
            sweep_id: format!("sweep-issue-{n}-0"),
            started_at: at(0),
            facts: Default::default(),
        }),
    )
}

#[test]
fn a_departed_item_is_forgotten_but_an_unobserved_repo_is_kept() {
    let mut tracker = StateTracker::default();
    let rows = vec![resolved("o/r", row(0, 1)), resolved("o/held", row(1, 2))];
    tracker.diff(&rows, &observed(&["o/r", "o/held"]), at(0), Duration::seconds(REFRESH));
    // Next tick: `o/r` observed with no rows; `o/held` not observed at all.
    let out = tracker.diff(&[], &observed(&["o/r"]), at(60), Duration::seconds(REFRESH));
    assert!(out.is_empty());
    // `o/held` returns unchanged: still quiet (not re-announced).
    let held = tracker.diff(
        &[resolved("o/held", row(1, 2))],
        &observed(&["o/held"]),
        at(120),
        Duration::seconds(REFRESH),
    );
    assert!(held.is_empty(), "{held:?}");
    // `o/r`'s item reappears: first sight again.
    let back = tracker.diff(
        &[resolved("o/r", row(0, 1))],
        &observed(&["o/r"]),
        at(180),
        Duration::seconds(REFRESH),
    );
    assert_eq!(back, vec![(0, StateTransition::Changed)]);
}

#[test]
fn resolve_rows_drops_unresolved_workspaces_and_names_observed_slugs() {
    let resolve = |idx: usize| {
        (idx == 0).then(|| QueueRepoRef {
            repo: "o/r".into(),
            visibility: RepoVisibility::Private,
        })
    };
    let observed_ws: BTreeSet<usize> = [0, 1].into_iter().collect();
    let (rows, slugs) = resolve_rows(vec![row(0, 1), row(1, 2)], &observed_ws, resolve);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slug, "o/r");
    assert_eq!(rows[0].visibility, RepoVisibility::Private);
    assert_eq!(slugs, observed(&["o/r"]));
}

#[test]
fn refresh_secs_falls_back_on_garbage() {
    assert_eq!(refresh_secs(None), DEFAULT_REFRESH_SECS);
    assert_eq!(refresh_secs(Some("0")), DEFAULT_REFRESH_SECS);
    assert_eq!(refresh_secs(Some("x")), DEFAULT_REFRESH_SECS);
    assert_eq!(refresh_secs(Some(" 30 ")), 30);
}

#[test]
fn build_record_carries_the_gate_and_omits_what_is_absent() {
    let mut r = row(0, 5);
    r.in_pool = false;
    r.exclusion = Some("cooling_down".into());
    r.gate_until = Some(at(300));
    r.iw = None;
    r.weight = None;
    let record = build_record(&resolved("o/r", r), StateTransition::Changed, "host-a", at(0), None);
    assert_eq!(record.repo, "o/r");
    assert_eq!(record.gate_until, Some(at(300)));
    assert_eq!(record.iw, None);
    let value = serde_json::to_value(&record).unwrap();
    assert!(value.get("weight").is_none());
}

#[test]
fn claimed_since_is_the_first_observation_and_resets_when_unclaimed() {
    let claimed = |n| {
        let mut r = row(0, n);
        r.in_pool = false;
        r.exclusion = Some("claimed".into());
        resolved("o/r", r)
    };
    let free = |n| resolved("o/r", row(0, n));
    let seen = observed(&["o/r"]);
    let refresh = Duration::seconds(REFRESH);
    let mut t = StateTracker::default();
    t.diff(&[free(1)], &seen, at(0), refresh);
    assert_eq!(t.claimed_since("o/r", 1), None, "unclaimed is absent, not now");
    t.diff(&[claimed(1)], &seen, at(60), refresh);
    t.diff(&[claimed(1)], &seen, at(120), refresh);
    assert_eq!(t.claimed_since("o/r", 1), Some(at(60)));
    t.diff(&[free(1)], &seen, at(180), refresh);
    assert_eq!(t.claimed_since("o/r", 1), None);
    t.diff(&[claimed(1)], &seen, at(240), refresh);
    assert_eq!(t.claimed_since("o/r", 1), Some(at(240)), "a re-claim restarts the bound");
}

#[test]
fn doctor_state_is_scoped_to_its_pr() {
    let cp =
        br#"{"phase":"doctor-done","doctor_escalation":{"pr":7,"rejections":2,"escalated":true}}"#;
    assert_eq!(doctor_state_from(cp, 7), Some((2, true)));
    assert_eq!(doctor_state_from(cp, 8), None, "another PR's history never applies");
    assert_eq!(doctor_state_from(br#"{"phase":"x"}"#, 7), None);
    assert_eq!(doctor_state_from(b"not json", 7), None);
}
