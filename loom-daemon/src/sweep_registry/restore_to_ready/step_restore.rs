//! Per-role claim restore when a step dies (Issue #11898; design #11894 §5).
//!
//! | Released claim | Restored to |
//! |---|---|
//! | `loom:curating` | `loom:triage` |
//! | `loom:evaluating` | `loom:curated` |
//! | `loom:building` | `loom:issue` |
//! | `loom:reviewing` | `loom:review-requested` |
//! | `loom:treating` | `loom:changes-requested` |
//!
//! The table itself is [`StepRole::claim_label`] / [`StepRole::restore_label`].
//!
//! # Builder
//!
//! First, as for every role: an unreadable issue, or one that no longer
//! carries `loom:building`, gets no write ([`ClaimRelease::Untouched`]). For a
//! Builder even the claim-only removal is skipped on a failed read, because
//! dropping `loom:building` blind could drop the open-PR hold below.
//! Otherwise a Builder step's claim is the sweep's claim, so its release is
//! the sweep's:
//! [`SweepRegistry::restore_label_to_ready_checked`], with every carve-out
//! (frozen, park veto, PR, closed, never-ready, the tracker marker, a
//! finished split tracker, the #11438 no-op release) and the #11852 open-PR
//! hold: an issue whose linked PR is open keeps `loom:building` and nothing
//! is written ([`ClaimRelease::HeldByOpenPr`]).
//! That hold has an operator off-switch (`LOOM_RELEASE_OPEN_PR_VETO=0`) for
//! the sweep path. A step does not honour it: the step engine draws by item
//! state, and an issue back in `loom:issue` beside its own open PR would be
//! drawn for a Builder step on every tick. So with the switch off, the step
//! asks the same probe ([`SweepRegistry::probe_open_linked_pr`]) itself
//! before the shared release.
//!
//! A Builder that concluded "no changes needed" the way `builder.md` →
//! "Signaling 'No Changes Needed'" prescribes writes its marker and exits,
//! leaving the claim for orchestration. A step has no `/loom:sweep` around
//! it, so the release is that orchestration (#15818): when the step's own
//! marker is in its worktree ([`step_noop_marker`]) and the issue is open,
//! unpaused and without an open PR, the release records the no-op release
//! for the step, releases the claim through the shared restore, and notes a
//! post-state with `noop_marker`, which classifies as `noop`.
//!
//! # The other claims
//!
//! One REST read of the item (an issue or a PR, through the issues endpoint)
//! decides. The reaper runs this on every step exit, a clean one included,
//! so the claim must still be there before anything is restored:
//!
//! - the read failed: never a restore; at most the step's own claim label is
//!   removed (`stale_after_minutes` is the backstop).
//! - the claim label is gone: nothing is written. The step finished, or a
//!   later role holds the item.
//! - `loom:frozen`: no label write at all (#11743).
//! - closed: the claim goes, nothing is added.
//! - a release veto ([`crate::work_finder::restore_veto`], the claim itself
//!   excluded): the claim goes, the hold stays, nothing is added.
//! - the item already carries a label the role moves it *to*
//!   ([`advanced_labels`]): the step finished its write and died before
//!   removing its claim. The claim goes; restoring the ready label would move
//!   the item backwards.
//! - otherwise: the claim goes and the ready label is added, in one edit.
//!
//! The merge step has no claim label: its claim is the PR lease, which ages
//! out on its own, so nothing is written.

use super::*;
use crate::step_role::StepRole;

use crate::sweep_registry::step_reap::LABEL_CLOCK_SKEW_SECS;

/// The labels `role` moves its item to on success. Seeing one at release means
/// the step got that far. Champion promotion moves an issue to `loom:issue`
/// (`promoted`) or back to `loom:triage` (`revise`, #11969): a revise that
/// died before removing `loom:evaluating` must not get `loom:curated` back
/// beside its `loom:triage`.
#[must_use]
pub(crate) fn advanced_labels(role: StepRole) -> &'static [&'static str] {
    match role {
        StepRole::Curator => &["loom:curated", "loom:issue"],
        StepRole::ChampionPromote => &["loom:issue", "loom:triage"],
        StepRole::Builder => &["loom:review-requested"],
        StepRole::Judge => &["loom:pr", "loom:changes-requested"],
        StepRole::Doctor => &["loom:review-requested"],
        StepRole::ChampionMerge => &[],
    }
}

/// What a step release writes, decided from the item's labels and state.
/// Pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepReleasePlan {
    /// Write nothing (frozen item, or no claim label to release).
    Nothing,
    /// Remove the claim label only.
    RemoveClaim,
    /// Remove the claim label and add the role's ready label.
    Restore,
}

/// [`StepReleasePlan`] for `role` on an item with `labels` and `closed`
/// (`None`: the read failed).
///
/// The reaper calls this on **every** step exit, a clean exit 0 included: a
/// step has no completion signal like a sweep's checkpoint. So the plan first
/// asks whether the claim is still there:
///
/// - read failed: never restore. At most the step's own claim label goes
///   (a no-op when the step already removed it); `stale_after_minutes` is the
///   backstop for anything left behind.
/// - claim label absent: write nothing. The step released it (and moved the
///   item on), or another role holds the item now: a Doctor that finished and
///   a Judge that claimed since must not get `loom:changes-requested` back.
#[must_use]
pub(crate) fn plan_step_release(
    role: StepRole,
    labels: &[String],
    closed: Option<bool>,
) -> StepReleasePlan {
    let Some(claim) = role.claim_label() else {
        return StepReleasePlan::Nothing;
    };
    if closed.is_none() {
        return StepReleasePlan::RemoveClaim;
    }
    if !labels.iter().any(|l| l == claim) {
        return StepReleasePlan::Nothing;
    }
    let veto = crate::work_finder::restore_veto(labels, &[claim]);
    if veto == Some(crate::work_finder::FROZEN_LABEL) {
        return StepReleasePlan::Nothing;
    }
    let advanced = labels
        .iter()
        .any(|l| advanced_labels(role).contains(&l.as_str()));
    if veto.is_some() || closed == Some(true) || advanced {
        return StepReleasePlan::RemoveClaim;
    }
    StepReleasePlan::Restore
}

/// The issue worktree of `root` when it carries the `.no-changes-needed`
/// marker that a Builder step which started at `started_at` wrote (#15818).
/// The worktree is where `worktree.sh` made it: under the configured worktree
/// root ([`crate::worktree_root::worktree_root_readable`]), which an override
/// moves off the default base (#15881).
///
/// The marker is untracked and outlives its pass — the worktree persists
/// between draws — so a file older than the step is an earlier pass's
/// conclusion, not this one's: a later crash on the same issue must stay a
/// crash. A marker written this step is at least as new as the step, give or
/// take the clock slack of [`LABEL_CLOCK_SKEW_SECS`]. A marker whose time
/// cannot be read is not taken for one.
#[must_use]
pub(crate) fn step_noop_marker(
    root: &Path,
    issue: u32,
    started_at: DateTime<Utc>,
) -> Option<PathBuf> {
    let worktree =
        crate::worktree_root::worktree_root_readable(root).join(format!("issue-{issue}"));
    let written = std::fs::metadata(worktree.join(".no-changes-needed"))
        .and_then(|m| m.modified())
        .ok()?;
    (DateTime::<Utc>::from(written)
        >= started_at - chrono::Duration::seconds(LABEL_CLOCK_SKEW_SECS))
    .then_some(worktree)
}

/// Whether a Builder step's own no-changes marker speaks for the release of
/// an issue in the state `signals` read (#15818): the issue is open and
/// carries no hold, so releasing the claim is the whole of the Builder's
/// conclusion. A closed or paused issue is another role's or the Builder's
/// own verdict, and the shared restore handles it. Pure.
fn marker_releases_claim(signals: &outcome_journal::complexity_signal::IssueSignals) -> bool {
    signals.closed == Some(false)
        && crate::work_finder::restore_veto(&signals.labels, &["loom:building"]).is_none()
}

impl SweepRegistry {
    /// Release a dead step's claim on `item` back to `role`'s ready stage
    /// (#11898). `sweep_id` is the step's own, for the Builder no-op release;
    /// `started_at` is when the step started, which tells a Builder's own
    /// no-changes marker from an earlier pass's (#15818).
    pub(crate) fn restore_step_claim(
        &mut self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        started_at: DateTime<Utc>,
    ) -> Result<ClaimRelease> {
        if self.config.skip_label_flip {
            return Ok(ClaimRelease::Released);
        }
        match role {
            StepRole::Builder => self.restore_builder_step(item, sweep_id, started_at),
            StepRole::ChampionMerge => Ok(ClaimRelease::Released),
            StepRole::Curator | StepRole::ChampionPromote | StepRole::Judge | StepRole::Doctor => {
                self.restore_role_step(item, role, sweep_id)
            }
        }
    }

    fn restore_builder_step(
        &mut self,
        issue: u32,
        sweep_id: &str,
        started_at: DateTime<Utc>,
    ) -> Result<ClaimRelease> {
        let signals = self.release_issue_signals(issue);
        // #15818: probed, like the read above, before anything is written.
        let marker = step_noop_marker(&self.config.workspace_root, issue, started_at);
        let released = self.release_builder_step(issue, sweep_id, &signals, marker.as_deref());
        let (release, noop_marker) = match released {
            Ok((release, noop_marker)) => (Ok(release), noop_marker),
            Err(e) => (Err(e), false),
        };
        // A Builder step moved its issue when its PR is open: the release's
        // own verdict, so the ledger and the release agree (#11909).
        let pr_open = matches!(release, Ok(ClaimRelease::HeldByOpenPr(_)));
        let post = signals.closed.map(|closed| {
            Self::step_post_state(StepRole::Builder, &signals.labels, closed, pr_open, noop_marker)
        });
        crate::sweep_registry::step_spawn::ended::note_post(
            &self.config.workspace_root,
            sweep_id,
            post,
        );
        release
    }

    /// The Builder step's release, and whether it was made on the Builder's
    /// no-changes marker's behalf (#15818).
    fn release_builder_step(
        &mut self,
        issue: u32,
        sweep_id: &str,
        signals: &outcome_journal::complexity_signal::IssueSignals,
        marker: Option<&Path>,
    ) -> Result<(ClaimRelease, bool)> {
        // The same rule as `plan_step_release`, before the shared release
        // (which fails open to a restore on a failed read, as a sweep's crash
        // path wants): a Builder step that exited with `loom:building` gone
        // is finished, and an unreadable issue is not touched at all, since
        // removing `loom:building` blind could drop the open-PR hold (#11852).
        if signals.closed.is_none() {
            log::info!(
                "sweep_registry: Builder step on #{issue} ended; the issue could not be read — \
                 writing nothing, claim staleness is the backstop (#11898)"
            );
            return Ok((ClaimRelease::Untouched, false));
        }
        if !signals.labels.iter().any(|l| l == "loom:building") {
            return Ok((ClaimRelease::Untouched, false));
        }
        if !crate::release_veto::open_pr_veto_enabled() {
            if let OpenPrProbe::Open(pr) = self.probe_open_linked_pr(issue) {
                log::info!(
                    "sweep_registry: Builder step on #{issue} died with open linked PR #{pr} — \
                     keeping `loom:building` (the step engine ignores the open-PR veto's \
                     off-switch, #11898)"
                );
                return Ok((ClaimRelease::HeldByOpenPr(pr), false));
            }
        }
        if self.noop_release_covers_dispatch(issue, sweep_id) {
            self.restore_label_after_reap(issue, sweep_id)?;
            return Ok((ClaimRelease::Released, false));
        }
        // #15818: the step's own marker is its no-op conclusion. The shared
        // restore releases the claim as the sweep orchestrator would, and the
        // no-op release is recorded for this dispatch as
        // `record-noop-release.sh` would, after the write so the carve-out
        // above stays the self-reporting sweep's.
        if let Some(worktree) = marker.filter(|_| marker_releases_claim(signals)) {
            let release = self.restore_label_to_ready_checked(issue)?;
            if matches!(release, ClaimRelease::HeldByOpenPr(_)) {
                return Ok((release, false));
            }
            let note = crate::sweep_registry::step_outcome_notice::marker_excerpt(worktree);
            self.record_noop_release_for(issue, sweep_id, note);
            log::info!(
                "sweep_registry: Builder step {sweep_id} on #{issue} left its own \
                 `.no-changes-needed` marker — released `loom:building` for it and recorded \
                 the no-op release (#15818)"
            );
            return Ok((release, true));
        }
        Ok((self.restore_label_to_ready_checked(issue)?, false))
    }

    /// The outcome ledger's post-state of a `role` step on an item with
    /// `labels` and `closed`, read before the release writes anything
    /// (#11909). `pr_open`: a Builder's linked PR is open (the release's
    /// open-PR hold decided it). `noop_marker`: the release released a
    /// Builder's claim on its no-changes marker's behalf (#15818). Pure.
    ///
    /// Each claim label *replaces* its role's ready label, so "the ready
    /// label is gone" proves nothing: a crashed step leaves exactly that.
    /// The item moved only when it carries a label the role moves it *to*
    /// ([`advanced_labels`], the release's own rule), a Builder's PR is
    /// open, or a merge step's PR left `loom:pr` for a stage or a hold. A
    /// claim still on an item that did not move is held: the step died
    /// mid-work. The one such claim that is not held is the one the release
    /// let go on the Builder's marker: it was on the item when this was read,
    /// and is the Builder's no-op conclusion, not a death.
    ///
    /// The merge step's "for a stage or a hold" is there for Champion's PR
    /// triage (#12499), which runs as the same role on a PR that never had
    /// `loom:pr`: "no `loom:pr`" alone would read a triage that wrote nothing
    /// as a verdict and redraw it every tick. Every merge-step move off
    /// `loom:pr` that leaves the PR open lands on one (a rejection's
    /// `loom:changes-requested`, the Verdict-State Janitor's surviving
    /// verdict).
    #[must_use]
    pub fn step_post_state(
        role: StepRole,
        labels: &[String],
        closed: bool,
        pr_open: bool,
        noop_marker: bool,
    ) -> crate::step_dispatch::outcome_ledger::PostState {
        let has = |l: &str| labels.iter().any(|x| x == l);
        let claim = role.claim_label().is_some_and(has);
        let moved = !closed
            && match role {
                StepRole::Builder => {
                    pr_open
                        || advanced_labels(role).iter().any(|l| has(l))
                        || !claim && !has("loom:issue")
                }
                StepRole::ChampionMerge => {
                    !has("loom:pr")
                        && [
                            "loom:review-requested",
                            "loom:changes-requested",
                            "loom:blocked",
                            "loom:operator",
                        ]
                        .into_iter()
                        .any(has)
                }
                _ => advanced_labels(role).iter().any(|l| has(l)),
            };
        crate::step_dispatch::outcome_ledger::PostState {
            moved,
            closed,
            claim_held: claim && !moved && !closed && !noop_marker,
            noop_marker,
        }
    }

    /// The ledger's post-state from the release's own read, before any
    /// restore write (`step_spawn::ended`, #11909).
    fn note_step_post(
        &self,
        role: StepRole,
        sweep_id: &str,
        labels: &[String],
        closed: Option<bool>,
    ) {
        let post = closed.map(|closed| Self::step_post_state(role, labels, closed, false, false));
        crate::sweep_registry::step_spawn::ended::note_post(
            &self.config.workspace_root,
            sweep_id,
            post,
        );
    }

    fn restore_role_step(&self, item: u32, role: StepRole, sweep_id: &str) -> Result<ClaimRelease> {
        let (Some(claim), Some(ready)) = (role.claim_label(), role.restore_label()) else {
            return Ok(ClaimRelease::Released);
        };
        let signals = self.release_issue_signals(item);
        self.note_step_post(role, sweep_id, &signals.labels, signals.closed);
        let plan = plan_step_release(role, &signals.labels, signals.closed);
        log::info!(
            "sweep_registry: {role} step on #{item} died — releasing `{claim}` ({plan:?}, \
             restore target `{ready}`, #11898)"
        );
        self.apply_step_release_plan(item, role, plan)
            .map(|()| match plan {
                StepReleasePlan::Nothing if crate::work_finder::is_frozen(&signals.labels) => {
                    ClaimRelease::Frozen
                }
                StepReleasePlan::Nothing => ClaimRelease::Untouched,
                _ => ClaimRelease::Released,
            })
    }

    pub(crate) fn plan_roll_step_release(
        &self,
        number: u32,
        role: StepRole,
        labels: &[String],
        closed: bool,
    ) -> Option<crate::auto_update::pause_manifest::RollStepLabelRelease> {
        use crate::auto_update::pause_manifest::RollStepLabelRelease;
        match plan_step_release(role, labels, Some(closed)) {
            StepReleasePlan::Nothing => None,
            StepReleasePlan::RemoveClaim => Some(RollStepLabelRelease::ClaimRemoved),
            StepReleasePlan::Restore
                if role
                    .restore_label()
                    .is_some_and(|ready| labels.iter().any(|label| label == ready))
                    || role == StepRole::Builder
                        && self.claim_took_ready_label(number) == Some(false) =>
            {
                Some(RollStepLabelRelease::ClaimRemoved)
            }
            StepReleasePlan::Restore => Some(RollStepLabelRelease::QueueRestored),
        }
    }

    pub(crate) fn add_roll_ready_label(&self, item: u32, role: StepRole) -> Result<()> {
        let ready = role
            .restore_label()
            .ok_or_else(|| anyhow::anyhow!("missing ready label for {role}"))?;
        let kind = if role.acts_on_pr() { "pr" } else { "issue" };
        self.run_claim_release_edit(
            item,
            vec![
                kind.into(),
                "edit".into(),
                item.to_string(),
                "--add-label".into(),
                ready.into(),
            ],
        )
    }

    pub(crate) fn remove_roll_claim_label(&self, item: u32, role: StepRole) -> Result<()> {
        self.apply_step_release_plan(item, role, StepReleasePlan::RemoveClaim)
    }

    fn apply_step_release_plan(
        &self,
        item: u32,
        role: StepRole,
        plan: StepReleasePlan,
    ) -> Result<()> {
        let (Some(claim), Some(ready)) = (role.claim_label(), role.restore_label()) else {
            return Ok(());
        };
        let kind = if role.acts_on_pr() { "pr" } else { "issue" };
        let mut args = vec![
            kind.to_string(),
            "edit".to_string(),
            item.to_string(),
            "--remove-label".to_string(),
            claim.to_string(),
        ];
        match plan {
            StepReleasePlan::Nothing => return Ok(()),
            StepReleasePlan::RemoveClaim => {}
            StepReleasePlan::Restore => {
                args.extend(["--add-label".to_string(), ready.to_string()]);
            }
        }
        self.run_claim_release_edit(item, args)
    }
}

#[cfg(test)]
#[path = "step_restore_tests.rs"]
mod tests;
