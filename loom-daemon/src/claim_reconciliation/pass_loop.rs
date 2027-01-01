//! The per-repo body of one claim-reconciliation pass (Issue #4348), and the
//! mid-pass rate-limit-breaker re-check Issue #8953 added to it.
//!
//! Lives in its own sibling module rather than inline in
//! `claim_reconciliation.rs`: the loop is the one piece of
//! `run_reconciliation_pass` worth unit-testing on its own — everything else
//! in that function is env-gating and summary logging.

use std::path::Path;

pub(super) mod building_heal;
pub(crate) mod merge_observation;

use super::{forge, merge_sequence, review_conflict, VerdictReconcileStats};

/// Aggregated counts from [`run_reconciliation_pass_over_roots`] — the same
/// four scalar accumulators `run_reconciliation_pass` used to keep as loose
/// locals before Issue #8953 extracted the per-repo loop into its own
/// testable function, plus `roots_processed` so callers/tests can see
/// whether a mid-pass breaker trip cut the loop short.
#[derive(Default)]
pub(super) struct ReconciliationPassStats {
    pub(super) total_checked: usize,
    pub(super) total_reclaimed: usize,
    pub(super) total_pr_checked: usize,
    pub(super) total_pr_reclaimed: usize,
    pub(super) verdict_stats: VerdictReconcileStats,
    /// Number of `roots` actually visited before the loop returned. Equal to
    /// `roots.len()` unless `is_suppressed` tripped mid-pass and stopped the
    /// remainder short (Issue #8953).
    pub(super) roots_processed: usize,
}

/// The per-repo body of one reconciliation pass (Issue #4348), split out of
/// [`super::run_reconciliation_pass`] so it can be exercised in tests with an
/// injected `is_suppressed` closure instead of the process-global rate-limit
/// breaker singleton. `rate_limit_breaker`'s `GLOBAL` handle is a `OnceLock`
/// shared by the entire test binary ("first registration wins" — see its own
/// doc comment); registering it from a test here would leak into every other
/// test that happens to run afterward in the same process, exactly the
/// hazard `observability/collector/tests.rs`'s `dispatch_halt_from_breaker`
/// tests document and avoid for the sibling `host_breaker`. Injecting the
/// check as a closure keeps this function pure-testable without touching
/// `GLOBAL` at all.
///
/// Re-checks `is_suppressed()` at the top of **every** iteration, not just
/// once before the loop starts (Issue #8953): a rate-limit trip triggered by
/// repo N's `gh` call (surfaced via `global_observe_failure` inside
/// [`forge::reconcile_workspace`] / [`forge::reconcile_pr_claims`] /
/// [`forge::reconcile_pr_verdicts`]) now stops repos `N+1..roots.len()` from
/// making their own doomed `gh` calls in the *same* pass — mirroring the
/// "protect the rest of the current pass, not just the next one" shape #7619
/// already applied to `work_finder`'s own dispatch-guard chain. Before this,
/// the breaker was consulted only once before the loop
/// ([`super::run_reconciliation_pass`]'s own top-of-function check), so a
/// trip on repo N still let repos N+1..len() each issue their full listing
/// fan-out against an already-exhausted shared quota.
pub(super) fn run_reconciliation_pass_over_roots(
    roots: &[std::path::PathBuf],
    gh_bin: &Path,
    is_startup: bool,
    is_suppressed: impl Fn() -> bool,
) -> ReconciliationPassStats {
    let mut stats = ReconciliationPassStats::default();
    for root in roots {
        if is_suppressed() {
            log::info!(
                "claim_reconciliation: pass stopping early after {}/{} workspace(s) — shared \
                 GitHub API rate limit exhausted mid-pass (#8953)",
                stats.roots_processed,
                roots.len()
            );
            break;
        }
        // #9548: every pass below writes (claim labels, verdict anchors and
        // stale notices, conflict flags). Their `gh` calls resolve the repo
        // from the checkout, which is an `upstream` remote when there is one;
        // a root this installation may not write to is skipped whole.
        if !crate::write_scope::gate_root_with(root, gh_bin, "claim reconciliation") {
            stats.roots_processed += 1;
            continue;
        }
        let (checked, reclaimed) = forge::reconcile_workspace(gh_bin, root, is_startup);
        stats.total_checked += checked;
        stats.total_reclaimed += reclaimed;
        // #14816 (parent #14811): stale issue-side `loom:curating` claims the
        // roll-requeue bug left behind. Lease-evidenced release, self-logging
        // like building_heal below — no stats plumbing here.
        super::curating_reclaim::reconcile_curating_claims(gh_bin, root);
        let (pr_checked, pr_reclaimed) = forge::reconcile_pr_claims(gh_bin, root);
        stats.total_pr_checked += pr_checked;
        stats.total_pr_reclaimed += pr_reclaimed;
        stats
            .verdict_stats
            .merge(forge::reconcile_pr_verdicts(gh_bin, root));
        // #10256: after the verdict pass (which revokes before it
        // invalidates), confirm merges and route drops of queued PRs within
        // this tick. Returns before any forge call in direct mode. Live merge
        // groups are authorized on their own schedule, not here (#17666).
        crate::forge_merge_queue::gh_lifecycle::daemon_tick(gh_bin, root);
        // #8922: AFTER the verdict pass, so a verdict it just re-queued to
        // `loom:review-requested` is checked for base conflicts on this tick.
        //
        // #4429 follow-up: the conflict pass reads ONE open-PR listing and
        // hands it on when it wrote nothing, so the sequence pass below does
        // not list every open PR a second time. Since #10349 every PR-side
        // listing here is the ETag'd REST one — no GraphQL `gh pr list`.
        let (_, open_prs) = review_conflict::reconcile_review_conflicts_sharing(gh_bin, root);
        // #9686: after review conflicts, so a repair the conflict pass just
        // deferred (sequenced behind an open predecessor) is recorded by the
        // same tick, and holds a predecessor landing just released are seen
        // before the next planning pass reads the label set.
        merge_sequence::reconcile_merge_sequences_with(gh_bin, root, open_prs.as_deref());
        // #17954: look after the repository's merge batch, if it has one or is
        // configured to. After the sequence pass, which may have just released
        // a landed candidate's members.
        crate::cli::merge_pr_batch::maintain(gh_bin, root, open_prs.as_deref());
        // #10178: a CI-only gate whose exact head is now green goes back to review.
        // Rides the conflict pass's shared listing (no extra read); when that pass wrote,
        // it hands nothing on and this waits one tick. The head is re-read before any write.
        if let Some(open) = open_prs.as_deref() {
            super::ci_gate_recovery::reconcile(gh_bin, root, open);
        }
        // #12760: open PRs stacked on a parent that closed unmerged are
        // replayed onto the default branch and retargeted (rebase repos) or
        // flagged (merge repos, conflicts). Rides the same shared listing, or
        // lists for itself when the conflict pass wrote.
        super::orphan_stack::reconcile(gh_bin, root, open_prs.as_deref());
        // Issue #9464: after every other reconciliation — a claim this pass
        // just reclaimed must not be immediately "healed" back. Re-applies
        // `loom:building` to OPEN issues whose sweep is live here but whose
        // forge-visible claim label went missing; never touches a CLOSED
        // issue (#9463). Self-logging; best-effort.
        building_heal::heal_missing_building_labels(gh_bin, root);
        // #14902: observe confirmed merges regardless of who made them and
        // finish the issue bookkeeping they skipped — the partial-increment
        // reset, Champion's close check, the branch-derived close and the
        // closed-issue strip — plus, since #14904, the post-merge worktree
        // cleanup: eligible worktrees are removed (reclaiming a redirected
        // cargo target dir; ledger mechanism `merge_observation`) and the
        // landed local branches deleted. It makes no merge-mode check, so it
        // runs on direct-mode workspaces too (the merge-queue hook above
        // returns early there). The merged-stack pass below reads only the
        // merge records this wrote, not any state it mutated.
        merge_observation::reconcile(gh_bin, root);
        // #16710: after the observation pass, so a merge it just confirmed is
        // judged this tick. Returns before any forge call when the workspace
        // holds no open watch; each watch ties its registered head to the
        // commit it landed as, judges that commit's required checks, and
        // lands a revert through the repository's own protections on red.
        crate::main_ci_watch::reconcile(gh_bin, root);
        // #14903: stacked children of a parent that merged outside
        // merge-pr.sh — still based on the merged parent's branch, or
        // already retargeted onto the default branch by GitHub's
        // delete-on-merge flow and recoverable only through git ancestry
        // against a recorded merge. Runs after merge_observation so a merge
        // observed this tick is reconciled this tick.
        super::merged_stack::reconcile(gh_bin, root, open_prs.as_deref());
        stats.roots_processed += 1;
    }
    stats
}

#[cfg(test)]
#[path = "pass_loop_tests.rs"]
mod tests;
