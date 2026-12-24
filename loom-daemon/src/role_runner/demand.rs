//! PR queue debt per axis: which open PR rows are work a role will drain.
//!
//! The demand-weighted role width, the Champion-first ceiling reservation and
//! the per-repository judge and doctor lanes they were sized for (#9392,
//! #9414, #10630, #10632) are retired (#17748): the step tick dispatches the
//! item roles, so no role-runner tick refreshed the ledger they read. Two
//! readers keep the per-axis rule:
//!
//! - **The role runner's queue gate** ([`listing_has_work`]): whether a label
//!   listing holds an item its role would drain, so an all-parked queue stays
//!   shut.
//! - **The build back-off's debt** ([`listing_debt`]): the `review + changes +
//!   merge` open PRs of one all-open listing, which the step tick records for
//!   the work finder.
//!
//! Each axis leaves out the PRs its role will not drain
//! ([`axis_park_labels`]). `autonomous.roleRunner.demandWidth` is parsed only
//! to warn ([`warn_retired_demand_width`]): every key is ignored, never
//! rejected.

use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

use crate::forge_listing::RestIssue;
use crate::work_finder::build_backoff::DebtReading;

/// One PR queue whose depth is debt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DebtAxis {
    /// `loom:review-requested` — judge's queue.
    Review,
    /// `loom:changes-requested` — doctor's queue.
    Changes,
    /// `loom:pr` — champion's merge queue.
    Merge,
}

impl DebtAxis {
    /// Every axis.
    pub const ALL: [Self; 3] = [Self::Review, Self::Changes, Self::Merge];

    /// The label whose open PR rows this axis counts.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Review => "loom:review-requested",
            Self::Changes => "loom:changes-requested",
            Self::Merge => "loom:pr",
        }
    }

    /// The axis a queue label feeds, if any.
    #[must_use]
    pub fn for_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.label() == label)
    }

    /// The axis `role`'s queue drains. Judge keys on review requests only:
    /// a `loom:changes-requested` PR is doctor's work until doctor returns it.
    #[must_use]
    pub fn for_role(role: &str) -> Option<Self> {
        match role {
            "judge" => Some(Self::Review),
            "doctor" => Some(Self::Changes),
            "champion" => Some(Self::Merge),
            _ => None,
        }
    }
}

/// Labels that make a `loom:pr` PR one Champion will not merge — held for a
/// human (#9410). The authoritative set is `champion-pr-merge.md`'s
/// "`loom:blocked` / `loom:operator` PRs ... are still not merge-eligible".
/// The critical-file hold (#6879) is one of these: it adds `loom:operator`
/// (`champion-critical-file-hold.md`); there is no separate
/// `loom:critical-file-hold` label, only a comment marker. `loom:frozen`
/// (#11743) is in it too: no role touches a frozen PR, and
/// `champion-pr-merge.md` skips it.
///
/// Derived (#11795): [`crate::work_finder::HOLD_NAMES`], the three holds and
/// the retired names that fold into them, so an unmigrated
/// `loom:operator-only` PR is still held.
pub use crate::work_finder::HOLD_NAMES as MERGE_HOLD_LABELS;

/// Labels whose presence means `axis`'s owning role will not drain the PR.
/// Each set is defined once, where its role's skip rule lives:
///
/// - Merge: [`MERGE_HOLD_LABELS`] (`champion-pr-merge.md`).
/// - Changes and review: [`crate::work_finder::PARK_LABELS`] (`loom:blocked`,
///   `loom:operator`, `loom:frozen` and the retired names that fold into
///   them, all from the label registry), the set `pr-queue` drops for Judge
///   and Doctor (#9421, #11743). Since #11861 `loom:operator` is in it on a PR
///   too: no role acts on an item a human must decide. The Doctor-cycle-cap
///   park (`loom:blocked` + `loom:changes-requested`) falls in this set.
///   `loom:treating` is a live Doctor claim, not a park, so it stays counted.
pub(crate) fn axis_park_labels(axis: DebtAxis) -> &'static [&'static str] {
    match axis {
        DebtAxis::Merge => &MERGE_HOLD_LABELS,
        DebtAxis::Changes | DebtAxis::Review => &crate::work_finder::PARK_LABELS,
    }
}

/// Open PR rows that count as debt on `axis`. PRs the axis's owning role will
/// not drain are left out ([`axis_park_labels`]): merge debt skips PRs held
/// for a human ([`MERGE_HOLD_LABELS`]), changes debt skips parked PRs
/// ([`crate::work_finder::PARK_LABELS`], #9421), and so does review debt
/// (#11743, #11861).
/// Counting undrainable PRs would keep the work finder's build back-off
/// (#9410) engaged on a host with many of them. Uses the labels already in
/// the listing rows. One exception on the changes axis (#11861): a Champion
/// hold sent to Doctor (`loom:changes-requested` + `loom:blocked`, its park
/// record in the body) is Doctor work; Doctor's `pr-queue` confirms it from
/// the trusted hold marker before acting.
pub fn count_axis_rows<'a>(axis: DebtAxis, rows: impl IntoIterator<Item = &'a RestIssue>) -> usize {
    let parks = axis_park_labels(axis);
    rows.into_iter()
        .filter(|r| r.is_pull_request && r.state.eq_ignore_ascii_case("open"))
        .filter(|r| {
            !r.labels.iter().any(|l| parks.contains(&l.as_str())) || champion_round_trip(axis, r)
        })
        .count()
}

/// The debt one **all-open** listing carries (#17748): per axis,
/// [`count_axis_rows`] over the rows that carry the axis's label. One listing
/// observes every axis at once, where the retired ledger saw each only when
/// its role ran.
#[must_use]
pub fn listing_debt(rows: &[RestIssue]) -> DebtReading {
    let count = |axis: DebtAxis| {
        count_axis_rows(
            axis,
            rows.iter()
                .filter(|r| r.labels.iter().any(|l| l == axis.label())),
        )
    };
    DebtReading {
        review: count(DebtAxis::Review),
        changes: count(DebtAxis::Changes),
        merge: count(DebtAxis::Merge),
    }
}

/// The listing-only hint that a parked PR is a Champion hold on its round
/// trip (#11861): out at Doctor on the changes axis, handed back to Judge on
/// the review axis. The body's park record is the hint; the role's
/// `pr-queue` confirms it from the trusted hold marker before acting. On the
/// changes axis a newer park record supersedes the hold (#17037): an
/// operator-parked PR is no Doctor run's work.
fn champion_round_trip(axis: DebtAxis, r: &RestIssue) -> bool {
    let shape = match axis {
        DebtAxis::Changes => crate::champion_hold::doctor_shape(&r.labels),
        DebtAxis::Review => crate::champion_hold::judge_shape(&r.labels),
        DebtAxis::Merge => false,
    };
    let declares = |body: &str| {
        crate::champion_hold::body_declares_hold(body)
            && (axis != DebtAxis::Changes || !crate::champion_hold::superseding_park(body))
    };
    shape && r.body.as_deref().is_some_and(declares)
}

/// Whether a queue label's listing holds work its role would drain: the
/// role runner's queue-gate decision (#9435). Pure over `(label, rows)`.
///
/// The merge and changes axes open the gate only on an open PR their role
/// will drain ([`count_axis_rows`]), so an all-parked `loom:changes-requested`
/// queue no longer dispatches a Doctor run that finds nothing. A label with no
/// axis keeps the plain "any row" rule. Review deliberately does not go
/// through [`count_axis_rows`], which also drops non-PR and non-open rows: it
/// keeps "any row", less parked rows (`loom:frozen` since #11743, every park
/// since #11861, which is the set Judge's `pr-queue` drops), so an all-parked
/// review queue no longer dispatches a Judge whose `pr-queue` would serve
/// nothing.
#[must_use]
pub fn listing_has_work(label: &str, rows: &[RestIssue]) -> bool {
    match DebtAxis::for_label(label) {
        Some(DebtAxis::Review) => rows.iter().any(|r| {
            !r.labels
                .iter()
                .any(|l| crate::work_finder::PARK_LABELS.contains(&l.as_str()))
                || champion_round_trip(DebtAxis::Review, r)
        }),
        Some(axis) => count_axis_rows(axis, rows) > 0,
        None => !rows.is_empty(),
    }
}

/// The retired `demandWidth` block, under `autonomous.roleRunner`.
pub const DEMAND_WIDTH_KEY: &str = "demandWidth";

/// Every key `autonomous.roleRunner.demandWidth` had when it was retired
/// (#17748): demand-weighted width (`enabled`, `perRun`, `max`), the
/// Champion-first reservation (`reserve`, `nonPrFloor`), the ledger's
/// freshness limit (`staleSecs`) and the per-repository lanes (`laneK`,
/// `perRepoCap`, `doctorMaxPerRepo`).
pub const RETIRED_DEMAND_WIDTH_KEYS: [&str; 9] = [
    "enabled",
    "perRun",
    "max",
    "reserve",
    "nonPrFloor",
    "staleSecs",
    "doctorMaxPerRepo",
    "laneK",
    "perRepoCap",
];

/// What an `autonomous.roleRunner` block still sets under the retired
/// `demandWidth`, as paths under `roleRunner`: `demandWidth.<key>` for each
/// key of the block, sorted, or `demandWidth` alone when the block is not an
/// object. Empty when the block is absent or `null`. Every one is ignored;
/// the list is only what [`warn_retired_demand_width`] names.
#[must_use]
pub fn retired_demand_width_keys(block: &serde_json::Value) -> Vec<String> {
    match block.get(DEMAND_WIDTH_KEY) {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Object(obj)) => {
            let mut keys: Vec<String> = obj
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| format!("{DEMAND_WIDTH_KEY}.{k}"))
                .collect();
            keys.sort();
            keys
        }
        Some(_) => vec![DEMAND_WIDTH_KEY.to_string()],
    }
}

/// Warn, once per key per process, that an `autonomous.roleRunner` block
/// still sets `demandWidth`. Nothing reads it: the item roles run as steps,
/// and the build back-off counts its own debt from the step tick's listing.
/// The config is never rejected, so a host that sets it keeps starting.
pub fn warn_retired_demand_width(block: &serde_json::Value) {
    for key in retired_demand_width_keys(block) {
        let first = warned()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        if first {
            log::warn!(
                "role_runner: autonomous.roleRunner.{key} is retired and ignored: the item \
                 roles run as work-finder steps and the build back-off reads the step tick's \
                 own listing (#17748)"
            );
        }
    }
}

fn warned() -> &'static Mutex<BTreeSet<String>> {
    static WARNED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(BTreeSet::new()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "tests/demand.rs"]
mod tests;
