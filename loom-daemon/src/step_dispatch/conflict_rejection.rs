//! A Champion merge step's `rejected`, settled against the PR (#17691).
//!
//! `rejected` says a criterion failed, not what became of the PR. For a stale
//! PR the session moved it out of `loom:pr`. For a base conflict it left
//! `loom:pr` in place, so the next draw on any host was another merge step on
//! the same conflict, about every two minutes, until the hourly conflict pass
//! came round.
//!
//! So the step's end sends no release for a `rejected` line
//! ([`crate::fleet_dispatch::worker::defer_release`]): the captain's row stays
//! and no host is granted the PR. The next step tick settles it here, with the
//! registry lock released, from a fresh read of the PR:
//!
//! | The PR now | Labels | Captain release | Ledger |
//! |---|---|---|---|
//! | closed, merges cleanly, or left `loom:pr` for anything but this conflict | none | `verdict` | as classified |
//! | conflicts with its base | the conflict pass's own transition ([`route_rejected`]) | `ci_wait` | `noop` / [`BASE_CONFLICT`] |
//! | a peer already routed the conflict | none | `ci_wait` | `noop` / [`BASE_CONFLICT`] |
//! | `mergeable=UNKNOWN`, permission unverifiable, or a write failed | none | `base_conflict_hold` | `noop` / [`BASE_CONFLICT`] |
//! | could not be read | none | `base_conflict_hold` | `probe_failed`, as for any step |
//!
//! "Could not be read" means the step's post-state read failed. A merge step
//! holds no claim label, so nothing else takes that read before this one.
//!
//! The labels are what hold a conflicting PR: every host reads them, they
//! survive a captain restart, and neither time nor a base move ends them. The
//! `ci_wait` hold (5 min, no inputs) only covers a host whose listing predates
//! them. A last-good listing can be older than that, so it draws no merge step
//! at all ([`crate::step_dispatch::tick::exclude_stale_merges`]). The hold never delays the PR's return: a routed PR gets `loom:pr` back only
//! from a Judge, whose own verdict clears every hold on the item.
//!
//! An unsettled PR is asked again on each later tick for [`RETRY_FOR`], and
//! once more at the first tick past it ([`retry`]). Its captain hold ([`CONFLICT_HOLD_OUTCOME`], 5 min, no merge
//! slot) is renewed each time it stays unsettled and lifted as soon as the PR
//! turns out not to conflict, with this host's own ledger wait. A retry that
//! routes it turns that hold into a `ci_wait` one, starting then. A PR still
//! unsettled at that last ask is left to the conflict pass: once the hold
//! lapses, a fresh listing can draw a merge step on it until the pass visits.
//!
//! The release is sent once, with no acknowledgement or retry (#18051). If the
//! captain misses the `ci_wait` conversion of a routed PR, only the labels hold
//! it, so a host whose listing predates them can run one more merge session.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::outcome_ledger::{OutcomeClass, StepOutcome, BASE_CONFLICT};
use crate::claim_reconciliation::review_conflict::{route_rejected, RejectedPr};
use crate::fleet_dispatch::table::{CI_WAIT_OUTCOME, CONFLICT_HOLD_OUTCOME};
use crate::fleet_dispatch::worker;
use crate::step_role::StepRole;
use crate::sweep_registry::step_spawn::ended::EndedStep;

/// How long an unsettled rejection is asked again. The conflict pass was seen
/// to visit a workspace about once an hour; past that it has the PR.
pub const RETRY_FOR: Duration = Duration::from_secs(3600);

/// One read of a PR: its labels, and whether it is closed.
pub(super) type PrRead = (Vec<String>, bool);

/// Unsettled PRs and when to stop asking, per workspace root.
type Unsettled = HashMap<PathBuf, BTreeMap<u32, Waiting>>;

/// One unsettled PR: when to stop asking, and the step whose grant speaks for
/// the captain's hold on it.
struct Waiting {
    until: Instant,
    sweep_id: String,
}

fn unsettled() -> std::sync::MutexGuard<'static, Unsettled> {
    static UNSETTLED: OnceLock<Mutex<Unsettled>> = OnceLock::new();
    UNSETTLED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Is `outcome` a merge step's `rejected`, the one this module settles?
#[must_use]
pub fn is_rejection(role: StepRole, outcome: &StepOutcome) -> bool {
    role == StepRole::ChampionMerge
        && outcome.class == OutcomeClass::Verdict
        && outcome.reason == "rejected"
}

fn route(gh_bin: &Path, root: &Path, item: u32, read: Option<&PrRead>) -> RejectedPr {
    match read {
        None => RejectedPr::Unsettled,
        Some((_, true)) => RejectedPr::NoConflict,
        Some((_, false)) => route_rejected(gh_bin, root, item),
    }
}

/// Settle `step`, whose session reported `line`, given a `read` of its PR made
/// just now: route a base conflict, send the release its end kept back, and
/// return the line the ledger classifies. Any other step's line is returned as
/// it is.
pub(super) fn settle(
    gh_bin: &Path,
    root: &Path,
    step: &EndedStep,
    line: Option<StepOutcome>,
    read: Option<&PrRead>,
) -> Option<StepOutcome> {
    let rejected = line.as_ref().is_some_and(|l| is_rejection(step.role, l));
    let found = if rejected {
        route(gh_bin, root, step.item, read)
    } else {
        RejectedPr::NoConflict
    };
    if found == RejectedPr::NoConflict {
        worker::release_deferred(&step.sweep_id, OutcomeClass::Verdict.as_str());
        return line;
    }
    log::info!(
        "work_finder: PR #{} was rejected by {} and is {found:?} against its base (#17691)",
        step.item,
        step.sweep_id
    );
    if found == RejectedPr::Unsettled {
        unsettled().entry(root.to_path_buf()).or_default().insert(
            step.item,
            Waiting {
                until: Instant::now() + RETRY_FOR,
                sweep_id: step.sweep_id.clone(),
            },
        );
        worker::hold_deferred(&step.sweep_id);
    } else {
        worker::release_deferred(&step.sweep_id, CI_WAIT_OUTCOME);
    }
    Some(StepOutcome::new(OutcomeClass::Noop, BASE_CONFLICT))
}

/// Does `root` have a rejection to ask about again?
pub(super) fn has_unsettled(root: &Path) -> bool {
    unsettled().contains_key(root)
}

/// Ask again about each unsettled rejection of `root`, `read` giving the PR as
/// it is now. One that is settled, or is still unsettled after [`RETRY_FOR`], is
/// dropped. `recovered` is told each PR that turned out not to conflict, so
/// this host's own wait for the rejection can end too.
pub(super) fn retry(
    gh_bin: &Path,
    root: &Path,
    read: impl Fn(u32) -> Option<PrRead>,
    mut recovered: impl FnMut(u32),
) {
    let waiting = unsettled().remove(root).unwrap_or_default();
    let now = Instant::now();
    let left: BTreeMap<u32, Waiting> = waiting
        .into_iter()
        .filter(|(item, w)| {
            match route(gh_bin, root, *item, read(*item).as_ref()) {
                RejectedPr::Unsettled if w.until > now => {
                    worker::hold_deferred(&w.sweep_id);
                    true
                }
                // The last ask: renew the hold once and forget the grant.
                RejectedPr::Unsettled => {
                    worker::release_deferred(&w.sweep_id, CONFLICT_HOLD_OUTCOME);
                    false
                }
                // Lifts the captain's hold: the PR is drawable at once.
                RejectedPr::NoConflict => {
                    worker::release_deferred(&w.sweep_id, OutcomeClass::Verdict.as_str());
                    recovered(*item);
                    false
                }
                RejectedPr::Conflict => {
                    worker::release_deferred(&w.sweep_id, CI_WAIT_OUTCOME);
                    false
                }
            }
        })
        .collect();
    if !left.is_empty() {
        unsettled().insert(root.to_path_buf(), left);
    }
}

#[cfg(test)]
#[path = "conflict_rejection_tests.rs"]
mod tests;
