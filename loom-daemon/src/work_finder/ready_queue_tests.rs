//! Coverage for the per-issue ready queue (Issue #8852): the rows the step
//! tick records are ranked with the daemon's own comparator and published
//! with their level. Its own file, independent of the shared
//! `work_finder/tests.rs` harness.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use super::super::*;
use crate::types::{QueueDisposition, ReadyQueueRow};

/// A queue row as the step tick records one: the item's ordering keys and
/// its disposition.
fn row(
    idx: usize,
    weight: u32,
    n: u32,
    labels: &[&str],
    created: &str,
    disposition: QueueDisposition,
) -> ready_queue::TickQueueRow {
    let labels: Vec<String> = labels.iter().map(|l| (*l).to_string()).collect();
    ready_queue::TickQueueRow {
        key: PriorityCandidate {
            workspace_idx: idx,
            workspace_weight: weight,
            created_at: Some(created.to_string()),
            number: n,
            level: crate::priority_pick::Level::of(&labels),
            main_red_fix: false,
        },
        disposition: Some(disposition),
        detail: None,
        updated_at: None,
        held_until: None,
        story_points: None,
        step: None,
    }
}

/// The queue follows the daemon's own comparator (#11508): level first, then
/// oldest first, then number. Workspace priority is not a rank key, and each
/// row reports its level (#11510).
#[test]
fn queue_is_ranked_by_dispatch_order_and_reports_the_level() {
    let report = TickReport {
        queue: vec![
            row(
                0,
                1,
                5,
                &["loom:issue"],
                "2026-09-03T00:00:00Z",
                QueueDisposition::DeferredCapacity,
            ),
            row(
                0,
                1,
                6,
                &["loom:issue", "loom:important"],
                "2026-09-04T00:00:00Z",
                QueueDisposition::Dispatched,
            ),
            row(
                0,
                1,
                8,
                &["loom:issue"],
                "2026-09-05T00:00:00Z",
                QueueDisposition::DeferredCapacity,
            ),
            row(
                0,
                1,
                7,
                &["loom:issue"],
                "2026-09-01T00:00:00Z",
                QueueDisposition::DeferredCapacity,
            ),
            row(1, 10, 1, &["loom:issue"], "2026-09-09T00:00:00Z", QueueDisposition::Dispatched),
        ],
        ..TickReport::default()
    };
    let roots = vec![PathBuf::from("/repo/a"), PathBuf::from("/repo/b")];
    let q: Vec<ReadyQueueRow> = ready_queue::finish(&report.queue, &roots);

    let order: Vec<(u32, QueueDisposition)> = q.iter().map(|r| (r.issue, r.disposition)).collect();
    assert_eq!(
        order,
        vec![
            (6, QueueDisposition::Dispatched),
            (7, QueueDisposition::DeferredCapacity),
            (5, QueueDisposition::DeferredCapacity),
            (8, QueueDisposition::DeferredCapacity),
            (1, QueueDisposition::Dispatched),
        ]
    );
    assert_eq!(q[4].repo, "/repo/b");
    assert_eq!(q[0].rank, 1);
    assert_eq!(q[0].level, crate::priority_pick::Level::Important);
    assert_eq!(q[1].level, crate::priority_pick::Level::Default);
    assert!(!q[0].urgent, "urgent is always false");
    let wire = serde_json::to_value(&q[0]).unwrap();
    assert_eq!(wire["level"], "important");
    assert!(wire.get("operator_priority").is_none() && wire.get("tier").is_none(), "{wire}");
}

fn oldest_first(a: Option<&String>, b: Option<&String>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// The documented #11103/#11508/#11547 order, written out independently of
/// `candidate_keys`: verified red-main fix first; level highest first;
/// `createdAt` oldest first; number asc. A change to dispatch order must update both this and
/// `candidate_keys` — which is the point.
fn reference_cmp(a: &PriorityCandidate, b: &PriorityCandidate) -> std::cmp::Ordering {
    b.main_red_fix
        .cmp(&a.main_red_fix)
        .then(b.level.cmp(&a.level))
        .then(oldest_first(a.created_at.as_ref(), b.created_at.as_ref()))
        .then(a.number.cmp(&b.number))
}

/// Every candidate over a small domain that exercises every key's tie and
/// both directions of every key, plus a workspace priority the keys ignore.
fn candidate_domain() -> Vec<PriorityCandidate> {
    use crate::priority_pick::Level;
    let times = [
        None,
        Some("2026-01-01T00:00:00Z"),
        Some("2026-02-01T00:00:00Z"),
    ];
    let mut out = Vec::new();
    for workspace_weight in [0, 100] {
        for main_red_fix in [false, true] {
            for level in [Level::Default, Level::Important, Level::VeryImportant] {
                for created_at in times {
                    for number in [1, 2] {
                        out.push(PriorityCandidate {
                            workspace_weight,
                            main_red_fix,
                            level,
                            created_at: created_at.map(str::to_string),
                            number,
                            ..PriorityCandidate::default()
                        });
                    }
                }
            }
        }
    }
    out
}

/// The property, exhaustively over every pair in the domain: the
/// lexicographic compare of `candidate_keys` IS `candidate_cmp`, and both
/// match the documented order.
#[test]
fn candidate_keys_lexicographic_compare_is_candidate_cmp() {
    let domain = candidate_domain();
    for a in &domain {
        for b in &domain {
            let by_keys = ready_queue::candidate_keys(a).cmp(&ready_queue::candidate_keys(b));
            assert_eq!(by_keys, candidate_cmp(a, b), "{a:?} vs {b:?}");
            assert_eq!(by_keys, reference_cmp(a, b), "{a:?} vs {b:?}");
        }
    }
}

/// The wire projection names the keys in comparator order, carries each
/// row's own values, and distinguishes every pair the comparator does
/// (workspace priority, not a key, never distinguishes two rows).
#[test]
fn candidate_keys_project_to_named_wire_keys() {
    assert_eq!(
        ready_queue::ordering_names(),
        vec!["main_red_fix", "level", "created_at", "number"]
    );
    let c = PriorityCandidate {
        workspace_weight: 7,
        level: crate::priority_pick::Level::VeryImportant,
        created_at: Some("2026-01-01T00:00:00Z".into()),
        number: 42,
        main_red_fix: true,
        ..PriorityCandidate::default()
    };
    let values: Vec<serde_json::Value> = ready_queue::plan_keys(&c)
        .into_iter()
        .map(|k| k.value)
        .collect();
    assert_eq!(
        values,
        vec![
            serde_json::json!(true),
            serde_json::json!(2),
            serde_json::json!("2026-01-01T00:00:00Z"),
            serde_json::json!(42),
        ]
    );
    let domain = candidate_domain();
    for a in &domain {
        for b in &domain {
            let equal_keys = ready_queue::plan_keys(a) == ready_queue::plan_keys(b);
            assert_eq!(equal_keys, candidate_cmp(a, b).is_eq(), "{a:?} vs {b:?}");
        }
    }
}
