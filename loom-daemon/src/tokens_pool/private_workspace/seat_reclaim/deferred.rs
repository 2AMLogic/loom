//! The second look (#18062): a checkout only a fetch could clear is inspected
//! again after every removal that needs none, so a slow or failing fetch never
//! spends an admission's budget ahead of one.
//!
//! Fetching and sizing free nothing by themselves, so both also stop
//! [`EXTRA_WORK_WINDOW`] into the pass, budgeted or not.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::{
    inspect_entry, preserve, stopped_at, Budget, CloneUnderInspection, InspectionPhase, PrLookup,
    PrNumberLookup, RegisteredCheckout, SeatReclaimArgs, SeatReclaimOutcome,
};
use crate::tokens_pool::private_workspace::repository::WorktreeEntry;

/// Fetching and sizing start only this long after the pass began. The host
/// cuts the whole exec off at
/// [`DOCKER_RUN_TIMEOUT`](crate::tokens_pool::docker_cli::DOCKER_RUN_TIMEOUT)
/// (600s) and then loses the report, so the extra work leaves it a margin.
pub(super) const EXTRA_WORK_WINDOW: Duration = Duration::from_secs(420);

/// How long a fetch or a sizing walk may still run, at most `limit`: `None`
/// once `until` has passed or an admission's budget is spent.
pub(super) fn time_left(budget: &Budget, until: Instant, limit: Duration) -> Option<Duration> {
    if budget.exhausted() {
        return None;
    }
    let window = limit.min(until.saturating_duration_since(Instant::now()));
    Some(budget.cap(window)).filter(|left| !left.is_zero())
}

/// The pull request a checkout stands for, as the forge is asked about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PrTarget {
    /// The one on this branch.
    Branch(String),
    /// The one a detached checkout's marker names.
    Number(u64),
}

/// Immutable fetch inputs only. No first-look answer can establish that
/// the branch is still clear of open PRs when the retry runs (#17893).
pub(super) struct MissingHeads {
    pub(super) target: PrTarget,
    pub(super) tip: String,
    pub(super) heads: Vec<String>,
}

/// A checkout the first look left unrecorded.
pub(super) struct Deferred {
    /// Why it stays if the second look never runs.
    pub(super) reason: String,
    missing: Option<MissingHeads>,
}

/// Which look [`inspect_entry`] is taking.
#[derive(Clone, Copy)]
pub(super) enum Look<'a> {
    /// Fetches nothing.
    Local,
    /// May fetch what the clone lacks, until `until`.
    Fetching { first: &'a Deferred, until: Instant },
}

impl<'a> Look<'a> {
    /// Only prefetch for the checkout the first look asked about.
    pub(super) fn missing_for(self, target: &PrTarget, tip: &str) -> &'a [String] {
        match self {
            Self::Local => &[],
            Self::Fetching { first, .. } => first
                .missing
                .as_ref()
                .filter(|item| item.target == *target && item.tip == tip)
                .map_or(&[], |item| &item.heads),
        }
    }
}

/// What [`inspect_entry`] concluded about one checkout.
pub(super) enum Inspected {
    /// Git removed the registration.
    Removed,
    Kept,
    /// First look only: kept unless a fetch shows otherwise.
    Deferred(Deferred),
}

/// Keep a checkout that only a fetch could clear: recorded at the second
/// look, handed back for one at the first.
pub(super) fn keep_or_defer(
    look: Look<'_>,
    outcome: &mut SeatReclaimOutcome,
    id: &str,
    reason: &str,
    missing: Option<MissingHeads>,
) -> Inspected {
    match look {
        Look::Local => Inspected::Deferred(Deferred {
            reason: reason.to_owned(),
            missing,
        }),
        Look::Fetching { .. } => {
            preserve(outcome, id, reason);
            Inspected::Kept
        }
    }
}

/// A deferred checkout and what inspecting it again needs.
pub(super) struct Retry {
    repo: PathBuf,
    repository: String,
    entry: WorktreeEntry,
    id: String,
    canonical: Option<PathBuf>,
    deferred: Deferred,
}

impl Retry {
    pub(super) fn new(
        clone: &CloneUnderInspection<'_>,
        checkout: &RegisteredCheckout<'_>,
        deferred: Deferred,
    ) -> Self {
        Self {
            repo: clone.path.to_path_buf(),
            repository: clone.repository.to_owned(),
            entry: checkout.entry.clone(),
            id: checkout.id.clone(),
            canonical: checkout.canonical.clone(),
            deferred,
        }
    }
}

/// What the second look shares with the first.
pub(super) struct Pass<'a> {
    pub(super) root: &'a Path,
    pub(super) args: &'a SeatReclaimArgs,
    pub(super) pr_at_head: &'a PrLookup<'a>,
    pub(super) pr_by_number: &'a PrNumberLookup<'a>,
    pub(super) now: DateTime<Utc>,
    pub(super) budget: &'a Budget,
    pub(super) until: Instant,
}

/// Run every gate again for each deferred checkout, fetching where the clone
/// lacks what a gate asks about. Each ends up removed or recorded, including
/// those the pass has no time left for.
pub(super) fn second_look(pass: &Pass<'_>, retries: Vec<Retry>, outcome: &mut SeatReclaimOutcome) {
    if retries.is_empty() {
        return;
    }
    // The forge facade clamps each read to this deadline, including any
    // transport retry. A timeout yields an unknown PR state.
    let until = pass.budget.0.map_or(pass.until, |end| end.min(pass.until));
    let _reads = crate::gh_invocation::read_deadline::enter(until);
    // Only a checkout that contains no registered worktree was deferred, and
    // the pass's registrations do not change under it.
    let checkout_ancestors = BTreeSet::new();
    for retry in retries {
        if outcome.inspection_error.is_some()
            || pass.budget.stops(outcome)
            || Instant::now() >= pass.until
        {
            preserve(outcome, &retry.id, &retry.deferred.reason);
            continue;
        }
        let clone = CloneUnderInspection {
            root: pass.root,
            path: &retry.repo,
            repository: &retry.repository,
            checkout_ancestors: &checkout_ancestors,
        };
        let checkout = RegisteredCheckout {
            id: retry.id.clone(),
            entry: &retry.entry,
            canonical: retry.canonical.clone(),
        };
        // The first look already counted this checkout.
        let scanned = outcome.worktrees_scanned;
        let inspected = inspect_entry(
            &clone,
            &checkout,
            pass.args,
            pass.pr_at_head,
            pass.pr_by_number,
            pass.now,
            pass.budget,
            Look::Fetching {
                first: &retry.deferred,
                until: pass.until,
            },
            outcome,
        );
        outcome.worktrees_scanned = scanned;
        match inspected {
            Ok(Inspected::Removed) => {}
            // More time might have cleared it, even if no later checkout is
            // left to find the budget spent.
            Ok(_) => {
                pass.budget.stops(outcome);
            }
            Err(error) => {
                preserve(outcome, &retry.id, &retry.deferred.reason);
                outcome.inspection_error = Some(stopped_at(&retry.id, error));
                outcome.inspection_error_phase = Some(InspectionPhase::Reap);
            }
        }
    }
}
