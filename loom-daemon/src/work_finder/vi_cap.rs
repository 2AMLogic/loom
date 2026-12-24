//! The `loom:very-important` flood cap, applied where the level is read
//! (#11509).
//!
//! A label cannot be refused when it is applied, so the cap is enforced where
//! the level is read. Per workspace, only the [`VERY_IMPORTANT_CAP`] oldest
//! **open** very-important issues keep the level
//! ([`crate::priority_pick::very_important_holders`]); every other
//! very-important issue in that listing is **demoted**: its in-memory labels
//! have `loom:very-important` replaced by `loom:important`, so
//! [`crate::priority_pick::Level::of`] stays the one level source and the
//! draw and the published ready queue all see `important`. The forge labels
//! are never touched.
//!
//! The step engine's draw applies it ([`apply`]) over the items it weighed.
//! Until #17567 the `loom:issue` scheduling tick also ran it over its ready
//! listing, with every open very-important issue of the workspace fetched
//! beside it; that pass went with the tick (#17747).
//!
//! The cap never reads who applied the label, so it binds every actor
//! (operator, Guide, Champion) alike. Demotions are kept on the
//! [`super::TickReport`], exported in `pick.decision`
//! (`very_important_demoted`).

use super::WorkItem;
use crate::priority_pick::{
    very_important_holders, IssueKey, Level, IMPORTANT_LABEL, VERY_IMPORTANT_CAP,
    VERY_IMPORTANT_LABEL,
};

/// One very-important issue the cap ranked as important this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViDemotion {
    /// The workspace's index in the tick.
    pub workspace_idx: usize,
    /// The demoted issue.
    pub number: u32,
    /// The issue holding the workspace's very-important slot.
    pub holder: u32,
}

fn is_very_important(item: &WorkItem) -> bool {
    item.labels.iter().any(|l| l == VERY_IMPORTANT_LABEL)
}

/// The registry's `hold` labels (#10013), derived rather than hand-listed,
/// with the retired names that fold into one (#11795).
use super::labels::HOLD_NAMES as HOLD_SET;

/// The approved-ready label: with [`super::labels::BUILDING_LABEL`], the
/// states in which a very-important issue is live work.
const READY_LABEL: &str = "loom:issue";

/// Whether `item` is eligible to hold the very-important slot (#11559): it
/// is live (`loom:issue` or `loom:building`) and carries no `hold` label.
/// Does not check the very-important label itself.
fn holds_slot(item: &WorkItem) -> bool {
    let live = item
        .labels
        .iter()
        .any(|l| l == READY_LABEL || l == super::labels::BUILDING_LABEL);
    live && !item.labels.iter().any(|l| HOLD_SET.contains(&l.as_str()))
}

fn key(item: &WorkItem) -> IssueKey {
    IssueKey {
        number: item.number,
        created_at: item.created_at.clone(),
        level: Level::VeryImportant,
        main_red_fix: false,
    }
}

/// Apply the cap to workspace `idx`'s `ready` listing. `open_vi` is every
/// open very-important issue of the workspace (any state), or `None` when
/// unknown; the ready listing's own very-important issues always count too.
/// Only rows that pass [`holds_slot`] (from either input) can hold the slot;
/// every other very-important ready issue is demoted once a holder exists,
/// eligible or not. With no eligible holder nothing is demoted.
/// Returns the demotions, in `ready` order. Pure: no forge, no log.
pub fn apply(idx: usize, ready: &mut [WorkItem], open_vi: Option<&[WorkItem]>) -> Vec<ViDemotion> {
    let ready_vi = ready.iter().filter(|i| is_very_important(i)).count();
    if ready_vi <= VERY_IMPORTANT_CAP && open_vi.is_none() {
        return Vec::new();
    }
    let open: Vec<IssueKey> = ready
        .iter()
        .filter(|i| is_very_important(i))
        .chain(open_vi.unwrap_or_default())
        .filter(|i| holds_slot(i))
        .map(key)
        .collect();
    let holders = very_important_holders(&open);
    let Some(&holder) = holders.first() else {
        return Vec::new();
    };
    let mut demoted = Vec::new();
    for item in ready.iter_mut() {
        if !is_very_important(item) || holders.contains(&item.number) {
            continue;
        }
        item.labels.retain(|l| l != VERY_IMPORTANT_LABEL);
        if !item.labels.iter().any(|l| l == IMPORTANT_LABEL) {
            item.labels.push(IMPORTANT_LABEL.to_string());
        }
        demoted.push(ViDemotion {
            workspace_idx: idx,
            number: item.number,
            holder,
        });
    }
    demoted
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "vi_cap_tests.rs"]
mod tests;
