//! Per-issue ready-queue recording (Issue #8852).
//!
//! The step tick (`step_dispatch::tick`) records one
//! [`TickQueueRow`] per item it lists, with the item's ordering keys and, once
//! the tick decides, what it did with it, so the operator can see which issue
//! is next and what is holding each one.
//!
//! Rows are ranked with [`super::candidate_cmp`], the comparator the queue is
//! published in, so the queue order is never re-derived here. An item the
//! classification or the draw passed is ranked by the same comparator, which
//! shows where it would sit once unblocked.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::types::{PlanKey, QueueDisposition, ReadyQueueRow};

use super::{candidate_cmp, PriorityCandidate, WorkItem};

/// One recorded row before it is ranked and given a repo name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickQueueRow {
    /// The ordering keys, exactly as dispatch uses them.
    pub key: PriorityCandidate,
    /// What the tick did with it. `None` only until the tick decides;
    /// [`finish`] treats a still-`None` row as a capacity deferral.
    pub disposition: Option<QueueDisposition>,
    /// Specifics (park label, open PR number, error text).
    pub detail: Option<String>,
    /// The issue's `updatedAt` from the listing, which seeds its queue-dwell
    /// clock (#8856, `observability::ops::dwell`).
    pub updated_at: Option<String>,
    /// When a time-boxed hold clears (Issue #9311): `RecheckInterval`,
    /// `DispatchBackoff`/`OpenPrBackoff`, `NoopCooldown`, `Declined`, or
    /// `PrlessRetry`. `None` for every other disposition, including a
    /// candidate still awaiting pass 2 — `dispatch_plan::annotate_rows` copies
    /// this straight into `RowPlan::held_until`.
    pub held_until: Option<DateTime<Utc>>,
    /// The issue's resolved story-point size (#9432), from its single
    /// `points:*` label (Issue #9674). Resolved once here from the listing's
    /// label projection — zero extra forge reads — so the disposition
    /// exporter can sum the frozen backlog's weight without reading the
    /// forge.
    pub story_points: Option<u32>,
    /// The step the row's item is drawn for (#11909): every step-tick row
    /// names one; `None` on the issue-sweep rows, which the plan reads as
    /// `builder`.
    pub step: Option<crate::work_finder::step_item::Step>,
}

/// The ordering keys for `item` in workspace `idx`. The level comes only
/// from the item's own `loom:important` / `loom:very-important` label
/// (#11508).
///
/// `repo_red` is whether that repo's `main` is verified red this tick
/// (#9244): [`PriorityCandidate::main_red_fix`] is set only then, so a marker
/// on a green repo is inert. It is the leading ordering key (#11547).
#[must_use]
pub fn key_of(
    idx: usize,
    workspace_weight: u32,
    item: &WorkItem,
    repo_red: bool,
) -> PriorityCandidate {
    PriorityCandidate {
        workspace_idx: idx,
        workspace_weight,
        created_at: item.created_at.clone(),
        number: item.number,
        level: crate::priority_pick::Level::of(&item.labels),
        main_red_fix: repo_red && item.is_main_red_fix(),
    }
}

/// Sort one workspace's items into the in-workspace order (#11103): verified
/// red-main fix first (#11547), level, oldest `createdAt`, issue number.
/// `repo_red` is whether the repo's `main` is verified red this tick: on a
/// green repo the marker has no effect on the order.
pub fn sort_lanes(items: &mut [WorkItem], repo_red: bool) {
    items.sort_by(|a, b| {
        super::workspace_draw::in_workspace_cmp(
            &key_of(0, 0, a, repo_red),
            &key_of(0, 0, b, repo_red),
        )
    });
}

/// The dispatch-order seam (Issue #9288): [`candidate_cmp`] is the
/// lexicographic compare of [`candidate_keys`].
pub use super::ordering::{candidate_keys, CandidateKey, KeyValue};

/// The comparator's key names, in order — the plan's `ordering`.
#[must_use]
pub fn ordering_names() -> Vec<String> {
    candidate_keys(&PriorityCandidate::default())
        .iter()
        .map(|k| k.name.to_string())
        .collect()
}

/// `c`'s keys as wire [`PlanKey`]s.
#[must_use]
pub fn plan_keys(c: &PriorityCandidate) -> Vec<PlanKey> {
    candidate_keys(c)
        .iter()
        .map(|k| PlanKey {
            name: k.name.to_string(),
            value: k.value.to_json(),
        })
        .collect()
}

/// Set the outcome for candidate `cand` whose row is still undecided; `false`
/// when there was none, so the caller does not count one decided earlier.
pub fn resolve(
    rows: &mut [TickQueueRow],
    cand: &PriorityCandidate,
    disposition: QueueDisposition,
    detail: Option<String>,
) -> bool {
    let row = rows.iter_mut().find(|r| {
        r.disposition.is_none()
            && r.key.workspace_idx == cand.workspace_idx
            && r.key.number == cand.number
    });
    let Some(row) = row else {
        return false;
    };
    row.disposition = Some(disposition);
    row.detail = detail;
    true
}

/// The display name of workspace `idx`: its repo root, or `workspace #idx`.
fn repo_name(idx: usize, roots: &[PathBuf]) -> String {
    roots
        .get(idx)
        .map_or_else(|| format!("workspace #{idx}"), |p| p.display().to_string())
}

/// Display names for a list of workspace indexes.
#[must_use]
pub fn repo_names(idxs: &[usize], roots: &[PathBuf]) -> Vec<String> {
    idxs.iter().map(|i| repo_name(*i, roots)).collect()
}

/// Rank the recorded rows in dispatch order and name each row's repo.
///
/// `roots[i]` is workspace `i`'s repo root; an index with no root is shown as
/// `workspace #i`.
#[must_use]
pub fn finish(rows: &[TickQueueRow], roots: &[PathBuf]) -> Vec<ReadyQueueRow> {
    ranked(rows)
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            debug_assert!(r.disposition.is_some(), "unresolved queue row #{}", r.key.number);
            let disposition = r.disposition.unwrap_or(QueueDisposition::DeferredCapacity);
            ReadyQueueRow {
                rank: i + 1,
                repo: repo_name(r.key.workspace_idx, roots),
                issue: r.key.number,
                workspace_weight: r.key.workspace_weight,
                // Deprecated by #9244 (its label deleted in #11105): always
                // false, kept only for wire compatibility.
                urgent: false,
                // The level dispatch ordered it by (after the cap, #11509).
                level: r.key.level,
                // The verified red-main fix (#9244): a gate bypass since
                // #11508, not an ordering key.
                main_red_fix: r.key.main_red_fix,
                created_at: r.key.created_at.clone(),
                story_points: r.story_points,
                disposition,
                detail: r.detail.clone(),
                state: disposition.state().to_string(),
                reason: disposition.reason().to_string(),
                plan: crate::types::RowPlan::default(),
            }
        })
        .collect()
}

/// `rows` in comparator order — the order [`finish`] ranks them in, shared
/// with `dispatch_plan::annotate` so the two index the same row.
#[must_use]
pub fn ranked(rows: &[TickQueueRow]) -> Vec<&TickQueueRow> {
    let mut sorted: Vec<&TickQueueRow> = rows.iter().collect();
    sorted.sort_by(|a, b| candidate_cmp(&a.key, &b.key));
    sorted
}

#[cfg(test)]
#[path = "ready_queue_tests.rs"]
mod tests;
