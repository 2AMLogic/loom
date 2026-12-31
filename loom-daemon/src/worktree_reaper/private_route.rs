//! Host reaping never treats a private job as authority over a host worktree.
use super::finished::ConfirmRemoval;
use super::*;
use crate::worktree_ops::open_backup::BackupRecord;
/// The shared removal loop behind [`reap_worktrees`] and [`reap_pr_worktrees`]
/// (issue #5939).
///
/// `parse_name` turns a directory name into the number that identifies it
/// (issue number or PR number) or `None` to skip the entry entirely;
/// `classify` applies that class's safety gates. `quarantine` handles
/// [`WorktreeDecision::RemoveWithQuarantine`] (issue #6653) — a dirty
/// worktree whose grace period already elapsed — by pushing its uncommitted
/// changes into a `loom-quarantine:` stash and returning the stash's commit
/// sha, or `None` to signal the push failed / found nothing to stash (in
/// which case the worktree is preserved, never removed, exactly like any
/// other skip). Everything else — the enumeration, `scanned` accounting, the
/// skip/remove/fail bookkeeping — is identical for both classes by
/// construction, which is the point: the `pr-<N>` pass cannot drift from the
/// `issue-<N>` pass's gate handling because there is only one copy of it.
///
/// `confirm` may supply a verified finished PR for checked Git removal.
/// Otherwise the normal orphan, quarantine or backup route applies. The
/// fresh confirmation ([`crate::worktree_ops::hygiene_pass`]) runs once for every worktree
/// the gates decided to remove, immediately before the quarantine or the
/// removal, and `Err(reason)` keeps the worktree. It is never asked about a
/// worktree a gate already preserved.
///
/// `backup` handles [`WorktreeDecision::RemoveWithBackup`] (issue #12458) —
/// the worktree of an **open** item the idle gates found reapable — by
/// pushing a snapshot of its whole state to a remote backup ref and verifying
/// the remote holds it (`open_backup::backup_to_remote`). The `Ok` record
/// names what was pushed where, and is logged and recorded in
/// [`ReapReport::backed_up`] before the removal; `Err(why)` keeps the
/// worktree, exactly like any other skip. It runs **after** `confirm`, so a
/// worktree the fresh read keeps is never pushed for nothing.
pub(super) fn reap_worktrees_generic(
    repo_root: &Path,
    parse_name: &dyn Fn(&str) -> Option<u32>,
    classify: &dyn Fn(&Path, u32) -> WorktreeDecision,
    quarantine: &dyn Fn(&Path, u32) -> Option<String>,
    backup: &dyn Fn(&Path, u32) -> Result<BackupRecord, String>,
    remove: &dyn Fn(&Path, u32) -> bool,
    confirm: &ConfirmRemoval<'_>,
) -> ReapReport {
    let mut report = ReapReport::default();

    for entry in enumerate_worktree_dirs(repo_root) {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(num) = parse_name(&name) else {
            continue;
        };
        report.scanned += 1;
        if name.starts_with("issue-")
            && crate::tokens_pool::private_workspace::export::has_issue(repo_root, num)
        {
            report
                .skipped
                .push((num, "private workspace ownership; host worktree is unrelated".into()));
            continue;
        }

        let worktree_path = entry.path().canonicalize().unwrap_or_else(|_| entry.path());
        // #8413: `classify` only sees registry-visible liveness (claim-lock,
        // `.loom-in-use`, a process whose cwd is inside). An in-session builder
        // mid-`cargo` has none of those, so its worktree stayed removable while
        // a compile was running. `removal_veto` adds the registry-INDEPENDENT
        // signals — a live `loom-daemon inflight` claim on this tree, or a write
        // inside the activity window — downgrading a removal to `SkipInUse`.
        let decision = removal_veto(&worktree_path, classify(&worktree_path, num));

        if let Some(reason) = skip_reason(&decision) {
            // Becoming ineligible clears prior failed removal attempts (#7939).
            clear_stuck_record(&worktree_path);
            report.skipped.push((num, reason));
            continue;
        }

        // A large tree can take time to measure. Do this before the fresh
        // forge read, so the byte walk cannot age the destructive decision.
        let measure = || {
            if crate::observability::ops::spans_exported() {
                crate::fs_util::tree_size_bytes(&worktree_path)
            } else {
                0
            }
        };
        let held = (decision == WorktreeDecision::Remove).then(measure);
        let finished = match confirm(&worktree_path, num, &decision) {
            Ok(finished) => finished,
            Err(reason) => {
                report.skipped.push((num, reason));
                continue;
            }
        };

        if matches!(decision, WorktreeDecision::RemoveWithQuarantine) {
            match quarantine(&worktree_path, num) {
                Some(stash_sha) => {
                    log::warn!(
                        "worktree_reaper: {} quarantined uncommitted/untracked changes in \
                         {name} before reclaim (stash {stash_sha}) — recover with `git stash \
                         apply {stash_sha}`",
                        repo_root.display()
                    );
                }
                None => {
                    // #7939: this worktree is not going to be removed this
                    // tick — clear any stuck-removal record for it now,
                    // rather than only on a successful `remove()` call this
                    // route never reaches.
                    clear_stuck_record(&worktree_path);
                    report.skipped.push((
                        num,
                        "uncommitted changes (quarantine-stash failed or nothing to stash)"
                            .to_string(),
                    ));
                    continue;
                }
            }
        } else if matches!(decision, WorktreeDecision::RemoveWithBackup) {
            // #12458: an OPEN item's worktree. The gates say clean, idle and
            // pushed; the backup is the proof. Nothing is removed until the
            // remote has been read back holding the snapshot.
            match backup(&worktree_path, num) {
                Ok(record) => {
                    // Success path (#13442): the log record carries the restore
                    // recipe, but a working backup is not a warning.
                    log::info!(
                        "worktree_reaper: {} {name} (open item, idle) — pushed a remote \
                         backup before removal: {}",
                        repo_root.display(),
                        record.describe()
                    );
                    report.backed_up.push((num, record));
                }
                Err(why) => {
                    clear_stuck_record(&worktree_path);
                    log::warn!(
                        "worktree_reaper: {} keeping {name} (open item, idle) — remote backup \
                         failed, nothing removed: {why}",
                        repo_root.display()
                    );
                    report
                        .skipped
                        .push((num, format!("remote backup failed: {why}")));
                    continue;
                }
            }
        }

        // Backup and quarantine can change what the subsequent removal frees.
        let held = held.unwrap_or_else(measure);
        let removed = match &finished {
            Some(pr) => {
                if let Err(reason) = pr.check_checkout(repo_root, &worktree_path, num) {
                    clear_stuck_record(&worktree_path);
                    report.skipped.push((num, reason));
                    continue;
                }
                remove_with_backoff(repo_root, pr.kind, num, &worktree_path, || {
                    pr.remove(repo_root, &worktree_path)
                })
            }
            None => remove(&worktree_path, num),
        };
        if removed {
            if let Some(pr) = finished {
                pr.publish(repo_root, &name, held);
            }
            report.removed.push(num);
            report.bytes_removed = report.bytes_removed.saturating_add(held);
        } else {
            report.failed.push(num);
        }
    }

    report
}

/// [`reap_worktrees`] with the pre-removal confirm (see
/// [`reap_worktrees_generic`]); `reap_worktrees` itself confirms nothing.
pub(super) fn reap_worktrees_confirmed(
    repo_root: &Path,
    opts: &CleanOptions,
    probes: &WorktreeProbes<'_>,
    quarantine: &dyn Fn(&Path, u32) -> Option<String>,
    backup: &dyn Fn(&Path, u32) -> Result<BackupRecord, String>,
    remove: &dyn Fn(&Path, u32) -> bool,
    confirm: &ConfirmRemoval<'_>,
) -> ReapReport {
    reap_worktrees_generic(
        repo_root,
        &crate::worktree_ops::naming::issue_from_worktree,
        &|path, issue_num| clean::classify_worktree(path, issue_num, opts, probes),
        quarantine,
        backup,
        remove,
        confirm,
    )
}

/// [`reap_pr_worktrees`] with the pre-removal confirm.
pub(super) fn reap_pr_worktrees_confirmed(
    repo_root: &Path,
    opts: &CleanOptions,
    probes: &clean::PrWorktreeProbes<'_>,
    backup: &dyn Fn(&Path, u32) -> Result<BackupRecord, String>,
    remove: &dyn Fn(&Path, u32) -> bool,
    confirm: &ConfirmRemoval<'_>,
) -> ReapReport {
    reap_worktrees_generic(
        repo_root,
        &crate::worktree_ops::naming::pr_from_worktree,
        &|path, pr_num| clean::classify_pr_worktree(path, pr_num, opts, probes),
        // `classify_pr_worktree` never returns `RemoveWithQuarantine` (issue
        // #6653's quarantine-then-reclaim path is scoped to issue-<N>
        // worktrees only, so far) — this closure is unreachable for the
        // `pr-<N>` pass.
        &|_: &Path, _: u32| None,
        backup,
        remove,
        confirm,
    )
}

#[cfg(test)]
#[path = "confirm_tests.rs"]
mod confirm_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_issue_never_classifies_quarantines_or_removes_same_named_host_worktree() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join(".loom/worktrees/issue-7");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("keep"), "host work").unwrap();
        std::fs::create_dir_all(root.path().join(".loom/private-jobs")).unwrap();
        std::fs::write(root.path().join(".loom/private-jobs/issue-7.json"), "{}").unwrap();
        let report = reap_worktrees_generic(
            root.path(),
            &crate::worktree_ops::naming::issue_from_worktree,
            &|_, _| panic!("host worktree classification must not run"),
            &|_, _| panic!("host quarantine must not run"),
            &|_, _| panic!("host backup must not run"),
            &|_, _| panic!("host removal must not run"),
            &|_, _, _| panic!("the confirm must not run"),
        );
        assert_eq!(report.scanned, 1);
        assert_eq!(report.skipped.len(), 1);
        assert!(report.removed.is_empty());
        assert_eq!(std::fs::read_to_string(worktree.join("keep")).unwrap(), "host work");
    }
}
