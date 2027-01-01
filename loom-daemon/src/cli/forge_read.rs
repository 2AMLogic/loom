//! The `forge` half of `loom-tools`, shared with `loom-daemon forge` (#14395,
//! epic #12708; design `docs/design/loom-tools-cli-boundary.md` §3.1, §13).
//!
//! `loom-tools forge <verb>` parses the very same [`ForgeAction`] tree
//! `loom-daemon forge` does and runs the very same
//! [`handle_forge_command`](super::forge_action::handle_forge_command); the
//! only thing this module adds is the answer to "is this verb served?". A verb
//! that is not served is refused with [`EX_WRITE_VERB_NOT_MIGRATED`] before
//! any handler runs, so no second implementation exists and no write can slip
//! onto the tools path ahead of its own slice. #14519 added the shared writes
//! and #14520 added the remaining merge-queue verbs. The attended
//! `operator-holds` audit stays on `loom-daemon`.
//!
//! [`ForgeAction::is_served`] is an exhaustive `match` with no wildcard:
//! adding a verb to `ForgeAction` does not compile until its author has said
//! whether the tools binary serves it. [`ForgeReadCli::reaches_forge`]
//! determines which served invocations resolve `mode` before they run (§10.3).

use anyhow::Result;
use clap::Args;

use super::forge_action::{handle_forge_command, ForgeAction};
use crate::forge_merge_queue::mode::{resolve_merge_mode, MergeModeError, ResolvedMergeMode};
use crate::forge_merge_queue::MergeQueueCmd;

/// Exit status for a `forge` verb `loom-tools` does not serve (BSD
/// `EX_USAGE`). Not `1`: `check-claim`, `check-open-pr` and friends use `1` as
/// the data answer "safe", and a refusal must never read as one.
pub const EX_WRITE_VERB_NOT_MIGRATED: i32 = 64;

/// `loom-tools forge <verb>`: the [`ForgeAction`] subcommand tree, unchanged.
///
/// The field is private so the crate-private `ForgeAction` type does not leak
/// into the public API; the binary only parses and hands the value back to
/// [`handle_forge_read_command`].
#[derive(Args)]
pub struct ForgeReadCli {
    #[command(subcommand)]
    action: ForgeAction,
}

impl ForgeReadCli {
    /// Whether the selected verb is served by `loom-tools` (see
    /// [`ForgeAction::is_served`]).
    #[must_use]
    pub fn is_served(&self) -> bool {
        self.action.is_served()
    }

    /// Whether the selected verb may reach the forge, and so must pass the
    /// mode gate (design §10.3) before it runs. `false` only for verbs that
    /// stay local or reject an invalid merge mode before any forge call.
    #[must_use]
    pub fn reaches_forge(&self) -> bool {
        // #14520: a merge-queue verb is classified by what it does in the
        // resolved `champion.mergeMode`, not by its name.
        if let ForgeAction::MergeQueue { action } = &self.action {
            return action.0.reaches_forge(&current_merge_mode());
        }
        !matches!(
            self.action,
            // Reads local git objects only (its own doc comment).
            ForgeAction::RebaseGuard(_)
                // Classify stdin locally.
                | ForgeAction::VerdictBodyCheck
                | ForgeAction::WorkflowWriteAllCheck
                | ForgeAction::WorkflowSecretsCheck
                // Pure formatting of the dashboard footer.
                | ForgeAction::DashboardLink { .. }
                // This host's forge-call sink: local files only.
                | ForgeAction::Calls(_)
                // Local-only by trace: a per-PR directory under
                // `LOOM_VERDICT_LOCK_DIR` (or `$HOME/.loom/locks/post-verdict`)
                // held across the gate read and the writes of another verb; it
                // makes no forge call itself (`forge_verdict_cmd::verdict_lock`).
                | ForgeAction::VerdictLock { .. }
                // Appends a marker line to the `LOOM_PICK_JOURNAL` file and
                // is a no-op outside a journaled run or on an unknown class;
                // no forge call (`pick_journal::record_ci_refusal`).
                | ForgeAction::JournalCiRefusal { .. }
                | ForgeAction::JournalPrOpened { .. }
        )
    }

    /// The exit status a MODE refusal takes for a verb whose exit codes are
    /// data. `check-claim`, `check-open-pr` and `check-branch` answer `0`
    /// (blocked / exists), `1` (VERIFIED clear) and `EX_PROBE_FAILED` (5, no
    /// verdict — fail closed). A mode the gate cannot resolve is the last of
    /// those, not the second: left to `run()`'s generic error exit it would
    /// wear `1`, and `worktree.sh`'s fresh-branch probe reads `1` as "clear
    /// to claim" and creates the worktree. So for exactly these verbs the
    /// refusal exits with the verb's own no-verdict code; every other verb
    /// keeps the plain command error. An allow-list: a verb not named here
    /// has no data codes to collide with.
    #[must_use]
    pub fn no_verdict_exit(&self) -> Option<i32> {
        match &self.action {
            ForgeAction::CheckClaim { .. } => Some(crate::forge_check_claim::EX_PROBE_FAILED),
            ForgeAction::CheckOpenPr { .. } => Some(crate::forge_check_open_pr::EX_PROBE_FAILED),
            ForgeAction::CheckBranch { .. } => Some(crate::forge_check_branch::EX_PROBE_FAILED),
            _ => None,
        }
    }

    /// The verb as typed, for the refusal message.
    #[must_use]
    pub fn verb(&self) -> &'static str {
        self.action.verb()
    }
}

/// `champion.mergeMode` for the current checkout, resolved exactly as
/// `forge_merge_queue::Env::current` does (without detecting the forge).
fn current_merge_mode() -> Result<ResolvedMergeMode, MergeModeError> {
    let root = crate::repo_root::find_repo_root_from_cwd()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    resolve_merge_mode(&root)
}

/// Run the verb through the one shared handler. Refuses (exit
/// [`EX_WRITE_VERB_NOT_MIGRATED`]) a verb the tools binary does not serve.
///
/// # Errors
/// Whatever [`handle_forge_command`] returns; most handlers exit the process
/// themselves, with their documented exit codes.
pub fn handle_forge_read_command(cli: ForgeReadCli) -> Result<()> {
    if !cli.is_served() {
        eprintln!(
            "loom-tools forge: `{}` is not served by loom-tools; use `loom-daemon forge {}`.",
            cli.verb(),
            cli.verb()
        );
        std::process::exit(EX_WRITE_VERB_NOT_MIGRATED);
    }
    handle_forge_command(cli.action)
}

impl ForgeAction {
    /// `true` for a verb the tools binary serves, `false` for one still kept
    /// in `loom-daemon`. All currently declared verbs run through the shared
    /// [`handle_forge_command`](super::forge_action::handle_forge_command).
    /// A verb that can reach the forge also passes the binary's mode gate.
    ///
    /// The `issue` and `pr` passthroughs exec the person's own `gh`;
    /// [`handle_forge_command`] vets a write op (`pr merge`, `issue
    /// comment`, ...) with `write_target` exactly as `loom-daemon forge` does.
    #[must_use]
    pub(crate) fn is_served(&self) -> bool {
        match self {
            Self::OperatorHolds(_) => false,
            // #16709: new, read-only; served by `loom-daemon` only until a
            // consumer (#16712) needs it on the tools path.
            Self::VerdictProof { .. } | Self::DcoGate(_) => false,
            // #18135: new, read-only; Champion runs it through `loom-daemon`.
            Self::SettleChecks { .. } => false,
            Self::Issue { .. }
            | Self::Pr { .. }
            | Self::Auth { .. }
            | Self::CheckOpenPr { .. }
            | Self::PriorityLabels(_)
            | Self::RebaseGuard(_)
            | Self::PrCongestion { .. }
            | Self::PrStack(_)
            | Self::JournalCiRefusal { .. }
            | Self::JournalPrOpened { .. }
            | Self::WaitChecks { .. }
            | Self::Rerun { .. }
            | Self::CheckClaim { .. }
            | Self::CheckBranch { .. }
            | Self::TreeUnchanged { .. }
            | Self::VerdictEquivalent { .. }
            | Self::VersionOnlyDiff { .. }
            | Self::AdditiveMigrations { .. }
            | Self::LockedDepsOnly { .. }
            | Self::GrantWidening { .. }
            | Self::RevertSafety { .. }
            | Self::ResyncWaiver { .. }
            | Self::SuspectCriticalDiff { .. }
            | Self::MergeMethod { .. }
            | Self::MergeConfig { .. }
            | Self::Token { .. }
            | Self::IsFleet { .. }
            | Self::TrustedComments { .. }
            | Self::PromotionAuthor { .. }
            | Self::ClaimLiveness { .. }
            | Self::VerdictStaleNotice { .. }
            | Self::VerdictBodyCheck
            | Self::WorkflowWriteAllCheck
            | Self::WorkflowSecretsCheck
            | Self::VerdictGate { .. }
            | Self::MayWrite { .. }
            | Self::Calls(_)
            | Self::Identities { .. }
            | Self::AutoMerge { .. }
            | Self::DisableAutoMerge { .. }
            // Writes served since #14519: the comment chokepoint, REST issue
            // filing, CI rerun, the auto-merge compat verbs, the verdict
            // labels/reconcile/lock family, the Doctor's handback and the
            // parent sub-issue link. The shared handler retains each scope
            // check. Verdict locks and the CI-refusal journal stay local.
            | Self::Comment { .. }
            | Self::CreateIssue(_)
            | Self::Parent { .. }
            | Self::DashboardLink { .. }
            | Self::VerdictLabels { .. }
            | Self::DoctorHandback { .. }
            | Self::VerdictReconcile { .. }
            | Self::VerdictLock { .. } => true,
            // #14520: every queue verb. The mutating ones keep their own
            // vetting: `write_target` (enqueue, dequeue, handoff, revoke) and
            // the in-handler `may_write_from` (reconcile's queue branch,
            // group-check; `step` runs reconcile first) run on this path too.
            Self::MergeQueue { action } => match action.0 {
                MergeQueueCmd::Mode
                | MergeQueueCmd::Preflight { .. }
                | MergeQueueCmd::Status { .. }
                | MergeQueueCmd::Forecast { .. }
                | MergeQueueCmd::Enqueue { .. }
                | MergeQueueCmd::Dequeue { .. }
                | MergeQueueCmd::Reconcile { .. }
                | MergeQueueCmd::Handoff { .. }
                | MergeQueueCmd::Step { .. }
                | MergeQueueCmd::Revoke { .. }
                | MergeQueueCmd::GroupCheck { .. }
                | MergeQueueCmd::AuthorizeCheck { .. } => true,
            },
        }
    }

    /// The verb's command name, for diagnostics.
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Self::OperatorHolds(_) => "operator-holds",
            Self::Issue { .. } => "issue",
            Self::Pr { .. } => "pr",
            Self::Auth { .. } => "auth",
            Self::CheckOpenPr { .. } => "check-open-pr",
            Self::PriorityLabels(_) => "priority-labels",
            Self::RebaseGuard(_) => "rebase-guard",
            Self::PrCongestion { .. } => "pr-congestion",
            Self::PrStack(_) => "pr-stack",
            Self::JournalCiRefusal { .. } => "journal-ci-refusal",
            Self::DcoGate(_) => "dco-gate",
            Self::WaitChecks { .. } => "wait-checks",
            Self::SettleChecks { .. } => "settle-checks",
            Self::Rerun { .. } => "rerun",
            Self::CheckClaim { .. } => "check-claim",
            Self::CheckBranch { .. } => "check-branch",
            Self::AutoMerge { .. } => "auto-merge",
            Self::DisableAutoMerge { .. } => "disable-auto-merge",
            Self::TreeUnchanged { .. } => "tree-unchanged",
            Self::VerdictEquivalent { .. } => "verdict-equivalent",
            Self::VersionOnlyDiff { .. } => "version-only-diff",
            Self::AdditiveMigrations { .. } => "additive-migrations",
            Self::LockedDepsOnly { .. } => "locked-deps-only",
            Self::GrantWidening { .. } => "grant-widening",
            Self::RevertSafety { .. } => "revert-safety",
            Self::ResyncWaiver { .. } => "resync-waiver",
            Self::SuspectCriticalDiff { .. } => "suspect-critical-diff",
            Self::MergeMethod { .. } => "merge-method",
            Self::MergeConfig { .. } => "merge-config",
            Self::MergeQueue { .. } => "merge-queue",
            Self::Token { .. } => "token",
            Self::IsFleet { .. } => "is-fleet",
            Self::TrustedComments { .. } => "trusted-comments",
            Self::PromotionAuthor { .. } => "promotion-author",
            Self::ClaimLiveness { .. } => "claim-liveness",
            Self::VerdictStaleNotice { .. } => "verdict-stale-notice",
            Self::VerdictBodyCheck => "verdict-body-check",
            Self::WorkflowWriteAllCheck => "workflow-write-all-check",
            Self::WorkflowSecretsCheck => "workflow-secrets-check",
            Self::VerdictGate { .. } => "verdict-gate",
            Self::VerdictProof { .. } => "verdict-proof",
            Self::VerdictLabels { .. } => "verdict-labels",
            Self::DoctorHandback { .. } => "doctor-handback",
            Self::VerdictReconcile { .. } => "verdict-reconcile",
            Self::VerdictLock { .. } => "verdict-lock",
            Self::MayWrite { .. } => "may-write",
            Self::Calls(_) => "calls",
            Self::Identities { .. } => "identities",
            Self::Comment { .. } => "comment",
            Self::CreateIssue(_) => "create-issue",
            Self::JournalPrOpened { .. } => "journal-pr-opened",
            Self::Parent { .. } => "parent",
            Self::DashboardLink { .. } => "dashboard-link",
        }
    }
}

#[cfg(test)]
mod tests;
