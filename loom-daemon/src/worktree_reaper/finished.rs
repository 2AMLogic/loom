//! The scheduled pass's final checks for a registered worktree of a finished PR.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use super::WorktreeKind;
use crate::git_utils::{get_current_commit, git_run};
use crate::observability::ops::reaper;
use crate::worktree_ops::clean::{self, PrStatus, WorktreeDecision};
use crate::worktree_ops::hygiene_pass::Pass;
use crate::worktree_ops::{cargo_target, naming, removal_log};

pub(super) type ConfirmRemoval<'a> =
    dyn Fn(&Path, u32, &WorktreeDecision) -> Result<Option<FinishedPr>, String> + 'a;

pub(super) struct FinishedPr {
    pub kind: WorktreeKind,
    number: u32,
    state: &'static str,
    finished_at: DateTime<Utc>,
    head: String,
    branch: Option<String>,
}

impl FinishedPr {
    fn new(
        kind: WorktreeKind,
        number: u32,
        status: &PrStatus,
        head: String,
        branch: Option<String>,
    ) -> Result<Self, String> {
        let (state, timestamp) = match status {
            PrStatus::Merged { merged_at } => ("merged", merged_at),
            PrStatus::ClosedNoMerge {
                closed_at: Some(at),
            } => ("closed_unmerged", at),
            _ => return Err(format!("PR #{number}: missing finish time or state")),
        };
        let finished_at = timestamp
            .parse()
            .map_err(|_| format!("PR #{number}: invalid finish time"))?;
        Ok(Self {
            kind,
            number,
            state,
            finished_at,
            head,
            branch,
        })
    }

    pub fn check_checkout(&self, root: &Path, path: &Path, number: u32) -> Result<(), String> {
        // A claim can begin during the byte walk or the forge round trip.
        if self.kind == WorktreeKind::Issue
            && (crate::worktree_ops::has_valid_claim(root, number)
                || crate::worktree_ops::liveness::active_spawn_loop_issues(root).contains(&number))
        {
            return Err(format!("issue #{number} has a live claim"));
        }
        if crate::worktree_ops::safety::read_in_use_marker(path).is_some()
            || !crate::worktree_ops::safety::find_processes_using_directory(path).is_empty()
        {
            return Err("worktree in use".into());
        }
        if let WorktreeDecision::SkipInUse(reason) =
            super::removal_veto(path, WorktreeDecision::Remove)
        {
            return Err(reason);
        }
        if !clean::is_loom_managed(path) || !path.join(".git").is_file() {
            return Err("missing managed linked-worktree marker".into());
        }
        if get_current_commit(path).as_deref() != Some(&self.head)
            || clean::current_branch(path) != self.branch
        {
            return Err(format!("checkout does not match PR #{} head or branch", self.number));
        }
        if self.state == "closed_unmerged"
            && !clean::branch_reachable_from_remotes(path, &self.head)
        {
            return Err("PR closed without merge, HEAD not fully pushed to a remote".into());
        }
        // Include *all* non-ignored untracked paths, whatever the repository's
        // status.showUntrackedFiles / diff.ignoreSubmodules settings.
        let status = git_run(
            path,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )
        .map_err(|e| format!("git status failed: {e}"))?;
        if !status.status.success() {
            return Err("git status could not verify a clean worktree".into());
        }
        if !status.stdout.is_empty() {
            return Err("uncommitted changes or non-ignored untracked files".into());
        }
        Ok(())
    }

    pub fn remove(&self, root: &Path, path: &Path) -> Result<(), String> {
        let target = cargo_target::resolve_for_worktree(path);
        // Git removes ignored residue itself. A new dirty file, a lock or an
        // unknown registration is a refusal. There is no orphan fallback.
        clean::remove_registered_worktree(root, path, false)?;
        removal_log::record(
            root,
            "worktree_reaper",
            path,
            self.branch.as_deref(),
            &format!("PR #{} {}", self.number, self.state),
        );
        if let Some(branch) = &self.branch {
            if !clean::is_protected_branch_name(branch)
                && clean::default_branch(root).as_ref() != Some(branch)
            {
                if let Err(why) = clean::delete_unheld_branch_at(root, branch, &self.head) {
                    log::warn!("worktree_reaper: preserving {branch}: {why}");
                }
            }
        }
        if let Some(line) = cargo_target::reclaim(root, path, &target, false).report_line() {
            log::info!("worktree_reaper: {line}");
        }
        Ok(())
    }

    pub fn publish(&self, root: &Path, name: &str, bytes: u64) {
        if !crate::observability::ops::spans_exported() {
            return;
        }
        let now = Utc::now();
        let removal = reaper::Removal {
            kind: "worktree",
            path: name,
            branch: self.branch.as_deref(),
            tip: Some(&self.head),
            bytes: Some(bytes),
        };
        let mut span = reaper::removal_span_for(root, self.kind.as_str(), &removal, now);
        span.attributes
            .insert("loom.pr_number".into(), self.number.to_string());
        span.attributes
            .insert("loom.reaper.removal.pr_state".into(), self.state.into());
        span.attributes.insert(
            "loom.reaper.removal.age_secs".into(),
            (now - self.finished_at).num_seconds().to_string(),
        );
        crate::observability::ops::emit_span(span);
    }
}

pub(super) fn confirm_issue(
    pass: &Pass<'_>,
    registered: Option<&HashSet<PathBuf>>,
    path: &Path,
    n: u32,
    decision: &WorktreeDecision,
) -> Result<Option<FinishedPr>, String> {
    let registered = registered.ok_or("could not verify Git worktree registration")?;
    if !registered.contains(path) || matches!(decision, WorktreeDecision::RemoveWithBackup) {
        return pass.confirm_issue(n).keep_reason().map_or(Ok(None), Err);
    }
    let observed = pass.observed_branch(n).ok_or("unknown branch PR status")?;
    if observed == PrStatus::NoPr {
        return pass
            .confirm_no_pr_issue(n)
            .keep_reason()
            .map_or(Ok(None), Err);
    }
    if matches!(decision, WorktreeDecision::RemoveWithQuarantine) {
        return Err("uncommitted changes in finished PR worktree".into());
    }
    if let Some(why) = pass.confirm_finished_issue(n).keep_reason() {
        return Err(why);
    }
    let branch = naming::branch_name(n);
    if clean::current_branch(path).as_ref() != Some(&branch) {
        return Err(format!("checkout is not on issue branch {branch}"));
    }
    let tip = get_current_commit(path).ok_or("unknown checkout head")?;
    let (pr, fresh) = pass
        .fresh_finished_branch(&branch, &tip, None)
        .ok_or_else(|| {
            format!(
                "no confirmed finished PR at {branch} head {tip} (open, reused or unknown branch)"
            )
        })?;
    if fresh != observed {
        return Err(format!("PR #{pr} changed since classification"));
    }
    FinishedPr::new(WorktreeKind::Issue, pr, &fresh, tip, Some(branch)).map(Some)
}

pub(super) fn confirm_pr(
    pass: &Pass<'_>,
    registered: Option<&HashSet<PathBuf>>,
    path: &Path,
    pr: u32,
    decision: &WorktreeDecision,
) -> Result<Option<FinishedPr>, String> {
    let registered = registered.ok_or("could not verify Git worktree registration")?;
    if !registered.contains(path) || matches!(decision, WorktreeDecision::RemoveWithBackup) {
        return pass.confirm_pull(pr).keep_reason().map_or(Ok(None), Err);
    }
    let fresh = pass.confirm_observed_pull(pr)?;
    let branch = clean::current_branch(path);
    let head = fresh.head_sha.ok_or("missing PR head")?;
    if let Some(branch) = &branch {
        let (source, head_branch) = fresh
            .head_source
            .ok_or("unknown PR head branch or repository")?;
        if head_branch != *branch {
            return Err(format!("checkout branch does not match PR #{pr} head branch"));
        }
        // The numbered PR can remain closed while another PR opens at the
        // very same branch and SHA. Removing this checkout would delete its ref.
        if pass.fresh_finished_branch(branch, &head, Some(&source))
            != Some((pr, fresh.status.clone()))
        {
            return Err(format!("PR #{pr}: unconfirmed or reused head branch {branch}"));
        }
    }
    FinishedPr::new(WorktreeKind::Pr, pr, &fresh.status, head, branch).map(Some)
}
