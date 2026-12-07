//! A Builder step that pushed its branch and ended with no PR (#17036).
//!
//! The sweep orchestrator already recovers this shape (the adopt-first arm
//! of `validate_phase::validate_builder`, #6074): a Builder that committed,
//! pushed and stopped before `gh pr create` leaves work on
//! `origin/feature/issue-N` that only a PR can put in review. The step
//! engine had no such arm. Its end classified the exit (`step-no-pr` /
//! `step-no-outcome-line`; `failed` / `unclassified` in the ledger), the
//! claim went back to `loom:issue`, and every such pass counted toward the
//! repeat cap and the failure ladders while the finished work sat on its
//! branch. On `2AMLogic/gf180-antifuse#809` the first Builder pass pushed
//! complete work and exited 0; the PR was opened by hand an hour later, from
//! that same branch.
//!
//! # What this does
//!
//! At the step's end, while it still holds its claim
//! ([`SweepRegistry::release_dead_step`], ahead of the release):
//!
//! 1. git alone — is the issue worktree on the issue's own branch, is that
//!    branch pushed, and does it hold substantive commits ahead of the
//!    default branch ([`adopt`])? Nothing else runs unless all three hold,
//!    so the ordinary PR-less exit costs no forge call.
//! 2. one probe — is a PR already linked to the issue? An open one is left
//!    to the release, which holds the claim for it as before.
//! 3. the sweep's own adopt path: `create-pr.sh`, adopt-first, behind the
//!    1:1 review-gate guard and the pre-PR gate receipt, with the recovery
//!    body.
//!
//! Because it runs before the claim release, the release's open-PR hold
//! (#11852) then keeps `loom:building` exactly as for a PR the session
//! opened itself: nothing here writes a label.
//!
//! # What it will not do
//!
//! - Put ungated work in review: `create-pr.sh` exits 7 for a `HEAD` with no
//!   passing `loom-daemon preflight` receipt (#10476), which is a refused
//!   recovery ([`PrRecovery::Refused`]), not a PR.
//! - Publish anything the session did not finish: only pushed commits are
//!   adopted, and only from a worktree with no substantive edit left
//!   uncommitted. Unpushed commits and uncommitted edits stay in the worktree.
//! - Run for any other end. A non-zero exit, a timeout, a cancel, a claim
//!   held elsewhere, a branch that is not ahead of the default branch, or a
//!   PR already open leaves the step's end as it was.
//! - Second-guess a session whose own word is that it moved the item another
//!   way ([`moved_without_pr`]): an issue it parked, closed or returned to
//!   triage does not gain a PR over a branch it also pushed.

use super::capture::{read_outcome_line, StepEnd, StepOutcomeClass, StepOutcomeLine};
use super::ended::PrRecovery;
use super::*;
use crate::script_helpers::{run_git, validate_phase};
use crate::step_role::StepRole;
use crate::worktree_ops::gh::OpenPrProbe;

/// What the issue worktree's branch holds at a Builder step's end, as git
/// answers it ([`branch_facts`]) and [`adopt`] decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BranchFacts {
    /// HEAD is the issue's own branch, `feature/issue-<N>`.
    on_issue_branch: bool,
    /// `refs/remotes/origin/<branch>` is HEAD, the state `git push` leaves:
    /// the PR is made of the pushed work alone.
    pushed: bool,
    /// The branch holds substantive commits ahead of the default branch
    /// (the sweep recovery's own predicate, #6074).
    ahead: bool,
    /// No substantive change is left uncommitted in the worktree: a session
    /// that stopped mid-edit did not finish, and its last push is not its
    /// result.
    clean: bool,
}

impl BranchFacts {
    /// Git alone says the branch holds finished, pushed work: what nothing
    /// else is asked until it holds.
    #[must_use]
    fn holds_pushed_work(self) -> bool {
        self.on_issue_branch && self.pushed && self.ahead && self.clean
    }
}

/// Whether a clean-exit Builder step's branch is put in a PR (#17036).
/// Pure. A tip that is not pushed, a branch that is not ahead of the default
/// branch and a worktree with edits left uncommitted are left alone, and so
/// is an issue whose PR is already open: there is nothing to recover and a
/// second PR would compete with it.
/// An unanswered probe is no reason to strand finished work — the adopt path
/// is adopt-first and the forge refuses a second PR for one head branch.
#[must_use]
pub(crate) fn adopt(facts: BranchFacts, pr: OpenPrProbe) -> bool {
    facts.holds_pushed_work() && !matches!(pr, OpenPrProbe::Open(_))
}

/// [`BranchFacts`] of `issue`'s worktree, read by git alone. `None` without
/// a worktree: nothing this host's checkout says about the branch.
fn branch_facts(worktree: &Path, issue: u32) -> Option<BranchFacts> {
    if !worktree.is_dir() {
        return None;
    }
    let branch = format!("feature/issue-{issue}");
    let head = run_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]);
    Some(BranchFacts {
        on_issue_branch: head.succeeded() && head.stdout_trimmed() == branch,
        pushed: pushed(worktree, &branch),
        ahead: validate_phase::pushed_branch_is_adoptable(worktree),
        clean: clean_worktree(worktree),
    })
}

/// Whether no substantive change is left uncommitted (the sweep recovery's
/// own filter, #7810). Fails closed: an unreadable `git status` is not clean.
fn clean_worktree(worktree: &Path) -> bool {
    let status = run_git(worktree, &["status", "--porcelain"]);
    status.succeeded()
        && validate_phase::substantive_status_lines(&status.stdout_lossy()).is_empty()
}

/// Whether `refs/remotes/origin/<branch>` is the checked-out commit.
fn pushed(worktree: &Path, branch: &str) -> bool {
    let sha = |rev: String| {
        run_git(worktree, &["rev-parse", "--verify", "--quiet", &rev])
            .ok_stdout_trimmed()
            .filter(|sha| !sha.is_empty())
    };
    sha("HEAD".to_string())
        .zip(sha(format!("refs/remotes/origin/{branch}")))
        .is_some_and(|(head, remote)| head == remote)
}

/// The Builder's verdict token for a PR it opened
/// (`targeted-role-invocation.md`, "Reason tokens").
const PR_OPENED: &str = "pr_opened";

/// Whether the session's outcome line says it moved the item by another
/// route than a PR — a `verdict` that is not [`PR_OPENED`]: parked, closed,
/// returned to triage. Pure.
#[must_use]
fn moved_without_pr(line: Option<&StepOutcomeLine>) -> bool {
    line.is_some_and(|l| l.class == StepOutcomeClass::Verdict && l.reason != PR_OPENED)
}

/// The longest PR title the forge is given.
const TITLE_MAX_CHARS: usize = 200;

/// The PR's title: the subject of the branch's own commit — the Builder
/// wrote it for this change, as a conventional commit like the PR title it
/// would have given — the oldest one that is not a merge, so a
/// sync-before-push merge is never the title. `None` without such a commit.
fn pr_title(worktree: &Path) -> Option<String> {
    let range = format!("{}..HEAD", validate_phase::resolve_default_branch(worktree));
    run_git(worktree, &["log", "--format=%s", "--no-merges", "--reverse", &range])
        .ok_stdout_trimmed()?
        .lines()
        .next()
        .map(|subject| subject.chars().take(TITLE_MAX_CHARS).collect())
        .filter(|subject: &String| !subject.is_empty())
}

/// The PR the adopt path's stdout names: its URL's last path segment
/// ([`validate_phase::parse_pr_number`]), for a run that exited zero.
fn opened_pr(created: &crate::cmd_out::CmdOutcome) -> Option<u32> {
    if !created.succeeded() {
        return None;
    }
    let stdout = created.stdout_trimmed();
    stdout
        .rsplit('/')
        .next()
        .and_then(|last| validate_phase::parse_pr_number(last))
        .and_then(|pr| u32::try_from(pr).ok())
}

impl SweepRegistry {
    /// #17036: put a clean-exit Builder step's pushed, PR-less branch in a
    /// PR ([`Self::open_pr_for_pushed_branch`]) and note what became of it
    /// for the step's end, which takes the note ([`Self::end_step`]). Any
    /// other step, any other end, and a session that moved the item another
    /// way ([`moved_without_pr`]) note nothing.
    pub(crate) fn recover_builder_pr(
        &mut self,
        sweep_id: &str,
        item: u32,
        role: StepRole,
        end: StepEnd,
    ) {
        if role != StepRole::Builder
            || end != StepEnd::Exited(Some(0))
            || self.config.skip_label_flip
        {
            return;
        }
        let log_path = self
            .entries
            .get(sweep_id)
            .map_or_else(|| self.compute_step_log_path(item, role), |i| i.log_path.clone());
        if moved_without_pr(read_outcome_line(&log_path, sweep_id, role, item).as_ref()) {
            return;
        }
        let Some(recovery) = self.open_pr_for_pushed_branch(sweep_id, item) else {
            return;
        };
        self.builder_pr_recoveries
            .insert(sweep_id.to_string(), recovery);
    }

    /// Open the PR for `item`'s pushed branch when git says it holds
    /// finished, pushed work and no PR is linked to the issue; `None`
    /// otherwise, having asked the forge nothing until git said so. The PR
    /// the adopt path names — on its stdout, or else as the forge holds it
    /// once the script is done — is noted as the issue's open PR, so the
    /// claim release that follows holds the claim for it: the forge's own
    /// link from a PR just created to the issue it closes need not be
    /// readable yet.
    fn open_pr_for_pushed_branch(&self, sweep_id: &str, item: u32) -> Option<PrRecovery> {
        let root = &self.config.workspace_root;
        let worktree =
            crate::worktree_root::worktree_root_readable(root).join(format!("issue-{item}"));
        let facts = branch_facts(&worktree, item)?;
        if !facts.holds_pushed_work() {
            return None;
        }
        if !adopt(facts, self.probe_open_linked_pr(item)) {
            return None;
        }
        let issue = i64::from(item);
        let branch = format!("feature/issue-{item}");
        let title =
            pr_title(&worktree).unwrap_or_else(|| validate_phase::conventional_pr_title("", issue));
        let body =
            validate_phase::build_recovery_pr_body(issue, &worktree.display().to_string(), false);
        let stars = crate::forge_priority_labels::labels_for_body(root, &body);
        let created =
            validate_phase::create_recovery_pr(root, &worktree, &branch, &title, &body, &stars);
        let opened = if created.succeeded() {
            opened_pr(&created).map(PrRecovery::Opened).or_else(|| {
                let pr = self.probe_open_linked_pr(item);
                log::debug!(
                    "sweep_registry: Builder step {sweep_id} on #{item}: the adopt path exited 0 \
                     without naming a PR; the forge holds {pr:?} for the issue"
                );
                match pr {
                    OpenPrProbe::Open(pr) => Some(PrRecovery::Opened(pr)),
                    _ => None,
                }
            })
        } else {
            None
        };
        Some(match opened {
            Some(recovery @ PrRecovery::Opened(pr)) => {
                self.record_open_pr_memo(item, OpenPrProbe::Open(pr));
                log::info!(
                    "sweep_registry: Builder step {sweep_id} on #{item} pushed {branch} with no \
                     PR — opened PR #{pr} from it before the claim release (#17036)"
                );
                recovery
            }
            _ => {
                let tail: String = created.stderr_trimmed().chars().rev().take(300).collect();
                log::warn!(
                    "sweep_registry: Builder step {sweep_id} on #{item} pushed {branch} with no \
                     PR and none could be opened from it ({}); the work stays on the branch \
                     (#17036): {}",
                    created.failure_reason("create-pr.sh"),
                    tail.chars().rev().collect::<String>()
                );
                PrRecovery::Refused
            }
        })
    }
}

#[cfg(test)]
#[path = "builder_pr_recovery_tests.rs"]
mod tests;
