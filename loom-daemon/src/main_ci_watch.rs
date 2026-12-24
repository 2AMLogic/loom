//! The main-branch CI watch behind Champion's protected-merge path (#16710,
//! child of #16708).
//!
//! # What this is
//!
//! A kept-set or critical-file PR merged through the protected path lands
//! without a human at the merge button. What stands in for that human is
//! required CI on the landed commit and, when it goes red, a revert that
//! lands by itself. This module is the second half: a durable per-workspace
//! watch that ties an admitted PR head to the commit it became on the default
//! branch, reads that commit's required checks until they conclude, and on a
//! confirmed failure opens and lands a revert through the repository's own
//! protections.
//!
//! # Shape
//!
//! - **Registration** (`loom-daemon main-ci-watch register --pr N --head SHA`)
//!   is the one call Champion makes before the merge. It pins
//!   `(repository, PR, head)` under `.loom/state/main-ci-watch/pr-<N>.json`
//!   ([`record::Store`]) in the daemon's reconciled checkout. The CLI requires
//!   the daemon's acknowledgement of that exact registration.
//!   A private-clone session cannot reach the daemon: it refuses with a typed
//!   reason and the dispatcher places that merge on a host checkout
//!   ([`placement`]).
//! - **The tick** ([`tick::run_pass`]) rides the claim-reconciliation pass
//!   that already visits every registered root. For each open watch it does
//!   one step and persists the result before doing anything that could be
//!   repeated, so a restart resumes from the record.
//! - **The tie** ([`tick`]) accepts a merge only when the PR's merged head is
//!   exactly the registered head. The commit it became on the default branch
//!   — a squash, a merge, or a merge-queue group commit, all read from the
//!   PR's `merge_commit_sha` — is what the watch then judges.
//! - **The verdict** ([`verdict`]) is the base branch's required contexts and
//!   nothing else: a failure of a non-required check never reverts, an
//!   unknown required set never concludes, and a cancelled or
//!   not-yet-registered check is not a verdict.
//! - **The revert** ([`revert`]) undoes the PR's own diff on top of the
//!   current default branch, so later unrelated commits stay. It lands as a
//!   PR: required checks green on the revert head, then the repository's
//!   merge method (`forge_merge_pr`, direct mode) or the merge queue (queue
//!   mode, where the queue's own authorization requires a Judge).
//! - **Telemetry** ([`telemetry`]) records each landed protected merge with
//!   its repository, PR and landed SHA, and each revert linked to it,
//!   with a durable outbox and stable identity across restarts.
//!
//! # Fail direction
//!
//! Nothing here guesses. An unreadable PR, a failed required-context lookup
//! or a CI read that cannot be established leaves the watch open for the
//! next tick; past a bounded window the watch ends `Unresolved` and says why
//! — on the PR, in telemetry and in the log. A conflicting or refused revert
//! is surfaced the same way and never forced.
//!
//! A red `main` that no registered merge explains is not this module's: the
//! main-health gate's halt and fix issue ([`crate::main_health_gate`]) stay
//! as they are.

use std::path::Path;

mod evidence;
pub mod forge;
pub mod placement;
pub mod record;
pub(crate) mod registration;
pub mod revert;
pub mod telemetry;
pub mod tick;
pub mod verdict;

/// `LOOM_MAIN_CI_WATCH_SETTLE_SECS`: how long a landed commit's required CI
/// (or a revert's landing) may stay unsettled before the watch is surfaced
/// as unresolved instead of waiting forever.
pub const SETTLE_WINDOW_ENV: &str = "LOOM_MAIN_CI_WATCH_SETTLE_SECS";

/// Six hours: several times a full CI run, short enough that a wedged check
/// is noticed the same day.
pub const DEFAULT_SETTLE_WINDOW_SECS: i64 = 6 * 60 * 60;

/// The settle window in seconds: env override, else the default. A value
/// that is not a positive number of seconds is the default.
#[must_use]
pub fn settle_window_secs() -> i64 {
    std::env::var(SETTLE_WINDOW_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_SETTLE_WINDOW_SECS)
}

/// One pass over a workspace root's open watches: the daemon's entry point,
/// called from the claim-reconciliation tick after the merge-observation
/// pass (so a merge observed this tick is judged this tick). Returns before
/// any forge call when the workspace holds no open watch.
pub fn reconcile(gh_bin: &Path, root: &Path) {
    let store = record::Store::for_root(root);
    if store.open().is_empty() {
        return;
    }
    if crate::rate_limit_breaker::global_skip_pass("claim_reconciliation") {
        return;
    }
    let Some(mut forge) = forge::GhForge::resolve(gh_bin, root) else {
        log::debug!(
            "main_ci_watch: no forge for {} — {} watch(es) wait for a GitHub checkout",
            root.display(),
            store.open().len()
        );
        return;
    };
    // #9548: the pass pushes a revert branch, opens and labels its PR,
    // comments and merges. Vet the repository it writes to here, not only in
    // the claim-reconciliation loop, so `main-ci-watch tick` is gated too.
    if !crate::write_scope::gate_repo_with(root, forge.nwo(), gh_bin, "main CI watch") {
        return;
    }
    let now = chrono::Utc::now();
    tick::run_pass(
        &mut forge,
        &store,
        || crate::rate_limit_breaker::global_skip_pass("claim_reconciliation"),
        now,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settle_window_defaults_to_six_hours_and_ignores_a_bad_override() {
        assert_eq!(DEFAULT_SETTLE_WINDOW_SECS, 6 * 60 * 60);
        assert_eq!(settle_window_secs(), DEFAULT_SETTLE_WINDOW_SECS);
    }

    #[test]
    fn reconcile_makes_no_forge_call_without_a_watch() {
        // An absent store is the common state of every workspace: the pass
        // returns before resolving a repository or a reader.
        let dir = tempfile::tempdir().unwrap();
        reconcile(Path::new("/nonexistent/gh"), dir.path());
    }
}
