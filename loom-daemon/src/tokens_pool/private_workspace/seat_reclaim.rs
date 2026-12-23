//! Reclaim inside private-workspace seat volumes (#14678, Asks 1 and 3 — the
//! periodic idle pass; the shared object store is #14680, the per-seat size
//! telemetry is #14693).
//!
//! # What this reclaims, and where it runs
//!
//! A seat volume (`/workspace` inside `loom-codex-workspace-<seat>`) grows as
//! seats × registered repos × (clone + worktrees + scratch) and the host-side
//! reaper never sees inside it — its `reaper.pass` spans report
//! `preserved.private_workspace` for everything there. The disk-pressure
//! incident behind this issue (two workers at 100%, 224 GB across 7 seats)
//! was mostly per-step scratch and finished-work checkouts no host pass could
//! reach. This module adds the missing in-volume pass:
//!
//! - **Scratch**: `cache/<role>-<n>.*` entries and top-level step dirs
//!   (`<role>-<n>.*`, `*-tmp`) older than the existing
//!   `autonomous.worktreeReaper.scratchReclaim.maxAgeHours`. A step's own
//!   scratch directory ([`step_scratch_dir`], #17174) is one of these entries:
//!   the worker removes it when the invocation ends, and this pass removes one
//!   a killed worker left behind, past the same floor. Under `work/`, only
//!   real `<role>-<n>.<rand>` directories with a known role and a six- or
//!   eight-character scratch suffix qualify. Scratch sweeps require
//!   the newest descendant to be idle and preserve any path overlapping
//!   a registered clone or one of its linked worktrees.
//! - **Reproducible build and test caches** (#17445): in every in-volume,
//!   unlocked worktree the pass enumerates, a content-verified cargo build
//!   tree ([`crate::generated_artifact::build_tree`]) whose newest
//!   file is past the scratch floor loses the folders cargo generates
//!   (`.fingerprint`, `build`, `deps` and `incremental` under `debug` and
//!   `release`), while the worktree, its checkout and everything else in the
//!   tree stay; `pytest-of-<user>/` trees under
//!   `cache/`, `work/` and the container's `/tmp` go the same way, nested
//!   fixture `.git` directories included. Each is its own removal
//!   `kind` (`build-tree`, `pytest`), so an operator can tell a 3 GiB
//!   `target/` from the scratch beside it.
//! - **Worktrees**: linked checkouts under `repo` and `work/<slug>` that are
//!   clean, fully published, and whose branch has a confirmed **merged** PR
//!   at that exact tip past the existing reaper grace
//!   (`autonomous.worktreeReaper.gracePeriodSecs`). A **detached** checkout
//!   is a candidate only when Loom's own review helper made it
//!   (`pr-worktree.sh`'s `.loom-managed` marker naming the PR, #17485): the
//!   forge must then confirm that PR merged in the clone's own repository at
//!   exactly the checked-out SHA — the same evidence the branch path needs,
//!   asked by PR number, since a merged PR's source branch is often deleted
//!   and leaves no branch name to ask by. The directory's own name is never
//!   read. The checkout's administration directory must also name no
//!   unpublished work outside `refs/` (#17513): neither a root-level ref
//!   (`ORIG_HEAD`, a `SAVED_HEAD` made with `update-ref`) nor a reflog entry
//!   may hold a commit that neither the checkout's own HEAD nor the clone's
//!   live origin reaches — the operator's ruling keeps an amended or
//!   reset-away draft while anything still names it — and an entry the pass
//!   cannot classify or read keeps the checkout too.
//! - **Clone working trees** (#16005): additional clones (`work/<slug>`)
//!   carrying no linked worktree, no dirty files, no unpublished branch,
//!   stranded detached commit or stash, and unused past
//!   `autonomous.worktreeReaper.scratchReclaim.cloneMaxAgeHours` (default 168h
//!   / 7d). Keeps `.git` intact; the next `prepare_target` re-materializes
//!   the working tree. The single primary clone (`repo`) keeps its working
//!   tree because `bundle::observe` and `worker_setup::setup` evaluate
//!   `/workspace/repo/.loom/scripts/provision-codex-hooks.sh` on every job
//!   admission across the seat.
//! - **Whole idle clones** (#16145): an additional clone already tree-evicted
//!   whose last preparation is older still — past
//!   `autonomous.worktreeReaper.scratchReclaim.cloneRemoveAfterHours`
//!   (default 720h / 30d) — and that still passes the same cleanliness check
//!   is removed whole, `.git` and identity record included; the next
//!   `prepare_target` for that repository clones it again. The primary
//!   clone is never removed. Before the object store goes, the pass also
//!   proves the clone's own root-level refs and reflogs published, by the
//!   same rule as a worktree's (#17513). Each window resolves to `0` = off.
//!
//! The pass runs in two halves. The container half ([`seat_reclaim`]) is a
//! `private-workspace seat-reclaim` verb driven like `prepare`/`recover`; it
//! never mutates the `.identity` record of a clone it keeps (a whole-clone
//! removal, #16145, takes its record with the clone), never quarantines and
//! never takes a backup — a worktree it cannot prove finished is preserved
//! with a reason.
//! The host half ([`schedule_from_tick`], called from the eager-reclaim tier
//! 1 the way [`crate::scratch_reclaim`] is, and since #15968 from the
//! scheduled reaper's tick as well, so the pass keeps its own schedule
//! instead of running only once the disk is already in trouble) enumerates
//! the seats, takes each account's exclusive lease, requires the container
//! running and idle — the same admission [`super::lifecycle::run_job`]
//! applies — and execs the verb.
//! It never calls `docker::prepare_target`: preparation runs
//! `clean_worktrees`, which refuses a dirty worktree, and a dirty seat must
//! still get its scratch reclaimed and its size reported.
//!
//! # Off the dispatch tick (#14777)
//!
//! Each seat's exec is bounded by a 600s timeout, so a synchronous whole-host
//! walk can hold the dispatch loop's tick for `seats × 600s` — exactly while
//! free space is below the floor. Since #14777 the eager tier-1 trigger
//! therefore **schedules** the sequential walk on a blocking worker
//! ([`schedule_from_tick`]) and returns immediately: at most one walk is in
//! flight host-wide (a trigger during a walk returns pending and queues
//! nothing), the existing enable switch and host-wide cooldown still gate it,
//! and the walk's verdict — reclaimed something, or empty — is folded into
//! the originating root's eager-reclaim ledger exactly once on completion.
//! The deferral is per-root and the settlement host-wide (#15980): the walk
//! also settles every other root whose eager pass found it in flight, so a
//! walk the reaper's tick started delivers those too instead of dropping
//! them.
//!
//! # A pass that cannot run is visible (#15968)
//!
//! The completion line names every skipped seat's **class**
//! (`agent-1=1.4s:skip(image)`, never a bare `:skip`): eight days of a stale
//! session image once went by as thirteen `:skip`s a pass, the reason itself
//! at `debug`. A seat the pass should have reached and could not —
//! [`SeatSkip::EndpointUnusable`], an image that predates the verb or
//! answers in another protocol, or [`SeatSkip::Other`] — is one `warn` per
//! walk, so at most one per host-wide cooldown, naming every account and
//! the cure. A busy, stopped or active seat is the pass working as designed
//! and stays at `debug`. A walk that reached no seat at all keeps its cause
//! with the host walk ([`last_walk_cause`]) for the eager-reclaim alert,
//! which used to claim every tier had run out of candidates — for any root
//! whose pass asks, not only the one whose trigger started the walk.
//!
//! # An older image is driven with the flags it knows (#17166)
//!
//! The host passes the verb its clone-eviction windows (#16005, #16145), and
//! an image older than either flag refuses the whole command line: every
//! seat on one stale image was skipped `image` each walk while its volume
//! filled. A rejected exec is therefore followed by one probe of the
//! container's own daemon and one more exec with the flags that release
//! knows ([`super::docker::seat_reclaim`]). Scratch and merged worktrees are
//! still reclaimed; only clone eviction waits for the image. A skip that
//! survives names the in-container daemon, and the warning and the alert say
//! which release the seat pass is written against.
//!
//! The same walk exports what it did to the store (#17217): one
//! `loom.seat_reclaim` span per seat — ran or skipped — with the seat, the
//! host, the session image (the in-container verb's version proxy), the
//! outcome, what it freed and how long it took. A host log line was the only
//! record of days of `skip(image)` walks while seat volumes filled
//! (2AMLogic/.loom#822); the spans are what "is reclaim running, and what
//! does it free?" is asked against, and a walk that reached no seat marks
//! every one of them an error, so one alert rule matches it.
//!
//! # Ownership vs per-job preparation (#14483)
//!
//! Job preparation (merged #14483) owns the **target clone at admission
//! time**: it forgives untracked caches, force-reaps linked worktrees whose
//! tip has a *finished* PR — merged **or closed-unmerged**, dirty ones
//! included — and offers the explicit `accounts session recover` listing.
//! This pass owns **all seats and all clones, idle**: it is merged-only,
//! clean-only, and publishes what it kept through `reaper.pass`. The dirty
//! sibling in a seat with a published tip at a merged PR is preparation's to
//! remove and this pass's to preserve; see
//! `defaults/docs/private-session-dispatch.md`.
//!
//! # A bounded turn at admission (#17486)
//!
//! The pass above only reaches a seat whose lease it can take and whose
//! container is running and idle, so a seat that is continuously re-admitted
//! never qualifies — `skip(busy)`, week after week — and its volume grows.
//! With `scratchReclaim.maintenanceWindowSecs` set (off by default) a job
//! admission gives such a seat **one bounded turn** instead: after it has
//! taken the lease and proven the seat idle, and before the job begins, it
//! drives the same verb under the same windows ([`Maintenance`],
//! [`admission_turn`]). The verb is handed the share of the window it may
//! keep starting removals in ([`BUDGET_ENV`]) and reports
//! [`SeatReclaimOutcome::budget_exhausted`] when it stops there; the exec
//! itself never outlasts what remains of the window, and no compatibility
//! probe or retry runs on an admission's time. Whatever the turn did, the
//! seat is inspected again and must be the same container, running and idle
//! before the job begins. One record per seat ([`MAINTENANCE_RECORD`]) paces
//! turns — for admissions and for the walk alike — so back-to-back jobs are
//! not each delayed. Nothing here reaches a stopped seat: it fails the
//! running-and-idle proof first, as it always did.
//!
//! # Safety
//!
//! Liveness is structural, not probed: the verb only ever runs while the
//! seat's account lease is held and the container is proven idle, so no step
//! session can be live in the volume; the scratch age floor then bounds the
//! blast radius to entries no recent step wrote. Future-dated mtimes are
//! never reclaimable ([`crate::scratch_reclaim::is_reclaimable_age`]).

use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::super::docker_cli;
use super::{bail, docker, forge_auth, repository, AccountBusy, Config, Context, Result};
use crate::fs_util::git_metadata_absent;
use crate::generated_artifact::build_tree::{
    discover_own_build_roots, generated_dirs, owns_its_git_dir, tracks_files_under,
    untracked_files_under,
};
use crate::step_role::StepRole;
use crate::worktree_ops::clean::check_grace_period;
use crate::worktree_ops::clean_owner::PrAtHead;

// ============================================================================
// The verb (container side)
// ============================================================================

/// Default idle clone working-tree eviction age floor in seconds (7 days,
/// #16005). Used when a caller invokes `private-workspace seat-reclaim`
/// without an explicit `--clone-max-age-secs`.
pub const DEFAULT_CLONE_MAX_AGE_SECS: i64 =
    (crate::scratch_reclaim::DEFAULT_CLONE_MAX_AGE_HOURS as i64) * 3600;

/// Default idle window for removing an already tree-evicted clone whole
/// (30 days, #16145). Used when a caller invokes
/// `private-workspace seat-reclaim` without an explicit
/// `--clone-remove-after-secs`.
pub const DEFAULT_CLONE_REMOVE_AFTER_SECS: i64 =
    (crate::scratch_reclaim::DEFAULT_CLONE_REMOVE_AFTER_HOURS as i64) * 3600;

#[derive(clap::Args)]
pub struct SeatReclaimArgs {
    #[arg(long)]
    pub account: String,
    /// Scratch age floor in seconds; the host resolves it from
    /// `autonomous.worktreeReaper.scratchReclaim.maxAgeHours`.
    #[arg(long)]
    pub max_age_secs: i64,
    /// Idle clone working-tree age floor in seconds (#16005); the host
    /// resolves it from
    /// `autonomous.worktreeReaper.scratchReclaim.cloneMaxAgeHours`. `0`
    /// disables the eviction.
    #[arg(long, default_value_t = DEFAULT_CLONE_MAX_AGE_SECS)]
    pub clone_max_age_secs: i64,
    /// Idle window in seconds after which an already tree-evicted clone is
    /// removed whole (#16145); the host resolves it from
    /// `autonomous.worktreeReaper.scratchReclaim.cloneRemoveAfterHours`. `0`
    /// disables the removal.
    #[arg(long, default_value_t = DEFAULT_CLONE_REMOVE_AFTER_SECS)]
    pub clone_remove_after_secs: i64,
    /// Post-merge grace in seconds; the host resolves it from
    /// `autonomous.worktreeReaper.gracePeriodSecs`.
    #[arg(long)]
    pub grace_secs: i64,
}

/// One item the pass removed (#14889): what the host logs per item and
/// exports as one `reaper.removal` span. Volume paths are relative to the
/// seat, and a removal on the container's separate tmpfs starts with `/tmp/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedItem {
    /// `worktree`, `scratch`, `tree`, `clone`, `build-tree` or `pytest`.
    pub kind: String,
    /// Volume-relative path, or the container's absolute tmpfs path.
    pub path: String,
    /// The removed worktree's branch (worktree removals only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The removed worktree's full pre-removal tip SHA (worktree removals
    /// only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip: Option<String>,
    /// The bytes the removal freed — the count scratch reclaim already
    /// computed, or the held size a worktree removal already adds up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl RemovedItem {
    /// The item's one-line audit description for the host log (#14889).
    /// Every free-form field is Debug-escaped, so a crafted name cannot
    /// forge or split the line; a long path rides here in full even when the
    /// span's bounded attributes drop it.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut line = format!("{} {:?}", self.kind, self.path);
        if let Some(branch) = &self.branch {
            line.push_str(&format!(", branch {branch:?}"));
        }
        if let Some(tip) = &self.tip {
            line.push_str(&format!(", tip {tip}"));
        }
        if let Some(bytes) = self.bytes {
            line.push_str(&format!(", {}", crate::fs_util::human_size(bytes)));
        }
        line
    }

    /// The item as the reaper's removal span carries it (#14889).
    #[must_use]
    pub fn removal(&self) -> crate::observability::ops::reaper::Removal<'_> {
        crate::observability::ops::reaper::Removal {
            kind: &self.kind,
            path: &self.path,
            branch: self.branch.as_deref(),
            tip: self.tip.as_deref(),
            bytes: self.bytes,
        }
    }
}

/// One linked checkout the pass evaluated and left in place (#17485): which
/// checkout, relative to the seat volume, and why it stayed — the gate that
/// preserved it, or the failure that stopped a removal the pass had already
/// decided on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutNote {
    /// The checkout's path relative to the seat volume
    /// (`repo/.loom/worktrees/pr-17406`); a checkout outside the volume,
    /// which has none, is named by its clone, position in Git's listing,
    /// and basename.
    pub path: String,
    /// [`PRESERVED`] when a gate kept it, [`REMOVAL_FAILED`] when
    /// `git worktree remove` did.
    pub disposition: String,
    /// The gate's fixed wording, or the removal failure.
    pub reason: String,
}

/// The disposition of a checkout a gate kept.
pub const PRESERVED: &str = "preserved";
/// The disposition of a checkout the pass decided to remove and could not.
pub const REMOVAL_FAILED: &str = "removal-failed";

/// Where the clone half stopped, independently of the worktree reap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneInspectionError {
    phase: String,
    path: String,
    reason: String,
}

impl CloneInspectionError {
    fn new(phase: &str, path: &str, reason: impl std::fmt::Display) -> Self {
        Self {
            phase: phase.to_owned(),
            path: path.to_owned(),
            reason: reason.to_string(),
        }
    }
}

/// Phase of an inspection failure in the original shared error field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InspectionPhase {
    Reap,
    Reclaim,
    #[serde(other)]
    Unknown,
}

/// One pass's outcome, reported to the host as the protocol `outcome`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatReclaimOutcome {
    /// Linked worktrees evaluated (the main checkout is never a candidate).
    pub worktrees_scanned: usize,
    pub worktrees_removed: usize,
    pub worktrees_failed: usize,
    /// The preserve wording of every worktree left in place, without a
    /// checkout name: what the host's reason buckets count. Which checkout
    /// each wording belongs to is [`Self::checkouts`].
    pub preserved: Vec<String>,
    /// One record per linked checkout evaluated and left in place (#17485):
    /// the checkout's seat-relative path with the preserve wording or the
    /// removal failure. Absent from a seat image that predates it (serde
    /// default), whose `preserved` wording names no checkout.
    #[serde(default)]
    pub checkouts: Vec<CheckoutNote>,
    /// Bytes freed on the seat volume. Reclaiming the separate /tmp tmpfs
    /// does not relieve disk pressure.
    pub bytes: u64,
    /// Step-scratch entries removed from the volume root, cache/ and work/.
    pub scratch_removed: usize,
    /// Step-scratch entries evaluated (shape-matched candidates).
    pub scratch_scanned: usize,
    /// Bytes freed by scratch removals alone.
    pub scratch_bytes: u64,
    /// Materialized additional-clone working trees evaluated (#16005).
    #[serde(default)]
    pub trees_scanned: usize,
    /// Idle additional-clone working trees evicted (#16005).
    #[serde(default)]
    pub trees_removed: usize,
    /// Eligible clone working-tree evictions that failed (#16005).
    #[serde(default)]
    pub trees_failed: usize,
    /// Bytes freed by clone working-tree evictions alone (#16005).
    #[serde(default)]
    pub tree_bytes: u64,
    /// Preserve wording for each additional clone whose working tree was kept
    /// (#16005).
    #[serde(default)]
    pub trees_preserved: Vec<String>,
    /// Tree-evicted additional clones evaluated for whole removal (#16145).
    #[serde(default)]
    pub clones_scanned: usize,
    /// Idle tree-evicted additional clones removed whole, `.git` included
    /// (#16145).
    #[serde(default)]
    pub clones_removed: usize,
    /// Eligible whole-clone removals that failed (#16145).
    #[serde(default)]
    pub clones_failed: usize,
    /// Bytes freed by whole-clone removals alone (#16145).
    #[serde(default)]
    pub clone_bytes: u64,
    /// Preserve wording for each tree-evicted clone kept whole (#16145).
    #[serde(default)]
    pub clones_preserved: Vec<String>,
    /// Content-verified cargo build trees evaluated inside the worktrees the
    /// pass enumerated (#17445).
    #[serde(default)]
    pub build_trees_scanned: usize,
    /// Idle cargo build trees whose generated folders were removed; the
    /// worktree and the rest of the tree stay (#17445).
    #[serde(default)]
    pub build_trees_removed: usize,
    /// Bytes freed by build-tree removals alone (#17445).
    #[serde(default)]
    pub build_tree_bytes: u64,
    /// `pytest-of-<user>` trees evaluated (#17445).
    #[serde(default)]
    pub pytest_scanned: usize,
    /// Idle `pytest-of-<user>` trees removed (#17445).
    #[serde(default)]
    pub pytest_removed: usize,
    /// Seat-volume bytes freed by `pytest-of-<user>` tree removals (#17445).
    #[serde(default)]
    pub pytest_bytes: u64,
    /// Bytes freed by pytest cleanup on the container's separate /tmp tmpfs.
    #[serde(default)]
    pub tmp_pytest_bytes: u64,
    /// One record per successful removal, worktrees, scratch, trees and
    /// clones alike (#14889, #16005, #16145). Absent from a counts-only seat
    /// image (serde default), which still yields the summaries and counts
    /// above.
    #[serde(default)]
    pub removed: Vec<RemovedItem>,
    /// An error that stopped inspection (#14889), naming the checkout or
    /// clone relative to the seat volume. New workers use this field for
    /// the checkout inventory and worktree inspection; older workers used it for either phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_error: Option<String>,
    /// The explicit phase of `inspection_error`, absent from older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_error_phase: Option<InspectionPhase>,
    /// A failure during clone inspection, after worktree decisions are complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_inspection_error: Option<CloneInspectionError>,
    /// The verb stopped at the budget an admission's maintenance turn handed
    /// it ([`BUDGET_ENV`], #17486) before it had evaluated every candidate.
    /// The counts above are what it freed until then; whatever it had not
    /// reached is untouched and waits for the next turn or the periodic
    /// pass. Never set by the periodic pass, which has no budget.
    #[serde(default)]
    pub budget_exhausted: bool,
}

impl SeatReclaimOutcome {
    /// Infer the phase of the shared error field on older seat images. The
    /// clone counters can only advance after the worktree pass completes.
    /// In the worktree pass, a scanned entry either gets a decision or
    /// stops inspection. A listing/discovery failure can occur before either
    /// phase increments a counter, leaving the phase unknown.
    fn inspection_phase(&self) -> Option<InspectionPhase> {
        let error = self.inspection_error.as_ref()?;
        if let Some(phase) = self.inspection_error_phase {
            return Some(phase);
        }
        if self.trees_scanned > 0
            || self.clones_scanned > 0
            || (error.starts_with("clone ") && error.ends_with(" is missing .git directory"))
        {
            return Some(InspectionPhase::Reclaim);
        }
        let decided = self
            .worktrees_removed
            .saturating_add(self.worktrees_failed)
            .saturating_add(self.preserved.len());
        if self.worktrees_scanned > decided {
            return Some(InspectionPhase::Reap);
        }
        Some(InspectionPhase::Unknown)
    }

    /// Whether worktree inspection stopped, or an older report leaves its
    /// completion uncertain. A known clone-phase error leaves the reap complete.
    #[must_use]
    pub fn inspection_incomplete(&self) -> bool {
        matches!(self.inspection_phase(), Some(InspectionPhase::Reap | InspectionPhase::Unknown))
    }

    fn clone_inspection_incomplete(&self) -> bool {
        self.clone_inspection_error.is_some()
            || matches!(
                self.inspection_phase(),
                Some(InspectionPhase::Reclaim | InspectionPhase::Unknown)
            )
    }

    /// Each linked checkout left in place as one `path: reason` entry
    /// (#17485). The identified records when the seat image emits them; the
    /// bare preserve wording — which names no checkout — from an image that
    /// predates them.
    #[must_use]
    pub fn kept_checkouts(&self) -> Vec<String> {
        if self.checkouts.is_empty() {
            return self.preserved.clone();
        }
        self.checkouts
            .iter()
            .map(|note| format!("{}: {} ({})", note.path, note.reason, note.disposition))
            .collect()
    }
}

/// The PR-state lookup a checkout on a branch consults, injected so tests
/// never contact a forge: `(clone, repository, branch, tip) -> state`.
pub type PrLookup<'a> = dyn Fn(&Path, &str, &str, &str) -> PrAtHead + 'a;

/// The PR-state lookup a Loom-managed detached checkout consults
/// (#17485): `(clone, repository, pr, tip) -> state`, the PR read by the
/// number its marker names.
pub type PrNumberLookup<'a> = dyn Fn(&Path, &str, u64, &str) -> PrAtHead + 'a;

/// The container's temp dir: with the volume's `cache/` and `work/`, the
/// third place pytest's `pytest-of-<user>/` scratch root ends up (#17445).
/// Scanned for that name alone, so the long-lived `tmux-<uid>` socket dir
/// beside it is never a candidate.
const TMP_ROOT: &str = "/tmp";

/// One in-volume pass. `root` is the seat volume root (`/workspace`).
pub(super) fn seat_reclaim(
    root: &Path,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    pr_by_number: &PrNumberLookup<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<SeatReclaimOutcome> {
    reclaim(
        root,
        Path::new(TMP_ROOT),
        args,
        pr_at_head,
        pr_by_number,
        now,
        &Budget::from_env(),
    )
}

/// [`seat_reclaim`] with the environment edges the verb depends on named: the
/// temp dir pytest's scratch root may sit under and the [`Budget`]: none for
/// the periodic pass, the share of its window a job admission's turn hands
/// down.
#[allow(clippy::too_many_arguments)]
fn reclaim(
    root: &Path,
    tmp: &Path,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    pr_by_number: &PrNumberLookup<'_>,
    now: DateTime<Utc>,
    budget: &Budget,
) -> anyhow::Result<SeatReclaimOutcome> {
    if args.account.is_empty() {
        anyhow::bail!("seat reclaim requires the account identity");
    }
    anyhow::ensure!(real_dir(root), "seat volume root must be a real directory");
    let root = root.canonicalize()?;
    let mut outcome = SeatReclaimOutcome::default();
    // A scratch directory can contain a checkout even if its own name and
    // contents at the top level look disposable.
    let inventory = match volume_inventory(&root, &args.account) {
        Ok(inventory) => inventory,
        Err(error) => {
            outcome.inspection_error = Some(error);
            outcome.inspection_error_phase = Some(InspectionPhase::Reap);
            return Ok(outcome);
        }
    };
    let protected = inventory.scratch_protected_paths();
    reclaim_scratch(&root, &protected, args.max_age_secs, now, budget, &mut outcome);
    reap_pytest_trees(&root, tmp, &protected, args.max_age_secs, now, budget, &mut outcome);
    match reap_merged_worktrees(
        &root,
        &inventory,
        args,
        pr_at_head,
        pr_by_number,
        now,
        budget,
        &mut outcome,
    ) {
        // Stopped at the budget: the surviving paths are incomplete, so no
        // clone may be evicted on them.
        Ok(None) => {}
        Ok(Some(surviving_paths)) => {
            evict_idle_trees(
                &root,
                &inventory.clones,
                &surviving_paths,
                args,
                now,
                budget,
                &mut outcome,
            );
        }
        Err(error) => {
            outcome.inspection_error = Some(error);
            outcome.inspection_error_phase = Some(InspectionPhase::Reap);
        }
    }
    Ok(outcome)
}

// ============================================================================
// The verb's budget (an admission's maintenance turn)
// ============================================================================

/// The environment variable a job admission's maintenance turn hands the
/// verb its share of the window in (#17486): milliseconds the verb may keep
/// **starting** removals. Once spent it finishes the removal in progress,
/// reports everything it freed with [`SeatReclaimOutcome::budget_exhausted`],
/// and exits — so the turn ends inside its window instead of being cut off
/// by the host. The periodic pass never sets it, and a session image that
/// predates it ignores it.
pub(super) const BUDGET_ENV: &str = "LOOM_SEAT_RECLAIM_BUDGET_MS";

/// How much longer the verb may keep starting removals (#17486). `None`
/// when no budget was handed down: the periodic pass runs to completion.
#[derive(Clone, Copy)]
struct Budget(Option<Instant>);

impl Budget {
    /// The budget [`BUDGET_ENV`] names.
    fn from_env() -> Self {
        Self::parse(std::env::var(BUDGET_ENV).ok().as_deref())
    }

    /// The budget an env value names: `None` when it is absent, unreadable
    /// or out of range, so a malformed value never bounds the periodic pass.
    fn parse(value: Option<&str>) -> Self {
        Self(
            value
                .and_then(|value| value.trim().parse::<u64>().ok())
                .and_then(|millis| millis.checked_mul(1_000_000))
                .map(Duration::from_nanos)
                .and_then(|budget| Instant::now().checked_add(budget)),
        )
    }

    /// Whether the verb must stop starting removals: no budget was handed
    /// down, or the one that was is spent.
    fn exhausted(&self) -> bool {
        self.0.is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// [`Self::exhausted`], recorded in the report when it is.
    fn stops(&self, outcome: &mut SeatReclaimOutcome) -> bool {
        let exhausted = self.exhausted();
        outcome.budget_exhausted |= exhausted;
        exhausted
    }
}

// ============================================================================
// Scratch selection (pure gates + the sweep)
// ============================================================================

/// Whether `name` matches the per-step scratch shape `<role>-<n>` with an
/// optional `.`/`-` remainder: `sta-6421.tar.gz`, `judge-9661`,
/// `builder-6940.x`, `squad-6940-dir`, `loom-7456-check.log`. Reserved roots
/// (`repo`, `work`, `cache`, `identity.json`, dot-entries) match no prefix of
/// this shape. Pure.
#[must_use]
pub fn is_step_scratch_name(name: &str) -> bool {
    step_scratch_suffix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.') || rest.starts_with('-'))
}

/// Remainder after a step's role and decimal issue number.
fn step_scratch_suffix(name: &str) -> Option<&str> {
    let (role, rest) = name.split_once('-')?;
    if role.is_empty() || !role.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return None;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0).then(|| &rest[digits..])
}

/// Whether `name` is a top-level step dir ending in `-tmp`:
/// `doctor-6422-tmp`, `curator-repro-tmp`. Pure.
#[must_use]
pub fn is_tmp_step_name(name: &str) -> bool {
    name.len() > 4 && name.ends_with("-tmp")
}

/// The env entry a private-clone exec carries whose value is the step's
/// scratch directory on the seat volume ([`step_scratch_dir`]): the host names
/// it, the session-exec worker creates it, points the step's `TMPDIR` at it
/// and removes it when the invocation ends (#17174).
pub const STEP_SCRATCH_ENV: &str = "LOOM_PRIVATE_SCRATCH";

/// The per-step scratch directory one job runs with:
/// [`super::CACHE`]/`<role>-<issue>.<id>`, a name [`is_step_scratch_name`]
/// accepts, so a directory a killed worker leaves behind is an ordinary
/// scratch entry to [`reclaim_scratch`] and its age floor. `role` is the job's
/// `LOOM_ROLE` with every character that is not a plain identifier rewritten,
/// else `step`; `issue` is the job's, `0` without one. Pure.
#[must_use]
pub fn step_scratch_dir(role: Option<&str>, issue: Option<u64>, id: &str) -> String {
    let role: String = role
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let role = if role.is_empty() { "step" } else { &role };
    let id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    let id = if id.is_empty() { "0" } else { &id };
    format!("{}/{role}-{}.{id}", super::CACHE, issue.unwrap_or(0))
}

/// Whether `path` is a directory [`step_scratch_dir`] could have named under
/// `root`: exactly one component below it, of the step-scratch shape. The
/// worker acts on the entry only in this shape, so a value naming anything
/// else — a clone, a cache, a path off the volume — is ignored. Pure.
#[must_use]
pub fn is_step_scratch_dir(root: &str, path: &str) -> bool {
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|name| !name.contains('/') && is_step_scratch_name(name))
}

/// The item's path relative to the volume root (#14889): the record names
/// the item without a host path, and `cache/judge-42` stays distinct from a
/// top-level `judge-42`.
fn relative(root: &Path, path: &Path) -> String {
    let path = path.strip_prefix(root).unwrap_or(path);
    // JSON paths are strings. Preserve the byte escapes of a non-UTF-8 name
    // so distinct files don't collapse to the same replacement character.
    path.to_str()
        .map_or_else(|| format!("{path:?}"), str::to_owned)
}

/// A scan may start only at a real directory. The volume root is canonical
/// and each intermediate component is checked before inspecting its children.
fn real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

/// Whether a scan of `dir`, which is `root` or directly below it, stays
/// outside every repository. The inventory knows the checkouts of the
/// volume's own clones; `root` or `dir` can also be the checkout of a
/// repository kept elsewhere, whose files may look like scratch.
fn scannable(root: &Path, dir: &Path) -> bool {
    real_dir(dir) && git_metadata_absent(root) && git_metadata_absent(dir)
}

fn overlaps_checkout(path: &Path, protected: &[PathBuf]) -> bool {
    protected
        .iter()
        .any(|checkout| path.starts_with(checkout) || checkout.starts_with(path))
}

/// Recognize legacy `mktemp` scratch in the shared `work/` namespace.
/// Observed step directories use six or eight alphanumeric bytes. The
/// suffix must include a letter to distinguish it from a version number.
fn is_work_step_name(name: &str) -> bool {
    let Some((role, rest)) = name.split_once('-') else {
        return false;
    };
    let Some((issue, suffix)) = rest.split_once('.') else {
        return false;
    };
    (role == "step" || StepRole::ALL.iter().any(|step| step.role_name() == role))
        && !issue.is_empty()
        && issue.bytes().all(|b| b.is_ascii_digit())
        && matches!(suffix.len(), 6 | 8)
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        && suffix.bytes().any(|b| b.is_ascii_alphabetic())
}

fn reclaim_scratch(
    root: &Path,
    protected: &[PathBuf],
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    let work = root.join("work");
    let cache = root.join("cache");
    for dir in [root, &cache, &work] {
        if !scannable(root, dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget.stops(outcome) {
                return;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(ty) = entry.file_type() else { continue };
            let matches = if dir == work {
                ty.is_dir() && is_work_step_name(&name)
            } else {
                (ty.is_dir() || ty.is_file())
                    && (is_step_scratch_name(&name) || (dir == root && is_tmp_step_name(&name)))
            };
            if !matches {
                continue;
            }
            let path = entry.path();
            if overlaps_checkout(&path, protected) || (ty.is_dir() && !git_metadata_absent(&path)) {
                continue;
            }
            outcome.scratch_scanned += 1;
            reclaim_idle_entry(root, &path, ScratchKind::Step, max_age_secs, now, budget, outcome);
        }
    }
}

// ============================================================================
// Reproducible build and test caches (#17445)
// ============================================================================

/// Prefix of pytest's per-user scratch root, `pytest-of-<user>/`, under
/// which its numbered `pytest-<N>/` runs keep fixture repositories.
const PYTEST_ROOT_PREFIX: &str = "pytest-of-";

/// Deepest below a scan root a `pytest-of-<user>` tree is looked for:
/// `cache/<step>/tmp.xxxx/pytest-of-loom` is depth 3.
const PYTEST_DISCOVERY_MAX_DEPTH: usize = 3;

/// Directory entries pytest discovery visits before giving up (an unfound
/// tree is simply kept, the safe direction).
const PYTEST_DISCOVERY_MAX_ENTRIES: usize = 50_000;

/// Never descended into: Git metadata, the fixed-name dependency trees, and
/// the volume's own bookkeeping and agent-state directories under `work/`.
const PYTEST_DISCOVERY_SKIP: &[&str] = &[
    ".git",
    ".loom",
    ".identity",
    ".claude",
    "node_modules",
    ".venv",
];

fn is_pytest_run_name(name: &str) -> bool {
    name.strip_prefix("pytest-")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// A pytest root contains numbered run directories. Pytest also maintains
/// a current symlink and may leave a UUID-named directory during cleanup.
/// Any other top-level content makes the root ambiguous.
fn has_pytest_layout(root: &Path, budget: &Budget) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let mut has_run = false;
    for entry in entries {
        if budget.exhausted() {
            return false;
        }
        let Ok(entry) = entry else { return false };
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_dir() && is_pytest_run_name(&name) {
            has_run = true;
        } else if file_type.is_dir()
            && name.strip_prefix("garbage-").is_some_and(|id| {
                id.len() == 36
                    && uuid::Uuid::parse_str(id).is_ok_and(|id| id.get_version_num() == 4)
            })
        {
            continue;
        } else if name == "pytest-current" && file_type.is_symlink() {
            let Ok(target) = entry.path().read_link() else {
                return false;
            };
            if !target
                .parent()
                .is_some_and(|parent| parent == root || parent.as_os_str().is_empty())
                || !target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_pytest_run_name)
            {
                return false;
            }
        } else {
            return false;
        }
    }
    has_run
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScratchKind {
    Step,
    BuildTree,
    Pytest,
}

/// File bytes released by unlinking this tree. Count a multiply-linked
/// inode once, and only if every link to it is inside the removal. Never
/// follow symlinks. A failed inspection or eligibility check keeps the tree.
fn removal_bytes(path: &Path, eligible: impl Fn(&Path, &std::fs::Metadata) -> bool) -> Option<u64> {
    let mut pending = vec![path.to_path_buf()];
    let mut links = HashMap::new();
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().ok()?;
        if !eligible(&path, &meta) {
            return None;
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(path).ok()? {
                pending.push(entry.ok()?.path());
            }
        } else if meta.nlink() == 1 {
            bytes = bytes.saturating_add(meta.len());
        } else {
            let seen = links.entry((meta.dev(), meta.ino())).or_insert(0u64);
            *seen += 1;
            if *seen == meta.nlink() {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    Some(bytes)
}

/// Step and build trees cannot contain another checkout. Pytest's own
/// single-checkout fixture repositories can go with a run, while gitfiles,
/// shared administration directories, bare owners and the history of a
/// checkout elsewhere ([`owns_its_git_dir`]) stay.
fn scratch_git_safe(dir: &Path, kind: ScratchKind) -> bool {
    if kind != ScratchKind::Pytest {
        return git_metadata_absent(dir);
    }
    // The parent already verified that this is a real, standalone .git dir.
    if dir.file_name().is_some_and(|name| name == ".git") {
        return true;
    }
    let git = dir.join(".git");
    match git.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {
            ["commondir", "worktrees"].iter().all(|name| {
                matches!(
                    git.join(name).symlink_metadata(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound
                )
            }) && owns_its_git_dir(dir)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_metadata_absent(dir),
        _ => false,
    }
}

fn reclaim_idle_entry(
    root: &Path,
    path: &Path,
    kind: ScratchKind,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    if let Some(bytes) = remove_idle(path, kind, max_age_secs, now, budget) {
        record_removal(root, path, kind, bytes, outcome);
    } else {
        budget.stops(outcome);
    }
}

fn past_age_floor(meta: &std::fs::Metadata, max_age_secs: i64, now: DateTime<Utc>) -> bool {
    meta.modified().is_ok_and(|modified| {
        let age = (now - DateTime::<Utc>::from(modified)).num_seconds();
        crate::scratch_reclaim::is_reclaimable_age(age, max_age_secs)
    })
}

/// Remove `path` when everything in it is idle and safe to discard, and
/// return the bytes that freed. `None` when it stays, as it does when the
/// budget runs out before the removal starts.
fn remove_idle(
    path: &Path,
    kind: ScratchKind,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
) -> Option<u64> {
    let bytes = removal_bytes(path, |entry, meta| {
        !budget.exhausted()
            && past_age_floor(meta, max_age_secs, now)
            && (!meta.is_dir() || scratch_git_safe(entry, kind))
    })?;
    if budget.exhausted() {
        return None;
    }
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = result {
        log::debug!("seat_reclaim: could not remove {}: {error}", path.display());
        return None;
    }
    Some(bytes)
}

fn record_removal(
    root: &Path,
    path: &Path,
    kind: ScratchKind,
    bytes: u64,
    outcome: &mut SeatReclaimOutcome,
) {
    let on_volume = path.starts_with(root);
    if on_volume {
        outcome.bytes += bytes;
    }
    let name = match kind {
        ScratchKind::Step => {
            outcome.scratch_removed += 1;
            outcome.scratch_bytes += bytes;
            "scratch"
        }
        ScratchKind::BuildTree => {
            outcome.build_trees_removed += 1;
            outcome.build_tree_bytes += bytes;
            "build-tree"
        }
        ScratchKind::Pytest => {
            outcome.pytest_removed += 1;
            if on_volume {
                outcome.pytest_bytes += bytes;
            } else {
                outcome.tmp_pytest_bytes += bytes;
            }
            "pytest"
        }
    };
    outcome.removed.push(RemovedItem {
        kind: name.into(),
        path: relative(root, path),
        branch: None,
        tip: None,
        bytes: Some(bytes),
    });
}

/// Every real `pytest-of-<user>` directory under `cache/`, `work/` and
/// `tmp`, never below a recorded clone: a clone and its worktrees keep their
/// own. A found root is not descended into.
fn pytest_roots(root: &Path, tmp: &Path, protected: &[PathBuf], budget: &Budget) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> =
        [root.join("cache"), root.join("work"), tmp.to_path_buf()]
            .into_iter()
            .filter(|dir| dir == tmp && real_dir(dir) || dir != tmp && scannable(root, dir))
            .filter_map(|dir| dir.canonicalize().ok().map(|dir| (dir, 0)))
            .collect();
    let mut visited = 0usize;
    'walk: while let Some((dir, depth)) = stack.pop() {
        if protected.iter().any(|checkout| dir.starts_with(checkout)) || !git_metadata_absent(&dir)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > PYTEST_DISCOVERY_MAX_ENTRIES || budget.exhausted() {
                break 'walk;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() || PYTEST_DISCOVERY_SKIP.contains(&name.as_str()) {
                continue;
            }
            let path = entry.path();
            if name
                .strip_prefix(PYTEST_ROOT_PREFIX)
                .is_some_and(|user| !user.is_empty())
            {
                if !overlaps_checkout(&path, protected)
                    && git_metadata_absent(&path)
                    && has_pytest_layout(&path, budget)
                {
                    found.push(path);
                }
            } else if depth + 1 < PYTEST_DISCOVERY_MAX_DEPTH {
                stack.push((path, depth + 1));
            }
        }
    }
    found.sort();
    found
}

/// Reap the idle `pytest-of-<user>` trees under `cache/`, `work/` and `tmp`
/// (#17445): multi-GiB trees of fixture repositories, nested `.git`
/// directories included, that no step-scratch shape matches. One that is
/// fresh, clock-skewed or unreadable stays.
fn reap_pytest_trees(
    root: &Path,
    tmp: &Path,
    protected: &[PathBuf],
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    let roots = pytest_roots(root, tmp, protected, budget);
    if budget.stops(outcome) {
        return;
    }
    for path in roots {
        if budget.exhausted() {
            outcome.budget_exhausted = true;
            return;
        }
        outcome.pytest_scanned += 1;
        reclaim_idle_entry(root, &path, ScratchKind::Pytest, max_age_secs, now, budget, outcome);
    }
}

/// Free the idle cargo build trees inside one in-volume, unlocked worktree
/// (#17445). A worktree the pass preserves — detached, unmerged, open PR,
/// dirty — keeps its `target/` forever otherwise, and a multi-GiB one is
/// most of what filled a seat.
///
/// Only the folders cargo generates go ([`generated_dirs`]). Agents keep
/// handbacks, reviews and probes elsewhere in `target/`, and those stay with
/// the uplifted binaries. What a person puts inside a generated folder is
/// not looked for: every real build has archives and build-script output
/// there that no check can tell from user work, so a proof over the contents
/// kept nearly every tree on a fleet host (operator, 2026-12-22).
///
/// The root must be found by content ([`discover_own_build_roots`]), have no
/// files tracked in either the index or HEAD, and be idle by its newest
/// entry anywhere, not only in the folders that go. A folder holding Git
/// metadata stays, and so does one below a repository inside the root. A root
/// whose removal could make the checkout look clean stays whole
/// ([`checkout_stays_dirty_without`]).
fn reap_build_trees(
    root: &Path,
    worktree: &Path,
    max_age_secs: i64,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    let stop = || budget.exhausted();
    for rel in discover_own_build_roots(worktree, &stop) {
        if budget.stops(outcome) {
            return;
        }
        outcome.build_trees_scanned += 1;
        let path = worktree.join(&rel);
        if generated_dirs(&path, &stop).is_empty()
            || tracks_files_under(worktree, &rel) != Some(false)
            || removal_bytes(&path, |_, meta| {
                !budget.exhausted() && past_age_floor(meta, max_age_secs, now)
            })
            .is_none()
        {
            continue;
        }
        // Listed again after the walk above, which can take a while.
        let folders = generated_dirs(&path, &stop);
        if !checkout_stays_dirty_without(worktree, &rel, &folders) {
            continue;
        }
        let mut freed = None;
        for dir in folders {
            if budget.stops(outcome) {
                break;
            }
            if let Some(bytes) =
                remove_idle(&dir, ScratchKind::BuildTree, max_age_secs, now, budget)
            {
                freed = Some(freed.unwrap_or(0) + bytes);
            }
        }
        if let Some(bytes) = freed {
            record_removal(root, &path, ScratchKind::BuildTree, bytes, outcome);
        }
    }
    budget.stops(outcome);
}

/// Whether a checkout that is dirty now is still dirty once `folders` are gone
/// from its build root `rel`: Git reports no untracked file in them, or it
/// also reports one elsewhere in the root.
///
/// A checkout Git calls clean goes whole, ignored notes included, so freeing
/// the only files Git reports would hand it to the merged-worktree reap. This
/// has to hold for every later pass too, and needs no record to do so: the
/// pass removes nothing from a build root but its generated folders, so the
/// file elsewhere is still there. `false` when Git cannot say.
fn checkout_stays_dirty_without(worktree: &Path, rel: &str, folders: &[PathBuf]) -> bool {
    let goes = |file: &PathBuf| {
        let file = worktree.join(file);
        folders.iter().any(|folder| file.starts_with(folder))
    };
    untracked_files_under(worktree, rel)
        .is_some_and(|reported| reported.is_empty() || !reported.iter().all(goes))
}

// ============================================================================
// Worktree reap (merged-only, clean-only, in-volume)
// ============================================================================

struct VolumeClone {
    path: PathBuf,
    repository: String,
    identity_record: PathBuf,
    is_primary: bool,
    entries: Vec<repository::WorktreeEntry>,
}

struct VolumeInventory {
    clones: Vec<VolumeClone>,
    /// Bare repositories and their linked checkouts can contain local work.
    /// Neither they nor their containing directories are reclaim candidates.
    protected_paths: BTreeSet<PathBuf>,
}

impl VolumeInventory {
    fn scratch_protected_paths(&self) -> Vec<PathBuf> {
        let mut paths = self.protected_paths.clone();
        for entry in self.clones.iter().flat_map(|clone| &clone.entries) {
            paths.insert(entry.path.clone());
            if let Ok(canonical) = entry.path.canonicalize() {
                paths.insert(canonical);
            }
        }
        paths.into_iter().collect()
    }
}

/// Every clone of the volume with its recorded repository: the legacy primary
/// (`repo`, identity at the volume root) and each `work/<slug>` carrying a
/// `work/.identity/<slug>.json` record. Inspect Git metadata regardless of the
/// directory name: an unrecorded clone can own a checkout inside a recorded
/// one. A gitfile is allowed only for a verified registration of a known
/// clone. An incomplete inventory prevents every worktree removal.
fn volume_inventory(root: &Path, account: &str) -> Result<VolumeInventory, String> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let mut candidates = vec![(root.join("repo"), Some(root.join("identity.json")), true)];
    let work = root.join("work");
    match work.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == NotFound => {}
        Ok(_) => return Err(stopped_at("work", "not a real directory")),
        Err(error) => return Err(stopped_at("work", error)),
    }
    match work.join(".identity").symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == NotFound => {}
        Ok(_) => return Err(stopped_at("work/.identity", "not a real directory")),
        Err(error) => return Err(stopped_at("work/.identity", error)),
    }
    match std::fs::read_dir(&work) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| stopped_at("work", error))?;
                let name = entry.file_name();
                let identity_record = name
                    .to_str()
                    .filter(|name| super::safe_segment(name) && !name.contains(".."))
                    .map(|name| work.join(".identity").join(format!("{name}.json")));
                candidates.push((entry.path(), identity_record, false));
            }
        }
        Err(error) if error.kind() == NotFound => {}
        Err(error) => return Err(stopped_at("work", error)),
    }

    let mut clones = Vec::new();
    let mut protected_paths = BTreeSet::new();
    let mut deferred: Vec<(PathBuf, String)> = Vec::new();
    for (path, identity_record, is_primary) in candidates {
        let rel = relative(root, &path);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == NotFound => continue,
            Err(error) => return Err(stopped_at(&rel, error)),
        };
        let git_metadata = match path.join(".git").symlink_metadata() {
            Ok(metadata) => Some(metadata),
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => None,
            Err(error) => return Err(stopped_at(&rel, error)),
        };
        if git_metadata.is_none() && (metadata.is_dir() || metadata.is_symlink()) {
            protect_bare_repository(&path, &mut protected_paths)
                .map_err(|error| stopped_at(&rel, error))?;
        }
        if !is_primary
            && git_metadata
                .as_ref()
                .is_some_and(std::fs::Metadata::is_file)
        {
            // The checkout's name is irrelevant. Verify its registration once
            // every recorded clone is known, before using any clone name rule.
            deferred.push((path, rel));
            continue;
        }
        let Some(identity_record) = identity_record else {
            if git_metadata.is_some() && !unregistered_residue(&path) {
                return Err(stopped_at(&rel, "clone directory name is not a safe segment"));
            }
            continue;
        };
        let Some(repository) = repository::recorded_identity(&identity_record, account)
            .map_err(|error| stopped_at(&rel, error))?
        else {
            if git_metadata.is_none() {
                continue;
            }
            return Err(stopped_at(&rel, "clone identity record missing"));
        };
        // Preparation requires a real clone and private Git directory. Do
        // not inventory another repository through a symlink or a gitfile.
        if !metadata.is_dir()
            || path.canonicalize().ok().as_deref() != Some(&path)
            || !git_metadata.is_some_and(|metadata| metadata.is_dir())
        {
            return Err(stopped_at(&rel, "missing or invalid private Git directory"));
        }
        clones.push(VolumeClone {
            path,
            repository,
            identity_record,
            is_primary,
            entries: Vec::new(),
        });
    }
    let mut owned = Vec::new();
    for (path, rel) in deferred {
        let owner = gitfile_owner(&path, &clones)
            .ok_or_else(|| stopped_at(&rel, "checkout ownership cannot be verified"))?;
        owned.push((path, rel, owner.path.clone()));
    }
    // Read every known clone's registrations once. In addition to the
    // reciprocal gitfiles, Git itself must list each deferred checkout.
    for clone in &mut clones {
        clone.entries = repository::worktree_entries(&clone.path)
            .map_err(|error| stopped_at(&relative(root, &clone.path), error))?;
        if !clone
            .entries
            .first()
            .is_some_and(|entry| entry.path.canonicalize().ok().as_deref() == Some(&clone.path))
        {
            return Err(stopped_at(
                &relative(root, &clone.path),
                "Git did not list its primary checkout",
            ));
        }
        for entry in clone.entries.iter().skip(1) {
            match entry.path.canonicalize() {
                Ok(canonical) => {
                    if canonical.starts_with(root)
                        && (canonical != entry.path
                            || gitfile_owner(&canonical, std::slice::from_ref(clone)).is_none())
                    {
                        return Err(stopped_at(
                            &relative(root, &canonical),
                            "worktree registration mismatch",
                        ));
                    }
                }
                Err(error) if error.kind() == NotFound && !entry.locked => {}
                Err(error) if error.kind() == NotFound => {
                    // A moved checkout can still resolve through its gitfile
                    // while Git lists only the old path.
                    return Err(stopped_at(
                        &relative(root, &entry.path),
                        "locked worktree path missing",
                    ));
                }
                Err(error) => return Err(stopped_at(&relative(root, &entry.path), error)),
            }
        }
    }
    for (path, rel, owner) in owned {
        if !clones.iter().any(|clone| {
            clone.path == owner
                && clone
                    .entries
                    .iter()
                    .any(|entry| entry.path.canonicalize().ok().as_deref() == Some(path.as_path()))
        }) {
            return Err(stopped_at(&rel, "checkout missing from its owner's Git registrations"));
        }
    }
    Ok(VolumeInventory {
        clones,
        protected_paths,
    })
}

/// A bare owner has Git's administrative files directly under its root.
/// Ask Git for its registrations even when the path has no clone identity.
/// The inventory only uses these paths to protect data from recursive removal.
fn protect_bare_repository(path: &Path, protected: &mut BTreeSet<PathBuf>) -> anyhow::Result<()> {
    let head = path.join("HEAD").try_exists()?;
    let objects = path.join("objects").try_exists()?;
    // A damaged owner can still hold registrations. Let a failed Git
    // listing stop the inventory rather than ignoring a missing HEAD.
    if !(head && objects || (head || objects) && path.join("worktrees").try_exists()?) {
        return Ok(());
    }
    anyhow::ensure!(path.canonicalize()? == path, "bare Git directory is a symlink");
    let entries = repository::bare_worktree_entries(path)?;
    anyhow::ensure!(
        entries.first().is_some_and(|entry| entry.path == path),
        "Git did not list the bare repository"
    );
    for entry in entries {
        protected.insert(entry.path.clone());
        match entry.path.canonicalize() {
            Ok(canonical) => {
                protected.insert(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !entry.locked => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Preparation and interrupted removal use reserved, non-ready paths. They
/// may be skipped only if their real Git directory holds no registrations.
fn unregistered_residue(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(slug) = name
        .strip_prefix(".cloning-")
        .or_else(|| name.strip_prefix(repository::REMOVING_PREFIX))
    else {
        return false;
    };
    if !super::safe_segment(slug)
        || slug.contains("..")
        || path.canonicalize().ok().as_deref() != Some(path)
        || !path
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
    {
        return false;
    }
    let registrations = path.join(".git/worktrees");
    match registrations.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Ok(metadata) if metadata.is_dir() => {
            std::fs::read_dir(registrations).is_ok_and(|mut entries| entries.next().is_none())
        }
        _ => false,
    }
}

/// Resolve the checkout's reciprocal Git registration. Check that the
/// registration belongs to a known clone before opening its back-pointer.
/// Both gitfiles are bounded regular files, even for an invalid checkout.
fn gitfile_owner<'a>(checkout: &Path, clones: &'a [VolumeClone]) -> Option<&'a VolumeClone> {
    if checkout.canonicalize().ok().as_deref() != Some(checkout) {
        return None;
    }
    let checkout_git = checkout.join(".git");
    let text = read_small_regular(&checkout_git, 65536)?;
    let gitdir = checkout
        .join(
            text.strip_prefix("gitdir: ")?
                .trim_end_matches(['\r', '\n']),
        )
        .canonicalize()
        .ok()?;
    let owner = clones
        .iter()
        .find(|clone| gitdir.parent() == Some(clone.path.join(".git/worktrees").as_path()))?;
    let back = read_small_regular(&gitdir.join("gitdir"), 65536)?;
    let registered_gitfile = gitdir
        .join(back.trim_end_matches(['\r', '\n']))
        .canonicalize()
        .ok()?;
    (registered_gitfile == checkout_git).then_some(owner)
}

/// Inventory the whole seat before removing any worktree. Git can remove a
/// clean parent with a linked checkout in an ignored directory, even if the
/// child is locked or registered to a different clone. A failed listing
/// therefore stops the pass before any worktree removal can take place.
/// Return the protected paths of all registrations that survived, so clone
/// eviction cannot undo a worktree's preservation; `None` when the budget
/// ran out first and that set is incomplete.
#[allow(clippy::too_many_arguments)]
fn reap_merged_worktrees(
    root: &Path,
    inventory: &VolumeInventory,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    pr_by_number: &PrNumberLookup<'_>,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) -> Result<Option<BTreeSet<PathBuf>>, String> {
    let mut checkouts_by_clone = Vec::new();
    let mut checkout_ancestors: BTreeSet<PathBuf> = inventory
        .protected_paths
        .iter()
        .flat_map(|path| path.ancestors().map(Path::to_path_buf))
        .collect();
    let mut surviving_paths = checkout_ancestors.clone();
    for clone in &inventory.clones {
        let checkouts: Vec<_> = clone
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let canonical = entry.path.canonicalize().ok();
                let path = canonical.as_deref().unwrap_or(&entry.path);
                let checkout = RegisteredCheckout {
                    id: checkout_id(root, &clone.path, path, index),
                    entry,
                    canonical,
                };
                checkout.add_ancestors(&mut checkout_ancestors);
                checkout
            })
            .collect();
        checkouts_by_clone.push((clone, checkouts));
    }
    for (recorded, checkouts) in checkouts_by_clone {
        let clone = CloneUnderInspection {
            root,
            path: &recorded.path,
            repository: &recorded.repository,
            checkout_ancestors: &checkout_ancestors,
        };
        for checkout in checkouts {
            if budget.exhausted() {
                // The checkouts not yet evaluated have not joined
                // `surviving_paths`, so it is incomplete: hand back none,
                // and no clone an unevaluated checkout may own is evicted.
                outcome.budget_exhausted = true;
                return Ok(None);
            }
            let removed = inspect_entry(
                &clone,
                &checkout,
                args,
                pr_at_head,
                pr_by_number,
                now,
                budget,
                outcome,
            )
            .map_err(|error| stopped_at(&checkout.id, error))?;
            if outcome.budget_exhausted {
                // Stopped inside this checkout, or the turn is over anyway.
                return Ok(None);
            }
            if !removed {
                checkout.add_ancestors(&mut surviving_paths);
                if checkout.entry.path != recorded.path {
                    surviving_paths.insert(checkout.entry.path.clone());
                }
                if let Some(canonical) = &checkout.canonical {
                    if canonical != &recorded.path {
                        surviving_paths.insert(canonical.clone());
                    }
                }
            }
        }
    }
    Ok(Some(surviving_paths))
}

fn stopped_at(id: &str, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", id.escape_debug())
}

/// The owning clone and listing position distinguish outside checkouts with
/// the same basename without disclosing their parent directories.
fn checkout_id(root: &Path, clone: &Path, path: &Path, index: usize) -> String {
    if path.starts_with(root) {
        relative(root, path)
    } else {
        let name = path.file_name().unwrap_or_default();
        format!("{}/<external-{}>/{}", relative(root, clone), index + 1, name.to_string_lossy())
    }
}

const MANAGED_MARKER: &str = ".loom-managed";
const MARKER_READ_LIMIT: u64 = 4096;
const INDEX_FLAGS_REASON: &str = "Git index flags can hide tracked changes";

/// Follow the bounded control-record read in `export`: a symlink or FIFO
/// must not turn a read into a read of another resource.
fn read_small_regular(path: &Path, limit: u64) -> Option<String> {
    String::from_utf8(crate::fs_util::read_regular_bounded(path, limit)?).ok()
}

/// Read only the local regular-file sentinel written by `pr-worktree.sh`.
fn read_managed_pr(path: &Path) -> Option<u64> {
    let text = read_small_regular(&path.join(MANAGED_MARKER), MARKER_READ_LIMIT)?;
    let number = text
        .strip_prefix(
            "# Loom-managed worktree marker\n# Created by .loom/scripts/pr-worktree.sh\n# PR: ",
        )?
        .strip_suffix(
            "\n# Removing this file makes Loom treat the worktree as user-owned and refuse\n\
             # to clean it up automatically.\n",
        )?;
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok().filter(|&pr| pr > 0)
}

/// Record a checkout the pass evaluated and kept: the bare wording the
/// host's reason buckets count, and beside it the checkout it belongs to.
fn preserve(outcome: &mut SeatReclaimOutcome, id: &str, reason: &str) {
    outcome.preserved.push(reason.to_owned());
    outcome.checkouts.push(CheckoutNote {
        path: id.to_owned(),
        disposition: PRESERVED.into(),
        reason: reason.to_owned(),
    });
}

/// One enumerated clone under inspection: the volume root it belongs to
/// (for the containment gate and relative record paths), the clone's path
/// and its recorded repository.
struct CloneUnderInspection<'a> {
    root: &'a Path,
    path: &'a Path,
    repository: &'a str,
    checkout_ancestors: &'a BTreeSet<PathBuf>,
}

struct RegisteredCheckout<'a> {
    entry: &'a repository::WorktreeEntry,
    canonical: Option<PathBuf>,
    id: String,
}

impl RegisteredCheckout<'_> {
    fn add_ancestors(&self, ancestors: &mut BTreeSet<PathBuf>) {
        // Keep the registered name even if the checkout cannot be resolved,
        // and account for aliases too.
        ancestors.extend(self.entry.path.ancestors().skip(1).map(Path::to_path_buf));
        if let Some(canonical) = &self.canonical {
            ancestors.extend(canonical.ancestors().skip(1).map(Path::to_path_buf));
        }
    }
}

/// One worktree's gates and, when every gate passes, its removal. Preserve
/// decisions land in `outcome.preserved`, each with the checkout it belongs
/// to in `outcome.checkouts`; a removal the pass decided on and Git refused
/// is recorded there with its failure; an `Err` is a Git inspection failure,
/// which stops the whole pass. Return `true` only when Git removed the
/// registration, so later clone eviction protects all surviving worktrees.
#[allow(clippy::too_many_arguments)]
fn inspect_entry(
    clone: &CloneUnderInspection<'_>,
    checkout: &RegisteredCheckout<'_>,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    pr_by_number: &PrNumberLookup<'_>,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<bool> {
    let (root, repo, path) = (clone.root, clone.path, &checkout.entry.path);
    let id = &checkout.id;
    outcome.worktrees_scanned += 1;
    let Some(canonical) = checkout.canonical.as_deref() else {
        preserve(outcome, id, "worktree state unreadable");
        return Ok(false);
    };
    if canonical == repo {
        // The main checkout is what the seat IS; never a candidate.
        outcome.worktrees_scanned -= 1;
        return Ok(false);
    }
    if checkout.entry.locked {
        preserve(outcome, id, "worktree locked (in use)");
        return Ok(false);
    }
    if !canonical.starts_with(root) {
        preserve(outcome, id, "worktree outside the private volume");
        return Ok(false);
    }
    // Keep a parent for this pass even if a child is later reaped.
    if clone.checkout_ancestors.contains(canonical) || clone.checkout_ancestors.contains(path) {
        preserve(outcome, id, "contains a registered worktree");
        return Ok(false);
    }
    // Before the merged gates, so a checkout they preserve is freed too. A
    // checkout they remove goes whole, as it did before this step existed.
    // Whether it is clean is read first: build output counts until it is gone.
    let status = repository::worktree_status(path);
    reap_build_trees(root, canonical, args.max_age_secs, now, budget, outcome);
    if budget.stops(outcome) {
        // Not evaluated: the caller hands back no surviving set.
        outcome.worktrees_scanned -= 1;
        return Ok(false);
    }
    let branch = repository::current_branch(path)?;
    if crate::primary_checkout_reaper::in_special_git_state(path) {
        preserve(outcome, id, "Git operation in progress");
        return Ok(false);
    }
    if repository::has_worktree_private_refs(path)? {
        preserve(outcome, id, "worktree-local refs present");
        return Ok(false);
    }
    match repository::origin_matches(repo, clone.repository) {
        Ok(true) => {}
        Ok(false) => {
            preserve(outcome, id, "clone origin differs from its recorded repository");
            return Ok(false);
        }
        Err(_) => {
            preserve(outcome, id, "clone origin unreadable");
            return Ok(false);
        }
    }
    // Root-level refs and reflogs of the worktree's own administration
    // directory (#17513): `git worktree remove` deletes that directory, and
    // a draft named only by `ORIG_HEAD`, a `SAVED_HEAD` or a reflog entry
    // goes with it. An entry the pass cannot read keeps the checkout.
    let admin_dir = match repository::linked_admin_dir(repo, canonical)? {
        Some(admin_dir) => admin_dir,
        None => {
            preserve(outcome, id, "worktree state unreadable");
            return Ok(false);
        }
    };
    let head = repository::head_commit(path)?;
    let mut origin = repository::LiveOrigin::new(repo, clone.repository, None);
    let kept =
        match repository::unpublished_root_work(path, &admin_dir, head.as_deref(), &mut origin)? {
            None => None,
            Some(repository::RootWork::Blocked(repository::AdminBlock::Operation(_))) => {
                Some("Git operation in progress".into())
            }
            Some(repository::RootWork::OriginUnreadable) => Some("clone origin unreadable".into()),
            Some(repository::RootWork::Blocked(repository::AdminBlock::Entry { name, reason })) => {
                Some(format!("worktree metadata unreadable ({name}: {reason})"))
            }
            Some(repository::RootWork::Reference(name)) => {
                Some(format!("unpublished work in worktree root ref {name}"))
            }
            Some(repository::RootWork::Reflog) => {
                Some("unpublished work in worktree reflog".into())
            }
        };
    if let Some(reason) = kept {
        preserve(outcome, id, &reason);
        return Ok(false);
    }

    enum PrTarget<'a> {
        Branch(&'a str),
        Number(u64),
    }
    let target = if let Some(branch) = branch.as_deref() {
        if repository::ahead_of_origin(path, "HEAD")? > 0 {
            preserve(outcome, id, "unpushed commits on HEAD");
            return Ok(false);
        }
        PrTarget::Branch(branch)
    } else {
        // The forge must confirm the exact detached tip. Only a local
        // sentinel outside the index can identify which PR to look up.
        let Some(pr) = read_managed_pr(canonical) else {
            preserve(outcome, id, "detached HEAD (unnamed work)");
            return Ok(false);
        };
        if !repository::git(path, &["ls-files", "--cached", "--", MANAGED_MARKER])?.is_empty() {
            preserve(outcome, id, "detached HEAD (unnamed work)");
            return Ok(false);
        }
        PrTarget::Number(pr)
    };
    if !status?.is_empty() {
        preserve(outcome, id, "uncommitted changes in worktree");
        return Ok(false);
    }
    if repository::index_hides_tracked_paths(path)? {
        preserve(outcome, id, INDEX_FLAGS_REASON);
        return Ok(false);
    }
    let tip = repository::git(path, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    let state = match target {
        PrTarget::Branch(branch) => pr_at_head(repo, clone.repository, branch, &tip),
        PrTarget::Number(pr) => pr_by_number(repo, clone.repository, pr, &tip),
    };
    match state {
        PrAtHead::Open => preserve(outcome, id, "PR still open"),
        PrAtHead::ClosedNoMerge => {
            preserve(outcome, id, "PR closed without merging (not merged)");
        }
        PrAtHead::NoPr => preserve(
            outcome,
            id,
            if matches!(target, PrTarget::Number(_)) {
                "no merged PR at this commit"
            } else {
                "no merged PR for the branch at this tip"
            },
        ),
        PrAtHead::Unknown => preserve(outcome, id, "PR status unknown"),
        PrAtHead::Merged(merged_at) => {
            let Ok(merged) = DateTime::parse_from_rfc3339(&merged_at) else {
                preserve(outcome, id, "PR status unknown (unparseable merge time)");
                return Ok(false);
            };
            let (past, _) = check_grace_period(merged.with_timezone(&Utc), args.grace_secs, now);
            if !past {
                preserve(outcome, id, "merged PR grace period not passed");
                return Ok(false);
            }
            let held = removal_bytes(canonical, |_, _| !budget.exhausted()).unwrap_or(0);
            if budget.stops(outcome) {
                outcome.worktrees_scanned -= 1;
                return Ok(false);
            }
            match repository::git(repo, &["worktree", "remove", "--", &path.to_string_lossy()]) {
                Ok(_) => {
                    outcome.worktrees_removed += 1;
                    outcome.bytes += held;
                    outcome.removed.push(RemovedItem {
                        kind: "worktree".into(),
                        path: id.clone(),
                        branch,
                        tip: Some(tip),
                        bytes: Some(held),
                    });
                    return Ok(true);
                }
                Err(error) => {
                    outcome.worktrees_failed += 1;
                    outcome.checkouts.push(CheckoutNote {
                        path: id.clone(),
                        disposition: REMOVAL_FAILED.into(),
                        reason: error.to_string(),
                    });
                }
            }
        }
    }
    Ok(false)
}

// ============================================================================
// Idle clone eviction: working tree (#16005), then the whole clone (#16145)
// ============================================================================

/// Evict the checked-out working trees of idle additional clones (`work/<slug>`)
/// while keeping `.git` intact (#16005), and remove whole the clones that stay
/// evicted past a second, longer window (#16145). Runs after
/// [`reap_merged_worktrees`] so a clone whose last merged worktree was reaped
/// in the same pass becomes eligible immediately.
///
/// The single primary clone (`repo`) is never a candidate for either:
/// `bundle::observe` and `worker_setup::setup` read
/// `/workspace/repo/.loom/scripts/provision-codex-hooks.sh` on every admission
/// across the seat without preparing `/workspace/repo`.
///
/// Each window is independent: a `clone_max_age_secs` of `0` turns the
/// working-tree eviction off, a `clone_remove_after_secs` of `0` the whole
/// clone removal, and with both off this half of the pass does nothing.
fn evict_idle_trees(
    root: &Path,
    clones: &[VolumeClone],
    surviving_paths: &BTreeSet<PathBuf>,
    args: &SeatReclaimArgs,
    now: DateTime<Utc>,
    budget: &Budget,
    outcome: &mut SeatReclaimOutcome,
) {
    let tree_window = args.clone_max_age_secs;
    let clone_window = args.clone_remove_after_secs;
    if (tree_window <= 0 && clone_window <= 0) || budget.exhausted() {
        outcome.budget_exhausted |= budget.exhausted();
        return;
    }
    // Off means off: the residue of a whole-clone removal is only ever
    // touched while the removal itself is enabled.
    if clone_window > 0 {
        // A removal whose last step failed left `work/.removing-<slug>`
        // behind (#16145); finish it first, so what this pass frees is
        // reported with everything else.
        let swept = repository::sweep_abandoned_removals(&root.join("work"), surviving_paths);
        if swept > 0 {
            log::debug!(
                "seat_reclaim: finished an earlier whole-clone removal under {}, freed {}",
                root.join("work").display(),
                crate::fs_util::human_size(swept)
            );
            outcome.clone_bytes += swept;
            outcome.bytes += swept;
        }
    }
    for clone in clones {
        if clone.is_primary {
            continue;
        }
        if budget.exhausted() {
            outcome.budget_exhausted = true;
            return;
        }
        let Ok(canonical) = clone.path.canonicalize() else {
            outcome.trees_scanned += 1;
            outcome
                .trees_preserved
                .push(format!("clone state unreadable ({})", relative(root, &clone.path)));
            continue;
        };
        if canonical != clone.path || !canonical.starts_with(root) {
            outcome.trees_scanned += 1;
            outcome
                .trees_preserved
                .push(format!("clone outside the private volume ({})", relative(root, &canonical)));
            continue;
        }
        let rel = relative(root, &canonical);
        if !canonical.join(".git").is_dir() {
            outcome.clone_inspection_error =
                Some(CloneInspectionError::new("clone-discovery", &rel, "missing .git directory"));
            break;
        }
        let entries = match repository::working_tree_entries(&canonical) {
            Ok(entries) => entries,
            Err(_) => {
                outcome.trees_scanned += 1;
                outcome
                    .trees_preserved
                    .push(format!("clone state unreadable ({})", relative(root, &canonical)));
                continue;
            }
        };
        // Tree-evicted by an earlier pass — the marker, not an empty
        // directory, is what says so, since a tool may have left an
        // untracked file or a `.loom/` directory behind since: a candidate
        // for whole removal once idle past the second window. With that
        // window off it falls through to the tree path, which only ever
        // evicts what the same gates let past.
        let remove_whole = clone_window > 0 && repository::is_tree_evicted(&canonical);
        let (window, preserved, phase) = if remove_whole {
            outcome.clones_scanned += 1;
            (clone_window, &mut outcome.clones_preserved, "clone-removal")
        } else if tree_window > 0 && !entries.is_empty() {
            outcome.trees_scanned += 1;
            (tree_window, &mut outcome.trees_preserved, "clone-tree-eviction")
        } else {
            continue;
        };
        if let Some(reason) = recently_used_reason(&clone.identity_record, &rel, window, now) {
            preserved.push(reason);
            continue;
        }
        match unclean_reason(root, clone, &rel, surviving_paths, remove_whole) {
            Ok(Some(reason)) => {
                preserved.push(reason);
                continue;
            }
            Err(error) => {
                outcome.clone_inspection_error =
                    Some(CloneInspectionError::new(phase, &rel, error));
                break;
            }
            Ok(None) => {}
        }
        if remove_whole {
            remove_clone(&canonical, &clone.identity_record, &rel, outcome);
        } else {
            evict_tree(&canonical, &entries, &rel, outcome);
        }
    }
}

/// The cleanliness gates a clone must pass before the pass removes any part
/// of it, its working tree (#16005) or the whole clone (#16145): no linked
/// worktree, no dirty files, no unpublished branch, no stranded detached
/// commit and no stash — a stash lives only in `.git`, so it would be lost
/// with the clone. A whole removal also reads the root-level refs and
/// reflogs of the clone's own `.git`, which go with its object store
/// (#17513); a tree eviction keeps both in place. `Ok(Some(reason))`
/// preserves the clone with that wording; `Err` is a Git inspection
/// failure, which stops the whole pass.
fn unclean_reason(
    root: &Path,
    clone: &VolumeClone,
    rel: &str,
    surviving_paths: &BTreeSet<PathBuf>,
    remove_whole: bool,
) -> anyhow::Result<Option<String>> {
    let canonical = &clone.path;
    // A checkout owned by another clone is invisible to this clone's Git
    // listing. Its registration must still protect the containing clone.
    if surviving_paths.contains(canonical)
        || repository::worktree_entries(canonical)?
            .iter()
            .any(|w| w.path.canonicalize().ok().as_deref() != Some(canonical.as_path()))
    {
        return Ok(Some(format!("linked worktree in use ({rel})")));
    }
    match repository::origin_matches(canonical, &clone.repository) {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Some(format!("clone origin differs from its recorded repository ({rel})")));
        }
        Err(_) => return Ok(Some(format!("clone origin unreadable ({rel})"))),
    }
    let work = repository::inspect_recoverable_work(root, canonical)?;
    if !work.dirty_worktrees.is_empty() {
        return Ok(Some(format!("uncommitted changes in clone ({rel})")));
    }
    if repository::index_hides_tracked_paths(canonical)? {
        return Ok(Some(format!("{INDEX_FLAGS_REASON} ({rel})")));
    }
    if let Some(first) = work.branches.first() {
        return Ok(Some(format!("unpushed commits on branch {} ({rel})", first.branch)));
    }
    if !work.detached.is_empty() {
        return Ok(Some(format!("unpushed commits on detached HEAD ({rel})")));
    }
    if repository::has_stash(canonical)? {
        return Ok(Some(format!("stash in clone ({rel})")));
    }
    if repository::has_worktree_private_refs(canonical)? {
        return Ok(Some(format!("worktree-local refs present ({rel})")));
    }
    if repository::has_unpublished_refs(canonical, remove_whole)? {
        return Ok(Some(format!("unpublished refs in clone ({rel})")));
    }
    if !remove_whole {
        return Ok(None);
    }
    // The root-level refs and reflogs of the clone's own `.git` go with its
    // object store (#17513), where a tree eviction keeps both: a draft a
    // reset, an amend or `update-ref` left behind would be unreadable after.
    let head = repository::head_commit(canonical)?;
    let mut origin = repository::LiveOrigin::new(canonical, &clone.repository, None);
    let kept = match repository::unpublished_root_work(
        canonical,
        &canonical.join(".git"),
        head.as_deref(),
        &mut origin,
    )? {
        None => None,
        Some(repository::RootWork::Blocked(repository::AdminBlock::Operation(_))) => {
            Some(format!("Git operation in progress ({rel})"))
        }
        Some(repository::RootWork::OriginUnreadable) => {
            Some(format!("clone origin unreadable ({rel})"))
        }
        Some(repository::RootWork::Blocked(repository::AdminBlock::Entry { name, reason })) => {
            Some(format!("clone metadata unreadable ({name}: {reason}) ({rel})"))
        }
        Some(repository::RootWork::Reference(name)) => {
            Some(format!("unpublished work in clone root ref {name} ({rel})"))
        }
        Some(repository::RootWork::Reflog) => {
            Some(format!("unpublished work in clone reflog ({rel})"))
        }
    };
    Ok(kept)
}

/// The idle gate both clone windows share: `None` when the clone's identity
/// record — rewritten by every preparation, so its mtime is the last time
/// the seat used this repository — is at least `window_secs` old; otherwise
/// the preserve wording, covering a record that cannot be read and a
/// clock-skewed future timestamp alike.
fn recently_used_reason(
    identity_record: &Path,
    rel: &str,
    window_secs: i64,
    now: DateTime<Utc>,
) -> Option<String> {
    let Ok(modified) = std::fs::metadata(identity_record).and_then(|m| m.modified()) else {
        return Some(format!("clone state unreadable ({rel})"));
    };
    let modified: DateTime<Utc> = modified.into();
    let age_secs = (now - modified).num_seconds();
    if !crate::scratch_reclaim::is_reclaimable_age(age_secs, window_secs) {
        return Some(format!("clone used recently, grace period not passed ({rel})"));
    }
    None
}

fn evict_tree(canonical: &Path, entries: &[PathBuf], rel: &str, outcome: &mut SeatReclaimOutcome) {
    match repository::evict_working_tree(canonical, entries) {
        Ok(bytes) => {
            outcome.trees_removed += 1;
            outcome.tree_bytes += bytes;
            outcome.bytes += bytes;
            outcome.removed.push(RemovedItem {
                kind: "tree".into(),
                path: rel.to_owned(),
                branch: None,
                tip: None,
                bytes: Some(bytes),
            });
        }
        Err(error) => {
            log::debug!(
                "seat_reclaim: could not evict working tree {}: {error}",
                canonical.display()
            );
            outcome.trees_failed += 1;
        }
    }
}

fn remove_clone(
    canonical: &Path,
    identity_record: &Path,
    rel: &str,
    outcome: &mut SeatReclaimOutcome,
) {
    match repository::remove_idle_clone(canonical, identity_record) {
        Ok(bytes) => {
            outcome.clones_removed += 1;
            outcome.clone_bytes += bytes;
            outcome.bytes += bytes;
            outcome.removed.push(RemovedItem {
                kind: "clone".into(),
                path: rel.to_owned(),
                branch: None,
                tip: None,
                bytes: Some(bytes),
            });
        }
        Err(error) => {
            log::debug!("seat_reclaim: could not remove clone {}: {error}", canonical.display());
            outcome.clones_failed += 1;
        }
    }
}

/// The GitHub host and `owner/name` slug of a clone's own repository URL —
/// the scope both production lookups ask the forge in. `None` for a
/// repository on any other forge or in a form that names no slug.
fn github_repository(repository: &str) -> Option<(String, String)> {
    let host = std::env::var("GH_HOST").unwrap_or_else(|_| "github.com".into());
    let slug = super::forge_auth::github_slug(repository, &host)?;
    Some((host, slug))
}

/// The production lookup a checkout on a branch binds: resolves the GitHub
/// host/slug of the clone's own repository URL, then asks
/// [`crate::worktree_ops::clean_owner::pr_at_head`] with the clone as the
/// probe's working directory. A repository on any other forge answers
/// [`PrAtHead::Unknown`] — preserved, never removed on a guess.
pub(super) fn github_pr_at_head(
    repo: &Path,
    repository: &str,
    branch: &str,
    tip: &str,
) -> PrAtHead {
    let Some((host, slug)) = github_repository(repository) else {
        return PrAtHead::Unknown;
    };
    crate::worktree_ops::clean_owner::pr_at_head(repo, &host, &slug, branch, tip)
}

/// The production lookup a Loom-managed detached checkout binds (#17485):
/// the same scope and the same clone as [`github_pr_at_head`], asking for
/// one PR by the number the checkout's marker names.
pub(super) fn github_pr_by_number(repo: &Path, repository: &str, pr: u64, tip: &str) -> PrAtHead {
    let Some((host, slug)) = github_repository(repository) else {
        return PrAtHead::Unknown;
    };
    crate::worktree_ops::clean_owner::pr_by_number(repo, &host, &slug, pr, tip)
}

// ============================================================================
// The host-side pass (leased, idle-only, no preparation)
// ============================================================================

/// Why a seat contributed no outcome to a walk. The first four are the pass
/// working as designed — a seat legitimately unavailable this pass, with
/// nothing for an operator to fix — and stay at `debug`. The other two are a
/// seat the pass should have reached and could not, and are the ones a person
/// must see (#15968).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatSkip {
    /// The account lease is held by a job; the next pass retries.
    Busy,
    /// The session container is not listed; nothing to reclaim this pass.
    Stopped,
    /// Running, but not idle: a step session is live in the volume.
    NotIdle,
    /// The seat took a maintenance turn within its minimum interval, from a
    /// job admission or an earlier walk (#17486); the next one is due later.
    Recent,
    /// The in-container `private-workspace seat-reclaim` verb could not be
    /// driven to a usable report: the session image predates the verb,
    /// answers in another protocol, or the exec failed. Carries the
    /// endpoint's own reason, naming the image the container runs and —
    /// after a rejected exec — the daemon the probe read inside it (#17166).
    EndpointUnusable(String),
    /// Any other failure on the way to the verb: the step that failed —
    /// its [`SeatFailure`], the fixed token the seat span exports — and the
    /// endpoint's own reason, which stays in the host log (#17485).
    Other { class: SeatFailure, reason: String },
}

/// The step on the way to the verb that failed a seat, as the fixed token
/// `loom.seat_reclaim.error` carries (#17485). The reason beside it names
/// paths, a profile or a container, so it is logged and never exported; the
/// class alone is bounded and says what an operator has to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatFailure {
    /// The account's private-session state directory could not be resolved.
    StateDir,
    /// The account lease could not be acquired or recovered (a lease a live
    /// job holds is [`SeatSkip::Busy`], not a failure).
    Lease,
    /// `docker inspect` could not read the session container.
    Inspect,
    /// The container is not the seat's own: its labels, containment
    /// settings, mounts, volume or an attached peer failed validation.
    Containment,
    /// The container's inspect state carries no id.
    ContainerIdentity,
    /// The running-and-idle proof could not be read.
    Idle,
}

impl SeatFailure {
    /// The token the seat span exports.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::StateDir => "state-dir",
            Self::Lease => "lease",
            Self::Inspect => "inspect",
            Self::Containment => "containment",
            Self::ContainerIdentity => "container-identity",
            Self::Idle => "idle",
        }
    }
}

impl SeatSkip {
    /// A seat the walk should have reached and could not: the failing step
    /// and its reason.
    pub fn failed(class: SeatFailure, reason: impl Into<String>) -> Self {
        Self::Other {
            class,
            reason: reason.into(),
        }
    }

    /// Whether this skip is the pass working as designed, with nothing for
    /// an operator to fix.
    #[must_use]
    pub fn is_benign(&self) -> bool {
        matches!(self, Self::Busy | Self::Stopped | Self::NotIdle | Self::Recent)
    }

    /// The class the completion line prints for a skipped seat.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Stopped => "stopped",
            Self::NotIdle => "not-idle",
            Self::Recent => "recent",
            Self::EndpointUnusable(_) => "image",
            Self::Other { .. } => "error",
        }
    }

    /// The bounded reason a seat span exports for an `error` outcome
    /// (#17485): the failing step's token, `None` for every other outcome.
    #[must_use]
    pub fn failure_token(&self) -> Option<&'static str> {
        match self {
            Self::Other { class, .. } => Some(class.token()),
            _ => None,
        }
    }
}

impl std::fmt::Display for SeatSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "seat busy; a job holds the account lease (retry next pass)",
            Self::Stopped => "session is stopped; nothing to reclaim this pass",
            Self::NotIdle => "seat is not running and idle; retry next pass",
            Self::Recent => {
                "seat took a maintenance turn within its minimum interval; retry next pass"
            }
            Self::EndpointUnusable(reason) | Self::Other { reason, .. } => reason,
        })
    }
}

/// The releases the seat pass is written against (#17166): the oldest
/// in-container daemon it drives at all, and the newest whose flag an older
/// image is driven without. What an operator compares the in-container
/// version a skip names against before rebuilding the image.
fn required_releases() -> String {
    format!(
        "the seat pass needs in-container loom-daemon {} or newer, {}+ for clone eviction",
        super::docker::SEAT_RECLAIM_SINCE,
        super::docker::CLONE_FLAG_SINCE
            .last()
            .map_or("", |(_, since)| *since)
    )
}

/// The in-container verb's result as a skip class (#15968). Any failure to
/// drive `private-workspace seat-reclaim` to a usable report is one
/// [`SeatSkip::EndpointUnusable`]: an image that predates the verb rejects
/// it with a non-zero exit and its error on stderr, which the host never
/// forwards ([`super::docker::command_env`]), so "no such verb", a protocol
/// mismatch and a failed exec all reach the host as the same failed call —
/// and the host says so, with the endpoint's reason and the `image` the
/// container runs. An image older than the clone-eviction flags but not the
/// verb never gets here: it is driven once more with the flags its daemon
/// knows ([`super::docker::seat_reclaim`], #17166). Pure.
pub(super) fn endpoint_skip(
    result: anyhow::Result<SeatReclaimOutcome>,
    image: Option<&str>,
) -> Result<SeatReclaimOutcome, SeatSkip> {
    result.map_err(|error| {
        SeatSkip::EndpointUnusable(match image {
            Some(image) => format!("{error:#} (session image {image})"),
            None => format!("{error:#}"),
        })
    })
}

/// One seat's contribution to a host walk (#14678): the account, the verb's
/// outcome (or the reason this seat was skipped), and how long the attempt
/// took — the per-seat elapsed figure the #14777 baseline records, so a live
/// pass distinguishes how long a skip cost from how long a reclaim ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatWalkResult {
    pub account: String,
    pub result: Result<SeatReclaimOutcome, SeatSkip>,
    pub elapsed: Duration,
    /// The session image reference the container runs (`Config.Image`), as
    /// the attempt's own `docker inspect` read it (#17217): the in-container
    /// verb's version proxy, which no outcome carries. `None` for an attempt
    /// that returned before the container was inspected — a seat whose
    /// account lease was busy, or a state-dir error.
    pub image: Option<String>,
}

/// The outcome one seat attempt's `loom.seat_reclaim` span carries (#17217):
/// the completion line's per-seat class as a fixed token. `Ok` is
/// `reclaimed` whether or not the verb freed anything, so "ran and found
/// nothing" stays distinguishable from "never ran"; a skip is
/// `skip(<class>)` for the benign classes and for an image the verb could
/// not be driven on, and `error` for [`SeatSkip::Other`] — the names the
/// completion line already prints. Never the skip's free-text reason: an
/// error's failing step rides beside its token instead
/// ([`SeatSkip::failure_token`]). Pure.
#[must_use]
pub fn seat_outcome(result: &Result<SeatReclaimOutcome, SeatSkip>) -> &'static str {
    match result {
        Ok(_) => "reclaimed",
        Err(SeatSkip::Busy) => "skip(busy)",
        Err(SeatSkip::Stopped) => "skip(stopped)",
        Err(SeatSkip::NotIdle) => "skip(not-idle)",
        Err(SeatSkip::Recent) => "skip(recent)",
        Err(SeatSkip::EndpointUnusable(_)) => "skip(image)",
        Err(SeatSkip::Other { .. }) => "error",
    }
}

impl SeatWalkResult {
    /// The attempt as its `loom.seat_reclaim` span carries it (#17217). A
    /// skipped seat freed nothing, so its bytes and counts are zeros rather
    /// than absent attributes. A seat that failed names the step that failed
    /// it (#17485), whichever other seats did. `walk_unreachable` is the
    /// walk's [`SeatReclaimReport::walk_unreachable`], which decides the
    /// severity.
    #[must_use]
    pub fn span_attempt(
        &self,
        walk_unreachable: Option<(usize, usize)>,
    ) -> crate::observability::ops::reaper::SeatAttempt<'_> {
        let (bytes, scratch_removed, worktrees_removed, trees_removed, clones_removed) =
            match &self.result {
                Ok(outcome) => (
                    outcome.bytes,
                    outcome.scratch_removed,
                    outcome.worktrees_removed,
                    outcome.trees_removed,
                    outcome.clones_removed,
                ),
                Err(_) => (0, 0, 0, 0, 0),
            };
        crate::observability::ops::reaper::SeatAttempt {
            account: &self.account,
            outcome: seat_outcome(&self.result),
            error: self.result.as_ref().err().and_then(SeatSkip::failure_token),
            image: self.image.as_deref(),
            bytes,
            scratch_removed,
            worktrees_removed,
            trees_removed,
            clones_removed,
            elapsed: self.elapsed,
            walk_unreachable,
            trigger: crate::observability::ops::reaper::SEAT_TRIGGER_WALK,
        }
    }
}

/// One host-wide pass's outcome over every private-workspace seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatReclaimReport {
    /// `Some(reason)` when no pass ran at all (disabled, or the cooldown had
    /// not elapsed). `None` on a pass that ran.
    pub skipped: Option<String>,
    /// Per-seat results: the account name and either the verb's outcome or
    /// the [`SeatSkip`] saying why this seat was skipped, with the attempt's
    /// elapsed time.
    pub seats: Vec<SeatWalkResult>,
}

impl SeatReclaimReport {
    /// Worktrees removed across every seat that ran.
    #[must_use]
    pub fn worktrees_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.worktrees_removed)
            .sum()
    }

    /// Scratch entries removed across every seat that ran.
    #[must_use]
    pub fn scratch_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.scratch_removed)
            .sum()
    }

    /// Idle clone working trees evicted across every seat that ran (#16005).
    #[must_use]
    pub fn trees_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.trees_removed)
            .sum()
    }

    /// Idle tree-evicted clones removed whole across every seat that ran
    /// (#16145).
    #[must_use]
    pub fn clones_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.clones_removed)
            .sum()
    }

    /// Idle cargo build trees removed from the worktrees the pass enumerated
    /// (#17445).
    #[must_use]
    pub fn build_trees_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.build_trees_removed)
            .sum()
    }

    /// Idle `pytest-of-<user>` trees removed across every seat that ran
    /// (#17445).
    #[must_use]
    pub fn pytest_removed(&self) -> usize {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.pytest_removed)
            .sum()
    }

    /// Whether any seat removed a worktree, scratch entry, idle clone
    /// working tree, or idle clone whole — or finished an earlier clone
    /// removal's residue, which frees bytes without a count of its own.
    #[must_use]
    pub fn reclaimed_anything(&self) -> bool {
        self.worktrees_removed() > 0
            || self.scratch_removed() > 0
            || self.trees_removed() > 0
            || self.clones_removed() > 0
            || self.bytes() > 0
    }

    /// Bytes freed on the seat volumes, excluding the containers' tmpfs mounts.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.seats
            .iter()
            .filter_map(|walk| walk.result.as_ref().ok())
            .map(|outcome| outcome.bytes)
            .sum()
    }

    /// One human-readable summary for the eager-reclaim log line.
    #[must_use]
    pub fn summary(&self) -> String {
        if let Some(reason) = &self.skipped {
            return format!("skipped: {reason}");
        }
        format!(
            "{} seat(s): {} worktree(s), {} scratch entries, {} tree(s), {} clone(s), \
             {} build tree(s), {} pytest tree(s) ({})",
            self.seats.len(),
            self.worktrees_removed(),
            self.scratch_removed(),
            self.trees_removed(),
            self.clones_removed(),
            self.build_trees_removed(),
            self.pytest_removed(),
            crate::fs_util::human_size(self.bytes())
        )
    }

    /// The seats skipped for a reason an operator must act on (#15968), in
    /// walk order. Empty when every skip was benign.
    #[must_use]
    pub fn unusable_seats(&self) -> Vec<(&str, &SeatSkip)> {
        self.seats
            .iter()
            .filter_map(|walk| match &walk.result {
                Err(skip) if !skip.is_benign() => Some((walk.account.as_str(), skip)),
                _ => None,
            })
            .collect()
    }

    /// Whether any seat was skipped because its in-container endpoint could
    /// not be driven — the skips whose cure is a newer session image.
    fn has_unusable_endpoint(&self) -> bool {
        self.seats
            .iter()
            .any(|walk| matches!(walk.result, Err(SeatSkip::EndpointUnusable(_))))
    }

    /// The unusable seats as one line: the accounts grouped under their class
    /// token and reason, so thirteen seats sharing one stale image read as
    /// one entry instead of thirteen copies of the same sentence. `None`
    /// when there is nothing an operator must act on.
    fn unusable_line(&self) -> Option<String> {
        let mut groups: Vec<(&'static str, String, Vec<&str>)> = Vec::new();
        for (account, skip) in self.unusable_seats() {
            let reason = skip.to_string();
            match groups
                .iter_mut()
                .find(|(token, group_reason, _)| *token == skip.token() && *group_reason == reason)
            {
                Some((_, _, accounts)) => accounts.push(account),
                None => groups.push((skip.token(), reason, vec![account])),
            }
        }
        (!groups.is_empty()).then(|| {
            groups
                .iter()
                .map(|(token, reason, accounts)| {
                    format!("[{token}] {} — {reason}", accounts.join(", "))
                })
                .collect::<Vec<_>>()
                .join("; ")
        })
    }

    /// The one warning a walk with seats it could not reach logs (#15968):
    /// every such account with its reason and the cure, on a single line. A
    /// walk runs at most once per host-wide cooldown, so this is at most one
    /// warning per cooldown — never one per seat per pass. `None` when every
    /// skip was benign.
    #[must_use]
    pub fn unusable_warning(&self) -> Option<String> {
        let line = self.unusable_line()?;
        let cure = if self.has_unusable_endpoint() {
            format!(
                " — the session image may predate the in-container `private-workspace \
                 seat-reclaim` verb or answer in another protocol ({}): update the session \
                 image",
                required_releases()
            )
        } else {
            String::new()
        };
        Some(format!(
            "private_workspace seat_reclaim: the seat pass could not reach {} seat(s) (#15968){cure}: \
             {line}",
            self.unusable_seats().len(),
        ))
    }

    /// Why the pass could not run, for the eager-reclaim alert (#15968):
    /// `Some` when the walk ran, **no seat ran**, and at least one seat was
    /// skipped for a reason an operator must act on — the pass then never
    /// reached the seats, and the alert names that instead of claiming every
    /// tier ran out of candidates. `None` when the walk did not run, when any
    /// seat ran (nothing to reclaim is then the honest verdict), or when
    /// every skip was benign.
    #[must_use]
    pub fn unusable_cause(&self) -> Option<String> {
        if self.skipped.is_some() || self.seats.iter().any(|walk| walk.result.is_ok()) {
            return None;
        }
        let line = self.unusable_line()?;
        let cure = if self.has_unusable_endpoint() {
            format!("; {}: update the session image", required_releases())
        } else {
            String::new()
        };
        Some(format!(
            "{} of {} seat(s) could not be reached: {line}{cure}",
            self.unusable_seats().len(),
            self.seats.len(),
        ))
    }

    /// The walk's severity for its `loom.seat_reclaim` spans (#17217):
    /// `Some((unreachable seats, seats in the walk))` exactly when
    /// [`Self::unusable_cause`] is `Some` — no seat ran and at least one skip
    /// needs an operator — so every span of such a walk is an error an alert
    /// rule can match. That method stays the one definition of "the walk
    /// could not run"; this only hands its verdict to the spans.
    #[must_use]
    pub fn walk_unreachable(&self) -> Option<(usize, usize)> {
        self.unusable_cause()
            .is_some()
            .then(|| (self.unusable_seats().len(), self.seats.len()))
    }
}

/// Publish one seat's completed outcome (#14889): the two per-seat
/// `reaper.pass` summaries (phases, counts and byte totals exactly as
/// before, the worktree one saying when its inspection stopped early), one
/// `reaper.removal` span and one info line per removed item, a warning per
/// removal Git refused and one when a Git error stopped the worktree half
/// mid-pass — the removals recorded before it stand and are each reported
/// once, and no checkout from the one it stopped at on was evaluated. Every
/// linked checkout left in place is named with its reason (#17485). A whole
/// clone removed (#16145) is one `kind = "clone"` span in `PHASE_RECLAIM`,
/// beside the `tree` evictions that precede it.
pub(super) fn report_seat(
    account: &str,
    outcome: &SeatReclaimOutcome,
    elapsed: std::time::Duration,
) {
    use crate::observability::ops::reaper;

    // The span's repo label is the seat's account name: one path-shaped
    // carrier, never a host path (`reaper::pass_span` takes the final
    // component only).
    let seat = Path::new("/private-workspace-seats").join(account);
    // Everything the reclaim phase freed that is neither scratch nor a
    // clone's tree or the clone itself (#17445).
    let cache_bytes = outcome.build_tree_bytes + outcome.pytest_bytes;
    let worktree_bytes = outcome
        .bytes
        .saturating_sub(outcome.scratch_bytes)
        .saturating_sub(outcome.tree_bytes)
        .saturating_sub(outcome.clone_bytes)
        .saturating_sub(cache_bytes);
    let preserved: Vec<&str> = outcome.preserved.iter().map(String::as_str).collect();
    let kept = outcome.kept_checkouts();
    let trees_preserved: Vec<&str> = outcome.trees_preserved.iter().map(String::as_str).collect();
    let clones_preserved: Vec<&str> = outcome
        .clones_preserved
        .iter()
        .map(String::as_str)
        .collect();
    reaper::publish(
        &seat,
        &reaper::Pass {
            class: "seat",
            phase: reaper::PHASE_REAP,
            scanned: outcome.worktrees_scanned,
            removed: outcome.worktrees_removed,
            failed: outcome.worktrees_failed,
            preserved: preserved.clone(),
            bytes: worktree_bytes,
            backed_up: 0,
            backup_refs: Vec::new(),
            incomplete: outcome.inspection_incomplete(),
        },
    );
    reaper::publish(
        &seat,
        &reaper::Pass {
            class: "seat",
            phase: reaper::PHASE_RECLAIM,
            scanned: outcome.scratch_scanned
                + outcome.trees_scanned
                + outcome.clones_scanned
                + outcome.build_trees_scanned
                + outcome.pytest_scanned,
            removed: outcome.scratch_removed
                + outcome.trees_removed
                + outcome.clones_removed
                + outcome.build_trees_removed
                + outcome.pytest_removed,
            failed: outcome.trees_failed + outcome.clones_failed,
            preserved: trees_preserved
                .iter()
                .copied()
                .chain(clones_preserved.iter().copied())
                .collect(),
            bytes: outcome.scratch_bytes + outcome.tree_bytes + outcome.clone_bytes + cache_bytes,
            backed_up: 0,
            backup_refs: Vec::new(),
            incomplete: outcome.clone_inspection_incomplete(),
        },
    );
    for item in &outcome.removed {
        let mut line = item.describe();
        if let Some(trace_id) = reaper::publish_removal(&seat, &item.removal()) {
            line.push_str(", trace_id=");
            line.push_str(trace_id.as_str());
        }
        log::info!("private_workspace seat_reclaim: seat {account} removed {line}");
    }
    for note in outcome
        .checkouts
        .iter()
        .filter(|note| note.disposition == REMOVAL_FAILED)
    {
        log::warn!(
            "private_workspace seat_reclaim: seat {account} could not remove {}: {}",
            note.path.escape_debug(),
            note.reason.escape_debug()
        );
    }
    if let Some(error) = &outcome.clone_inspection_error {
        log::warn!(
            "private_workspace seat_reclaim: seat {account} stopped {} inspection at {}: {}; \
             earlier removals stand and later clones were not evaluated",
            error.phase.escape_debug(),
            error.path.escape_debug(),
            error.reason.escape_debug()
        );
    }
    if let (Some(error), Some(phase)) = (&outcome.inspection_error, outcome.inspection_phase()) {
        // Current workers escape the path when recording their failure. The
        // legacy field can contain raw path characters, so escape those here.
        let error = if outcome.inspection_error_phase.is_none() {
            error.escape_debug().to_string()
        } else {
            error.clone()
        };
        match phase {
            InspectionPhase::Reap => log::warn!(
                "private_workspace seat_reclaim: seat {account} stopped at a Git inspection error \
                 after {} completed removal(s); unreported worktrees were not evaluated: {error}",
                outcome.removed.len()
            ),
            InspectionPhase::Reclaim => log::warn!(
                "private_workspace seat_reclaim: seat {account} stopped clone inspection \
                 (legacy report): {error}; earlier removals stand and later clones were not evaluated"
            ),
            InspectionPhase::Unknown => log::warn!(
                "private_workspace seat_reclaim: seat {account} stopped inspection in an unknown \
                 phase (legacy report): {error}; earlier removals stand"
            ),
        }
    }
    if outcome.worktrees_removed > 0
        || outcome.scratch_removed > 0
        || outcome.trees_removed > 0
        || outcome.clones_removed > 0
        || outcome.build_trees_removed > 0
        || outcome.pytest_removed > 0
        || outcome.bytes > 0
    {
        log::info!(
            "private_workspace seat_reclaim: seat {account} removed {} worktree(s), {} \
             scratch entries, {} tree(s), {} clone(s), {} build tree(s), {} pytest tree(s) \
             ({} on volume, {} on tmpfs) — kept worktrees={kept:?} \
             trees={trees_preserved:?} clones={clones_preserved:?}",
            outcome.worktrees_removed,
            outcome.scratch_removed,
            outcome.trees_removed,
            outcome.clones_removed,
            outcome.build_trees_removed,
            outcome.pytest_removed,
            crate::fs_util::human_size(outcome.bytes),
            crate::fs_util::human_size(outcome.tmp_pytest_bytes),
        );
    } else {
        log::debug!(
            "private_workspace seat_reclaim: seat {account} (took {:?}s) nothing to reclaim — \
             kept worktrees={kept:?} trees={trees_preserved:?} clones={clones_preserved:?}",
            elapsed.as_secs(),
        );
    }
}

/// Host-wide walk state: one marker key, not per-repo — the pass walks
/// every seat from whatever root the eager trigger names, so a per-root key
/// would re-run it once per registered root per tick. Since #14777 the
/// cooldown eligibility check, its recording and the single-flight marker
/// are one lock acquisition, and `active` additionally caps the whole host
/// at one in-flight walk (#14777).
struct WalkState {
    /// When a walk last started (recorded at schedule time, so a walk that
    /// outlasts the cooldown is still single-flighted, not re-triggered).
    last_run_at: Option<DateTime<Utc>>,
    /// The one walk currently in flight, if any.
    active: Option<ActiveWalk>,
    /// Monotonic walk id, so a late-clearing guard can only ever clear its
    /// own walk.
    next_id: u64,
    /// Why the most recent completed walk could not run (#15968), from
    /// [`SeatReclaimReport::unusable_cause`]: `None` for a walk that
    /// reached a seat, skipped only benignly, or never ran.
    unusable_cause: Option<String>,
}

/// The in-flight walk marker. It carries the roots whose eager passes
/// deferred their verdict to this walk (#15980): the walk is host-wide, so
/// every eager pass that finds it in flight is settled by it, whatever path
/// started the walk. Only the id is compared on clear: a late-clearing guard
/// (a worker that panicked long after a test reset, say) may only ever clear
/// its own walk.
struct ActiveWalk {
    id: u64,
    /// One entry per root whose eager pass returned [`SeatScheduling::Pending`]
    /// to this walk, so owes — and is owed — one verdict on its completion.
    /// A set: several passes from one root during one walk settle as one.
    deferrers: BTreeSet<PathBuf>,
}

static WALK_STATE: OnceLock<Mutex<WalkState>> = OnceLock::new();

fn walk_state_slot() -> &'static Mutex<WalkState> {
    WALK_STATE.get_or_init(|| {
        Mutex::new(WalkState {
            last_run_at: None,
            active: None,
            next_id: 0,
            unusable_cause: None,
        })
    })
}

/// Drop walk state. Test-only seam (the process-global would otherwise leak
/// between tests in the same binary).
#[cfg(test)]
#[doc(hidden)]
pub fn reset_state_for_test() {
    *walk_state_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = WalkState {
        last_run_at: None,
        active: None,
        next_id: 0,
        unusable_cause: None,
    };
}

/// Keep why the walk that just completed could not run (#15968), for the
/// eager-reclaim alert to read through [`last_walk_cause`]. The walk is
/// host-wide, so its cause is too: every root's next empty pass reads the
/// same answer, not only the root whose trigger started the walk. A walk
/// that reached a seat, skipped only benignly or never ran clears it.
pub(crate) fn record_walk_cause(report: &SeatReclaimReport) {
    walk_state_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unusable_cause = report.unusable_cause();
}

/// Why the most recent completed host walk could not run (#15968):
/// [`SeatReclaimReport::unusable_cause`] of the last walk — `None` when it
/// reached a seat, skipped only benignly, or never ran.
#[must_use]
pub fn last_walk_cause() -> Option<String> {
    walk_state_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unusable_cause
        .clone()
}

/// Whether a walk is in flight right now. Test-only observation seam for the
/// single-flight tests.
#[cfg(test)]
#[doc(hidden)]
pub fn walk_in_flight_for_test() -> bool {
    walk_state_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active
        .is_some()
}

/// Clears this walk's in-flight marker on drop — normal completion **and**
/// a panicked worker alike, so a failed walk cannot block the host's walks
/// forever (#14777: "worker failure permits a later eligible pass").
struct ActiveGuard {
    id: u64,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut state = walk_state_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active.as_ref().is_some_and(|walk| walk.id == self.id) {
            state.active = None;
        }
    }
}

/// Settle walk `id` at completion (#15980): take the roots that deferred to
/// it and clear the in-flight marker in **one** lock acquisition, so an
/// eager pass can never register against a walk that is already settling —
/// it either made it into the set, or finds no walk in flight and is told
/// so by the gates. Empty when `id` is no longer the active walk.
fn settle_walk(id: u64) -> BTreeSet<PathBuf> {
    let mut state = walk_state_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .active
        .take_if(|walk| walk.id == id)
        .map_or_default(|walk| walk.deferrers)
}

/// What the eligibility gates decided for one trigger. Pure.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WalkDecision {
    Start,
    /// A walk is already in flight — the trigger returns pending and queues
    /// no second walk, even past the cooldown; an eager trigger's verdict is
    /// deferred to the walk in flight (#15980).
    AlreadyRunning,
    Skip(String),
}

/// The trigger gates, pure (#14777): the existing enable switch, then the
/// single-flight marker (a walk in flight is a pending verdict regardless of
/// the cooldown, since a walk can outlast its own cooldown window), then the
/// host-wide cooldown.
fn walk_decision(
    enabled: bool,
    active: bool,
    last_run_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    min_interval_secs: u64,
) -> WalkDecision {
    if !enabled {
        return WalkDecision::Skip("disabled (scratchReclaim.enabled=false)".into());
    }
    if active {
        return WalkDecision::AlreadyRunning;
    }
    if let Some(reason) = cooldown_skip(last_run_at, now, min_interval_secs) {
        return WalkDecision::Skip(reason);
    }
    WalkDecision::Start
}

/// The seat sub-pass's disposition from one eager trigger (#14777): the walk
/// runs off the dispatch tick, so a trigger either finds a walk in flight or
/// schedules one, and never awaits the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatScheduling {
    /// A walk is in flight (scheduled by this trigger, or already running
    /// from any repository root). The pass's empty-pass verdict is deferred
    /// to the walk's completion.
    Pending,
    /// No seat work: the existing enable gate or host-wide cooldown said no.
    /// Carries the reason into the eager report.
    Skipped(String),
}

/// The walk body the coordinator runs on a blocking worker: given the
/// originating root, walk every seat and report. Injectable so the
/// single-flight tests can gate it on a channel.
type WalkBody = Arc<dyn Fn(PathBuf) -> SeatReclaimReport + Send + Sync>;

/// The production walk body: the sequential seat walk with its existing
/// lease, running/idle and reporting behavior, on this blocking worker.
fn run_walk(workspace: &Path) -> SeatReclaimReport {
    let maintenance = Maintenance::resolve(workspace);
    let seats = super::lifecycle::seat_reclaim_paced(workspace, &maintenance);

    for walk in &seats {
        match &walk.result {
            Ok(outcome) => report_seat(&walk.account, outcome, walk.elapsed),
            Err(skip) => log::debug!(
                "private_workspace seat_reclaim: {} skipped after {:?}s: {skip}",
                walk.account,
                walk.elapsed.as_secs(),
            ),
        }
    }

    let report = SeatReclaimReport {
        skipped: None,
        seats,
    };
    if report.reclaimed_anything() {
        log::info!(
            "private_workspace seat_reclaim: {} reclaimed across {} seat(s)",
            report.summary(),
            report.seats.len()
        );
    }
    report
}

fn secs_fmt(elapsed: Duration) -> String {
    format!("{:.1}s", elapsed.as_secs_f64())
}

/// Which path asked for a walk (#15968). Both share the enable gate, the
/// host-wide cooldown and the single-flight marker, and both keep why the
/// walk could not run for the next alert ([`record_walk_cause`]); they
/// differ only in whether the walk starts out owing its originating root a
/// verdict. Whichever started it, the walk settles every eager pass that
/// defers to it while it is in flight (#15980).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeatWalkTrigger {
    /// The eager pass, which defers its own empty-pass verdict to the walk
    /// it starts: completion folds that verdict into the originating root's
    /// ledger.
    EagerPass,
    /// The scheduled reaper's tick, which owes no eager pass anything when
    /// it starts a walk: the walk moves no streak and no flag in any root's
    /// ledger unless an eager pass defers to it meanwhile.
    ReaperTick,
}

impl SeatWalkTrigger {
    /// The roots the walk owes a verdict to from the moment it starts
    /// (#15980): an eager pass defers to the walk it starts, the reaper's
    /// tick to none.
    fn initial_deferrers(self, origin: &Path) -> BTreeSet<PathBuf> {
        match self {
            Self::EagerPass => BTreeSet::from([origin.to_path_buf()]),
            Self::ReaperTick => BTreeSet::new(),
        }
    }
}

/// Everything one completed walk logs: the one `warn` a walk with seats it
/// could not reach owes an operator (#15968) — per walk, so per host-wide
/// cooldown, never per seat — then the completion line the #14777 baseline
/// reads, with each skipped seat's class where a bare `:skip` used to hide
/// eight days of stale-image skips.
///
/// The walk also exports the completion line's facts to the store (#17217):
/// one `loom.seat_reclaim` span per seat, ran or skipped, since a walk that
/// skipped every seat freed nothing and, with only a host log line to show
/// for it, filled three roots to ENOSPC unseen (2AMLogic/.loom#822). The
/// walk's severity is decided once here, by [`SeatReclaimReport::unusable_cause`].
fn report_walk(origin: &Path, report: &SeatReclaimReport, elapsed: Duration) {
    if report.skipped.is_some() {
        return;
    }
    use crate::observability::ops::reaper;
    let unreachable = report.walk_unreachable();
    reaper::publish_seat_reclaim(
        report
            .seats
            .iter()
            .map(|seat| seat.span_attempt(unreachable)),
    );
    if let Some(warning) = report.unusable_warning() {
        log::warn!("{warning}");
    }
    let per_seat: Vec<String> = report
        .seats
        .iter()
        .map(|walk| match &walk.result {
            Ok(_) => format!("{}={}:ran", walk.account, secs_fmt(walk.elapsed)),
            Err(skip) => {
                format!("{}={}:skip({})", walk.account, secs_fmt(walk.elapsed), skip.token())
            }
        })
        .collect();
    log::info!(
        "private_workspace seat_reclaim: off-tick walk from {} finished in {} — {} [{}] (#14777)",
        origin.display(),
        secs_fmt(elapsed),
        report.summary(),
        per_seat.join(", "),
    );
}

/// Spawn the walk on a blocking worker and return immediately. The worker
/// clears the in-flight marker on exit (via [`ActiveGuard`], even on panic),
/// keeps why the walk could not run for the eager-reclaim alert
/// ([`record_walk_cause`]), settles what the walk owes every root that
/// deferred to it exactly once per root ([`settle_walk`]), and logs the
/// walk ([`report_walk`]).
fn spawn_walk(handle: &tokio::runtime::Handle, id: u64, origin: PathBuf, body: WalkBody) {
    let guard = ActiveGuard { id };
    handle.spawn_blocking(move || {
        let _guard = guard;
        let started = std::time::Instant::now();
        let report = body(origin.clone());
        let elapsed = started.elapsed();
        record_walk_cause(&report);
        for root in settle_walk(id) {
            crate::eager_reclaim::record_seat_verdict(&root, &report);
        }
        report_walk(&origin, &report, elapsed);
    });
}

/// Schedule one walk if the existing gates allow it, against `now`. The
/// eligibility check, the cooldown recording, the single-flight marker and
/// — for an eager trigger that finds a walk in flight — the deferral into
/// that walk's set are one lock acquisition (#15980); the spawn happens
/// after the lock is released. The `body` seam exists so the single-flight
/// tests can hold the walk on a channel.
fn schedule_with(
    workspace: &Path,
    now: DateTime<Utc>,
    trigger: SeatWalkTrigger,
    body: WalkBody,
) -> SeatScheduling {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return SeatScheduling::Skipped(
            "no async runtime in scope for the blocking walk worker (#14777)".into(),
        );
    };
    let config = crate::scratch_reclaim::read_scratch_reclaim_config(workspace);
    let enabled = crate::scratch_reclaim::resolve_enabled(&config);
    let min_interval_secs = crate::scratch_reclaim::resolve_min_interval_secs(&config);
    let id = {
        let mut state = walk_state_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match walk_decision(
            enabled,
            state.active.is_some(),
            state.last_run_at,
            now,
            min_interval_secs,
        ) {
            WalkDecision::Skip(reason) => {
                log::debug!("private_workspace seat_reclaim: trigger declined: {reason}");
                return SeatScheduling::Skipped(reason);
            }
            WalkDecision::AlreadyRunning => {
                if trigger == SeatWalkTrigger::EagerPass {
                    if let Some(walk) = state.active.as_mut() {
                        walk.deferrers.insert(workspace.to_path_buf());
                    }
                }
                return SeatScheduling::Pending;
            }
            WalkDecision::Start => {
                state.last_run_at = Some(now);
                state.next_id += 1;
                let id = state.next_id;
                state.active = Some(ActiveWalk {
                    id,
                    deferrers: trigger.initial_deferrers(workspace),
                });
                id
            }
        }
    };
    spawn_walk(&handle, id, workspace.to_path_buf(), body);
    SeatScheduling::Pending
}

/// The eager-reclaim tier-1 binding (#14678; off the dispatch tick since
/// #14777): honor the existing `autonomous.worktreeReaper.scratchReclaim.*`
/// surface for the enable gate, scratch age floor and cooldown — no new
/// flags — and schedule the sequential seat walk on a blocking worker,
/// returning without awaiting it. The worktree half's grace comes from the
/// existing `autonomous.worktreeReaper.gracePeriodSecs`.
pub fn schedule_from_tick(workspace: &Path) -> SeatScheduling {
    schedule_with(
        workspace,
        Utc::now(),
        SeatWalkTrigger::EagerPass,
        Arc::new(|root| run_walk(&root)),
    )
}

/// The scheduled reaper's binding (#15968). The eager trigger fires only
/// below the free-space floor, so with space free the seat volumes were
/// never looked at and the disk was already in trouble by the first walk.
/// This runs the same walk on the reaper's own cadence, above the floor or
/// below it, under the same enable gate, cooldown and single-flight guard —
/// so still at most one walk per host per cooldown from both paths
/// together. It needs the runtime context the reaper's `spawn_blocking`
/// pass runs in; outside one it declines like any other skipped trigger.
pub fn schedule_from_reaper(workspace: &Path) -> SeatScheduling {
    schedule_with(
        workspace,
        Utc::now(),
        SeatWalkTrigger::ReaperTick,
        Arc::new(|root| run_walk(&root)),
    )
}

/// Test-only: [`schedule_with`] with an injected clock and walk body, so
/// tests outside this module (the tick-line's dispatch-advance coverage)
/// can gate a fake walk on a channel without touching production wiring.
#[cfg(test)]
#[doc(hidden)]
pub(crate) fn schedule_with_for_test(
    workspace: &Path,
    now: DateTime<Utc>,
    body: WalkBody,
) -> SeatScheduling {
    schedule_with(workspace, now, SeatWalkTrigger::EagerPass, body)
}

/// Whether the host-wide cooldown suppresses a pass at `now`. Pure: the
/// decision the report's `skipped` reason is built from. The window and its
/// wording are the shared [`crate::host_wide_cooldown::deferred_reason`]; the
/// `last_run_at` it is handed stays under the [`WalkState`] lock, so the
/// single-flight admission and the cooldown recording stay one step.
#[must_use]
pub fn cooldown_skip(
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    min_interval_secs: u64,
) -> Option<String> {
    crate::host_wide_cooldown::deferred_reason(last, now, min_interval_secs)
}

// ============================================================================
// The admission maintenance turn (#17486)
// ============================================================================

/// The file in a seat's lease directory that says when its last maintenance
/// turn was taken — by a job admission or by a walk — so the next one waits
/// for the minimum interval.
pub(super) const MAINTENANCE_RECORD: &str = "seat-maintenance.json";

/// The verb's windows, resolved once for a walk or a turn: the scratch age
/// floor, the two clone-eviction windows and the post-merge grace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerbWindows {
    pub max_age_secs: i64,
    pub clone_max_age_secs: i64,
    pub clone_remove_after_secs: i64,
    pub grace_secs: i64,
}

impl VerbWindows {
    /// Resolve every window from `workspace`'s effective configuration.
    #[must_use]
    pub fn resolve(workspace: &Path) -> Self {
        let config = crate::scratch_reclaim::read_scratch_reclaim_config(workspace);
        let secs = |hours: u64| i64::try_from(hours.saturating_mul(3600)).unwrap_or(i64::MAX);
        Self {
            max_age_secs: secs(crate::scratch_reclaim::resolve_max_age_hours(&config)),
            clone_max_age_secs: secs(crate::scratch_reclaim::resolve_clone_max_age_hours(&config)),
            clone_remove_after_secs: secs(
                crate::scratch_reclaim::resolve_clone_remove_after_hours(&config),
            ),
            grace_secs: crate::worktree_reaper::resolve_grace_period(
                &crate::worktree_reaper::read_worktree_reaper_config(workspace),
            ),
        }
    }
}

/// What a job admission needs to give its seat a maintenance turn (#17486),
/// resolved once **before** the seat's lease is taken — the configuration
/// lookup can run Git, and it must never come out of a job's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Maintenance {
    /// The window one turn may take; `None` keeps turns off: no window is
    /// configured, or reclaim is disabled outright.
    pub window: Option<Duration>,
    /// The minimum interval between two turns of one seat.
    pub min_interval: Duration,
    /// The verb's windows.
    pub windows: VerbWindows,
}

/// The window `secs` configures (#17486): `None` for `0` (off), and never
/// more than the seat verb's own exec budget, so a turn can hold a job no
/// longer than one periodic pass could.
#[must_use]
pub fn maintenance_window(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs).min(super::docker::EXEC_TIMEOUT))
}

impl Maintenance {
    /// Maintenance off (#17486): what a read-only probe admits with. No turn
    /// is ever taken, so no window is resolved.
    pub const OFF: Self = Self {
        window: None,
        min_interval: Duration::ZERO,
        windows: VerbWindows {
            max_age_secs: 0,
            clone_max_age_secs: 0,
            clone_remove_after_secs: 0,
            grace_secs: 0,
        },
    };

    /// Resolve an admission's maintenance settings from `workspace`.
    #[must_use]
    pub fn resolve(workspace: &Path) -> Self {
        let config = crate::scratch_reclaim::read_scratch_reclaim_config(workspace);
        let window = crate::scratch_reclaim::resolve_enabled(&config)
            .then(|| {
                maintenance_window(crate::scratch_reclaim::resolve_maintenance_window_secs(&config))
            })
            .flatten();
        Self {
            window,
            min_interval: Duration::from_secs(
                crate::scratch_reclaim::resolve_maintenance_min_interval_secs(&config),
            ),
            windows: VerbWindows::resolve(workspace),
        }
    }
}

/// One seat's maintenance record: when its last turn was taken.
#[derive(Serialize, Deserialize)]
struct MaintenanceRecord {
    last_turn_at: String,
}

/// Whether the seat is due a turn at `now`: no record names one within
/// `min_interval`. A record that cannot be read or understood makes the seat
/// **not** due — optional maintenance never runs on a state it cannot prove.
pub(super) fn turn_due(dir: &Path, now: DateTime<Utc>, min_interval: Duration) -> bool {
    let bytes = match std::fs::read(dir.join(MAINTENANCE_RECORD)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    let Ok(record) = serde_json::from_slice::<MaintenanceRecord>(&bytes) else {
        return false;
    };
    DateTime::parse_from_rfc3339(&record.last_turn_at).is_ok_and(|last| {
        let interval = i128::try_from(min_interval.as_millis()).unwrap_or(i128::MAX);
        i128::from(now.signed_duration_since(last).num_milliseconds()) >= interval
    })
}

/// Write the seat's record atomically: `at` is when its current turn was taken.
pub(super) fn record_turn(dir: &Path, at: DateTime<Utc>) -> Result<()> {
    let staged = dir.join(format!("{MAINTENANCE_RECORD}.tmp"));
    std::fs::write(
        &staged,
        serde_json::to_vec(&MaintenanceRecord {
            last_turn_at: at.to_rfc3339(),
        })?,
    )?;
    std::fs::rename(&staged, dir.join(MAINTENANCE_RECORD))?;
    Ok(())
}

/// What a job admission's maintenance turn did (#17486). With the window
/// off there is no turn at all: the admission never reaches one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceTurn {
    /// The seat took a turn within its minimum interval. Nothing ran.
    Recent,
    /// The verb answered with a report, whether or not it freed anything.
    Ran(Box<SeatReclaimOutcome>),
    /// The window elapsed before the verb answered. The turn is abandoned:
    /// a current image stops on its own at the share it was given, and one
    /// that does not is left to finish — the job begins only once the seat
    /// is proven idle again.
    Abandoned,
    /// The verb could not be driven to a report: an image that refuses the
    /// invocation, another protocol, or a failed exec.
    Failed(SeatSkip),
}

impl MaintenanceTurn {
    /// The seat span's outcome token (#17486): the walk's vocabulary, plus
    /// `abandoned` for a turn its window ended and `skip(recent)` for a
    /// turn the seat's interval deferred.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Ran(outcome) if outcome.budget_exhausted => "abandoned",
            Self::Ran(_) => "reclaimed",
            Self::Abandoned => "abandoned",
            Self::Recent => "skip(recent)",
            Self::Failed(_) => "skip(image)",
        }
    }

    /// Whether the verb was attempted — a turn that ran, was abandoned or
    /// failed, as opposed to one the seat's interval deferred.
    #[must_use]
    pub fn attempted(&self) -> bool {
        !matches!(self, Self::Recent)
    }
}

/// The maintenance turn a job admission gives its seat (#17486). Called with
/// the seat's exclusive lease held and its container proven running and
/// idle, **before** the job is begun: nothing in flight can be preempted, and
/// the verb never enters a volume a job is using.
///
/// A due seat gets one turn of the same leased, idle-only reclaim verb the
/// periodic walk drives, bounded by the window. `deadline` is the window's
/// end for the whole admission: started by the first seat that takes a turn
/// and shared by every seat it tries after that, so a selection that falls
/// through from one seat to the next is delayed once, not once per seat. A
/// seat whose turn would begin after that end takes none.
///
/// Once the turn is over the seat is inspected again and must still be the
/// same container, running and idle — a job never begins beside a reclaim
/// still at work — and the fresh state is returned for the job's own
/// admission. `None` when no turn was attempted: the window is off, the
/// seat's interval deferred it, or the admission's window is already spent.
///
/// # Errors
/// [`super::AccountBusy`] when the seat is not provably idle after its turn;
/// an inspection that could not answer.
pub(super) fn admission_turn(
    workspace: &Path,
    maintenance: &Maintenance,
    config: &Config,
    dir: &Path,
    before: &serde_json::Value,
    deadline: &std::cell::Cell<Option<Instant>>,
) -> Result<Option<serde_json::Value>> {
    let Some(window) = maintenance.window else {
        return Ok(None);
    };
    let now = Utc::now();
    if !turn_due(dir, now, maintenance.min_interval) {
        report_turn(
            &config.account,
            &MaintenanceTurn::Recent,
            Duration::ZERO,
            before["Config"]["Image"].as_str(),
        );
        return Ok(None);
    }
    let started = Instant::now();
    let deadline = match deadline.get() {
        Some(deadline) if deadline <= started => {
            log::debug!(
                "private_workspace seat_reclaim: admission turn for {} skipped: the \
                 admission's maintenance window is spent",
                config.account
            );
            return Ok(None);
        }
        Some(deadline) => deadline,
        None => {
            let end = started + window;
            deadline.set(Some(end));
            end
        }
    };
    // Reserved before the verb runs: a daemon that dies mid-turn leaves the
    // seat paced, not due a second turn on the next admission. A record that
    // cannot be written leaves the turn untaken — the job is not delayed for
    // maintenance that cannot be paced.
    if record_turn(dir, now).is_err() {
        log::debug!(
            "private_workspace seat_reclaim: admission turn for {} skipped: its maintenance \
             record could not be written",
            config.account
        );
        return Ok(None);
    }
    let turn = run_turn(workspace, maintenance, config, deadline);
    let elapsed = started.elapsed();
    let _ = record_turn(dir, Utc::now());
    report_turn(&config.account, &turn, elapsed, before["Config"]["Image"].as_str());

    let after = docker::inspect(&config.container)?
        .context("private account session is unavailable after its maintenance turn")?;
    if after["Id"] != before["Id"] {
        bail!(
            "private account session was replaced during its maintenance turn; workspace was \
             not claimed"
        );
    }
    if after["State"]["Running"] != true || !docker::idle(Some(&after), &config.container)? {
        return Err(AccountBusy(
            "private account session is busy after its maintenance turn; workspace was not claimed",
        )
        .into());
    }
    Ok(Some(after))
}

/// One turn: the verb's credential lookup and its single exec share the
/// `deadline`, so neither can outlast the window. The lookup is charged
/// first; an exec gets only what remains of the window, and none at all when
/// nothing does.
fn run_turn(
    workspace: &Path,
    maintenance: &Maintenance,
    config: &Config,
    deadline: Instant,
) -> MaintenanceTurn {
    let auth = forge_auth::ExecAuth::resolve(workspace, &config.repository);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return MaintenanceTurn::Abandoned;
    }
    let windows = &maintenance.windows;
    match docker::seat_reclaim_within(
        config,
        windows.max_age_secs,
        windows.clone_max_age_secs,
        windows.clone_remove_after_secs,
        windows.grace_secs,
        &auth,
        remaining,
    ) {
        Ok(outcome) => MaintenanceTurn::Ran(Box::new(outcome)),
        Err(error) if error.downcast_ref::<docker_cli::DockerTimedOut>().is_some() => {
            MaintenanceTurn::Abandoned
        }
        Err(error) => MaintenanceTurn::Failed(SeatSkip::EndpointUnusable(format!("{error:#}"))),
    }
}

/// Publish one admission turn (#17486): the walk's own report for a turn
/// that ran — the `reaper.pass` pair, a `reaper.removal` span and a log line
/// per removal — then the turn's `loom.seat_reclaim` span, tagged as an
/// admission's, and one completion line.
fn report_turn(account: &str, turn: &MaintenanceTurn, elapsed: Duration, image: Option<&str>) {
    use crate::observability::ops::reaper;

    let outcome = match turn {
        MaintenanceTurn::Ran(outcome) => {
            report_seat(account, outcome, elapsed);
            Some(outcome)
        }
        _ => None,
    };
    reaper::publish_seat_reclaim([reaper::SeatAttempt {
        account,
        outcome: turn.token(),
        error: None,
        image,
        bytes: outcome.map_or(0, |o| o.bytes),
        scratch_removed: outcome.map_or(0, |o| o.scratch_removed),
        worktrees_removed: outcome.map_or(0, |o| o.worktrees_removed),
        trees_removed: outcome.map_or(0, |o| o.trees_removed),
        clones_removed: outcome.map_or(0, |o| o.clones_removed),
        elapsed,
        walk_unreachable: None,
        trigger: reaper::SEAT_TRIGGER_ADMISSION,
    }]);
    let summary = match outcome {
        Some(outcome) => format!(
            "{} worktree(s), {} scratch entries, {} tree(s), {} clone(s) ({})",
            outcome.worktrees_removed,
            outcome.scratch_removed,
            outcome.trees_removed,
            outcome.clones_removed,
            crate::fs_util::human_size(outcome.bytes),
        ),
        None => "nothing ran".to_owned(),
    };
    let line = format!(
        "private_workspace seat_reclaim: admission turn for {account} {} in {} — {summary} (#17486)",
        turn.token(),
        secs_fmt(elapsed),
    );
    if turn.attempted() {
        log::info!("{line}");
    } else {
        // A seat on its interval is every admission after a turn: one span
        // each, but a log line only for whoever asks for detail.
        log::debug!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated_artifact::build_tree::tests::{
        cargo_tree, mixed_tree, write as build_file, SIG,
    };
    use crate::test_git_helpers::{configure, git_out, run as raw_git};
    use crate::worktree_ops::clean_owner::pr_at_head_in_rows;
    use chrono::Duration;
    use std::process::Command;

    /// [`seat_reclaim`] as the tests drive it: an empty temp dir where the
    /// verb scans the container's `/tmp`.
    fn pass(
        root: &Path,
        args: &SeatReclaimArgs,
        pr_at_head: &PrLookup<'_>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<SeatReclaimOutcome> {
        pass_with_lookups(root, args, pr_at_head, &no_pr, now)
    }

    fn pass_with_lookups(
        root: &Path,
        args: &SeatReclaimArgs,
        pr_at_head: &PrLookup<'_>,
        pr_by_number: &PrNumberLookup<'_>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<SeatReclaimOutcome> {
        let tmp = tempfile::tempdir().unwrap();
        reclaim(root, tmp.path(), args, pr_at_head, pr_by_number, now, &Budget(None))
    }

    /// The volume fixture: a remote, a prepared primary clone (`repo` with
    /// its identity record), and nothing else — the same shape
    /// [`super::super::tests::RepoFixture`] builds for the prepare tests.
    struct Volume {
        _temp: tempfile::TempDir,
        remote: PathBuf,
        root: PathBuf,
    }

    impl Volume {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let remote = temp.path().join("remote");
            let root = temp.path().join("volume");
            std::fs::create_dir(&remote).unwrap();
            std::fs::create_dir(&root).unwrap();
            raw_git(&remote, &["init", "-b", "main"]);
            configure(&remote);
            std::fs::write(remote.join("fixture"), "base").unwrap();
            raw_git(&remote, &["add", "."]);
            raw_git(&remote, &["commit", "-m", "fixture"]);
            let args = repository::PrepareArgs {
                account: "fixture".into(),
                repository: remote.to_string_lossy().into_owned(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: None,
                slug: None,
                mirror_objects: None,
            };
            repository::prepare(&root, &args).unwrap();
            Self {
                _temp: temp,
                remote,
                root,
            }
        }

        fn repo(&self) -> PathBuf {
            self.root.join("repo")
        }

        /// A linked worktree under the clone's `.loom/worktrees`, on a new
        /// branch with one commit; `push` publishes the branch and fetches it
        /// back, so the clone's remote-tracking refs name the tip (the
        /// unpublished-branch gate reads those, not the remote).
        fn worktree(&self, name: &str, push: bool) -> PathBuf {
            let branch = format!("feature/{name}");
            let path = self.repo().join(".loom/worktrees").join(name);
            raw_git(
                &self.repo(),
                &[
                    "worktree",
                    "add",
                    "-b",
                    &branch,
                    path.to_string_lossy().as_ref(),
                ],
            );
            std::fs::write(path.join(name), "work").unwrap();
            raw_git(&path, &["add", "."]);
            raw_git(&path, &["commit", "-m", name]);
            if push {
                raw_git(&path, &["push", self.remote.to_string_lossy().as_ref(), &branch]);
                // Update the clone's remote-tracking refs: `rev-list --not
                // --remotes=origin` reads those, not the remote itself.
                raw_git(&path, &["fetch", "origin"]);
            }
            path
        }
    }

    fn args(max_age_secs: i64, grace_secs: i64) -> SeatReclaimArgs {
        SeatReclaimArgs {
            account: "fixture".into(),
            max_age_secs,
            clone_max_age_secs: DEFAULT_CLONE_MAX_AGE_SECS,
            clone_remove_after_secs: DEFAULT_CLONE_REMOVE_AFTER_SECS,
            grace_secs,
        }
    }

    fn args_with_clone_age(
        max_age_secs: i64,
        clone_max_age_secs: i64,
        grace_secs: i64,
    ) -> SeatReclaimArgs {
        args_with_windows(
            max_age_secs,
            clone_max_age_secs,
            DEFAULT_CLONE_REMOVE_AFTER_SECS,
            grace_secs,
        )
    }

    fn args_with_windows(
        max_age_secs: i64,
        clone_max_age_secs: i64,
        clone_remove_after_secs: i64,
        grace_secs: i64,
    ) -> SeatReclaimArgs {
        SeatReclaimArgs {
            account: "fixture".into(),
            max_age_secs,
            clone_max_age_secs,
            clone_remove_after_secs,
            grace_secs,
        }
    }

    fn merged_days_ago(days: i64) -> String {
        (Utc::now() - Duration::days(days)).to_rfc3339()
    }

    /// The by-number lookup of a fixture with no Loom-managed detached
    /// checkout: nothing is ever confirmed merged.
    fn no_pr(_: &Path, _: &str, _: u64, _: &str) -> PrAtHead {
        PrAtHead::Unknown
    }

    // ===================================================================
    // Pure gates
    // ===================================================================

    #[test]
    fn step_scratch_shapes_match_only_step_names() {
        for name in [
            "sta-6421",
            "sta-6421.tar.gz",
            "judge-9661.json",
            "builder-6940.x",
            "squad-6940-dir",
            "loom-7456-check.log",
            "role_1-2",
        ] {
            assert!(is_step_scratch_name(name), "{name}");
        }
        for reserved in [
            "repo",
            "work",
            "cache",
            "identity.json",
            ".identity",
            ".cloning-x",
            "main",
            "not-step",
            "steps-late",
            "builder-x",
            "-6422",
        ] {
            assert!(!is_step_scratch_name(reserved), "{reserved}");
        }
        assert!(is_tmp_step_name("doctor-6422-tmp"));
        assert!(is_tmp_step_name("curator-repro-tmp"));
        assert!(!is_tmp_step_name("tmp"));
        assert!(!is_tmp_step_name("work"));
    }

    /// #17174: the directory a job's step scratch lives in is a step-scratch
    /// entry directly under the cache root, whatever the role and issue look
    /// like — so the idle pass reclaims one a killed worker leaves behind —
    /// and nothing else is mistaken for it.
    #[test]
    fn a_per_step_scratch_dir_is_a_step_scratch_entry_under_the_cache_root() {
        for (role, issue, id, dir) in [
            (
                Some("builder"),
                Some(17174),
                "1a2b3c4d",
                "/workspace/cache/builder-17174.1a2b3c4d",
            ),
            (Some("sweep-lifecycle"), None, "0a1b", "/workspace/cache/sweep_lifecycle-0.0a1b"),
            (None, Some(7), "ff", "/workspace/cache/step-7.ff"),
            (Some("role_1"), Some(2), "a1b2", "/workspace/cache/role_1-2.a1b2"),
            (Some("!!!"), Some(1), "a/b", "/workspace/cache/___-1.ab"),
            (Some(""), Some(1), "", "/workspace/cache/step-1.0"),
        ] {
            let named = step_scratch_dir(role, issue, id);
            assert_eq!(named, dir);
            let name = Path::new(&named).file_name().unwrap().to_str().unwrap();
            assert!(is_step_scratch_name(name), "{named}");
            assert!(is_step_scratch_dir(super::super::CACHE, &named), "{named}");
        }
        for path in [
            "",
            "/workspace/cache",
            "/workspace/cache/",
            "/workspace/cache/uv",
            "/workspace/cache/builder-x",
            "/workspace/cache/builder-1714.x/y",
            "/workspace/cache/../repo/builder-1.x",
            "/tmp/builder-17174.1a2b3c4d",
            "/workspace/cachex/builder-1.x",
        ] {
            assert!(!is_step_scratch_dir(super::super::CACHE, path), "{path}");
        }
        // The names the filing found filling a seat's `/tmp` are of no shape
        // the lease-end drain matches: that is why they survived it, and why
        // a step's scratch now goes in a directory that goes whole.
        for name in [
            "loom-judge-1414.VITbTlZZ",
            "judge497-release.vWFeYu",
            "tpor574-loom.nUOMhzok",
        ] {
            assert!(!is_step_scratch_name(name), "{name}");
            assert!(!is_tmp_step_name(name), "{name}");
            assert!(!is_step_scratch_dir(super::super::CACHE, &format!("/workspace/cache/{name}")));
        }
    }

    // ===================================================================
    // The periodic-pass fixture: eligible beside dirty / unpublished /
    // open-PR / closed-unmerged siblings. Only the eligible checkout
    // disappears (#14678).
    // ===================================================================

    #[test]
    fn only_the_eligible_checkout_is_removed() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        // Everything a removal needs — so for the dirty sibling, published
        // tip at a merged PR past grace, cleanliness alone preserves it.
        let eligible = volume.worktree("issue-10", true);
        let dirty = volume.worktree("issue-11", true);
        std::fs::write(dirty.join("untracked"), "dirty").unwrap();
        let unpublished = volume.worktree("issue-12", false);
        let open = volume.worktree("issue-13", true);
        let closed_unmerged = volume.worktree("issue-14", true);
        let within_grace = volume.worktree("issue-15", true);

        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            match branch {
                "feature/issue-10" | "feature/issue-11" => PrAtHead::Merged(merged_days_ago(30)),
                "feature/issue-13" => PrAtHead::Open,
                "feature/issue-14" => PrAtHead::ClosedNoMerge,
                "feature/issue-15" => PrAtHead::Merged(merged_days_ago(0)),
                _ => PrAtHead::NoPr,
            }
        };
        let outcome = pass(&volume.root, &args(0, 3600), &lookup, Utc::now()).unwrap();

        assert!(!eligible.exists(), "the eligible checkout must disappear");
        assert!(dirty.exists(), "dirty is preserved by cleanliness alone");
        assert!(unpublished.exists(), "unpublished is preserved");
        assert!(open.exists(), "an open PR is preserved");
        assert!(closed_unmerged.exists(), "closed-unmerged is preserved");
        assert!(within_grace.exists(), "merged inside the grace window is preserved");

        assert_eq!(outcome.worktrees_removed, 1);
        assert_eq!(outcome.worktrees_failed, 0);
        assert_eq!(outcome.worktrees_scanned, 6);
        let reasons = outcome.preserved.join("\n");
        assert!(reasons.contains("uncommitted changes in worktree"), "{reasons}");
        assert!(reasons.contains("unpushed commits on HEAD"), "{reasons}");
        assert!(reasons.contains("PR still open"), "{reasons}");
        assert!(reasons.contains("PR closed without merging"), "{reasons}");
        assert!(reasons.contains("merged PR grace period not passed"), "{reasons}");
        // The branch ref and its commits survive the checkout's removal.
        assert!(
            raw_git(&volume.repo(), &["rev-parse", "--verify", "refs/heads/feature/issue-10"])
                .len()
                == 40
        );
    }

    /// PR-fetch residue shadowing a merged branch: the pass must hand the
    /// branch's true name to the PR lookup (so the checkout is reclaimed),
    /// skip a detached sibling, and leave every ref it does not own — the
    /// branch ref and the residue — exactly where it was (#15027).
    #[test]
    fn residue_shadowed_worktrees_pass_their_true_branch_to_the_pr_lookup() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let shadowed = volume.worktree("issue-344", true);
        let detached = volume.repo().join(".loom/worktrees").join("detached");
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "add",
                "--detach",
                detached.to_string_lossy().as_ref(),
            ],
        );
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "refs/heads/feature/issue-344"]);
        raw_git(&repo, &["update-ref", "refs/feature/issue-344", &tip]);
        raw_git(&repo, &["update-ref", "refs/remotes/feature/issue-344", &tip]);
        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            if branch == "feature/issue-344" {
                PrAtHead::Merged(merged_days_ago(30))
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(&volume.root, &args(0, 0), &lookup, Utc::now()).unwrap();
        assert!(!shadowed.exists(), "the shadowed checkout is reclaimed by its true name");
        assert!(detached.exists(), "a detached worktree is never a candidate");
        assert_eq!(outcome.worktrees_removed, 1);
        let reasons = outcome.preserved.join("\n");
        assert!(reasons.contains("detached HEAD (unnamed work)"), "{reasons}");
        assert!(
            raw_git(&repo, &["rev-parse", "--verify", "refs/heads/feature/issue-344"]).len() == 40,
            "the branch ref survives the checkout's removal"
        );
        assert_eq!(raw_git(&repo, &["rev-parse", "refs/feature/issue-344"]), tip);
        assert_eq!(raw_git(&repo, &["rev-parse", "refs/remotes/feature/issue-344"]), tip);
    }

    #[test]
    fn main_checkout_and_foreign_worktrees_are_never_candidates() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        // A worktree the clone knows about but that lives outside the volume
        // (a host path): preserved, never followed.
        let outside = volume._temp.path().join("outside-wt");
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "add",
                "-b",
                "feature/issue-20",
                outside.to_string_lossy().as_ref(),
            ],
        );
        raw_git(
            &outside,
            &[
                "push",
                volume.remote.to_string_lossy().as_ref(),
                "feature/issue-20",
            ],
        );
        raw_git(&outside, &["fetch", "origin"]);
        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            if branch == "feature/issue-20" {
                PrAtHead::Merged(merged_days_ago(30))
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(&volume.root, &args(0, 0), &lookup, Utc::now()).unwrap();
        assert_eq!(outcome.worktrees_removed, 0);
        assert!(outside.exists());
        assert!(outcome
            .preserved
            .iter()
            .any(|r| r.contains("outside the private volume")));
    }

    // ===================================================================
    // Loom-managed detached review checkouts (#17485)
    // ===================================================================

    /// The marker `pr-worktree.sh` writes into a review checkout it made
    /// for `pr`.
    fn write_review_marker(path: &Path, pr: u64) {
        std::fs::write(
            path.join(".loom-managed"),
            format!(
                "# Loom-managed worktree marker\n# Created by .loom/scripts/pr-worktree.sh\n\
                 # PR: {pr}\n# Removing this file makes Loom treat the worktree as user-owned \
                 and refuse\n# to clean it up automatically.\n"
            ),
        )
        .unwrap();
    }

    /// Add `pattern` to a clone's local ignore list, the way a Loom
    /// install's `.gitignore` block already ignores its own markers.
    fn ignore_locally(clone: &Path, pattern: &str) {
        let exclude = clone.join(".git/info/exclude");
        let mut rules = std::fs::read_to_string(&exclude).unwrap_or_default();
        if !rules.lines().any(|rule| rule == pattern) {
            rules.push_str(pattern);
            rules.push('\n');
            std::fs::write(&exclude, rules).unwrap();
        }
    }

    /// A detached checkout `name` under `clone`'s `.loom/worktrees`, at
    /// `sha`, carrying the review marker for `pr`: the shape
    /// `pr-worktree.sh` leaves when the PR's branch is checked out
    /// elsewhere. Its marker is ignored, as in a Loom install, so the
    /// checkout is clean to `git status`.
    fn detached_review_checkout(clone: &Path, name: &str, sha: &str, pr: u64) -> PathBuf {
        let path = clone.join(".loom/worktrees").join(name);
        raw_git(
            clone,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_string_lossy().as_ref(),
                sha,
            ],
        );
        write_review_marker(&path, pr);
        ignore_locally(clone, ".loom-managed");
        path
    }

    #[test]
    fn reclaim_keeps_parents_of_registered_checkouts_even_across_clones() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let (other, _, _) = volume.additional_clone("other");
        ignore_locally(&repo, ".loom/worktrees/");

        let mut nested = Vec::new();
        for (name, owner) in [("parent-same", &repo), ("parent-other", &other)] {
            let parent = detached_review_checkout(&repo, name, &tip, 99);
            let child = parent.join(".loom/worktrees/draft");
            raw_git(
                owner,
                &[
                    "worktree",
                    "add",
                    "--lock",
                    "--detach",
                    child.to_str().unwrap(),
                ],
            );
            std::fs::write(child.join("draft"), "unpublished draft").unwrap();
            assert!(raw_git(&parent, &["status", "--porcelain"]).is_empty());
            nested.push((owner, parent, child));
        }

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, _| panic!("a parent or its locked child reached the forge"),
            Utc::now(),
        )
        .unwrap();

        assert_eq!((outcome.worktrees_removed, outcome.worktrees_failed), (0, 0));
        assert_eq!(
            outcome
                .preserved
                .iter()
                .filter(|p| *p == "contains a registered worktree")
                .count(),
            2
        );
        let parents = repository::worktree_entries(&repo).unwrap();
        for (owner, parent, child) in nested {
            assert!(parent.is_dir() && child.is_dir());
            assert_eq!(std::fs::read_to_string(child.join("draft")).unwrap(), "unpublished draft");
            assert!(parents.iter().any(|entry| entry.path == parent));
            assert!(repository::worktree_entries(owner)
                .unwrap()
                .iter()
                .any(|entry| entry.path == child && entry.locked));
        }
    }

    #[test]
    fn bare_owner_protects_its_nested_checkout_without_blocking_other_reviews() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let (host, record, _) = volume.additional_clone("host");
        let host_tip = raw_git(&host, &["rev-parse", "HEAD"]);
        let parent = detached_review_checkout(&host, "parent", &host_tip, 99);
        let child = parent.join(".loom/worktrees/draft");
        let bare = volume.root.join("work/team.git");
        raw_git(&repo, &["clone", "--bare", ".", bare.to_str().unwrap()]);
        raw_git(
            &bare,
            &[
                "worktree",
                "add",
                "--lock",
                "--detach",
                child.to_str().unwrap(),
            ],
        );
        std::fs::write(child.join("draft"), "local draft").unwrap();
        ignore_locally(&host, ".loom/worktrees/");
        let control = detached_review_checkout(&repo, "finished", &tip, 100);
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(60));

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, pr, _| {
                assert_eq!(pr, 100, "the parent of a locked checkout reached the forge");
                PrAtHead::Merged(merged_days_ago(30))
            },
            now,
        )
        .unwrap();

        assert!(!outcome.inspection_incomplete(), "{outcome:?}");
        assert_eq!(outcome.worktrees_removed, 1);
        assert!(!control.exists());
        assert!(host.join("fixture").is_file() && record.is_file());
        assert!(parent.is_dir());
        assert_eq!(std::fs::read_to_string(child.join("draft")).unwrap(), "local draft");
        assert!(repository::worktree_entries(&host)
            .unwrap()
            .iter()
            .any(|w| w.path == parent));
        assert!(repository::worktree_entries(&bare)
            .unwrap()
            .iter()
            .any(|w| w.path == child && w.locked));
    }

    #[test]
    fn clone_eviction_keeps_foreign_registered_worktrees_after_reaping_its_own() {
        let _fork = super::super::tests::fork_guard();
        for already_evicted in [false, true] {
            let volume = Volume::new();
            let (clone, record, _) = volume.additional_clone("host");
            let (control, control_record, _) = volume.additional_clone("control");
            let now = Utc::now();
            for (repo, record) in [(&clone, &record), (&control, &control_record)] {
                if already_evicted {
                    let entries = repository::working_tree_entries(repo).unwrap();
                    repository::evict_working_tree(repo, &entries).unwrap();
                }
                ignore_locally(repo, ".loom/worktrees/");
                let tip = raw_git(repo, &["rev-parse", "HEAD"]);
                detached_review_checkout(repo, "finished", &tip, 99);
                set_mtime(record, now - Duration::days(60));
            }
            // This sibling is hosted in the idle clone, but only the primary
            // clone knows its registration. The host clone's status is clean.
            let locked = clone.join(".loom/worktrees/locked");
            raw_git(
                &volume.repo(),
                &[
                    "worktree",
                    "add",
                    "--lock",
                    "--detach",
                    locked.to_str().unwrap(),
                ],
            );
            std::fs::write(locked.join("draft"), "unpublished draft").unwrap();
            assert!(repository::worktree_status(&clone).unwrap().is_empty());

            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| panic!("unexpected branch lookup"),
                &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
                now,
            )
            .unwrap();

            assert_eq!(outcome.worktrees_removed, 2, "{outcome:?}");
            assert_eq!(outcome.preserved, ["worktree locked (in use)"]);
            assert!(!clone.join(".loom/worktrees/finished").exists());
            assert_eq!(repository::worktree_entries(&clone).unwrap().len(), 1);
            assert_eq!(std::fs::read_to_string(locked.join("draft")).unwrap(), "unpublished draft");
            assert!(repository::worktree_entries(&volume.repo())
                .unwrap()
                .iter()
                .any(|entry| entry.path == locked && entry.locked));
            assert!(record.is_file());
            if already_evicted {
                assert_eq!(outcome.clones_removed, 1, "{outcome:?}");
                assert_eq!(outcome.clones_preserved, ["linked worktree in use (work/host)"]);
                assert!(!control.exists() && !control_record.exists());
            } else {
                assert_eq!(outcome.trees_removed, 1, "{outcome:?}");
                assert_eq!(outcome.trees_preserved, ["linked worktree in use (work/host)"]);
                assert!(clone.join("fixture").is_file());
                assert!(materialized_entries(&control).is_empty());
            }
        }
    }

    #[test]
    fn clean_worktrees_with_private_refs_are_preserved_at_a_merged_tip() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let mut saved = Vec::new();
        for (name, reference) in [
            ("review", "refs/worktree/saved-review"),
            ("bisect-ref", "refs/bisect/saved-review"),
            ("rewritten-ref", "refs/rewritten/saved-review"),
        ] {
            let checkout = detached_review_checkout(&repo, name, &tip, 99);
            raw_git(&checkout, &["commit", "--allow-empty", "-m", name]);
            let unpublished = raw_git(&checkout, &["rev-parse", "HEAD"]);
            assert_ne!(unpublished, tip);
            raw_git(&checkout, &["update-ref", reference, &unpublished]);
            raw_git(&checkout, &["switch", "--detach", &tip]);
            assert!(raw_git(&checkout, &["status", "--porcelain"]).is_empty());
            assert!(!crate::primary_checkout_reaper::in_special_git_state(&checkout));
            saved.push((checkout, format!("worktrees/{name}/{reference}"), unpublished));
        }
        let attached = volume.worktree("attached", true);
        let reference = "refs/worktree/saved-attached";
        raw_git(&attached, &["update-ref", reference, &saved[0].2]);
        saved.push((attached, format!("worktrees/attached/{reference}"), saved[0].2.clone()));
        let control = detached_review_checkout(&repo, "control", &tip, 100);

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("a worktree with private refs reached the forge"),
            &|_, _, pr, sha| {
                assert_eq!(pr, 100);
                assert_eq!(sha, tip);
                PrAtHead::Merged(merged_days_ago(30))
            },
            Utc::now(),
        )
        .unwrap();

        assert_eq!(outcome.worktrees_removed, 1, "{outcome:?}");
        assert_eq!(outcome.preserved, ["worktree-local refs present"; 4]);
        assert!(!control.exists());
        let registrations = repository::worktree_entries(&repo).unwrap();
        for (checkout, reference, unpublished) in saved {
            assert!(checkout.is_dir());
            assert!(registrations.iter().any(|entry| entry.path == checkout));
            assert_eq!(raw_git(&repo, &["rev-parse", "--verify", &reference]), unpublished);
        }
    }

    /// The administration directory of the linked checkout at `path`.
    fn admin_dir(checkout: &Path) -> PathBuf {
        PathBuf::from(raw_git(checkout, &["rev-parse", "--absolute-git-dir"]))
    }

    /// #17513: `for-each-ref` lists neither a root-level ref nor a reflog
    /// entry, and a non-forced `git worktree remove` deletes the directory
    /// holding both. A draft named only by `ORIG_HEAD`, only by a custom
    /// `SAVED_HEAD`, or only by a reflog entry each keeps an otherwise
    /// eligible checkout past two passes — each on its own, so one cannot
    /// mask a failure to detect another — and stays readable through its
    /// name. A checkout whose metadata names published work only still goes.
    #[test]
    fn root_refs_and_reflogs_keep_an_otherwise_eligible_checkout() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);

        // A detached managed checkout at `tip` that committed a draft and
        // reset away from it; `keep` decides what still names the draft.
        let drafted = |name: &str, keep: fn(&Path, &str)| -> (PathBuf, String) {
            let checkout = detached_review_checkout(&repo, name, &tip, 99);
            raw_git(&checkout, &["commit", "-q", "--allow-empty", "-m", "draft"]);
            let draft = raw_git(&checkout, &["rev-parse", "HEAD"]);
            raw_git(&checkout, &["reset", "-q", "--hard", &tip]);
            assert_eq!(raw_git(&checkout, &["rev-parse", "HEAD"]), tip);
            assert!(raw_git(&checkout, &["status", "--porcelain"]).is_empty());
            keep(&admin_dir(&checkout), &draft);
            (checkout, draft)
        };
        let orig_only = drafted("orig-only", |admin, draft| {
            assert_eq!(
                std::fs::read_to_string(admin.join("ORIG_HEAD"))
                    .unwrap()
                    .trim(),
                draft
            );
            std::fs::remove_dir_all(admin.join("logs")).unwrap();
        });
        let saved_only = drafted("saved-only", |admin, draft| {
            std::fs::write(admin.join("SAVED_HEAD"), format!("{draft}\n")).unwrap();
            std::fs::remove_file(admin.join("ORIG_HEAD")).unwrap();
            std::fs::remove_dir_all(admin.join("logs")).unwrap();
        });
        let reflog_only = drafted("reflog-only", |admin, _| {
            std::fs::remove_file(admin.join("ORIG_HEAD")).unwrap();
        });
        assert_eq!(raw_git(&reflog_only.0, &["rev-parse", "HEAD@{1}"]), reflog_only.1);
        let kept = [
            (&orig_only.0, "unpublished work in worktree root ref ORIG_HEAD"),
            (&saved_only.0, "unpublished work in worktree root ref SAVED_HEAD"),
            (&reflog_only.0, "unpublished work in worktree reflog"),
        ];
        for round in ["control", "control-again"] {
            // Ordinary Git metadata: `ORIG_HEAD` and `FETCH_HEAD` naming
            // published commits, a stale lock and a reflog of published
            // history.
            let control = detached_review_checkout(&repo, round, &tip, 100);
            let admin = admin_dir(&control);
            std::fs::write(admin.join("ORIG_HEAD"), format!("{tip}\n")).unwrap();
            std::fs::write(admin.join("FETCH_HEAD"), format!("{tip}\t\tbranch 'main' of origin\n"))
                .unwrap();
            std::fs::write(admin.join("index.lock"), "").unwrap();

            let asked: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(Vec::new());
            let by_number = |_: &Path, _: &str, pr: u64, sha: &str| -> PrAtHead {
                asked.borrow_mut().push(pr);
                assert_eq!(sha, tip);
                match pr {
                    99 | 100 => PrAtHead::Merged(merged_days_ago(30)),
                    _ => PrAtHead::NoPr,
                }
            };
            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                &by_number,
                Utc::now(),
            )
            .unwrap();

            assert_eq!(
                (outcome.worktrees_removed, outcome.worktrees_failed),
                (1, 0),
                "{outcome:?}"
            );
            assert!(!control.exists(), "a checkout naming published work only still goes");
            let notes: std::collections::BTreeMap<String, &str> = outcome
                .checkouts
                .iter()
                .map(|note| (note.path.clone(), note.reason.as_str()))
                .collect();
            for (path, reason) in &kept {
                let id = relative(&volume.root, path);
                assert_eq!(notes.get(&id).copied(), Some(*reason), "{outcome:?}");
            }
            assert_eq!(
                *asked.borrow(),
                [100],
                "a checkout holding a draft never reaches the forge"
            );
            let registrations = repository::worktree_entries(&repo).unwrap();
            for path in kept.iter().map(|(path, _)| path) {
                assert!(path.is_dir(), "{} must stay", path.display());
                assert!(registrations.iter().any(|entry| entry.path == **path));
            }
            assert_eq!(raw_git(&orig_only.0, &["rev-parse", "ORIG_HEAD"]), orig_only.1);
            assert_eq!(raw_git(&saved_only.0, &["rev-parse", "SAVED_HEAD"]), saved_only.1);
            assert_eq!(raw_git(&reflog_only.0, &["rev-parse", "HEAD@{1}"]), reflog_only.1);
            for (_, draft) in [&orig_only, &saved_only, &reflog_only] {
                assert_eq!(raw_git(&repo, &["cat-file", "-t", draft]), "commit");
            }
        }
    }

    #[test]
    fn a_worktree_origin_override_cannot_vouch_for_a_saved_draft() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let checkout = detached_review_checkout(&repo, "saved", &tip, 99);
        let other = volume._temp.path().join("other.git");
        raw_git(&repo, &["init", "--bare", other.to_str().unwrap()]);
        raw_git(&checkout, &["commit", "--allow-empty", "-m", "draft"]);
        let draft = raw_git(&checkout, &["rev-parse", "HEAD"]);
        raw_git(&checkout, &["push", other.to_str().unwrap(), "HEAD:refs/heads/draft"]);
        raw_git(&checkout, &["reset", "--hard", &tip]);
        raw_git(&checkout, &["update-ref", "SAVED_HEAD", &draft]);
        let admin = admin_dir(&checkout);
        std::fs::remove_file(admin.join("ORIG_HEAD")).unwrap();
        std::fs::remove_dir_all(admin.join("logs")).unwrap();

        raw_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        // Give the main checkout and the linked checkout separate fetch URLs.
        raw_git(&repo, &["config", "--unset-all", "remote.origin.url"]);
        raw_git(
            &repo,
            &[
                "config",
                "--worktree",
                "remote.origin.url",
                volume.remote.to_str().unwrap(),
            ],
        );
        raw_git(
            &checkout,
            &[
                "config",
                "--worktree",
                "remote.origin.url",
                other.to_str().unwrap(),
            ],
        );
        assert_eq!(
            raw_git(&repo, &["remote", "get-url", "origin"]),
            volume.remote.to_str().unwrap()
        );
        assert!(raw_git(&checkout, &["ls-remote", "--refs", "origin"]).contains(&draft));
        assert!(!raw_git(&repo, &["ls-remote", "--refs", "origin"]).contains(&draft));

        let reclaim = || {
            pass_with_lookups(
                &volume.root,
                &args(0, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                &|_, _, _, sha| {
                    assert_eq!(sha, tip);
                    PrAtHead::Merged(merged_days_ago(30))
                },
                Utc::now(),
            )
            .unwrap()
        };
        let outcome = reclaim();
        assert_eq!(outcome.worktrees_removed, 0, "{outcome:?}");
        assert_eq!(outcome.preserved, ["unpublished work in worktree root ref SAVED_HEAD"]);
        assert_eq!(raw_git(&checkout, &["rev-parse", "SAVED_HEAD"]), draft);

        let refspec = format!("{draft}:refs/heads/draft");
        raw_git(&repo, &["push", volume.remote.to_str().unwrap(), &refspec]);
        let published = reclaim();
        assert_eq!(published.worktrees_removed, 1, "{published:?}");
        assert!(!checkout.exists());
    }

    /// #17513: an administration-directory entry that could name work and
    /// cannot be classified or read keeps an otherwise eligible checkout
    /// with a bounded reason — an unknown directory, a file that is no ref,
    /// a symlink, a FIFO and an oversized entry alike, and whatever its name
    /// is, of which the reason carries at most a bounded part.
    #[test]
    fn an_unreadable_worktree_metadata_entry_keeps_the_checkout_with_a_bounded_reason() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let kept = [
            (
                "unknown-dir",
                "worktree metadata unreadable (mystery: an unrecognized directory)",
            ),
            ("not-a-ref", "worktree metadata unreadable (SAVED: no object name in it)"),
            ("symlink", "worktree metadata unreadable (LINK_HEAD: a symbolic link)"),
            ("fifo", "worktree metadata unreadable (FIFO_HEAD: not a regular file)"),
            ("oversized", "worktree metadata unreadable (BIG_HEAD: too large)"),
        ];
        let mut paths = Vec::new();
        for (name, _) in &kept {
            let checkout = detached_review_checkout(&repo, name, &tip, 99);
            let admin = admin_dir(&checkout);
            match *name {
                "unknown-dir" => std::fs::create_dir(admin.join("mystery")).unwrap(),
                "not-a-ref" => std::fs::write(admin.join("SAVED"), "not a ref\n").unwrap(),
                "symlink" => {
                    std::os::unix::fs::symlink(repo.join(".git/HEAD"), admin.join("LINK_HEAD"))
                        .unwrap()
                }
                "fifo" => {
                    let path =
                        std::ffi::CString::new(admin.join("FIFO_HEAD").to_str().unwrap()).unwrap();
                    // A FIFO at a ref's path is the shape the read refuses.
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
                _ => std::fs::write(admin.join("BIG_HEAD"), "x".repeat(1024 * 1024 + 1)).unwrap(),
            }
            paths.push(checkout);
        }
        let long = detached_review_checkout(&repo, "long-name", &tip, 99);
        std::fs::write(admin_dir(&long).join("L".repeat(200)), "x").unwrap();
        let control = detached_review_checkout(&repo, "control", &tip, 100);

        let asked: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(Vec::new());
        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            &|_, _, pr, _| {
                asked.borrow_mut().push(pr);
                PrAtHead::Merged(merged_days_ago(30))
            },
            Utc::now(),
        )
        .unwrap();

        assert_eq!((outcome.worktrees_removed, outcome.worktrees_failed), (1, 0), "{outcome:?}");
        assert!(!control.exists());
        assert_eq!(*asked.borrow(), [100]);
        let reason = |path: &Path| {
            let id = relative(&volume.root, path);
            outcome
                .checkouts
                .iter()
                .find(|note| note.path == id)
                .unwrap_or_else(|| panic!("no note for {id}"))
                .reason
                .clone()
        };
        for (path, (name, expected)) in paths.iter().zip(&kept) {
            assert!(path.is_dir(), "{name} must stay");
            assert_eq!(reason(path), *expected, "{name}");
        }
        let long_reason = reason(&long);
        assert!(long.is_dir());
        assert!(
            long_reason.starts_with(&format!("worktree metadata unreadable ({}…", "L".repeat(64)))
        );
        assert!(long_reason.len() < 64 + 60, "{long_reason}");
    }

    #[test]
    fn reclaim_preserves_tracked_edits_hidden_by_the_worktree_index() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let attached = volume.worktree("attached", true);
        let assumed = detached_review_checkout(&repo, "assumed", &tip, 99);
        let skipped = detached_review_checkout(&repo, "skipped", &tip, 99);
        let clean = detached_review_checkout(&repo, "clean", &tip, 99);
        for (checkout, flag) in [
            (&attached, "--assume-unchanged"),
            (&assumed, "--assume-unchanged"),
            (&skipped, "--skip-worktree"),
        ] {
            raw_git(checkout, &["update-index", flag, "--", "fixture"]);
            std::fs::write(checkout.join("fixture"), "local edit").unwrap();
            assert!(repository::worktree_status(checkout).unwrap().is_empty());
        }

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            &|_, _, _, sha| {
                assert_eq!(sha, tip);
                PrAtHead::Merged(merged_days_ago(30))
            },
            Utc::now(),
        )
        .unwrap();

        assert!(!clean.exists());
        let registrations = repository::worktree_entries(&repo).unwrap();
        for checkout in [attached, assumed, skipped] {
            assert_eq!(std::fs::read_to_string(checkout.join("fixture")).unwrap(), "local edit");
            assert!(registrations.iter().any(|entry| entry.path == checkout));
            assert!(outcome.checkouts.iter().any(|note| {
                note.path == relative(&volume.root, &checkout)
                    && note.disposition == PRESERVED
                    && note.reason == "Git index flags can hide tracked changes"
            }));
        }
        assert_eq!((outcome.worktrees_removed, outcome.worktrees_failed), (1, 0));
    }

    #[test]
    fn unrecorded_non_clone_entries_do_not_block_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("repo")).unwrap();
        std::fs::create_dir_all(root.path().join("work/notes")).unwrap();
        std::fs::write(root.path().join("work/README"), "notes").unwrap();
        assert!(volume_inventory(root.path(), "fixture")
            .unwrap()
            .clones
            .is_empty());
    }

    #[test]
    fn invalid_clone_identity_stops_the_inventory_before_any_worktree_decisions() {
        let _fork = super::super::tests::fork_guard();
        for invalid in [
            "missing",
            "malformed",
            "account",
            "protocol",
            "oversize",
            "symlink",
            "fifo",
        ] {
            let volume = Volume::new();
            let repo = volume.repo();
            let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
            let (other, record, _) = volume.additional_clone("other");
            ignore_locally(&repo, ".loom/worktrees/");
            let parent = detached_review_checkout(&repo, "parent", &tip, 99);
            let child = parent.join(".loom/worktrees/child");
            raw_git(
                &other,
                &[
                    "worktree",
                    "add",
                    "--lock",
                    "--detach",
                    child.to_str().unwrap(),
                ],
            );
            std::fs::write(child.join("draft"), "unpublished draft").unwrap();
            let eligible = detached_review_checkout(&repo, "eligible", &tip, 100);
            let mut identity: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            match invalid {
                "missing" => std::fs::remove_file(&record).unwrap(),
                "malformed" => std::fs::write(&record, "{").unwrap(),
                "account" | "protocol" => {
                    identity[invalid] = serde_json::json!("foreign");
                    std::fs::write(&record, identity.to_string()).unwrap();
                }
                "oversize" => {
                    std::fs::write(&record, format!("{identity}{}", " ".repeat(65536))).unwrap()
                }
                "symlink" => {
                    let elsewhere = volume._temp.path().join("identity.json");
                    std::fs::rename(&record, &elsewhere).unwrap();
                    std::os::unix::fs::symlink(elsewhere, &record).unwrap();
                }
                "fifo" => {
                    std::fs::remove_file(&record).unwrap();
                    assert!(Command::new("mkfifo")
                        .arg(&record)
                        .status()
                        .unwrap()
                        .success());
                }
                _ => unreachable!(),
            }

            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| panic!("unexpected branch lookup"),
                &|_, _, _, _| panic!("an incomplete inventory reached the forge"),
                Utc::now(),
            )
            .unwrap();

            assert_eq!(outcome.worktrees_scanned, 0, "{invalid}: {outcome:?}");
            assert_eq!(outcome.trees_scanned + outcome.clones_scanned, 0);
            let error = outcome.inspection_error.as_deref().unwrap();
            assert!(error.starts_with("work/other: "), "{invalid}: {error}");
            if invalid == "missing" {
                assert_eq!(error, "work/other: clone identity record missing");
            }
            assert_eq!(outcome.inspection_phase(), Some(InspectionPhase::Reap));
            assert!(outcome.inspection_incomplete());
            assert!(parent.is_dir() && eligible.is_dir());
            assert!(repository::worktree_entries(&repo)
                .unwrap()
                .iter()
                .any(|entry| entry.path == parent));
            assert_eq!(std::fs::read_to_string(child.join("draft")).unwrap(), "unpublished draft");
            assert!(repository::worktree_entries(&other)
                .unwrap()
                .iter()
                .any(|entry| entry.path == child && entry.locked));
        }
    }

    #[test]
    fn primary_clone_account_mismatch_stops_before_pr_lookup() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let checkout = detached_review_checkout(&repo, "review", &tip, 99);
        let mut args = args(0, 0);
        args.account = "another-account".into();

        let outcome = pass_with_lookups(
            &volume.root,
            &args,
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, _| panic!("a foreign account reached the forge"),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(outcome.worktrees_removed, 0);
        assert!(checkout.is_dir());
        assert!(outcome
            .inspection_error
            .as_deref()
            .unwrap()
            .starts_with("repo: private clone identity mismatch"));
        assert_eq!(outcome.inspection_phase(), Some(InspectionPhase::Reap));
    }

    #[test]
    fn a_clean_detached_review_checkout_with_a_paused_bisect_stays() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let checkout = detached_review_checkout(&repo, "bisect", &tip, 99);
        raw_git(&checkout, &["bisect", "start"]);
        raw_git(&checkout, &["bisect", "bad"]);
        assert_eq!(raw_git(&checkout, &["rev-parse", "HEAD"]), tip);
        assert!(raw_git(&checkout, &["status", "--porcelain"]).is_empty());
        let git_dir = raw_git(&checkout, &["rev-parse", "--absolute-git-dir"]);
        let bisect_log = Path::new(&git_dir).join("BISECT_LOG");
        let saved = std::fs::read(&bisect_log).unwrap();

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, sha| {
                assert_eq!(sha, tip);
                PrAtHead::Merged(merged_days_ago(30))
            },
            Utc::now(),
        )
        .unwrap();

        assert_eq!(outcome.preserved, ["Git operation in progress"]);
        assert_eq!(std::fs::read(bisect_log).unwrap(), saved);
        assert!(repository::worktree_entries(&repo)
            .unwrap()
            .iter()
            .any(|entry| entry.path == checkout));
    }

    #[test]
    fn reclaim_only_uses_a_local_untracked_unambiguous_review_marker() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let mut checkouts = Vec::new();
        for name in ["symlink", "tracked", "oversize", "duplicate", "fifo"] {
            let checkout = detached_review_checkout(&repo, name, &tip, 99);
            let marker = checkout.join(MANAGED_MARKER);
            let text = std::fs::read_to_string(&marker).unwrap();
            match name {
                "symlink" => {
                    let elsewhere = volume._temp.path().join("marker");
                    std::fs::rename(&marker, &elsewhere).unwrap();
                    std::os::unix::fs::symlink(elsewhere, &marker).unwrap();
                }
                "tracked" => {
                    raw_git(&checkout, &["add", "-f", MANAGED_MARKER]);
                    raw_git(&checkout, &["commit", "-m", "track the marker"]);
                }
                "oversize" => std::fs::write(
                    &marker,
                    format!("{text}{}", "x".repeat(MARKER_READ_LIMIT as usize)),
                )
                .unwrap(),
                "duplicate" => {
                    std::fs::write(&marker, text.replace("# PR: 99\n", "# PR: 99\n# PR: 100\n"))
                        .unwrap()
                }
                "fifo" => {
                    std::fs::remove_file(&marker).unwrap();
                    assert!(Command::new("mkfifo")
                        .arg(&marker)
                        .status()
                        .unwrap()
                        .success());
                }
                _ => unreachable!(),
            }
            checkouts.push(checkout);
        }

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, _| panic!("invalid marker reached the forge"),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(outcome.preserved, vec!["detached HEAD (unnamed work)"; checkouts.len()]);
        assert!(checkouts.iter().all(|path| path.is_dir()));
    }

    #[test]
    fn reclaim_checks_the_current_origin_before_the_forge_lookup() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let checkout = detached_review_checkout(&repo, "review", &tip, 99);

        for (command, reason) in [
            (
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.com/fork/widget",
                ][..],
                "clone origin differs from its recorded repository",
            ),
            (&["remote", "remove", "origin"][..], "clone origin unreadable"),
        ] {
            raw_git(&repo, command);
            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| panic!("unexpected branch lookup"),
                &|_, _, _, _| panic!("unverified repository reached the forge"),
                Utc::now(),
            )
            .unwrap();
            assert_eq!(outcome.preserved, [reason]);
            assert!(checkout.is_dir());
        }
    }

    /// #17485: a Loom-managed detached review checkout is reaped — its
    /// directory and its Git registration alike — once the forge confirms
    /// its PR merged in the clone's own repository at exactly the
    /// checked-out SHA, past grace. Under the primary clone and under a
    /// nested `work/<clone>`, whatever the directory is called, with
    /// ignored build output beside the marker, and from a source branch that
    /// exists nowhere anymore: the PR is asked for by number, and nothing
    /// but the checkout goes. An attached checkout is still judged by its
    /// branch, whatever its directory is called.
    #[test]
    fn a_managed_detached_review_checkout_is_reaped_once_its_pr_is_confirmed_merged() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let primary_repository = volume.remote.to_string_lossy().into_owned();

        // A published feature branch whose PR merged and whose source
        // branch has since been deleted, on the remote and in the clone.
        let source = volume.worktree("gone-source", true);
        let gone_sha = raw_git(&source, &["rev-parse", "HEAD"]);
        raw_git(
            &repo,
            &[
                "worktree",
                "remove",
                "--force",
                source.to_string_lossy().as_ref(),
            ],
        );
        raw_git(&repo, &["branch", "-D", "feature/gone-source"]);
        raw_git(&volume.remote, &["branch", "-D", "feature/gone-source"]);
        for clone in [&repo, &volume.remote] {
            assert!(!git_out(
                clone,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "refs/heads/feature/gone-source"
                ]
            )
            .status
            .success());
        }

        let gone = detached_review_checkout(&repo, "pr-99", &gone_sha, 99);
        ignore_locally(&repo, "target/");
        std::fs::create_dir_all(gone.join("target/debug")).unwrap();
        std::fs::write(gone.join("target/debug/blob"), "8.3 GB").unwrap();
        let (nested, _record, nested_remote) = volume.additional_clone("nested");
        let nested_repository = nested_remote.to_string_lossy().into_owned();
        let nested_sha = raw_git(&nested, &["rev-parse", "HEAD"]);
        let nested_checkout = detached_review_checkout(&nested, "review-100", &nested_sha, 100);
        // Attached checkouts whose directories merely look like reviews':
        // still judged by their branches, one kept and one taken. And an
        // arbitrary detached checkout, which is not this path's either.
        let attached = volume.worktree("pr-101", true);
        let attached_merged = volume.worktree("pr-102", true);
        let adhoc = repo.join(".loom/worktrees").join("adhoc");
        raw_git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                adhoc.to_string_lossy().as_ref(),
                &gone_sha,
            ],
        );

        let by_branch = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            match branch {
                "feature/pr-101" => PrAtHead::Open,
                "feature/pr-102" => PrAtHead::Merged(merged_days_ago(30)),
                _ => PrAtHead::NoPr,
            }
        };
        let asked: std::cell::RefCell<Vec<(PathBuf, String, u64, String)>> =
            std::cell::RefCell::new(Vec::new());
        let by_number = |clone: &Path, repository: &str, pr: u64, tip: &str| -> PrAtHead {
            asked.borrow_mut().push((
                clone.to_path_buf(),
                repository.to_owned(),
                pr,
                tip.to_owned(),
            ));
            match pr {
                99 if tip == gone_sha => PrAtHead::Merged(merged_days_ago(30)),
                100 if tip == nested_sha => PrAtHead::Merged(merged_days_ago(30)),
                _ => PrAtHead::Unknown,
            }
        };

        let outcome =
            pass_with_lookups(&volume.root, &args(0, 3600), &by_branch, &by_number, Utc::now())
                .unwrap();

        assert!(!gone.exists(), "the primary clone's review checkout is gone");
        assert!(!nested_checkout.exists(), "the nested clone's review checkout is gone");
        let listed = |clone: &Path| raw_git(clone, &["worktree", "list", "--porcelain"]);
        assert!(
            !listed(&repo).contains(".loom/worktrees/pr-99"),
            "deregistered under the primary clone"
        );
        assert!(
            !listed(&nested).contains(".loom/worktrees/review-100"),
            "deregistered under the nested clone"
        );
        assert!(adhoc.exists() && attached.exists());
        assert!(!attached_merged.exists(), "an attached `pr-<N>` goes by its branch, as before");
        assert_eq!((outcome.worktrees_removed, outcome.worktrees_failed), (3, 0));

        // One audit record per checkout: the detached ones carry no branch,
        // the attached one its own, each the tip it was confirmed merged at;
        // and the bytes are the three checkouts' alone.
        let record = |path: &str| {
            outcome
                .removed
                .iter()
                .find(|item| item.path == path)
                .unwrap_or_else(|| panic!("no record for {path}"))
        };
        let first = record("repo/.loom/worktrees/pr-99");
        let second = record("work/nested/.loom/worktrees/review-100");
        let third = record("repo/.loom/worktrees/pr-102");
        assert_eq!(outcome.removed.len(), 3);
        for (item, sha, branch) in [
            (first, &gone_sha, None),
            (second, &nested_sha, None),
            (
                third,
                &raw_git(&repo, &["rev-parse", "refs/heads/feature/pr-102"]),
                Some("feature/pr-102"),
            ),
        ] {
            assert_eq!(item.kind, "worktree");
            assert_eq!(item.branch.as_deref(), branch);
            assert_eq!(item.tip.as_deref(), Some(sha.as_str()));
            assert!(item.bytes.is_some_and(|bytes| bytes > 0));
        }
        assert_eq!(
            outcome.bytes,
            first.bytes.unwrap() + second.bytes.unwrap() + third.bytes.unwrap()
        );

        // Nothing but the checkouts went: the deleted branch's commit is
        // still in the clone, the removed attached checkout's branch ref
        // survives its removal, and both clones stand with the primary's
        // record.
        assert_eq!(raw_git(&repo, &["cat-file", "-t", &gone_sha]), "commit");
        assert_eq!(
            raw_git(&repo, &["rev-parse", "--verify", "refs/heads/feature/pr-102"]),
            third.tip.as_deref().unwrap()
        );
        assert!(volume.root.join("identity.json").exists());
        assert!(nested.join(".git").is_dir());

        // What stayed is named with its reason, and the forge was asked by
        // number exactly once per managed checkout, in its own clone's scope.
        let note = |path: &str| {
            outcome
                .checkouts
                .iter()
                .find(|note| note.path == path)
                .unwrap_or_else(|| panic!("no note for {path}"))
        };
        assert_eq!(note("repo/.loom/worktrees/pr-101").reason, "PR still open");
        assert_eq!(note("repo/.loom/worktrees/adhoc").reason, "detached HEAD (unnamed work)");
        assert_eq!(outcome.checkouts.len(), 2);
        assert_eq!(
            *asked.borrow(),
            vec![
                (repo.clone(), primary_repository, 99, gone_sha.clone()),
                (nested.clone(), nested_repository, 100, nested_sha.clone()),
            ]
        );
    }

    /// #17485: uncertain ownership and unpublished work are preserved, each
    /// named with its reason — an arbitrary detached checkout, a `pr-<N>`
    /// directory without the marker, a builder's marker, a marker whose PR
    /// is not this repository's or has moved past this commit, an unreadable
    /// forge answer, an open or a closed-unmerged PR, a merge inside grace,
    /// and a dirty, locked or out-of-volume checkout. Only the last gate
    /// before removal is ever asked of the forge, and only for a managed
    /// checkout inside the volume.
    #[test]
    fn uncertain_detached_checkouts_are_preserved_each_with_its_reason() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let sha = raw_git(&repo, &["rev-parse", "HEAD"]);
        let detached = |name: &str| {
            let path = repo.join(".loom/worktrees").join(name);
            raw_git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    path.to_string_lossy().as_ref(),
                    &sha,
                ],
            );
            path
        };

        let adhoc = detached("adhoc");
        let unmarked = detached("pr-7");
        let issue_marked = detached("pr-8");
        std::fs::write(
            issue_marked.join(".loom-managed"),
            "# Loom-managed worktree marker\n# Created by .loom/scripts/worktree.sh\n\
             # Issue: 8\n# Branch: feature/issue-8\n",
        )
        .unwrap();
        ignore_locally(&repo, ".loom-managed");
        let foreign = detached_review_checkout(&repo, "pr-9", &sha, 9);
        let moved_on = detached_review_checkout(&repo, "pr-10", &sha, 10);
        let unreadable = detached_review_checkout(&repo, "pr-11", &sha, 11);
        let open = detached_review_checkout(&repo, "pr-12", &sha, 12);
        let closed = detached_review_checkout(&repo, "pr-13", &sha, 13);
        let within_grace = detached_review_checkout(&repo, "pr-14", &sha, 14);
        let dirty = detached_review_checkout(&repo, "pr-15", &sha, 15);
        std::fs::write(dirty.join("untracked"), "work in progress").unwrap();
        let locked = detached_review_checkout(&repo, "pr-16", &sha, 16);
        raw_git(&repo, &["worktree", "lock", locked.to_string_lossy().as_ref()]);
        // Managed, clean and merged — but registered from outside the seat
        // volume, which the clone must never remove from.
        let outside = ["outside-a", "outside-b"]
            .map(|parent| volume._temp.path().join(parent).join("outside-review"));
        for path in &outside {
            raw_git(&repo, &["worktree", "add", "--detach", path.to_str().unwrap(), &sha]);
            write_review_marker(path, 17);
        }
        // The control: the same checkout inside the volume does go.
        let eligible = detached_review_checkout(&repo, "pr-99", &sha, 99);

        let asked: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(Vec::new());
        let by_number = |_: &Path, repository: &str, pr: u64, tip: &str| -> PrAtHead {
            assert_eq!(
                repository,
                volume.remote.to_string_lossy().as_ref(),
                "the clone's own repository is the scope"
            );
            assert_eq!(tip, sha, "the checked-out commit is what is asked about");
            asked.borrow_mut().push(pr);
            match pr {
                9 => PrAtHead::Unknown,
                10 => PrAtHead::NoPr,
                11 => PrAtHead::Unknown,
                12 => PrAtHead::Open,
                13 => PrAtHead::ClosedNoMerge,
                14 => PrAtHead::Merged(merged_days_ago(0)),
                99 => PrAtHead::Merged(merged_days_ago(30)),
                other => panic!("the forge was asked about PR {other}"),
            }
        };

        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            &by_number,
            Utc::now(),
        )
        .unwrap();

        let kept = [
            (adhoc.as_path(), "detached HEAD (unnamed work)"),
            (unmarked.as_path(), "detached HEAD (unnamed work)"),
            (issue_marked.as_path(), "detached HEAD (unnamed work)"),
            (foreign.as_path(), "PR status unknown"),
            (moved_on.as_path(), "no merged PR at this commit"),
            (unreadable.as_path(), "PR status unknown"),
            (open.as_path(), "PR still open"),
            (closed.as_path(), "PR closed without merging (not merged)"),
            (within_grace.as_path(), "merged PR grace period not passed"),
            (dirty.as_path(), "uncommitted changes in worktree"),
            (locked.as_path(), "worktree locked (in use)"),
        ];
        for (path, _) in &kept {
            assert!(path.exists(), "{} must stay", path.display());
        }
        assert!(outside.iter().all(|path| path.exists()), "outside checkouts are never removed");
        assert!(!eligible.exists(), "the eligible checkout is the one that goes");
        assert_eq!((outcome.worktrees_removed, outcome.worktrees_failed), (1, 0));

        // Each kept checkout is named with its reason. The outside pair
        // shares a basename but has distinct IDs without host paths.
        let note = |path: &str| {
            outcome
                .checkouts
                .iter()
                .find(|note| note.path == path)
                .unwrap_or_else(|| panic!("no note for {path}"))
        };
        for (path, reason) in kept {
            let name = relative(&volume.root, path);
            let note = note(&name);
            assert_eq!(note.disposition, PRESERVED, "{name}");
            assert_eq!(note.reason, reason, "{name}");
        }
        let external_ids: BTreeSet<_> = outcome
            .checkouts
            .iter()
            .filter(|note| note.reason == "worktree outside the private volume")
            .map(|note| note.path.as_str())
            .collect();
        assert_eq!(external_ids.len(), 2);
        assert!(external_ids
            .iter()
            .all(|id| { id.starts_with("repo/<external-") && id.ends_with(">/outside-review") }));
        assert_eq!(outcome.checkouts.len(), kept.len() + 2);
        assert!(
            outcome
                .checkouts
                .iter()
                .all(|note| { !note.path.starts_with('/') && !note.path.contains("..") }),
            "seat-relative names only: {:?}",
            outcome.checkouts
        );
        assert_eq!(outcome.preserved.len(), outcome.checkouts.len());
        // The forge was asked only about the managed, clean, unlocked,
        // in-volume checkouts: the dirty, locked and outside ones never
        // got as far as a PR, and nothing without a PR marker did either.
        let mut wanted = asked.borrow().clone();
        wanted.sort_unstable();
        assert_eq!(wanted, [9, 10, 11, 12, 13, 14, 99]);
    }

    // ===================================================================
    // The seat report (#17485): every kept checkout named with its reason
    // ===================================================================

    /// #17485: the report tells a removal Git refused from a gate's
    /// preservation. Both an untracked tool cache and an initialized submodule
    /// pass the status gate, but Git declines removal with different causes.
    #[test]
    fn the_report_names_each_kept_checkout_and_tells_a_refusal_from_a_gate() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let open = volume.worktree("issue-40", true);
        let cache_checkout = volume.worktree("issue-41", true);
        let refused = cache_checkout.with_file_name("cache\nrefused");
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "move",
                cache_checkout.to_str().unwrap(),
                refused.to_str().unwrap(),
            ],
        );
        std::fs::create_dir_all(refused.join(".cache")).unwrap();
        std::fs::write(refused.join(".cache/tool"), "cache").unwrap();
        let taken = volume.worktree("issue-42", true);
        let submodule = volume.worktree("issue-43", true);
        raw_git(
            &submodule,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                volume.remote.to_str().unwrap(),
                "module",
            ],
        );
        raw_git(&submodule, &["commit", "-m", "add submodule"]);
        raw_git(&submodule, &["push", "origin", "feature/issue-43"]);
        assert!(raw_git(&submodule, &["status", "--porcelain"]).is_empty());
        let held = crate::fs_util::dir_size_bytes(&taken).unwrap();
        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            match branch {
                "feature/issue-40" => PrAtHead::Open,
                "feature/issue-41" | "feature/issue-42" | "feature/issue-43" => {
                    PrAtHead::Merged(merged_days_ago(30))
                }
                _ => PrAtHead::NoPr,
            }
        };

        let outcome =
            pass_with_lookups(&volume.root, &args(0, 0), &lookup, &no_pr, Utc::now()).unwrap();

        assert!(open.exists() && refused.exists() && submodule.join("module/fixture").is_file());
        assert!(!taken.exists(), "the clean merged checkout is the one that goes");
        assert_eq!(outcome.worktrees_removed, 1);
        assert_eq!(outcome.worktrees_failed, 1);
        assert_eq!(outcome.worktrees_scanned, 4);
        assert_eq!(outcome.bytes, held, "nothing is freed by a removal that failed");
        assert_eq!(outcome.removed.len(), 1, "{:?}", outcome.removed);
        assert_eq!(outcome.removed[0].path, "repo/.loom/worktrees/issue-42");
        assert_eq!(outcome.removed[0].bytes, Some(held));

        let note = |path: &str| {
            outcome
                .checkouts
                .iter()
                .find(|note| note.path == path)
                .unwrap_or_else(|| panic!("no note for {path}"))
        };
        let gate = note("repo/.loom/worktrees/issue-40");
        assert_eq!(gate.disposition, PRESERVED);
        assert_eq!(gate.reason, "PR still open");
        let submodule = note("repo/.loom/worktrees/issue-43");
        assert_eq!(submodule.disposition, PRESERVED);
        let modules_reason =
            "worktree metadata unreadable (modules: a directory that may hold saved work)";
        assert_eq!(submodule.reason, modules_reason);
        let failed = note("repo/.loom/worktrees/cache\nrefused");
        assert_eq!(failed.disposition, REMOVAL_FAILED);
        assert_eq!(
            failed.reason,
            "workspace Git worktree failed (exit status: 128, cause: modified or untracked files); work is retained for recovery"
        );
        assert_eq!(outcome.checkouts.len(), 3);
        // The reason buckets count gates' decisions only.
        assert_eq!(outcome.preserved.len(), 2);
        assert!(outcome.preserved.contains(&gate.reason));
        assert!(outcome.preserved.contains(&submodule.reason));

        // The host line names each kept checkout beside its reason — the
        // refusal with its cause — and the refusal is its own warning.
        let logs = crate::test_log_capture::capture_logs(|| {
            report_seat("agent-1", &outcome, std::time::Duration::from_secs(1));
        });
        let summary = lines_at(&logs, log::Level::Info)
            .into_iter()
            .find(|line| line.contains("removed 1 worktree(s)"))
            .expect("the seat's summary line");
        assert!(summary.contains("repo/.loom/worktrees/issue-40: PR still open (preserved)"));
        assert!(summary
            .contains(&format!("repo/.loom/worktrees/issue-43: {modules_reason} (preserved)")));
        let warnings = lines_at(&logs, log::Level::Warn);
        assert_eq!(warnings.len(), 1, "{logs:?}");
        assert!(
            warnings.iter().any(|line| {
                line.contains("could not remove repo/.loom/worktrees/cache\\nrefused")
                    && line.contains("cause: modified or untracked files")
                    && !line.contains('\n')
            }),
            "{logs:?}"
        );
        let ((), captured) = crate::observability::ops::capture::capture(|| {
            report_seat("agent-1", &outcome, std::time::Duration::from_secs(1));
        });
        let reap = captured
            .spans
            .iter()
            .find(|span| {
                span.name.as_str() == "reaper.pass"
                    && span.attributes["loom.reaper.phase"] == "reap"
            })
            .unwrap();
        assert_eq!(reap.attributes["loom.reaper.removed"], "1");
        assert_eq!(reap.attributes["loom.reaper.failed"], "1");
        assert_eq!(reap.attributes["loom.reaper.preserved"], "2");
    }

    /// #17485: a Git error that stops inspection names the checkout it
    /// stopped at, so an operator can tell that it and every checkout after
    /// it were never judged — in the outcome, the host warning and on the
    /// seat's span.
    #[test]
    fn an_inspection_that_stops_names_the_checkout_it_stopped_at() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let taken = volume.worktree("a-taken", true);
        let broken = volume.worktree("m-broken", true);
        let renamed = broken.with_file_name("m\nbroken");
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "move",
                broken.to_str().unwrap(),
                renamed.to_str().unwrap(),
            ],
        );
        let unjudged = volume.worktree("z-unjudged", true);
        // Listing still names the middle checkout; nothing run inside it
        // answers any more.
        std::fs::remove_file(volume.repo().join(".git/worktrees/m-broken/HEAD")).unwrap();
        let lookup = |_: &Path, _: &str, _: &str, _: &str| -> PrAtHead {
            PrAtHead::Merged(merged_days_ago(30))
        };

        let outcome =
            pass_with_lookups(&volume.root, &args(0, 0), &lookup, &no_pr, Utc::now()).unwrap();

        assert!(!taken.exists(), "what was judged before the error stands");
        assert!(renamed.exists() && unjudged.exists(), "nothing after the error was judged");
        assert_eq!(outcome.worktrees_removed, 1);
        let error = outcome.inspection_error.as_deref().unwrap();
        assert!(
            error.starts_with("repo/.loom/worktrees/m\\nbroken: workspace Git branch failed"),
            "{error}"
        );
        assert!(outcome.inspection_incomplete());
        // Neither kept nor removed: the two that got no decision.
        assert!(outcome.checkouts.is_empty(), "{:?}", outcome.checkouts);
        assert_eq!(outcome.removed.len(), 1);

        let logs = crate::test_log_capture::capture_logs(|| {
            let ((), captured) = crate::observability::ops::capture::capture(|| {
                report_seat("agent-1", &outcome, std::time::Duration::from_secs(1));
            });
            for span in captured
                .spans
                .iter()
                .filter(|span| span.name.as_str() == "reaper.pass")
            {
                let expected = (span.attributes["loom.reaper.phase"] == "reap").then_some("true");
                assert_eq!(
                    span.clone()
                        .bounded()
                        .attributes
                        .get("loom.reaper.inspection_incomplete")
                        .map(String::as_str),
                    expected,
                );
            }
        });
        let warning = lines_at(&logs, log::Level::Warn)
            .into_iter()
            .find(|line| line.contains("Git inspection error"))
            .unwrap();
        assert!(
            warning.contains(
                "unreported worktrees were not evaluated: repo/.loom/worktrees/m\\nbroken: \
                 workspace Git branch failed"
            ),
            "{warning}"
        );
        assert!(!warning.contains('\n'));
    }

    #[test]
    fn a_clone_inspection_error_marks_reclaim_after_the_worktree_reap_completed() {
        let _fork = super::super::tests::fork_guard();
        for phase in ["clone-tree-eviction", "clone-removal"] {
            let volume = Volume::new();
            let removed = volume.worktree("finished", true);
            let (broken, record, _) = volume.additional_clone("broken");
            set_mtime(&record, Utc::now() - Duration::days(60));
            if phase == "clone-removal" {
                let entries = repository::working_tree_entries(&broken).unwrap();
                repository::evict_working_tree(&broken, &entries).unwrap();
            }
            // Listing the worktrees succeeds, but inspecting the clone's
            // recoverable work needs a readable index.
            std::fs::write(broken.join(".git/index"), "damaged index").unwrap();
            assert!(repository::worktree_entries(&broken).is_ok());
            assert!(repository::worktree_status(&broken).is_err());

            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
                &no_pr,
                Utc::now(),
            )
            .unwrap();

            assert_eq!(outcome.worktrees_removed, 1);
            assert!(!removed.exists() && broken.is_dir());
            assert!(outcome.inspection_error.is_none());
            let error = outcome.clone_inspection_error.as_ref().unwrap();
            assert_eq!(error.phase, phase);
            assert_eq!(error.path, "work/broken");
            assert!(error.reason.starts_with("workspace Git status failed"), "{error:?}");
            let decoded: SeatReclaimOutcome =
                serde_json::from_value(serde_json::to_value(&outcome).unwrap()).unwrap();
            assert_eq!(decoded, outcome);

            let logs = crate::test_log_capture::capture_logs(|| {
                let ((), captured) = crate::observability::ops::capture::capture(|| {
                    report_seat("agent-1", &decoded, std::time::Duration::from_secs(1));
                });
                let spans: Vec<_> = captured
                    .spans
                    .iter()
                    .filter(|span| span.name.as_str() == "reaper.pass")
                    .collect();
                assert_eq!(spans.len(), 2);
                let incomplete: Vec<_> = spans
                    .iter()
                    .filter(|span| {
                        span.attributes
                            .contains_key("loom.reaper.inspection_incomplete")
                    })
                    .map(|span| span.attributes["loom.reaper.phase"].as_str())
                    .collect();
                assert_eq!(incomplete, ["reclaim"]);
            });
            let warnings = lines_at(&logs, log::Level::Warn);
            assert_eq!(warnings.len(), 1, "{logs:?}");
            assert!(warnings[0].contains(&format!("stopped {phase} inspection at work/broken")));
            assert!(warnings[0].contains("later clones were not evaluated"));
            assert!(!warnings[0].contains("later checkout"));
        }
    }

    #[test]
    fn legacy_inspection_errors_mark_only_the_known_phase_or_report_uncertainty() {
        for (trees, clones, scanned, error, phase, expected_spans, warning) in [
            (
                1,
                0,
                1,
                "workspace Git status failed",
                InspectionPhase::Reclaim,
                &["reclaim"][..],
                "stopped clone inspection",
            ),
            (
                0,
                1,
                1,
                "workspace Git status failed",
                InspectionPhase::Reclaim,
                &["reclaim"][..],
                "stopped clone inspection",
            ),
            (
                0,
                0,
                1,
                "clone work/missing is missing .git directory",
                InspectionPhase::Reclaim,
                &["reclaim"][..],
                "stopped clone inspection",
            ),
            (
                0,
                0,
                2,
                "workspace Git status failed",
                InspectionPhase::Reap,
                &["reap"][..],
                "unreported worktrees were not evaluated",
            ),
            (
                0,
                0,
                1,
                "workspace Git worktree failed",
                InspectionPhase::Unknown,
                &["reap", "reclaim"][..],
                "unknown phase",
            ),
        ] {
            // The original worker used `inspection_error` in both phases.
            // There was no explicit phase or per-checkout note in its report.
            let outcome: SeatReclaimOutcome = serde_json::from_value(serde_json::json!({
                "worktrees_scanned": scanned,
                "worktrees_removed": 1,
                "worktrees_failed": 0,
                "preserved": [],
                "bytes": 123,
                "scratch_removed": 0,
                "scratch_scanned": 0,
                "scratch_bytes": 0,
                "trees_scanned": trees,
                "clones_scanned": clones,
                "inspection_error": error,
            }))
            .unwrap();
            assert_eq!(outcome.inspection_phase(), Some(phase));
            assert!(outcome.inspection_error_phase.is_none());
            let logs = crate::test_log_capture::capture_logs(|| {
                let ((), captured) = crate::observability::ops::capture::capture(|| {
                    report_seat("agent-1", &outcome, std::time::Duration::from_secs(1));
                });
                let incomplete: Vec<_> = captured
                    .spans
                    .iter()
                    .filter(|span| {
                        span.name.as_str() == "reaper.pass"
                            && span
                                .attributes
                                .contains_key("loom.reaper.inspection_incomplete")
                    })
                    .map(|span| span.attributes["loom.reaper.phase"].as_str())
                    .collect();
                assert_eq!(incomplete, expected_spans);
            });
            let warnings = lines_at(&logs, log::Level::Warn);
            assert_eq!(warnings.len(), 1, "{logs:?}");
            assert!(warnings[0].contains(warning), "{logs:?}");
            if phase != InspectionPhase::Reap {
                assert!(!warnings[0].contains("unreported worktrees"), "{logs:?}");
            }
        }
    }

    /// #17485: a seat image that predates the per-checkout records still
    /// decodes, and its bare preserve wording still reaches the host line;
    /// the current shape round-trips with its records.
    #[test]
    fn an_older_seat_report_still_decodes() {
        let older: SeatReclaimOutcome = serde_json::from_value(serde_json::json!({
            "worktrees_scanned": 3,
            "worktrees_removed": 0,
            "worktrees_failed": 0,
            "preserved": ["PR still open", "PR still open"],
            "bytes": 0,
            "scratch_removed": 0,
            "scratch_scanned": 0,
            "scratch_bytes": 0,
        }))
        .unwrap();
        assert!(older.checkouts.is_empty() && older.inspection_error.is_none());
        assert_eq!(older.kept_checkouts(), ["PR still open", "PR still open"]);
        let logs = crate::test_log_capture::capture_logs(|| {
            report_seat("agent-1", &older, std::time::Duration::from_secs(1));
        });
        assert!(
            lines_at(&logs, log::Level::Debug)
                .iter()
                .any(|line| line.contains("kept worktrees=[\"PR still open\", \"PR still open\"]")),
            "{logs:?}"
        );

        // Counters one side does not know, whichever side is newer, are
        // ignored rather than rejected.
        let mut wire = serde_json::to_value(&older).unwrap();
        wire["uv_cache_bytes"] = 25.into();
        wire["counter_of_a_later_release"] = serde_json::json!({"n": 1});
        assert_eq!(serde_json::from_value::<SeatReclaimOutcome>(wire).unwrap(), older);

        let current = SeatReclaimOutcome {
            checkouts: vec![CheckoutNote {
                path: "repo/.loom/worktrees/pr-9".into(),
                disposition: REMOVAL_FAILED.into(),
                reason: "workspace Git worktree failed (exit status: 128); work is retained for \
                         recovery"
                    .into(),
            }],
            inspection_error: Some("work/broken-clone: workspace Git worktree failed".into()),
            ..SeatReclaimOutcome::default()
        };
        let decoded: SeatReclaimOutcome =
            serde_json::from_str(&serde_json::to_string(&current).unwrap()).unwrap();
        assert_eq!(decoded, current);
        assert_eq!(decoded.kept_checkouts(), [
            "repo/.loom/worktrees/pr-9: workspace Git worktree failed (exit status: 128); work \
             is retained for recovery (removal-failed)"
        ]);
    }

    // ===================================================================
    // Scratch: ended vs live step, future-dated mtime, reserved roots
    // ===================================================================

    #[test]
    fn scratch_reclaim_removes_ended_steps_and_keeps_live_and_future_dated_ones() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let cache = volume.root.join("cache");
        std::fs::create_dir_all(cache.join("sta-6421.tar")).unwrap();
        std::fs::write(cache.join("sta-6421.tar").join("blob"), "4 GB").unwrap();
        std::fs::write(cache.join("judge-9661.json"), "log").unwrap();
        std::fs::write(cache.join("tool-cache"), "not a step").unwrap();
        std::fs::create_dir_all(volume.root.join("doctor-6422-tmp")).unwrap();
        std::fs::create_dir_all(volume.root.join("builder-6940.x")).unwrap();
        // A live step's scratch and a clock-skewed one: never reclaimable.
        std::fs::write(cache.join("live-7777.tar"), "fresh").unwrap();
        std::fs::write(cache.join("skewed-8888.tar"), "future").unwrap();

        let now = Utc::now();
        // Ended steps: mtime 48h in the past.
        for path in [
            cache.join("sta-6421.tar"),
            cache.join("judge-9661.json"),
            volume.root.join("doctor-6422-tmp"),
            volume.root.join("builder-6940.x"),
            cache.join("tool-cache"),
        ] {
            if path.is_dir() {
                age_tree(&path, now - Duration::hours(48));
            } else {
                set_mtime(&path, now - Duration::hours(48));
            }
        }
        // Clock skew: an mtime in the future.
        set_mtime(&cache.join("skewed-8888.tar"), now + Duration::hours(2));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(outcome.scratch_removed, 4, "{:?}", outcome);
        assert_eq!(outcome.scratch_scanned, 6);
        assert!(!cache.join("sta-6421.tar").exists());
        assert!(!cache.join("judge-9661.json").exists());
        assert!(!volume.root.join("doctor-6422-tmp").exists());
        assert!(!volume.root.join("builder-6940.x").exists());
        assert!(cache.join("tool-cache").exists(), "non-step cache entries stay");
        assert!(cache.join("live-7777.tar").exists(), "a live step's scratch stays");
        assert!(cache.join("skewed-8888.tar").exists(), "a future-dated entry stays");
        assert!(outcome.scratch_bytes > 0);
        // The reserved roots are never candidates at any age.
        assert!(volume.root.join("repo").exists());
        assert!(volume.root.join("cache").exists());
        assert!(volume.root.join("identity.json").exists());
    }

    /// Stamp an mtime (files and directories) the way the age gates read it.
    fn set_mtime(path: &Path, when: DateTime<Utc>) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(when.into())
            .unwrap();
    }

    #[test]
    fn a_dirty_seat_still_reclaims_its_scratch() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        std::fs::write(volume.repo().join("stray"), "unfinished work").unwrap();
        let cache = volume.root.join("cache");
        std::fs::write(cache.join("sta-6421.tar"), "4 GB").unwrap();

        let outcome = pass(
            &volume.root,
            &args(0, 3600),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            Utc::now(),
        )
        .unwrap();
        assert!(!cache.join("sta-6421.tar").exists(), "scratch is reclaimed");
        assert_eq!(outcome.scratch_removed, 1);
        assert_eq!(outcome.worktrees_removed, 0);
        assert!(volume.repo().join("stray").exists(), "the dirty main checkout is untouched");
    }

    /// #17174: a step's scratch directory a killed worker left behind is an
    /// ordinary scratch entry to the idle pass — removed whole once older than
    /// the age floor and recorded like any other — while a younger one and the
    /// long-lived caches beside it stay.
    #[test]
    fn a_leftover_per_step_scratch_dir_is_reclaimed_by_the_seat_pass() {
        let volume = Volume::new();
        let cache = volume.root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let name = |role: &str, issue: u64, id: &str| {
            Path::new(&step_scratch_dir(Some(role), Some(issue), id))
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };
        let leftover_name = name("builder", 17174, "1a2b3c4d");
        let leftover = cache.join(&leftover_name);
        std::fs::create_dir_all(leftover.join("tmp.a1B2c3Dd4e")).unwrap();
        std::fs::write(leftover.join("tmp.a1B2c3Dd4e/loom-judge-1414.VITbTlZZ"), "105 MB").unwrap();
        let fresh = cache.join(name("judge", 9661, "deadbeef"));
        std::fs::create_dir(&fresh).unwrap();
        let uv = cache.join("uv");
        std::fs::create_dir(&uv).unwrap();
        let now = Utc::now();
        age_tree(&leftover, now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        assert!(!leftover.exists(), "a leftover older than the floor is reclaimed");
        assert_eq!(outcome.scratch_removed, 1);
        assert_eq!(outcome.removed.len(), 1, "{:?}", outcome.removed);
        assert_eq!(outcome.removed[0].kind, "scratch");
        assert_eq!(outcome.removed[0].path, format!("cache/{leftover_name}"));
        assert!(fresh.exists(), "a directory younger than the floor is kept");
        assert!(uv.exists(), "a long-lived cache is never step scratch");
    }

    // ===================================================================
    // Reproducible build and test caches (#17445)
    // ===================================================================

    /// Stamp an mtime on every file and directory under `path`, children
    /// before parent, so setting a directory's own mtime is not undone by
    /// the writes beneath it; a link's own timestamps, never its target's.
    /// The way the newest-file idle gate reads a tree.
    fn age_tree(path: &Path, when: DateTime<Utc>) {
        for entry in std::fs::read_dir(path).unwrap().flatten() {
            let file_type = entry.file_type().unwrap();
            if file_type.is_symlink() {
                set_link_mtime(&entry.path(), when);
            } else if file_type.is_dir() {
                age_tree(&entry.path(), when);
            } else {
                set_mtime(&entry.path(), when);
            }
        }
        set_mtime(path, when);
    }

    fn set_link_mtime(path: &Path, when: DateTime<Utc>) {
        use std::os::unix::ffi::OsStrExt;
        let tv = libc::timeval {
            tv_sec: libc::time_t::try_from(when.timestamp()).unwrap(),
            tv_usec: 0,
        };
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path and `times` points at
        // two initialised timevals for the duration of the call.
        let rc = unsafe { libc::lutimes(c.as_ptr(), [tv, tv].as_ptr()) };
        assert_eq!(rc, 0, "lutimes failed: {}", std::io::Error::last_os_error());
    }

    /// A detached `pr-<N>` checkout under the primary clone.
    fn detached_pr(volume: &Volume, name: &str) -> PathBuf {
        let path = volume.repo().join(".loom/worktrees").join(name);
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "add",
                "--detach",
                path.to_string_lossy().as_ref(),
            ],
        );
        path
    }

    /// Run a Cargo command in a disposable checkout, on a crate with a
    /// dependency and a build script, so the target holds what every real one
    /// does: an `.rlib` and build-script output. The target is separate from
    /// the test runner's Cargo build.
    fn cargo_fixture(checkout: &Path, verb: &str) -> PathBuf {
        cargo_fixture_with(checkout, &[verb])
    }

    fn cargo_fixture_with(checkout: &Path, args: &[&str]) -> PathBuf {
        let target = checkout.join("target");
        build_file(
            &checkout.join("Cargo.toml"),
            b"[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
              [dependencies]\nhelper = { path = \"helper\" }\n[workspace]\n",
        );
        build_file(&checkout.join("src/main.rs"), b"fn main() { helper::f() }\n");
        build_file(
            &checkout.join("build.rs"),
            b"fn main() { let out = std::env::var(\"OUT_DIR\").unwrap();\n\
              std::fs::write(out + \"/generated.rs\", \"// generated\").unwrap(); }\n",
        );
        build_file(
            &checkout.join("helper/Cargo.toml"),
            b"[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        build_file(&checkout.join("helper/src/lib.rs"), b"pub fn f() {}\n");
        let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .current_dir(checkout)
            .args(args)
            .args(["--offline", "--quiet", "--target-dir"])
            .arg(&target)
            .env_remove("CARGO_BUILD_TARGET")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        target
    }

    #[test]
    fn reclaim_preserves_handwritten_notes_in_a_copied_rustdoc_page() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let checkout = detached_pr(&volume, "pr-9");
        let target = cargo_fixture(&checkout, "doc");
        let docs = target.join("doc/api");
        let review = docs.join("review-notes.html");
        let mut contents = std::fs::read(docs.join("index.html")).unwrap();
        contents.extend_from_slice(b"\n<p>Unpublished review findings</p>\n");
        std::fs::write(&review, &contents).unwrap();

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::hours(48),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(outcome.build_trees_scanned, 1);
        assert!(docs.join("index.html").is_file(), "{outcome:?}");
        assert_eq!(std::fs::read(review).unwrap(), contents);
    }

    #[test]
    fn reclaim_preserves_an_archive_with_the_only_copy_of_calibration_data() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let checkout = detached_pr(&volume, "pr-9");
        let target = cargo_fixture(&checkout, "build");
        let control = detached_pr(&volume, "pr-10");
        let control_target = cargo_fixture(&control, "build");

        let archive = target.join("debug/libbench_2026.a");
        let data = volume._temp.path().join("calibration.csv");
        std::fs::write(&data, b"reading,offset\n1,0.018\n").unwrap();
        let output = Command::new("ar")
            .arg("rcs")
            .arg(&archive)
            .arg(&data)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        std::fs::remove_file(data).unwrap();
        let contents = std::fs::read(&archive).unwrap();
        let handback = target.join("doctor-handback.md");
        std::fs::write(&handback, b"unpublished").unwrap();
        for built in [&target, &control_target] {
            let deps: Vec<_> = std::fs::read_dir(built.join("debug/deps"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert!(
                deps.iter()
                    .any(|path| path.extension().is_some_and(|ext| ext == "rlib")),
                "a real build has an .rlib: {deps:?}"
            );
        }

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::hours(48),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(outcome.build_trees_scanned, 2);
        assert_eq!(outcome.build_trees_removed, 2, "{outcome:?}");
        for built in [&target, &control_target] {
            for name in [".fingerprint", "build", "deps", "incremental"] {
                assert!(!built.join("debug").join(name).exists(), "{name}: {outcome:?}");
            }
        }
        assert!(control.join("fixture").is_file());
        assert_eq!(std::fs::read(archive).unwrap(), contents);
        assert_eq!(std::fs::read(handback).unwrap(), b"unpublished");
    }

    /// #17445: a worktree the pass preserves — here a detached `pr-<N>`
    /// checkout — keeps its checkout and every user file while the generated
    /// folders of its idle, content-verified `target/` go, recorded once.
    #[test]
    fn a_preserved_worktree_keeps_its_checkout_and_loses_its_idle_build_tree() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-9");
        std::fs::write(pr.join("notes.md"), "hand written").unwrap();
        cargo_tree(&pr.join("target"));
        // Alongside .cargo-lock, Cargo 1.99 writes two more profile locks.
        for lock in [".cargo-build-lock", ".cargo-artifact-lock"] {
            build_file(&pr.join("target/debug").join(lock), b"");
        }
        build_file(&pr.join("target/.rustdoc_fingerprint.json"), br#"{"rustc_vv":"rustc 1.99.0"}"#);
        build_file(&pr.join("target/x86_64-unknown-linux-gnu/CACHEDIR.TAG"), SIG.as_bytes());
        let now = Utc::now();
        age_tree(&pr.join("target"), now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        for gone in ["debug", "x86_64-unknown-linux-gnu/release"] {
            for name in [".fingerprint", "build", "deps", "incremental"] {
                assert!(!pr.join("target").join(gone).join(name).exists(), "{gone}/{name}");
            }
        }
        assert!(pr.join("target/debug/x").is_file(), "the built binary stays");
        assert!(pr.join("target/doc/x/index.html").is_file(), "docs stay");
        assert!(pr.join("fixture").is_file(), "the checkout stays");
        assert!(pr.join("notes.md").is_file(), "a user's untracked file stays");
        assert_eq!(outcome.build_trees_scanned, 1);
        assert_eq!(outcome.build_trees_removed, 1);
        assert!(outcome.build_tree_bytes > 0);
        assert_eq!(outcome.bytes, outcome.build_tree_bytes);
        assert_eq!(outcome.worktrees_removed, 0);
        assert_eq!(
            outcome.removed,
            vec![RemovedItem {
                kind: "build-tree".into(),
                path: "repo/.loom/worktrees/pr-9/target".into(),
                branch: None,
                tip: None,
                bytes: Some(outcome.build_tree_bytes),
            }]
        );
        let reasons = outcome.preserved.join("\n");
        assert!(reasons.contains("detached HEAD (unnamed work)"), "{reasons}");
    }

    /// A build tree is touched only when cargo marked it, git tracks none of
    /// it and all of it is idle; a symlink to one is never followed. Files
    /// beside the generated folders stay, a nested repository included.
    #[test]
    fn build_trees_are_reaped_only_when_marked_untracked_and_idle() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let now = Utc::now();
        let fake = pr.join("target-fake");
        build_file(&fake.join("CACHEDIR.TAG"), b"Signature: not-cargo\n");
        build_file(&fake.join("debug/x"), b"x");
        let mixed = pr.join("target-mixed");
        mixed_tree(&mixed);
        let mixed_docs = pr.join("target-mixed-docs");
        cargo_tree(&mixed_docs);
        let field_notes = mixed_docs.join("manual-review/doc/field-notes.md");
        build_file(&field_notes, b"unpublished notes");
        let tracked = pr.join("target-tracked");
        cargo_tree(&tracked);
        raw_git(&pr, &["add", "target-tracked/CACHEDIR.TAG"]);
        // A nested repository can also sit below Cargo's opaque doc/ tree.
        // Its index owns these files even though the outer index is empty.
        let embedded = pr.join("target-with-repo");
        cargo_tree(&embedded);
        let docs = embedded.join("doc/x");
        build_file(&docs.join("index.html"), b"unpublished");
        raw_git(&docs, &["init", "-q", "-b", "main"]);
        raw_git(&docs, &["add", "index.html"]);
        let fresh = pr.join("target-fresh");
        cargo_tree(&fresh);
        // One recent note anywhere in the tree means someone is using it.
        let noted = pr.join("target-noted");
        cargo_tree(&noted);
        age_tree(&noted, now - Duration::hours(48));
        build_file(&noted.join("review-31.md"), b"in progress");
        let elsewhere = volume._temp.path().join("elsewhere-target");
        cargo_tree(&elsewhere);
        std::os::unix::fs::symlink(&elsewhere, pr.join("target-link")).unwrap();
        for dir in [&fake, &mixed, &mixed_docs, &tracked, &embedded] {
            age_tree(dir, now - Duration::hours(48));
        }

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        for dir in [
            &fake,
            &mixed,
            &tracked,
            &embedded,
            &fresh,
            &pr.join("target-link"),
        ] {
            assert!(dir.exists(), "{} must stay", dir.display());
        }
        assert!(elsewhere.join("CACHEDIR.TAG").is_file(), "a link's target is never touched");
        assert!(std::fs::symlink_metadata(pr.join("target-link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(docs.join("index.html").is_file());
        assert!(docs.join(".git").is_dir());
        assert_eq!(std::fs::read(field_notes).unwrap(), b"unpublished notes");
        assert!(mixed.join("notes.rs").is_file());
        for dir in [&tracked, &fresh, &noted, &elsewhere] {
            assert!(dir.join("debug/deps").is_dir(), "{} must be whole", dir.display());
        }
        for dir in [&mixed, &mixed_docs, &embedded] {
            assert!(!dir.join("debug/deps").exists(), "{} must be freed", dir.display());
        }
        assert_eq!(outcome.build_trees_scanned, 6, "the fake target has no valid marker");
        assert_eq!(outcome.build_trees_removed, 3);
        assert_eq!(outcome.removed.len(), 3, "{:?}", outcome.removed);
        assert_eq!(outcome.bytes, outcome.build_tree_bytes);
    }

    #[test]
    fn build_reclaim_preserves_files_tracked_by_a_submodule() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let vendor = pr.join("vendor");
        raw_git(
            &pr,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                volume.remote.to_str().unwrap(),
                "vendor",
            ],
        );
        let target = vendor.join("target");
        cargo_tree(&target);
        raw_git(&vendor, &["add", "target/CACHEDIR.TAG"]);
        raw_git(&vendor, &["commit", "-m", "track cache tag"]);
        let tag = target.join("CACHEDIR.TAG");
        let edited = format!("{SIG}# unpublished edit");
        std::fs::write(&tag, &edited).unwrap();
        let now = Utc::now();
        age_tree(&target, now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(outcome.build_trees_removed, 0);
        assert_eq!(std::fs::read_to_string(tag).unwrap(), edited);
    }

    /// A submodule that lost its `.git` file looks like a plain directory, and
    /// the outer index and `HEAD` list nothing below it. Either one's record of
    /// the submodule is enough to keep the tracked edits inside.
    #[test]
    fn build_reclaim_preserves_a_submodule_whose_gitfile_is_missing() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        std::fs::create_dir_all(volume.repo().join(".git/info")).unwrap();
        std::fs::write(volume.repo().join(".git/info/exclude"), "target/\n").unwrap();
        let now = Utc::now();
        // (checkout, submodule path, recorded in the index, recorded in HEAD)
        let cases = [
            ("pr-20", "vendor", true, true),
            ("pr-21", "third/vendor", true, false),
            ("pr-22", "third/vendor", false, true),
        ];
        let mut edits = Vec::new();
        for (name, path, in_index, in_head) in cases {
            let pr = detached_pr(&volume, name);
            let remote = volume.remote.to_str().unwrap();
            raw_git(
                &pr,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    remote,
                    path,
                ],
            );
            let vendor = pr.join(path);
            let target = vendor.join("target");
            cargo_tree(&target);
            let input = target.join("debug/deps/input.txt");
            build_file(&input, b"committed");
            raw_git(&vendor, &["add", "-f", "target/debug/deps/input.txt"]);
            raw_git(&vendor, &["commit", "-m", "track an input"]);
            raw_git(&pr, &["add", path]);
            if in_head {
                raw_git(&pr, &["commit", "-m", "add a submodule"]);
            }
            if !in_index {
                raw_git(&pr, &["rm", "-q", "--cached", path]);
            }
            build_file(&input, b"unpublished edit");
            std::fs::rename(vendor.join(".git"), pr.join("saved-gitfile")).unwrap();
            // Beside the submodule, an ordinary tree is still freed.
            let own = pr.join("target");
            cargo_tree(&own);
            for tree in [&target, &own] {
                age_tree(tree, now - Duration::hours(48));
            }
            edits.push((input, own));
        }

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        for (input, own) in edits {
            let kept = std::fs::read(&input).ok();
            assert_eq!(kept.as_deref(), Some(&b"unpublished edit"[..]), "{outcome:?}");
            assert!(!own.join("debug/deps").exists(), "{outcome:?}");
        }
        assert_eq!(outcome.build_trees_removed, cases.len(), "{outcome:?}");
    }

    #[test]
    fn build_reclaim_requires_the_linked_worktree_index() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let target = pr.join("target");
        cargo_tree(&target);
        raw_git(&pr, &["add", "target/CACHEDIR.TAG"]);
        raw_git(&pr, &["commit", "-m", "track cache tag"]);
        let tag = target.join("CACHEDIR.TAG");
        let edited = format!("{SIG}# unpublished edit");
        std::fs::write(&tag, &edited).unwrap();
        // Git can report an empty index successfully when the file is missing.
        let index = PathBuf::from(raw_git(
            &pr,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        ));
        std::fs::rename(&index, index.with_extension("saved")).unwrap();
        assert!(raw_git(&pr, &["ls-files", "--", "target"]).is_empty());
        let untracked = pr.join("untracked-target");
        cargo_tree(&untracked);
        let now = Utc::now();
        for path in [&target, &untracked] {
            age_tree(path, now - Duration::hours(48));
        }

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(std::fs::read_to_string(tag).unwrap(), edited);
        assert!(untracked.is_dir(), "without the index, tracking is unknown");
        assert_eq!(outcome.build_trees_scanned, 2);
        assert_eq!(outcome.build_trees_removed, 0);
    }

    #[test]
    fn build_reclaim_preserves_head_files_staged_for_removal() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let target = pr.join("target");
        cargo_tree(&target);
        raw_git(&pr, &["add", "target/CACHEDIR.TAG"]);
        raw_git(&pr, &["commit", "-m", "track cache tag"]);
        raw_git(&pr, &["rm", "--cached", "target/CACHEDIR.TAG"]);
        let tag = target.join("CACHEDIR.TAG");
        let edited = format!("{SIG}# unpublished edit");
        std::fs::write(&tag, &edited).unwrap();
        let now = Utc::now();
        age_tree(&target, now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(std::fs::read_to_string(tag).unwrap(), edited);
        assert_eq!(outcome.build_trees_scanned, 1);
        assert_eq!(outcome.build_trees_removed, 0);
    }

    #[test]
    fn build_reclaim_preserves_notes_beside_non_cargo_cache_tags() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let reference = pr.join("offline-reference");
        let target = pr.join("target");
        cargo_tree(&target);
        let foreign_triple = target.join("manual-review");
        let now = Utc::now();
        for path in [&reference, &foreign_triple] {
            build_file(
                &path.join("CACHEDIR.TAG"),
                b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by pytest.\n",
            );
            build_file(&path.join("doc/field-notes.md"), b"unpublished notes");
        }
        for path in [&reference, &target] {
            age_tree(path, now - Duration::hours(48));
        }

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(outcome.build_trees_scanned, 1, "only the Cargo-marked root qualifies");
        assert_eq!(outcome.build_trees_removed, 1);
        for path in [&reference, &foreign_triple] {
            assert_eq!(
                std::fs::read(path.join("doc/field-notes.md")).unwrap(),
                b"unpublished notes"
            );
        }
    }

    /// Everything in `target/` outside the generated folders stays. Inside
    /// them nothing is looked for, which the operator accepted (2026-12-22).
    #[test]
    fn unpublished_files_outside_the_generated_folders_are_preserved() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-11");
        let files = [
            "doc/field-notes.md",
            "doc/x/handwritten.html",
            "doc/static.files/SourceSerif4-LICENSE-a2cfd9d5.md",
            "doc/static.files/main-417ebf0a.js",
            "x86_64-unknown-linux-gnu/doc/field-notes.md",
            "package/src/main.rs",
            "tmp/local-fix.patch",
            "nextest/report.md",
            "criterion/notes.txt",
            "llvm-cov-target/src/lib.rs",
            "doctor-handback.md",
            "review-base/debug/deps/notes.md",
            "debug/field-notes.md",
            "debug/examples/field-notes.md",
            "debug/libbench_2026.a",
        ];
        for (i, file) in files.iter().enumerate() {
            let target = pr.join(format!("target-{i}"));
            // Cargo can write its markers into an occupied directory, or the
            // user can add a file after building.
            if i % 2 == 0 {
                build_file(&target.join(file), b"unpublished");
            }
            cargo_tree(&target);
            if i % 2 == 1 {
                build_file(&target.join(file), b"unpublished");
            }
        }
        let outcome = pass(
            &volume.root,
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        for (i, file) in files.iter().enumerate() {
            assert_eq!(
                std::fs::read(pr.join(format!("target-{i}")).join(file))
                    .as_deref()
                    .ok(),
                Some(b"unpublished".as_slice()),
                "{file}: {outcome:?}"
            );
        }
        assert_eq!(outcome.build_trees_removed, files.len(), "{outcome:?}");
    }

    /// A folder holding a repository or a linked checkout is not generated.
    #[test]
    fn a_generated_folder_with_git_metadata_stays() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-12");
        let target = pr.join("target");
        cargo_tree(&target);
        let nested = target.join("debug/deps/draft");
        build_file(&nested.join("notes.md"), b"unpublished");
        raw_git(&nested, &["init", "-q", "-b", "main"]);
        // A Git directory that keeps its objects elsewhere still has private
        // refs. The host reaper keeps one too (`nested_repository`).
        let shared = target.join("debug/build/shared.git");
        build_file(&shared.join("HEAD"), b"ref: refs/heads/draft\n");
        build_file(&shared.join("commondir"), b"/elsewhere/.git\n");
        let now = Utc::now();
        age_tree(&target, now - Duration::hours(48));
        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(std::fs::read(nested.join("notes.md")).unwrap(), b"unpublished");
        assert!(shared.join("HEAD").exists(), "{outcome:?}");
        assert!(!target.join("debug/incremental").exists(), "{outcome:?}");
    }

    /// A repository anywhere on the path to a generated folder owns what is
    /// in it: the outer index cannot see its tracked edits. `.git` may be a
    /// directory or a linked checkout's file.
    #[test]
    fn a_repository_on_the_path_to_a_generated_folder_keeps_it() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-13");
        let triple = "x86_64-unknown-linux-gnu";
        // (target, where the repository is, the committed file it holds)
        let cases = [
            ("target", "debug", "deps/review.md"),
            ("target", "candidate", "release/build/review.md"),
            ("target-folder", "debug/build", "review.md"),
            ("target-nested", "candidate/debug", "incremental/review.md"),
            ("target-linked", "debug", "deps/review.md"),
        ];
        for (target, repo, file) in cases {
            let target = pr.join(target);
            cargo_tree(&target);
            for child in ["candidate", triple] {
                build_file(&target.join(child).join("CACHEDIR.TAG"), SIG.as_bytes());
            }
            build_file(&target.join(triple).join("debug/deps/generated"), b"x");
            let repo = target.join(repo);
            if target.ends_with("target-linked") {
                // A linked checkout of a repository outside the volume.
                let owner = volume._temp.path().join("owner");
                std::fs::create_dir(&owner).unwrap();
                raw_git(&owner, &["init", "-q", "-b", "main"]);
                configure(&owner);
                raw_git(&owner, &["commit", "-q", "--allow-empty", "-m", "base"]);
                std::fs::remove_dir_all(&repo).unwrap();
                raw_git(&owner, &["worktree", "add", "--detach", repo.to_str().unwrap()]);
                assert!(repo.join(".git").is_file());
            } else {
                std::fs::create_dir_all(&repo).unwrap();
                raw_git(&repo, &["init", "-q", "-b", "main"]);
                configure(&repo);
            }
            build_file(&repo.join(file), b"committed");
            raw_git(&repo, &["add", "-f", file]);
            raw_git(&repo, &["commit", "-q", "-m", "review"]);
            build_file(&repo.join(file), b"unstaged edit");
        }

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::hours(48),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        let lost: Vec<_> = cases
            .iter()
            .filter(|(target, repo, file)| {
                std::fs::read(pr.join(target).join(repo).join(file)).ok()
                    != Some(b"unstaged edit".to_vec())
            })
            .collect();
        assert!(lost.is_empty(), "lost {lost:?}: {outcome:?}");
        // Cargo's own folders beside a repository are still freed.
        for (target, ..) in cases {
            assert!(!pr.join(target).join(triple).join("debug/deps").exists(), "{target}");
        }
        assert_eq!(outcome.build_trees_removed, 4, "{outcome:?}");
    }

    /// Run the build-tree step on a thread, so a read that blocks on a
    /// special file fails the test instead of hanging it.
    fn reap_in_time(
        volume: &Volume,
        worktree: &Path,
        budget: Option<&str>,
    ) -> Option<SeatReclaimOutcome> {
        let (root, worktree) = (volume.root.clone(), worktree.to_path_buf());
        let budget = Budget::parse(budget);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut outcome = SeatReclaimOutcome::default();
            let now = Utc::now() + Duration::hours(48);
            reap_build_trees(&root, &worktree, 86_400, now, &budget, &mut outcome);
            let _ = send.send(outcome);
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(20))
            .ok()
    }

    fn fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    /// Make a later read of `path` show in its access time. Modification
    /// stays newer than access, so a `relatime` mount records the read too.
    fn mark_unread(path: &Path) {
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
    }

    fn unread(path: &Path) -> bool {
        std::fs::metadata(path).unwrap().accessed().unwrap() == std::time::UNIX_EPOCH
    }

    /// A checkout entry linked to a directory outside the seat volume: the
    /// pass opens nothing through it.
    #[test]
    fn discovery_reads_no_marker_through_a_symlink() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-14");
        let outside = volume._temp.path().join("outside");
        cargo_tree(&outside);
        std::os::unix::fs::symlink(&outside, pr.join("target")).unwrap();
        let marker = outside.join("CACHEDIR.TAG");
        mark_unread(&marker);
        let outcome = reap_in_time(&volume, &pr, None).expect("the pass finishes");
        assert_eq!(outcome.build_trees_scanned, 0);
        assert!(unread(&marker), "the marker outside the volume was read");
        assert!(outside.join("debug/deps").is_dir());
    }

    #[test]
    fn discovery_never_blocks_on_a_special_file() {
        let _fork = super::super::tests::fork_guard();
        for name in ["CACHEDIR.TAG", ".rustc_info.json"] {
            let volume = Volume::new();
            let pr = detached_pr(&volume, "pr-15");
            fifo(&pr.join("target").join(name));
            build_file(&pr.join("target/debug/deps/x"), b"x");
            let outcome = reap_in_time(&volume, &pr, None);
            assert_eq!(outcome.map(|o| o.build_trees_scanned), Some(0), "{name} in the checkout");

            let outside = volume._temp.path().join("outside");
            fifo(&outside.join(name));
            std::os::unix::fs::symlink(&outside, pr.join("target-link")).unwrap();
            let outcome = reap_in_time(&volume, &pr, None);
            assert_eq!(outcome.map(|o| o.build_trees_scanned), Some(0), "{name} behind a link");
        }
    }

    #[test]
    fn an_oversized_marker_proves_nothing() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-16");
        let padding = " ".repeat(2 * 1024 * 1024);
        let markers = [
            ("CACHEDIR.TAG", format!("{SIG}{padding}")),
            (".rustc_info.json", format!("{{\"rustc_fingerprint\":1}}{padding}")),
        ];
        for (name, marker) in &markers {
            let target = pr.join(format!("target{name}"));
            build_file(&target.join("debug/deps/x"), b"x");
            build_file(&target.join(name), marker.as_bytes());
        }
        let outcome = reap_in_time(&volume, &pr, None).expect("the pass finishes");
        assert_eq!(outcome.build_trees_scanned, 0, "{outcome:?}");
        for (name, _) in &markers {
            assert!(pr.join(format!("target{name}/debug/deps/x")).is_file(), "{name}");
        }
    }

    /// The discovery walk itself stops at the budget, before it reads.
    #[test]
    fn a_spent_budget_reads_no_marker() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-17");
        cargo_tree(&pr.join("target"));
        let marker = pr.join("target/CACHEDIR.TAG");
        mark_unread(&marker);
        let outcome = reap_in_time(&volume, &pr, Some("0")).expect("the pass finishes");
        assert!(outcome.budget_exhausted);
        assert!(unread(&marker), "the walk went on after the budget was spent");
    }

    /// A scan root inside a checkout owns what matches a scratch shape below
    /// it, also when the repository itself lives outside the volume.
    #[test]
    fn scratch_below_a_scan_root_that_is_a_checkout_stays() {
        let _fork = super::super::tests::fork_guard();
        let mut lost = Vec::new();
        // "" is the volume root, whose checkout holds both other scan roots.
        for (checkout, dirs) in [
            ("work", vec!["work"]),
            ("cache", vec!["cache"]),
            ("", vec!["", "work", "cache"]),
        ] {
            let volume = Volume::new();
            let checkout = volume.root.join(checkout);
            std::fs::create_dir_all(&checkout).unwrap();
            let owner = volume._temp.path().join("owner.git");
            let separate = format!("--separate-git-dir={}", owner.display());
            raw_git(&checkout, &["init", "-q", "-b", "main", &separate]);
            configure(&checkout);
            assert!(checkout.join(".git").is_file());
            let files: Vec<PathBuf> = dirs
                .iter()
                .flat_map(|dir| {
                    [
                        "judge-9.AbC1x2y3/review.md",
                        "pytest-of-loom/pytest-0/review.md",
                    ]
                    .map(|file| volume.root.join(dir).join(file))
                })
                .collect();
            for file in &files {
                build_file(file, b"committed");
                raw_git(&checkout, &["add", "-f", file.to_str().unwrap()]);
            }
            raw_git(&checkout, &["commit", "-q", "-m", "reviews"]);
            for file in &files {
                build_file(file, b"unstaged edit");
            }
            let _ = pass(
                &volume.root,
                &args_with_windows(86_400, 0, 0, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                Utc::now() + Duration::hours(48),
            )
            .unwrap();
            for file in files.iter().filter(|file| !file.is_file()) {
                lost.push(relative(&volume.root, file));
            }
        }
        assert!(lost.is_empty(), "lost {lost:?}");
    }

    /// The host reaper deletes a whole root, so its proof must refuse one
    /// that holds unpublished files beside real Cargo output. Each of these
    /// roots would otherwise go with the notes in it.
    #[test]
    fn the_host_proof_refuses_real_cargo_roots_holding_unpublished_files() {
        use crate::generated_artifact::build_tree::{has_untracked_user_work, prove_build_tree};
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let version = Command::new("rustc").arg("-vV").output().unwrap();
        let version = String::from_utf8(version.stdout).unwrap();
        let host = version
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap();
        let explicit = format!("{host}/doc/field-notes.md");
        let mut accepted = Vec::new();
        for (name, args, file) in [
            ("pr-20", vec!["doc", "--no-deps"], "doc/field-notes.md"),
            ("pr-21", vec!["doc", "--no-deps", "--target", host], explicit.as_str()),
            ("pr-22", vec!["build"], "debug/libcalibration_notes.a"),
        ] {
            let checkout = detached_pr(&volume, name);
            let target = cargo_fixture_with(&checkout, &args);
            build_file(&target.join(file), b"measurements");
            raw_git(
                &checkout,
                &[
                    "add",
                    "Cargo.toml",
                    "Cargo.lock",
                    "build.rs",
                    "src",
                    "helper",
                ],
            );
            if prove_build_tree(&target).is_ok() || !has_untracked_user_work(&checkout) {
                accepted.push(file.to_owned());
            }
        }
        assert!(accepted.is_empty(), "{accepted:?}");
    }

    #[test]
    fn build_reclaim_requires_the_registered_worktrees_own_git_directory() {
        let _fork = super::super::tests::fork_guard();
        for name in ["missing", "sibling-pointer", "foreign-clone"] {
            let volume = Volume::new();
            let sibling = detached_pr(&volume, "sibling");
            let pr = detached_pr(&volume, name);
            let target = pr.join("target");
            build_file(&target.join("CACHEDIR.TAG"), SIG.as_bytes());
            raw_git(&pr, &["add", "target/CACHEDIR.TAG"]);
            raw_git(&pr, &["commit", "-m", "tracked cache tag"]);
            let edited = format!("{SIG}# unpublished edit");
            build_file(&target.join("CACHEDIR.TAG"), edited.as_bytes());
            std::fs::remove_file(pr.join(".git")).unwrap();
            match name {
                "sibling-pointer" => {
                    std::fs::copy(sibling.join(".git"), pr.join(".git")).unwrap();
                }
                "foreign-clone" => {
                    raw_git(&pr, &["init", "-q"]);
                    raw_git(&pr, &["commit", "--allow-empty", "-m", "other repository"]);
                }
                _ => {}
            }
            let outcome = pass(
                &volume.root,
                &args(86_400, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                Utc::now() + Duration::days(2),
            )
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(target.join("CACHEDIR.TAG")).ok(),
                Some(edited),
                "{name}: {outcome:?}"
            );
        }
    }

    #[test]
    fn missing_primary_identity_protects_its_registered_worktrees() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let checkout = volume.root.join("work/judge-9.abcD1234/checkout");
        raw_git(&volume.repo(), &["worktree", "add", "--detach", checkout.to_str().unwrap()]);
        raw_git(&volume.repo(), &["worktree", "lock", checkout.to_str().unwrap()]);
        build_file(&checkout.join("notes.md"), b"unpublished");
        std::fs::remove_file(volume.root.join("identity.json")).unwrap();
        let outcome = pass(
            &volume.root,
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_some(), "{outcome:?}");
        assert!(outcome.removed.is_empty());
        assert_eq!(std::fs::read(checkout.join("notes.md")).unwrap(), b"unpublished");
    }

    #[test]
    fn scratch_bytes_count_only_the_last_link_to_each_inode() {
        let volume = Volume::new();
        let scratch = volume.root.join("cache/judge-9");
        build_file(&scratch.join("binary"), &[7; 128]);
        std::fs::hard_link(scratch.join("binary"), scratch.join("binary-copy")).unwrap();
        build_file(&scratch.join("shared"), &[3; 64]);
        let survivor = volume.root.join("survivor");
        std::fs::hard_link(scratch.join("shared"), &survivor).unwrap();
        let outcome = pass(
            &volume.root,
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        assert!(!scratch.exists());
        assert_eq!(std::fs::read(survivor).unwrap(), [3; 64]);
        assert_eq!(outcome.scratch_bytes, 128);
        assert_eq!(outcome.bytes, 128);
        assert_eq!(outcome.removed[0].bytes, Some(128));
    }

    /// A worktree the pass removes whole does not count its build tree
    /// twice: a fresh one goes with the checkout and only the checkout is
    /// recorded; an idle one is freed and recorded first, and the checkout's
    /// own record then measures what is left. An untracked `target/` still
    /// pins its checkout: what is left of it may be user work.
    #[test]
    fn a_worktree_removed_whole_never_counts_its_build_tree_twice() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();

        // Fresh, and gitignored: the checkout is clean, so it goes whole.
        let ignored = volume.worktree("issue-40", false);
        std::fs::write(ignored.join(".gitignore"), "/target\n").unwrap();
        raw_git(&ignored, &["add", ".gitignore"]);
        raw_git(&ignored, &["commit", "-m", "ignore target"]);
        raw_git(
            &ignored,
            &[
                "push",
                volume.remote.to_string_lossy().as_ref(),
                "feature/issue-40",
            ],
        );
        raw_git(&ignored, &["fetch", "origin"]);
        cargo_tree(&ignored.join("target"));
        let merged = |branch: &str| -> PrAtHead {
            if branch.starts_with("feature/issue-4") {
                PrAtHead::Merged(merged_days_ago(30))
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(
            &volume.root,
            &args(24 * 3600, 3600),
            &|_: &Path, _: &str, branch: &str, _: &str| merged(branch),
            now,
        )
        .unwrap();
        assert!(!ignored.exists(), "a clean merged checkout goes with its fresh target");
        assert_eq!(outcome.build_trees_scanned, 1);
        assert_eq!(outcome.build_trees_removed, 0);
        assert_eq!(outcome.removed.len(), 1, "{:?}", outcome.removed);
        assert_eq!(outcome.removed[0].kind, "worktree");
        assert_eq!(outcome.bytes, outcome.removed[0].bytes.unwrap());
        assert_eq!(outcome.build_tree_bytes, 0);

        // Idle, ignored and merged: freed first, then the checkout goes.
        let idle = volume.worktree("issue-42", false);
        std::fs::write(idle.join(".gitignore"), "/target\n").unwrap();
        raw_git(&idle, &["add", ".gitignore"]);
        raw_git(&idle, &["commit", "-m", "ignore target"]);
        raw_git(
            &idle,
            &[
                "push",
                volume.remote.to_string_lossy().as_ref(),
                "feature/issue-42",
            ],
        );
        raw_git(&idle, &["fetch", "origin"]);
        cargo_tree(&idle.join("target"));
        // Idle and untracked: freed, and what is left keeps the checkout.
        let untracked = volume.worktree("issue-41", true);
        cargo_tree(&untracked.join("target"));
        for checkout in [&idle, &untracked] {
            age_tree(&checkout.join("target"), now - Duration::hours(48));
        }
        let outcome = pass(
            &volume.root,
            &args(24 * 3600, 3600),
            &|_: &Path, _: &str, branch: &str, _: &str| merged(branch),
            now,
        )
        .unwrap();
        assert!(!idle.exists());
        assert!(untracked.join("target/debug/x").is_file());
        assert!(!untracked.join("target/debug/deps").exists());
        let mut kinds: Vec<&str> = outcome
            .removed
            .iter()
            .map(|item| item.kind.as_str())
            .collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["build-tree", "build-tree", "worktree"], "{:?}", outcome.removed);
        assert_eq!(outcome.build_trees_removed, 2);
        assert_eq!(outcome.worktrees_removed, 1);
        let recorded: u64 = outcome.removed.iter().filter_map(|item| item.bytes).sum();
        assert_eq!(outcome.bytes, recorded, "nothing is counted twice");
    }

    /// Cargo output can be all that Git reports in a checkout. Freeing it would
    /// make the checkout look clean, to this pass or a later one, and the
    /// ignored notes beside it would go with the whole worktree. Such a tree
    /// stays. One with another reported file outside the generated folders is
    /// freed, and that file keeps the checkout.
    #[test]
    fn freeing_a_build_tree_never_makes_a_dirty_checkout_look_clean() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let exclude = volume.repo().join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "CACHEDIR.TAG\nreview-notes.md\n").unwrap();
        let now = Utc::now();
        let only = volume.worktree("issue-43", true);
        let beside = volume.worktree("issue-44", true);
        for checkout in [&only, &beside] {
            let target = checkout.join("target");
            build_file(&target.join("CACHEDIR.TAG"), SIG.as_bytes());
            build_file(&target.join("debug/deps/cache.o"), b"object");
            build_file(&target.join("review-notes.md"), b"unpublished");
        }
        build_file(&beside.join("target/debug/app"), b"binary");
        for checkout in [&only, &beside] {
            age_tree(&checkout.join("target"), now - Duration::hours(48));
        }
        assert_eq!(
            raw_git(&only, &["status", "--porcelain", "--untracked-files=all"]),
            "?? target/debug/deps/cache.o"
        );

        for turn in 1..=3 {
            let outcome = pass(
                &volume.root,
                &args_with_windows(24 * 3600, 0, 0, 3600),
                &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
                now,
            )
            .unwrap();
            for checkout in [&only, &beside] {
                assert_eq!(
                    std::fs::read(checkout.join("target/review-notes.md"))
                        .ok()
                        .as_deref(),
                    Some(b"unpublished".as_slice()),
                    "pass {turn}, {}: {outcome:?}",
                    checkout.display()
                );
            }
            assert_eq!(outcome.worktrees_removed, 0, "pass {turn}: {outcome:?}");
            assert_eq!(outcome.build_trees_removed, usize::from(turn == 1), "{outcome:?}");
            assert!(only.join("target/debug/deps/cache.o").is_file());
            assert!(!beside.join("target/debug/deps").exists());
        }
    }

    /// The pass inherits its environment, and Git reads pathspec settings from
    /// it. None may change which build trees stay, on any pass. The case runs
    /// in a process of its own per setting: this one's environment is shared.
    #[test]
    fn inherited_pathspec_settings_never_change_which_build_trees_stay() {
        let _fork = super::super::tests::fork_guard();
        let (_, module) = module_path!().split_once("::").unwrap();
        let case =
            format!("{module}::freeing_a_build_tree_never_makes_a_dirty_checkout_look_clean");
        for setting in ["LITERAL", "GLOB", "NOGLOB", "ICASE"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &case])
                .env(format!("GIT_{setting}_PATHSPECS"), "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{setting}: {stdout}");
            assert!(stdout.contains("1 passed"), "{setting} ran no test: {stdout}");
        }
    }

    /// #17445: step scratch under `work/` is reclaimed like `cache/`
    /// scratch, and nothing else under `work/` is — a recorded clone even
    /// when its slug reads like `<role>-<n>`, an unrecorded git repository,
    /// and the dot-directories Loom and the agents keep there.
    #[test]
    fn step_scratch_under_work_is_reclaimed_unless_it_is_a_clone() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let work = volume.root.join("work");
        let (clone, _record, _remote) = volume.additional_clone("acme-1234-01234567");
        assert!(
            is_step_scratch_name("acme-1234-01234567"),
            "the fixture's slug must read like step scratch"
        );
        let unrecorded = work.join("builder-7.P9aBC923/nested-repo");
        std::fs::create_dir_all(&unrecorded).unwrap();
        raw_git(&unrecorded, &["init", "-q", "-b", "main"]);
        let bare = work.join("judge-7.Wx7YR023");
        raw_git(&volume.repo(), &["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
        let kept = [
            work.join(".loom/leases"),
            work.join(".claude/sessions"),
            work.join(".identity/acme-1234-01234567.json"),
        ];
        std::fs::create_dir_all(&kept[0]).unwrap();
        std::fs::create_dir_all(&kept[1]).unwrap();
        let idle = work.join("builder-17174.VITbTlZZ");
        build_file(&idle.join("tmp.a1B2c3Dd/blob"), b"2 GB");
        let legacy = work.join("champion-358.QrTyUz");
        build_file(&legacy.join("blob"), b"step output");
        let ordinary_file = work.join("release-2026-notes.md");
        std::fs::write(&ordinary_file, "release notes").unwrap();
        let lookalikes = [
            "curator-repro-tmp",
            "release-2026-notes",
            "builder-9",
            "judge-9.",
            "bash-5.2",
            "bash-5.2C6789az",
            "builder-5.2",
            "builder-5.202612",
            "builder-5.20261215",
        ];
        for name in lookalikes {
            build_file(&work.join(name).join("local-fix.patch"), b"unpublished");
        }
        let active = work.join("judge-1.deadbeef");
        let result = active.join("pytest-of-loom/pytest-0/result");
        build_file(&result, b"initial");
        let now = Utc::now();
        let old = now - Duration::hours(48);
        for dir in [&idle, &legacy, &active, unrecorded.parent().unwrap(), &bare] {
            age_tree(dir, old);
        }
        for name in lookalikes {
            age_tree(&work.join(name), old);
        }
        set_mtime(&ordinary_file, old);
        std::fs::write(&result, "rewritten").unwrap();
        set_mtime(&result, now - Duration::minutes(5));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        assert!(!idle.exists());
        assert!(!legacy.exists(), "an idle six-character scratch suffix is reclaimed");
        assert!(ordinary_file.is_file());
        assert!(result.is_file(), "fresh descendant protects an old step directory");
        for name in lookalikes {
            assert_eq!(
                std::fs::read(work.join(name).join("local-fix.patch")).unwrap(),
                b"unpublished",
                "{name}"
            );
        }
        assert!(clone.join(".git").is_dir() && clone.join("fixture").is_file());
        assert!(unrecorded.join(".git").is_dir(), "an unrecorded repository is not scratch");
        assert_eq!(raw_git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
        for path in &kept {
            assert!(path.exists(), "{} must stay", path.display());
        }
        assert_eq!(outcome.scratch_removed, 2);
        assert_eq!(outcome.removed.len(), 2);
        for path in ["work/builder-17174.VITbTlZZ", "work/champion-358.QrTyUz"] {
            assert!(outcome
                .removed
                .iter()
                .any(|item| item.kind == "scratch" && item.path == path));
        }
        assert_eq!(outcome.bytes, outcome.scratch_bytes);
    }

    #[test]
    fn scratch_sweeps_preserve_registered_checkouts_regardless_of_location_or_name() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, _, _) = volume.additional_clone("pytest-of-tools-01234567");
        let now = Utc::now();
        let old = now - Duration::days(2);
        let notes = clone.join("notes.md");
        std::fs::write(&notes, "unpublished").unwrap();
        // The linked checkouts belong to an additional clone, and each has a
        // scratch-shaped ancestor. Both sweeps must consult its Git inventory.
        let mut files = vec![notes];
        for parent in [
            "work/judge-9.abcD1234",
            "cache/pytest-of-tools",
            "builder-7.tmp",
        ] {
            let scratch = volume.root.join(parent);
            // Put one checkout at a numbered run so its parent would
            // otherwise pass the pytest layout check.
            let checkout = scratch.join(if parent == "cache/pytest-of-tools" {
                "pytest-0"
            } else {
                "checkout"
            });
            raw_git(&clone, &["worktree", "add", "--detach", checkout.to_str().unwrap()]);
            raw_git(&clone, &["worktree", "lock", checkout.to_str().unwrap()]);
            let file = checkout.join("pytest-of-inner/notes");
            build_file(&file, b"unpublished");
            files.push(file);
            age_tree(&scratch, old);
        }

        age_tree(&clone, old);
        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        for file in files {
            assert_eq!(std::fs::read_to_string(file).unwrap(), "unpublished");
        }
    }

    #[test]
    fn scratch_keeps_the_locked_checkout_of_a_clone_with_no_identity_record() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, identity, _) = volume.additional_clone("acme-widget-01234567");
        let step = volume.root.join("work/judge-9.abcD1234");
        let checkout = step.join("checkout");
        raw_git(
            &clone,
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                checkout.to_str().unwrap(),
            ],
        );
        let review = checkout.join("review.md");
        std::fs::write(&review, "unpublished review").unwrap();
        std::fs::remove_file(identity).unwrap();

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::hours(48),
        )
        .unwrap();
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(std::fs::read_to_string(review).unwrap(), "unpublished review");
        assert!(repository::worktree_entries(&clone)
            .unwrap()
            .iter()
            .any(|entry| entry.path == checkout && entry.locked));
    }

    #[test]
    fn scratch_keeps_a_moved_checkout_with_a_locked_registration_at_its_old_path() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let original = detached_pr(&volume, "pr-9");
        raw_git(&repo, &["worktree", "lock", original.to_str().unwrap()]);
        let head = raw_git(&original, &["rev-parse", "HEAD"]);
        let step = volume.root.join("work/judge-9.abcD1234");
        std::fs::create_dir_all(&step).unwrap();
        let checkout = step.join("checkout");
        std::fs::rename(&original, &checkout).unwrap();
        let review = checkout.join("review.md");
        std::fs::write(&review, "unpublished review").unwrap();
        assert_eq!(raw_git(&checkout, &["rev-parse", "HEAD"]), head);
        assert!(repository::worktree_entries(&repo)
            .unwrap()
            .iter()
            .any(|entry| entry.path == original && entry.locked));

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::hours(48),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_some(), "{outcome:?}");
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(std::fs::read_to_string(review).unwrap(), "unpublished review");
        assert_eq!(raw_git(&checkout, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn an_incomplete_checkout_inventory_preserves_scratch() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, _, _) = volume.additional_clone("acme-widget-01234567");
        // The record is intact but Git cannot enumerate its worktrees.
        std::fs::rename(clone.join(".git"), clone.join("git-backup")).unwrap();
        let scratch = volume.root.join("work/judge-9.abcD1234/pytest-of-loom");
        build_file(&scratch.join("pytest-0/notes"), b"keep");
        let outcome = pass(
            &volume.root,
            &args(3600, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_some(), "{outcome:?}");
        assert!(outcome.removed.is_empty());
        assert!(scratch.join("pytest-0/notes").is_file());
    }

    /// #17445: an idle `pytest-of-<user>` tree goes whole wherever it sits
    /// — inside a step's fresh scratch, two levels under a `mktemp`
    /// directory, under the temp dir — nested fixture repositories and
    /// pytest's `pytest-current` link included. A fresh one stays, so does
    /// anything that is not pytest's root name, and a recorded clone is
    /// never looked inside.
    #[test]
    fn idle_pytest_trees_are_reaped_with_their_nested_fixture_repos() {
        let volume = Volume::new();
        let tmp = tempfile::tempdir().unwrap();
        let cache = volume.root.join("cache");
        let in_scratch = cache.join("builder-17174.1a2b3c4d/pytest-of-loom");
        let deep = cache.join("judge-9661.deadbeef/tmp.a1B2c3/pytest-of-loom");
        let in_tmp = tmp.path().canonicalize().unwrap().join("pytest-of-loom");
        let fresh = cache.join("curator-2.abcdef01/pytest-of-loom");
        let (clone, _record, _remote) = volume.additional_clone("acme-widget-01234567");
        let in_clone = clone.join("scratch/pytest-of-loom");
        for (root, run) in [
            (&in_scratch, "pytest-0"),
            (&deep, "pytest-12"),
            (&in_tmp, "pytest-3"),
            (&fresh, "pytest-7"),
            (&in_clone, "pytest-1"),
        ] {
            let fixture = root.join(run).join("fixture-repo");
            std::fs::create_dir_all(&fixture).unwrap();
            raw_git(&fixture, &["init", "-q", "-b", "main"]);
            std::fs::write(fixture.join("tracked"), "x").unwrap();
            raw_git(&fixture, &["add", "."]);
            raw_git(&fixture, &["commit", "-q", "-m", "fixture"]);
            // Pytest currently makes an absolute symlink. Keep one
            // relative symlink in the fixtures for relocated scratch.
            let current = if root == &deep {
                PathBuf::from(run)
            } else {
                root.join(run)
            };
            std::os::unix::fs::symlink(current, root.join("pytest-current")).unwrap();
        }
        build_file(
            &in_scratch.join("garbage-7a10f972-8390-40cf-bf3a-34ff181cb8e3/result"),
            b"pytest's interrupted cleanup",
        );
        let lookalikes = [
            cache.join("pytest-0"),
            cache.join("pytest-of-"),
            cache.join(".pytest_cache"),
        ];
        for dir in &lookalikes {
            std::fs::create_dir_all(dir.join("pytest-1")).unwrap();
        }
        let now = Utc::now();
        for root in [&in_scratch, &deep, &in_tmp] {
            age_tree(root, now - Duration::hours(48));
        }

        let outcome = reclaim(
            &volume.root,
            tmp.path(),
            &args(24 * 3600, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            &no_pr,
            now,
            &Budget(None),
        )
        .unwrap();

        assert!(!in_scratch.exists(), "reaped inside a step's fresh scratch");
        assert!(in_scratch.parent().unwrap().is_dir(), "the fresh scratch around it stays");
        assert!(!deep.exists(), "reaped from under a mktemp directory");
        assert!(deep.parent().unwrap().is_dir());
        assert!(!in_tmp.exists(), "reaped from under the temp dir");
        assert!(fresh.is_dir(), "a tree written within the floor stays");
        assert!(in_clone.join("pytest-1").is_dir(), "never looked for inside a recorded clone");
        for dir in &lookalikes {
            assert!(dir.join("pytest-1").is_dir(), "{} is not pytest's root", dir.display());
        }
        assert_eq!(outcome.pytest_scanned, 4, "the clone's tree is never found");
        assert_eq!(outcome.pytest_removed, 3);
        assert!(outcome.pytest_bytes > 0);
        assert!(outcome.tmp_pytest_bytes > 0);
        assert_eq!(outcome.bytes, outcome.pytest_bytes);
        assert_eq!(
            outcome.bytes + outcome.tmp_pytest_bytes,
            outcome
                .removed
                .iter()
                .filter_map(|item| item.bytes)
                .sum::<u64>()
        );
        assert_eq!(outcome.scratch_removed, 0);
        assert!(outcome.removed.iter().all(|item| item.kind == "pytest"));
        let paths: BTreeSet<String> = outcome
            .removed
            .iter()
            .map(|item| item.path.clone())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "cache/builder-17174.1a2b3c4d/pytest-of-loom".to_owned(),
                "cache/judge-9661.deadbeef/tmp.a1B2c3/pytest-of-loom".to_owned(),
                in_tmp.display().to_string(),
            ])
        );
    }

    /// A `.git` directory inside a run can be the only object store of a
    /// checkout elsewhere: `core.worktree` names it, or nothing does (`git init
    /// --separate-git-dir` leaves only the checkout's own gitfile). Such a run
    /// stays, as does one whose repository Git cannot read. An ordinary
    /// fixture and a `.git` that holds no history still go.
    #[test]
    fn pytest_sweep_preserves_the_history_of_a_checkout_outside_the_run() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let cache = volume.root.join("cache");
        let outside = volume._temp.path().canonicalize().unwrap().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let tool = |user: &str| cache.join(format!("pytest-of-{user}/pytest-0/tool"));
        let commit = |checkout: &Path| {
            build_file(&checkout.join("notes.md"), b"unpublished");
            raw_git(checkout, &["add", "."]);
            raw_git(checkout, &["commit", "-q", "-m", "local"]);
            raw_git(checkout, &["rev-parse", "HEAD"])
        };

        let mut owners = Vec::new();
        for user in ["worktree", "separate"] {
            let (checkout, git_dir) = (outside.join(user), tool(user).join(".git"));
            std::fs::create_dir_all(tool(user)).unwrap();
            let separate = format!("--separate-git-dir={}", git_dir.display());
            raw_git(&outside, &["init", "-q", "-b", "main", &separate, user]);
            if user == "worktree" {
                raw_git(&checkout, &["config", "core.worktree", checkout.to_str().unwrap()]);
            }
            let tip = commit(&checkout);
            owners.push((checkout, tip));
        }
        for user in ["unreadable", "fixture"] {
            std::fs::create_dir_all(tool(user)).unwrap();
            raw_git(&tool(user), &["init", "-q", "-b", "main"]);
            commit(&tool(user));
        }
        std::fs::write(tool("unreadable").join(".git/config"), "[core\n").unwrap();
        std::fs::create_dir_all(tool("empty").join(".git")).unwrap();
        build_file(&tool("standin").join(".git/HEAD"), b"ref: refs/heads/main\n");
        build_file(&tool("standin").join(".git/config"), b"[core]\n");
        let now = Utc::now();
        age_tree(&cache, now - Duration::days(2));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        for (checkout, tip) in owners {
            let found = git_out(&checkout, &["cat-file", "-e", &tip]);
            assert!(found.status.success(), "{} lost {tip}: {outcome:?}", checkout.display());
        }
        assert!(tool("unreadable").join("notes.md").is_file(), "{outcome:?}");
        for user in ["fixture", "empty", "standin"] {
            assert!(!tool(user).exists(), "{user}: {outcome:?}");
        }
        assert_eq!((outcome.pytest_scanned, outcome.pytest_removed), (6, 3), "{outcome:?}");
    }

    #[test]
    fn pytest_sweep_preserves_bare_repositories_and_ambiguous_roots() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let work = volume.root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bare = work.join("pytest-of-tools.git");
        raw_git(&volume.repo(), &["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
        raw_git(&bare, &["branch", "local-only", "HEAD"]);
        let branch = raw_git(&bare, &["rev-parse", "refs/heads/local-only"]);

        let prefixed = work.join("pytest-of-notes");
        let mixed = work.join("pytest-of-mixed");
        let wrong_type = work.join("pytest-of-file");
        let wrong_link = work.join("pytest-of-link");
        build_file(&prefixed.join("notes.md"), b"keep");
        build_file(&mixed.join("pytest-1/result"), b"result");
        build_file(&mixed.join("notes.md"), b"keep");
        build_file(&wrong_type.join("pytest-1"), b"keep");
        build_file(&wrong_link.join("pytest-1/result"), b"keep");
        std::os::unix::fs::symlink(&prefixed, wrong_link.join("pytest-current")).unwrap();
        let now = Utc::now();
        for path in [&bare, &prefixed, &mixed, &wrong_type, &wrong_link] {
            age_tree(path, now - Duration::days(2));
        }

        let outcome = pass(
            &volume.root,
            &args_with_windows(86_400, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert!(outcome.removed.is_empty(), "{:?}", outcome.removed);
        assert_eq!(outcome.pytest_scanned, 0);
        assert_eq!(raw_git(&bare, &["rev-parse", "refs/heads/local-only"]), branch);
        for path in [
            prefixed.join("notes.md"),
            mixed.join("notes.md"),
            wrong_type.join("pytest-1"),
            wrong_link.join("pytest-1/result"),
        ] {
            assert_eq!(std::fs::read(path).unwrap(), b"keep");
        }
    }

    #[test]
    fn tmp_pytest_cleanup_alone_does_not_relieve_seat_disk_pressure() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let tmp = tempfile::tempdir().unwrap();
        let pytest = tmp.path().join("pytest-of-loom");
        build_file(&pytest.join("pytest-0/result"), &[1; 4096]);
        let now = Utc::now();
        age_tree(&pytest, now - Duration::days(2));
        let outcome = reclaim(
            &volume.root,
            tmp.path(),
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            &no_pr,
            now,
            &Budget(None),
        )
        .unwrap();
        assert!(!pytest.exists());
        assert_eq!(outcome.pytest_removed, 1);
        assert_eq!(outcome.removed[0].bytes, Some(4096));
        assert_eq!(outcome.tmp_pytest_bytes, 4096);
        assert_eq!(outcome.pytest_bytes, 0);
        assert_eq!(outcome.bytes, 0);
        let report = walk(vec![SeatWalkResult {
            account: "fixture".into(),
            result: Ok(outcome),
            elapsed: std::time::Duration::ZERO,
            image: None,
        }]);
        assert!(!report.reclaimed_anything());
    }

    #[test]
    fn symlinked_scan_roots_are_never_cleaned_through() {
        let _fork = super::super::tests::fork_guard();
        use std::os::unix::fs::symlink;

        for name in ["work", "cache", "tmp"] {
            let volume = Volume::new();
            let outside = tempfile::tempdir().unwrap();
            let tmp = volume._temp.path().join("tmp");
            let link = if name == "tmp" {
                tmp.clone()
            } else {
                volume.root.join(name)
            };
            if link.exists() {
                std::fs::rename(&link, volume._temp.path().join("original-root")).unwrap();
            }
            symlink(outside.path(), &link).unwrap();
            for item in ["judge-9.AbC1x2y3/note", "pytest-of-loom/pytest-0/note"] {
                build_file(&outside.path().join(item), b"keep");
            }
            let now = Utc::now();
            age_tree(outside.path(), now - Duration::days(2));
            let outcome = reclaim(
                &volume.root,
                &tmp,
                &args(86_400, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                &no_pr,
                now,
                &Budget(None),
            )
            .unwrap();
            assert!(outcome.removed.is_empty(), "{name}: {outcome:?}");
            for item in ["judge-9.AbC1x2y3/note", "pytest-of-loom/pytest-0/note"] {
                assert!(outside.path().join(item).is_file(), "{name}/{item}");
            }
        }
    }

    /// The new classes reach the host's spans and lines with their own
    /// counts, and their bytes are never charged to the worktree phase.
    #[test]
    fn cache_reclaims_are_reported_apart_from_worktree_bytes() {
        let outcome = SeatReclaimOutcome {
            build_trees_scanned: 4,
            build_trees_removed: 3,
            build_tree_bytes: 300,
            pytest_scanned: 2,
            pytest_removed: 2,
            pytest_bytes: 50,
            bytes: 350,
            ..SeatReclaimOutcome::default()
        };
        let ((), captured) = crate::observability::ops::capture::capture(|| {
            report_seat("agent-7", &outcome, std::time::Duration::from_secs(1));
        });
        let passes: Vec<(&str, &str, &str, &str)> = captured
            .spans
            .iter()
            .filter(|span| span.name.as_str() == "reaper.pass")
            .map(|span| {
                (
                    span.attributes["loom.reaper.phase"].as_str(),
                    span.attributes["loom.reaper.scanned"].as_str(),
                    span.attributes["loom.reaper.removed"].as_str(),
                    span.attributes["loom.reaper.bytes"].as_str(),
                )
            })
            .collect();
        assert_eq!(passes, [("reap", "0", "0", "0"), ("reclaim", "6", "5", "350")]);
        let report = walk(vec![SeatWalkResult {
            account: "agent-7".into(),
            result: Ok(outcome),
            elapsed: std::time::Duration::from_secs(1),
            image: None,
        }]);
        assert_eq!(report.build_trees_removed(), 3);
        assert_eq!(report.pytest_removed(), 2);
        assert!(report.reclaimed_anything());
        assert!(
            report
                .summary()
                .contains("3 build tree(s), 2 pytest tree(s)"),
            "{}",
            report.summary()
        );
    }

    // ===================================================================
    // Removal records (#14889): every successful removal names what went,
    // with the volume-relative path keeping `cache/judge-42` distinct from
    // `judge-42`; preserved items produce none.
    // ===================================================================

    #[test]
    fn removal_records_name_each_removed_item_and_nothing_preserved() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let eligible = volume.worktree("issue-30", true);
        let expected_tip = raw_git(&eligible, &["rev-parse", "HEAD"]).trim().to_owned();
        let preserved = volume.worktree("issue-31", true);

        // Same-named scratch at the volume root and under cache/, plus a
        // live (preserved) sibling: the records must tell them apart.
        let cache = volume.root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("sta-6421"), "1234").unwrap();
        std::fs::write(volume.root.join("sta-6421"), "12").unwrap();
        std::fs::write(cache.join("live-7777"), "fresh").unwrap();
        let now = Utc::now();
        for path in [cache.join("sta-6421"), volume.root.join("sta-6421")] {
            set_mtime(&path, now - Duration::hours(48));
        }

        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            match branch {
                "feature/issue-30" => PrAtHead::Merged(merged_days_ago(30)),
                "feature/issue-31" => PrAtHead::Open,
                _ => PrAtHead::NoPr,
            }
        };
        let outcome = pass(&volume.root, &args(24 * 3600, 3600), &lookup, now).unwrap();

        assert_eq!(outcome.removed.len(), 3, "{:?}", outcome.removed);
        // The worktree record: relative path, branch and the FULL
        // pre-removal tip captured before deletion.
        let worktree = outcome
            .removed
            .iter()
            .find(|item| item.kind == "worktree")
            .expect("a worktree record");
        assert_eq!(worktree.path, "repo/.loom/worktrees/issue-30");
        assert_eq!(worktree.branch.as_deref(), Some("feature/issue-30"));
        assert_eq!(worktree.tip.as_deref(), Some(expected_tip.as_str()));
        assert_eq!(worktree.tip.as_deref().map(str::len), Some(40));
        assert_eq!(worktree.bytes, Some(outcome.bytes - outcome.scratch_bytes));

        // The scratch records: relative names, the byte counts reclaim
        // already computed, and the same name distinguishable by location.
        let scratch: Vec<_> = outcome
            .removed
            .iter()
            .filter(|item| item.kind == "scratch")
            .collect();
        assert_eq!(scratch.len(), 2);
        let by_path = |p: &str| {
            scratch
                .iter()
                .find(|item| item.path == p)
                .unwrap_or_else(|| panic!("no record for {p}"))
        };
        assert_eq!(by_path("cache/sta-6421").bytes, Some(4));
        assert_eq!(by_path("sta-6421").bytes, Some(2));
        assert_eq!(scratch.iter().filter(|item| item.bytes.is_some()).count(), 2);
        // The records' byte totals agree with the outcome's counters.
        assert_eq!(
            scratch
                .iter()
                .map(|item| item.bytes.unwrap_or(0))
                .sum::<u64>(),
            outcome.scratch_bytes
        );
        // Preserved items — the open-PR worktree and the live scratch
        // entry — produce zero records.
        assert!(
            outcome
                .removed
                .iter()
                .all(|item| !item.path.contains("issue-31") && !item.path.contains("live-7777")),
            "{:?}",
            outcome.removed
        );
        assert!(preserved.exists());
        assert!(cache.join("live-7777").exists());
        // The describe() line keeps the record auditable: path, branch, tip.
        let line = worktree.describe();
        assert!(
            line.contains("repo/.loom/worktrees/issue-30")
                && line.contains("feature/issue-30")
                && line.contains(&expected_tip),
            "{line}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_removal_names_remain_distinct_in_the_audit_record() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let root = Path::new("/volume");
        let one = root.join(OsStr::from_bytes(b"cache/judge-42-\xfe"));
        let two = root.join(OsStr::from_bytes(b"cache/judge-42-\xff"));
        assert_ne!(relative(root, &one), relative(root, &two));
        assert!(!relative(root, &one).contains('\u{fffd}'));
        let valid = "cache/judge-42-\u{fffd}";
        assert_eq!(relative(root, &root.join(valid)), valid);
    }

    #[test]
    fn bounded_removal_spans_identify_each_escaped_scratch_path_in_the_log() {
        let volume = tempfile::tempdir().unwrap();
        let cache = volume.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let long = format!("judge-42-{}", "\u{1}".repeat(70));
        let names = ["judge-42-a\nb", "judge-42-c\nd", &long, "judge-42-plain"];
        for name in names {
            std::fs::write(cache.join(name), b"same").unwrap();
        }
        let mut outcome = SeatReclaimOutcome::default();
        reclaim_scratch(
            volume.path(),
            &[],
            86_400,
            Utc::now() + Duration::days(2),
            &Budget(None),
            &mut outcome,
        );
        assert_eq!(outcome.scratch_removed, names.len());
        let (logs, captured) = crate::observability::ops::capture::capture(|| {
            crate::test_log_capture::capture_logs(|| {
                report_seat("fixture-seat", &outcome, std::time::Duration::from_secs(1))
            })
        });
        let spans: Vec<_> = captured
            .spans
            .into_iter()
            .filter(|span| span.name.as_str() == "reaper.removal")
            .map(|span| span.bounded())
            .collect();
        assert_eq!(spans.len(), names.len());
        for name in names {
            assert!(!cache.join(name).exists());
            let path = format!("cache/{name}");
            let matches: Vec<_> = logs
                .iter()
                .filter(|(_, line)| line.contains(&format!("{path:?}")))
                .collect();
            assert_eq!(matches.len(), 1, "one full escaped log line for {path:?}");
            let (_, line) = matches[0];
            assert!(!line.contains('\n'));
            let matching: Vec<_> = spans
                .iter()
                .filter(|span| {
                    line.contains(&format!("trace_id={}", span.context.trace_id.as_str()))
                })
                .collect();
            assert_eq!(matching.len(), 1, "one exported record matches {line}");
            let attrs = &matching[0].attributes;
            assert_eq!(attrs["loom.reaper.removal.bytes"], "4");
            assert_eq!(
                attrs.get("loom.reaper.removal.path"),
                (!name.chars().any(char::is_control)).then_some(&path)
            );
            let escaped = name.escape_debug().to_string();
            assert_eq!(
                attrs.get("loom.reaper.removal.name"),
                (escaped.len() <= 256).then_some(&escaped)
            );
        }
    }

    /// #14889: a Git inspection error no longer throws away the outcome —
    /// inspection stops exactly as before, but the scratch removals already
    /// completed and the failure indication reach the host together.
    #[test]
    fn a_git_inspection_failure_still_reports_the_completed_removals() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        // An eligible scratch entry: reclaimed before the worktree half runs.
        let cache = volume.root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("sta-6421"), "4 GB").unwrap();
        set_mtime(&cache.join("sta-6421"), Utc::now() - Duration::hours(48));
        // Git can enumerate this checkout before either scratch sweep, but
        // its status inspection fails later in the worktree phase.
        let broken = volume.worktree("broken-index", true);
        let index =
            raw_git(&broken, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        std::fs::write(index, b"invalid index").unwrap();
        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, Utc::now())
                .unwrap();
        assert_eq!(outcome.scratch_removed, 1, "{:?}", outcome);
        assert!(
            outcome
                .inspection_error
                .as_deref()
                .is_some_and(|e| !e.is_empty()),
            "the failure is carried alongside the removals: {:?}",
            outcome.inspection_error
        );
        assert_eq!(outcome.removed.len(), 1);

        // Drive the partial outcome through the host reporting path: the
        // failure is reported AND each earlier removal published once.
        let logs = crate::test_log_capture::capture_logs(|| {
            let ((), captured) = crate::observability::ops::capture::capture(|| {
                report_seat("agent-1", &outcome, std::time::Duration::from_secs(1));
            });
            let removals: Vec<_> = captured
                .spans
                .iter()
                .filter(|span| span.name.as_str() == "reaper.removal")
                .collect();
            assert_eq!(removals.len(), 1, "each earlier removal exactly once");
            let summaries: Vec<_> = captured
                .spans
                .iter()
                .filter(|span| span.name.as_str() == "reaper.pass")
                .map(|span| span.attributes["loom.reaper.phase"].as_str())
                .collect();
            assert_eq!(summaries, ["reap", "reclaim"], "both summaries stand");
            assert_eq!(removals[0].attributes["loom.reaper.removal.path"], "cache/sta-6421");
        });
        assert!(
            logs.iter().any(|(level, line)| *level == log::Level::Warn
                && line.contains("agent-1")
                && line.contains("Git inspection error")),
            "the host reports the failure: {logs:?}"
        );
        assert!(
            logs.iter()
                .any(|(_, line)| line.contains("agent-1") && line.contains("cache/sta-6421")),
            "the host still logs the removed item: {logs:?}"
        );
    }

    // ===================================================================
    // The merged-only row classification the verb's lookup builds on
    // (#14678: closed-unmerged is preserved here, finished-at-head is not
    // the same question).
    // ===================================================================

    fn row(
        state: &str,
        merged_at: Option<&str>,
        closed_at: Option<&str>,
        sha: &str,
    ) -> crate::worktree_ops::clean_owner::PrRowRest {
        serde_json::from_value(serde_json::json!({
            "state": state,
            "merged_at": merged_at,
            "closed_at": closed_at,
            "head": {"ref": "feature/x", "sha": sha, "repo": {"full_name": "Owner/Repo"}},
            "base": {"repo": {"full_name": "Owner/Repo"}},
        }))
        .unwrap()
    }

    /// The one shape every eligible sibling is built from: closed and merged
    /// at `sha`.
    fn merged(sha: &str) -> crate::worktree_ops::clean_owner::PrRowRest {
        row("closed", Some("2020-01-01T00:00:00Z"), Some("2020-01-01T00:00:00Z"), sha)
    }

    #[test]
    fn pr_at_head_rows_are_merged_only_and_open_wins() {
        assert_eq!(
            pr_at_head_in_rows(&[merged("tip")], "Owner/Repo", "feature/x", "tip"),
            PrAtHead::Merged("2020-01-01T00:00:00Z".into())
        );
        // A newer open PR on the same branch takes precedence over the merge.
        let open = row("open", None, None, "other");
        assert_eq!(
            pr_at_head_in_rows(&[merged("tip"), open], "Owner/Repo", "feature/x", "tip"),
            PrAtHead::Open
        );
        // Closed without merging at the tip: preserved by the seat pass.
        let closed = row("closed", None, Some("2020-01-01T00:00:00Z"), "tip");
        assert_eq!(
            pr_at_head_in_rows(&[closed], "Owner/Repo", "feature/x", "tip"),
            PrAtHead::ClosedNoMerge
        );
        // A merge at a different tip leaves no merge at this tip.
        assert_eq!(
            pr_at_head_in_rows(&[merged("older")], "Owner/Repo", "feature/x", "tip"),
            PrAtHead::NoPr
        );
        // A truncated or foreign record is never evidence.
        assert_eq!(
            pr_at_head_in_rows(&[merged("tip")], "Other/Repo", "feature/x", "tip"),
            PrAtHead::Unknown
        );
        let many: Vec<_> = (0..100).map(|i| merged(&format!("tip{i}"))).collect();
        assert_eq!(pr_at_head_in_rows(&many, "Owner/Repo", "feature/x", "tip"), PrAtHead::Unknown);
    }

    // ===================================================================
    // The host report folds seat outcomes
    // ===================================================================

    #[test]
    fn the_host_wide_cooldown_suppresses_only_a_recent_pass() {
        let now = Utc::now();
        assert!(cooldown_skip(None, now, 1800).is_none(), "a first pass runs");
        assert!(
            cooldown_skip(Some(now - chrono::Duration::seconds(60)), now, 1800).is_some(),
            "a pass 60s ago is inside a 30m cooldown"
        );
        let held = cooldown_skip(Some(now - chrono::Duration::seconds(1800)), now, 1800);
        assert!(held.is_none(), "a pass exactly one cooldown old re-runs: {held:?}");
        // Clock skew backwards never wedges the cooldown shut.
        assert!(cooldown_skip(Some(now + chrono::Duration::hours(1)), now, 1800).is_none());
    }

    #[test]
    fn report_sums_across_seats() {
        let one = SeatReclaimOutcome {
            worktrees_scanned: 3,
            worktrees_removed: 1,
            worktrees_failed: 0,
            preserved: vec!["PR still open".into()],
            bytes: 300,
            scratch_removed: 2,
            scratch_scanned: 2,
            scratch_bytes: 40,
            trees_scanned: 2,
            trees_removed: 1,
            trees_failed: 0,
            tree_bytes: 200,
            trees_preserved: vec!["uncommitted changes in clone (work/other)".into()],
            clones_scanned: 0,
            clones_removed: 0,
            clones_failed: 0,
            clone_bytes: 0,
            clones_preserved: Vec::new(),
            removed: Vec::new(),
            ..SeatReclaimOutcome::default()
        };
        let report = SeatReclaimReport {
            skipped: None,
            seats: vec![
                SeatWalkResult {
                    account: "agent-1".into(),
                    result: Ok(one),
                    elapsed: std::time::Duration::from_secs(3),
                    image: Some("ghcr.io/2amlogic/loom-worker-session:0.20.1313".into()),
                },
                SeatWalkResult {
                    account: "agent-2".into(),
                    result: Err(SeatSkip::Busy),
                    elapsed: std::time::Duration::from_millis(12),
                    image: None,
                },
            ],
        };
        assert_eq!(report.worktrees_removed(), 1);
        assert_eq!(report.scratch_removed(), 2);
        assert_eq!(report.trees_removed(), 1);
        assert_eq!(report.clones_removed(), 0);
        assert!(report.reclaimed_anything());
        assert_eq!(report.bytes(), 300);
        assert!(report.summary().contains("worktree"));
        assert!(report.summary().contains("1 tree(s)"));
        assert!(report.summary().contains("0 clone(s)"));
        let skipped = SeatReclaimReport {
            skipped: Some("disabled".into()),
            seats: Vec::new(),
        };
        assert!(skipped.summary().contains("disabled"));

        // A whole-clone removal counts on its own, and residue an earlier
        // pass left is a reclaim too (#16145).
        let clones = walk(vec![SeatWalkResult {
            account: "agent-3".into(),
            result: Ok(SeatReclaimOutcome {
                clones_scanned: 1,
                clones_removed: 1,
                clone_bytes: 4096,
                bytes: 4096,
                ..SeatReclaimOutcome::default()
            }),
            elapsed: std::time::Duration::from_secs(4),
            image: None,
        }]);
        assert_eq!(clones.clones_removed(), 1);
        assert_eq!(clones.trees_removed(), 0);
        assert!(clones.reclaimed_anything());
        assert!(clones.summary().contains("1 clone(s)"), "{}", clones.summary());
        let residue = walk(vec![SeatWalkResult {
            account: "agent-4".into(),
            result: Ok(SeatReclaimOutcome {
                clone_bytes: 2048,
                bytes: 2048,
                ..SeatReclaimOutcome::default()
            }),
            elapsed: std::time::Duration::from_secs(1),
            image: None,
        }]);
        assert!(residue.reclaimed_anything(), "a sweep that freed bytes is a reclaim");
    }

    // ===================================================================
    // Off the dispatch tick (#14777): scheduling, single-flight, recovery
    // ===================================================================

    /// Bounded wait for `cond` — the failure guard the #14777 test plan
    /// names: these tests gate a walk on a channel, so an unbounded wait
    /// would hang the binary instead of failing it.
    fn soon(cond: impl Fn() -> bool) -> bool {
        for _ in 0..2_000 {
            if cond() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    /// A walk body that signals each invocation and then holds the walk open
    /// until the test drops the release sender — the gate the single-flight
    /// tests open from the test side. The body is one shared [`Arc`], so
    /// every trigger handed a clone schedules the *same* counting walk.
    struct HeldWalk {
        release: Option<std::sync::mpsc::Sender<()>>,
        started: std::sync::mpsc::Receiver<PathBuf>,
        invocations: Arc<std::sync::atomic::AtomicUsize>,
        body: WalkBody,
    }

    impl HeldWalk {
        /// A held walk that reports nothing removed once released.
        fn new() -> Self {
            Self::returning(SeatReclaimReport {
                skipped: None,
                seats: Vec::new(),
            })
        }

        /// A held walk that reports `report` once released (#15980: the
        /// deferral tests need a walk that removed something as well as an
        /// empty one).
        fn returning(report: SeatReclaimReport) -> Self {
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let (started_tx, started_rx) = std::sync::mpsc::channel::<PathBuf>();
            let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let inv = Arc::clone(&invocations);
            let release = std::sync::Mutex::new(release_rx);
            let body: WalkBody = Arc::new(move |root| {
                inv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                started_tx.send(root).unwrap();
                // Hold the walk open: the trigger that scheduled it has long
                // since returned.
                let _ = release.lock().unwrap().recv();
                report.clone()
            });
            Self {
                release: Some(release_tx),
                started: started_rx,
                invocations,
                body,
            }
        }

        fn body(&self) -> WalkBody {
            Arc::clone(&self.body)
        }

        /// Open the gate: the held walk's `recv` fails and the worker exits.
        fn open_the_gate(&mut self) {
            self.release = None;
        }
    }

    /// AC: one walk host-wide. The first eligible trigger schedules the
    /// sequential walk on a blocking worker and returns without awaiting it;
    /// a trigger from a second root — even past the cooldown — finds the
    /// walk in flight and queues nothing, including after the worker is
    /// released. A later eligible trigger (cooldown elapsed) can start a
    /// new walk.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_walk_is_single_flight_across_roots_and_never_queues_a_duplicate() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("a");
        let root_b = tmp.path().join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let t0 = Utc::now();
        let mut walk = HeldWalk::new();

        // The first trigger returns immediately — this is the dispatch tick
        // advancing past a walk that is still blocked.
        let started = std::time::Instant::now();
        assert_eq!(
            schedule_with(&root_a, t0, SeatWalkTrigger::EagerPass, walk.body()),
            SeatScheduling::Pending
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "scheduling must not await the walk"
        );
        assert!(walk_in_flight_for_test());
        let walked_root = walk
            .started
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the scheduled walk must start");
        assert_eq!(walked_root, root_a, "the originating root reaches the body");

        // A second trigger from another root, past the cooldown, while the
        // first walk is still held: pending, not a second walk.
        assert_eq!(
            schedule_with(
                &root_b,
                t0 + chrono::Duration::seconds(3600),
                SeatWalkTrigger::EagerPass,
                walk.body()
            ),
            SeatScheduling::Pending
        );
        assert_eq!(
            walk.invocations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a walk in flight absorbs a past-cooldown trigger from another root"
        );

        // Release the worker; the watch for a queued duplicate keeps polling
        // until the walk has fully exited, so nothing can slip in behind it.
        walk.open_the_gate();
        assert!(soon(|| !walk_in_flight_for_test()), "the walk must finish after release");
        assert_eq!(
            walk.invocations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no duplicate walk was queued behind the in-flight one"
        );

        // The cooldown was recorded at schedule time, so a retrigger inside
        // that window is declined without seat work…
        assert!(matches!(
            schedule_with(
                &root_a,
                t0 + chrono::Duration::seconds(60),
                SeatWalkTrigger::EagerPass,
                walk.body()
            ),
            SeatScheduling::Skipped(reason)
                if reason.contains("cooldown"),
        ));

        // …while a later eligible trigger starts a new walk.
        assert_eq!(
            schedule_with(
                &root_b,
                t0 + chrono::Duration::seconds(7200),
                SeatWalkTrigger::EagerPass,
                walk.body()
            ),
            SeatScheduling::Pending
        );
        assert!(soon(|| { walk.invocations.load(std::sync::atomic::Ordering::SeqCst) == 2 }));
        // The released channel makes the second walk exit immediately.
        assert!(soon(|| !walk_in_flight_for_test()));
    }

    /// AC: a disabled pass performs no seat work — the trigger declines
    /// before anything is scheduled.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_disabled_pass_performs_no_seat_work() {
        reset_state_for_test();
        std::env::set_var(crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV, "0");
        let tmp = tempfile::tempdir().unwrap();
        let scheduling = schedule_with(
            tmp.path(),
            Utc::now(),
            SeatWalkTrigger::EagerPass,
            Arc::new(|_| panic!("a disabled pass must not run the walk body")),
        );
        std::env::remove_var(crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV);
        assert!(
            matches!(&scheduling, SeatScheduling::Skipped(reason) if reason.contains("disabled")),
            "got {scheduling:?}"
        );
        assert!(!walk_in_flight_for_test());
    }

    /// AC: completion or **worker failure** permits a later eligible pass —
    /// the in-flight marker is cleared by the drop guard even when the
    /// blocking worker panics, so one failed walk cannot wedge the host.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_worker_releases_the_flight_marker() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let t0 = Utc::now();
        let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inv = Arc::clone(&invocations);
        let body: WalkBody = Arc::new(move |_: PathBuf| {
            inv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("the injected worker failure");
        });

        assert_eq!(
            schedule_with(tmp.path(), t0, SeatWalkTrigger::EagerPass, Arc::clone(&body)),
            SeatScheduling::Pending
        );
        assert!(
            soon(|| !walk_in_flight_for_test()),
            "a panicked walk must clear the in-flight marker"
        );
        assert_eq!(invocations.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A later eligible trigger (cooldown elapsed) starts a new walk.
        assert_eq!(
            schedule_with(
                tmp.path(),
                t0 + chrono::Duration::seconds(3600),
                SeatWalkTrigger::EagerPass,
                Arc::clone(&body)
            ),
            SeatScheduling::Pending
        );
        assert!(soon(|| invocations.load(std::sync::atomic::Ordering::SeqCst) == 2));
        assert!(soon(|| !walk_in_flight_for_test()));
    }

    // ===================================================================
    // A pass that cannot run is visible (#15968)
    // ===================================================================

    fn skipped(account: &str, elapsed_ms: u64, skip: SeatSkip) -> SeatWalkResult {
        SeatWalkResult {
            account: account.into(),
            result: Err(skip),
            elapsed: std::time::Duration::from_millis(elapsed_ms),
            image: None,
        }
    }

    fn ran(account: &str, elapsed_ms: u64) -> SeatWalkResult {
        SeatWalkResult {
            account: account.into(),
            result: Ok(SeatReclaimOutcome::default()),
            elapsed: std::time::Duration::from_millis(elapsed_ms),
            image: None,
        }
    }

    /// `seat`, on the session image its container runs — the fact the walk's
    /// `docker inspect` supplies and the span carries (#17217).
    fn on_image(mut seat: SeatWalkResult, image: &str) -> SeatWalkResult {
        seat.image = Some(image.into());
        seat
    }

    fn walk(seats: Vec<SeatWalkResult>) -> SeatReclaimReport {
        SeatReclaimReport {
            skipped: None,
            seats,
        }
    }

    /// The incident's shape: thirteen idle seats, every one skipped because
    /// the image's binary rejected the verb (`agent-1` cost 1.4s, the rest
    /// 0.8s — the line the issue quotes). Each carries the image its
    /// container runs, as the walk's own inspect read it — a stale seat is
    /// skipped only after that inspection (#17217).
    fn stale_image_walk() -> SeatReclaimReport {
        const STALE_IMAGE: &str = "example/private-session:0.19.1313";
        walk(
            (1..=13)
                .map(|i| {
                    on_image(
                        skipped(
                            &format!("agent-{i}"),
                            if i == 1 { 1400 } else { 800 },
                            SeatSkip::EndpointUnusable(
                                "private workspace endpoint failed; use a current session image \
                                 supporting private-workspace protocol: Docker exec failed; inspect \
                                 the session with Docker locally (session image \
                                 example/private-session:0.19.1313)"
                                    .into(),
                            ),
                        ),
                        STALE_IMAGE,
                    )
                })
                .collect(),
        )
    }

    fn lines_at(logs: &[(log::Level, String)], level: log::Level) -> Vec<&str> {
        logs.iter()
            .filter(|(at, _)| *at == level)
            .map(|(_, line)| line.as_str())
            .collect()
    }

    /// A seat whose `seat-reclaim` execs the fake Docker answers (#17166).
    fn seat_config() -> super::super::Config {
        use super::super::Config;
        Config {
            schema_version: 1,
            account: "alice".into(),
            container: "loom-codex-workspace-alice".into(),
            engine: "engine".into(),
            docker_desktop: false,
            repository: "https://forge.example/a/b".into(),
            base: "main".into(),
            repositories: Vec::new(),
            volume: "loom-codex-workspace-alice".into(),
            profile: PathBuf::from("/external/alice"),
            gh_config: None,
            gh_gateway: None,
            session_image: None,
            extra_mounts: Vec::new(),
            mirror_binds: Vec::new(),
        }
    }

    /// A fake Docker for one seat's execs (#17166): every argv it is asked
    /// for, in order, in the returned log. The in-container version probe
    /// (`loom-daemon --version`) answers `version` — `None` fails it too, a
    /// container that is gone — and every other exec is `verb`'s.
    fn seat_engine(
        version: Option<&str>,
        verb: impl Fn(&[String]) -> (bool, String) + 'static,
    ) -> (
        super::super::docker::fake::Guard,
        std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>,
    ) {
        use super::super::docker;
        let argv = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = std::rc::Rc::clone(&argv);
        let version = version.map(str::to_owned);
        let guard = docker::fake::install_timed(Box::new(move |args, _| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            seen.borrow_mut().push(args.clone());
            if args.iter().any(|arg| arg == "--version") {
                return Ok(version
                    .as_deref()
                    .map_or((false, String::new()), |version| (true, version.to_owned())));
            }
            Ok(verb(&args))
        }));
        (guard, argv)
    }

    /// What an image that knows the verb answers a `seat-reclaim` exec with:
    /// the protocol envelope reporting one scratch entry removed — or clap's
    /// non-zero exit with nothing on stdout, when the command line carries a
    /// clone-eviction flag it predates (`accepts` names the ones it knows).
    fn an_image_accepting(
        accepts: &'static [&'static str],
    ) -> impl Fn(&[String]) -> (bool, String) + 'static {
        move |args| {
            let predates = ["--clone-max-age-secs", "--clone-remove-after-secs"]
                .into_iter()
                .any(|flag| args.iter().any(|arg| arg == flag) && !accepts.contains(&flag));
            if predates {
                return (false, String::new());
            }
            (
                true,
                serde_json::json!({
                    "protocol": super::super::PROTOCOL,
                    "outcome": {
                        "worktrees_scanned": 0,
                        "worktrees_removed": 0,
                        "worktrees_failed": 0,
                        "preserved": [],
                        "bytes": 512,
                        "scratch_removed": 1,
                        "scratch_scanned": 1,
                        "scratch_bytes": 512,
                    },
                })
                .to_string(),
            )
        }
    }

    /// The ways an image the seat pass cannot drive reach the host. An image
    /// that predates the verb: `docker exec` exits non-zero — the rejection
    /// is on stderr, which the host never forwards — and the version probe
    /// that follows (#17166) reads a daemon too old for the verb, so nothing
    /// is retried and the verb itself ran exactly once. An image that knows
    /// the verb, not this protocol, answers and is not probed at all. Both
    /// come back as the one skip class whose cure is a newer image, naming
    /// the image the container runs.
    #[test]
    fn an_endpoint_that_rejects_the_verb_or_answers_in_another_protocol_is_one_image_skip() {
        use super::super::{docker, forge_auth};
        let workspace = tempfile::tempdir().unwrap();
        let config = seat_config();
        let auth = forge_auth::ExecAuth::resolve_with(
            workspace.path(),
            &config.repository,
            &|_| None,
            &|_| None,
        );
        let image = Some("example/private-session:0.19.1313");

        // The image predates the verb: clap rejects `seat-reclaim` and the
        // exec exits non-zero with nothing on stdout.
        let (_stale, argv) = seat_engine(
            Some(
                "loom-daemon 0.19.1313 (commit 2d5fe17, built 2026-04-01T00:00:00Z, source \
                  2d5fe17 clean)",
            ),
            |args| {
                assert!(args.iter().any(|arg| arg == "seat-reclaim"), "{args:?}");
                (false, String::new())
            },
        );
        let skip = endpoint_skip(
            docker::seat_reclaim(
                &config,
                3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                60,
                &auth,
            ),
            image,
        )
        .unwrap_err();
        let argv = argv.borrow();
        assert_eq!(
            argv.len(),
            2,
            "the verb's exec, then the probe — never a probe first: {argv:?}"
        );
        assert!(
            argv[0].iter().any(|arg| arg == "seat-reclaim")
                && argv[1].iter().any(|arg| arg == "--version"),
            "{argv:?}"
        );
        drop(argv);
        assert!(matches!(skip, SeatSkip::EndpointUnusable(_)), "{skip:?}");
        assert_eq!(skip.token(), "image");
        assert!(!skip.is_benign());
        let reason = skip.to_string();
        assert!(
            reason.contains("private workspace endpoint failed")
                && reason.contains("Docker exec failed")
                && reason.contains("in-container loom-daemon 0.19.1313")
                && reason.ends_with("(session image example/private-session:0.19.1313)"),
            "{reason}"
        );

        // The image knows a `private-workspace` verb, not this protocol.
        let _old = docker::fake::install(Box::new(|args| {
            assert!(args.contains(&"seat-reclaim"), "{args:?}");
            Ok(r#"{"protocol":"loom-private-workspace-v0","outcome":{}}"#.to_string())
        }));
        let skip = endpoint_skip(
            docker::seat_reclaim(
                &config,
                3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                60,
                &auth,
            ),
            image,
        )
        .unwrap_err();
        assert!(matches!(skip, SeatSkip::EndpointUnusable(_)), "{skip:?}");
        assert!(
            skip.to_string()
                .contains("protocol mismatch; update session image"),
            "{skip}"
        );

        // An image Docker did not name leaves the reason standing on its own.
        assert_eq!(
            endpoint_skip(Err(anyhow::anyhow!("boom")), None)
                .unwrap_err()
                .to_string(),
            "boom"
        );
        assert_eq!(SeatSkip::Busy.token(), "busy");
        assert_eq!(SeatSkip::Stopped.token(), "stopped");
        assert_eq!(SeatSkip::NotIdle.token(), "not-idle");
        assert_eq!(SeatSkip::failed(SeatFailure::StateDir, "x").token(), "error");
        assert!(SeatSkip::Busy.is_benign());
        assert!(!SeatSkip::failed(SeatFailure::StateDir, "x").is_benign());
    }

    /// #17166: an image older than the clone-eviction flags refuses the whole
    /// command line, so every such seat skipped `image` for good and its
    /// scratch and merged worktrees were never reclaimed. A rejected exec is
    /// now followed by one version probe and, when the container's daemon
    /// predates a flag, exactly one more exec without the flags it cannot
    /// take: the seat is reclaimed — only clone eviction is lost — and the
    /// walk reports it as a seat that ran.
    #[test]
    fn an_image_that_rejects_a_clone_flag_is_driven_once_more_with_the_flags_it_knows() {
        use super::super::{docker, forge_auth, ROOT};
        let workspace = tempfile::tempdir().unwrap();
        let config = seat_config();
        let auth = forge_auth::ExecAuth::resolve_with(
            workspace.path(),
            &config.repository,
            &|_| None,
            &|_| None,
        );
        let image = Some("example/private-session:0.20.59");
        let drive = || {
            endpoint_skip(docker::seat_reclaim(&config, 3600, 604_800, 2_592_000, 60, &auth), image)
        };

        // 0.20.59, the incident's image: the verb, and neither clone flag
        // (#16005 landed in 0.20.62).
        let mut reclaimed = None;
        let (_stale, argv) = seat_engine(
            Some(
                "loom-daemon 0.20.59 (commit 9f1c2aa, built 2026-11-29T00:00:00Z, source \
                  9f1c2aa clean)",
            ),
            an_image_accepting(&[]),
        );
        let logs = crate::test_log_capture::capture_logs(|| reclaimed = Some(drive()));
        let outcome = reclaimed
            .expect("the seat was driven")
            .expect("the seat is reclaimed, not skipped for its image");
        assert_eq!(outcome.scratch_removed, 1);
        assert_eq!(
            (outcome.trees_removed, outcome.clones_removed),
            (0, 0),
            "clone eviction is skipped, not an error"
        );
        let argv = argv.borrow();
        assert_eq!(argv.len(), 3, "the verb, the probe, the verb once more: {argv:?}");
        let line = |n: usize| argv[n].join(" ");
        assert!(
            line(0).contains(
                "seat-reclaim --account alice --max-age-secs 3600 --clone-max-age-secs 604800 \
                 --clone-remove-after-secs 2592000 --grace-secs 60"
            ),
            "{}",
            line(0)
        );
        assert_eq!(
            argv[1],
            [
                "exec",
                "--workdir",
                ROOT,
                config.container.as_str(),
                "loom-daemon",
                "--version"
            ],
            "the probe reads the container's own daemon, under no credential"
        );
        assert!(
            line(2).contains("seat-reclaim --account alice --max-age-secs 3600 --grace-secs 60"),
            "base flags only: {}",
            line(2)
        );
        assert!(!line(2).contains("--clone-"), "{}", line(2));
        let envs = |n: usize| argv[n].iter().filter(|arg| *arg == "--env").count();
        assert_eq!(envs(2), envs(0), "the retry runs under the verb's own credential scope");
        let fallback = lines_at(&logs, log::Level::Info);
        assert_eq!(fallback.len(), 1, "{logs:?}");
        assert!(
            fallback[0].contains("in-container loom-daemon 0.20.59")
                && fallback[0].contains("--clone-max-age-secs")
                && fallback[0].contains("--clone-remove-after-secs"),
            "{}",
            fallback[0]
        );
        drop(argv);

        // The walk reports the seat as reclaimed, not `skip(image)`.
        let report = walk(vec![SeatWalkResult {
            account: "agent-1".into(),
            result: Ok(outcome),
            elapsed: std::time::Duration::from_millis(300),
            image: None,
        }]);
        assert!(report.unusable_cause().is_none() && report.unusable_warning().is_none());
        let logs = crate::test_log_capture::capture_logs(|| {
            report_walk(Path::new("/origin"), &report, std::time::Duration::from_secs(1));
        });
        assert!(lines_at(&logs, log::Level::Warn).is_empty(), "{logs:?}");
        let line = lines_at(&logs, log::Level::Info)[0];
        assert!(
            line.contains("1 seat(s): 0 worktree(s), 1 scratch entries, 0 tree(s), 0 clone(s)")
                && line.contains("[agent-1=0.3s:ran]"),
            "{line}"
        );

        // An image between the two flags (0.20.62–0.20.66) keeps the one it
        // knows: the retry carries `--clone-max-age-secs` alone.
        let (_middle, argv) = seat_engine(
            Some("loom-daemon 0.20.64 (commit 4d5fe17, built 2026-11-30T00:00:00Z)"),
            an_image_accepting(&["--clone-max-age-secs"]),
        );
        drive().expect("reclaimed without the flag it predates");
        let argv = argv.borrow();
        assert_eq!(argv.len(), 3, "{argv:?}");
        let retry = argv[2].join(" ");
        assert!(
            retry.contains("--clone-max-age-secs 604800")
                && !retry.contains("--clone-remove-after-secs"),
            "{retry}"
        );
    }

    /// #17166: only a flag the container's daemon predates is retried. A
    /// verb that answers (in another protocol) is not probed; a probe that
    /// reads nothing (the container is gone), a daemon that already accepts
    /// every flag, and one older than the verb itself each get no second
    /// exec; and a Docker that cannot be asked at all is neither. Every one
    /// is still the `image` skip, naming the daemon the probe read.
    #[test]
    fn a_failure_that_is_not_a_rejected_flag_is_never_retried() {
        use super::super::{docker, forge_auth};
        let workspace = tempfile::tempdir().unwrap();
        let config = seat_config();
        let auth = forge_auth::ExecAuth::resolve_with(
            workspace.path(),
            &config.repository,
            &|_| None,
            &|_| None,
        );
        let image = Some("example/private-session:0.20.70");
        let drive = || {
            endpoint_skip(docker::seat_reclaim(&config, 3600, 604_800, 2_592_000, 60, &auth), image)
        };
        let rejects = |args: &[String]| {
            assert!(args.iter().any(|arg| arg == "seat-reclaim"), "{args:?}");
            (false, String::new())
        };

        // Another protocol: the verb ran, so there is nothing to probe.
        let (_fake, argv) = seat_engine(
            Some("loom-daemon 0.20.70 (commit 4d5fe17, built 2026-12-01T00:00:00Z)"),
            |_| (true, r#"{"protocol":"loom-private-workspace-v0","outcome":{}}"#.to_string()),
        );
        let skip = drive().unwrap_err();
        assert_eq!(argv.borrow().len(), 1, "no probe, no retry: {:?}", argv.borrow());
        assert!(
            matches!(skip, SeatSkip::EndpointUnusable(_))
                && skip.to_string().contains("protocol mismatch"),
            "{skip}"
        );

        // A probe that names nothing to fall back to: no version at all, a
        // current daemon, one that predates the verb.
        for (version, named) in [
            (None, "in-container loom-daemon version unknown".to_string()),
            (
                Some("loom-daemon 0.20.103 (commit 93013fd, built 2026-12-07T04:39:34Z)"),
                "in-container loom-daemon 0.20.103".to_string(),
            ),
            (
                Some("loom-daemon 0.20.3 (commit 8c1d2aa, built 2026-11-20T00:00:00Z)"),
                "in-container loom-daemon 0.20.3".to_string(),
            ),
        ] {
            let (_fake, argv) = seat_engine(version, rejects);
            let skip = drive().unwrap_err();
            assert_eq!(
                argv.borrow().len(),
                2,
                "the verb and the probe, never a second verb: {:?}",
                argv.borrow()
            );
            assert!(matches!(skip, SeatSkip::EndpointUnusable(_)), "{skip}");
            assert!(skip.to_string().contains(&named), "{}", skip.to_string());
        }

        // Docker itself is not answering: neither probed nor retried.
        let execs = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = std::rc::Rc::clone(&execs);
        let _gone = docker::fake::install_timed(Box::new(move |args, _| {
            counter.set(counter.get() + 1);
            assert!(args.contains(&"seat-reclaim"), "{args:?}");
            Err(anyhow::anyhow!("fake Docker: engine offline"))
        }));
        let skip = drive().unwrap_err();
        assert_eq!(execs.get(), 1, "no probe of an engine that is not answering");
        assert!(matches!(skip, SeatSkip::EndpointUnusable(_)), "{skip}");
    }

    /// #17166: a walk no seat of which could be driven is one operator-facing
    /// failure naming the daemon inside the containers and the release the
    /// seat pass is written against — the two versions an operator compares
    /// before rebuilding the image — in its warning and in the cause the
    /// eager-reclaim alert reads.
    #[serial_test::serial]
    #[test]
    fn a_walk_that_could_drive_no_seat_names_the_in_container_and_the_required_versions() {
        use super::super::{docker, forge_auth};
        reset_state_for_test();
        let workspace = tempfile::tempdir().unwrap();
        let config = seat_config();
        let auth = forge_auth::ExecAuth::resolve_with(
            workspace.path(),
            &config.repository,
            &|_| None,
            &|_| None,
        );
        // An image older than the verb itself (#14678).
        let (_fake, _argv) = seat_engine(
            Some("loom-daemon 0.20.9 (commit 2d5fe17, built 2026-11-19T00:00:00Z)"),
            |args| {
                assert!(args.iter().any(|arg| arg == "seat-reclaim"), "{args:?}");
                (false, String::new())
            },
        );
        let skip = endpoint_skip(
            docker::seat_reclaim(
                &config,
                3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                60,
                &auth,
            ),
            Some("example/private-session:0.20.9"),
        )
        .unwrap_err();
        assert!(matches!(skip, SeatSkip::EndpointUnusable(_)), "{skip:?}");
        let report = walk(
            (1..=2)
                .map(|i| skipped(&format!("agent-{i}"), 300, skip.clone()))
                .collect(),
        );

        // The versions an operator compares, pinned here on purpose: the
        // incident's in-container daemon, the verb's first release and the
        // newest flag's.
        let versions = ["in-container loom-daemon 0.20.9", "0.20.14", "0.20.67"];
        let warning = report.unusable_warning().expect("the walk warns");
        for needle in versions
            .into_iter()
            .chain(["example/private-session:0.20.9", "update the session image"])
        {
            assert!(warning.contains(needle), "warning missing {needle:?}: {warning}");
        }
        let cause = report.unusable_cause().expect("no seat ran");
        for needle in versions {
            assert!(cause.contains(needle), "cause missing {needle:?}: {cause}");
        }
        let logs = crate::test_log_capture::capture_logs(|| {
            report_walk(Path::new("/origin"), &report, std::time::Duration::from_secs(1));
        });
        assert_eq!(lines_at(&logs, log::Level::Warn).len(), 1, "{logs:?}");
        record_walk_cause(&report);
        assert!(last_walk_cause().is_some_and(|kept| kept == cause), "{:?}", last_walk_cause());
    }

    /// AC: a non-benign skip is a `warn` naming the account, the verb and
    /// the cure — one for the whole walk, never one per seat — while the
    /// completion line carries each seat's class where the incident's line
    /// had a bare `:skip`.
    #[test]
    fn an_unreachable_walk_warns_once_and_names_each_seats_class_in_its_line() {
        let report = stale_image_walk();
        assert!(report.unusable_cause().is_some());
        let logs = crate::test_log_capture::capture_logs(|| {
            report_walk(Path::new("/origin"), &report, std::time::Duration::from_secs(9));
        });
        let warnings = lines_at(&logs, log::Level::Warn);
        assert_eq!(warnings.len(), 1, "one warn per walk, not per seat: {logs:?}");
        let warning = warnings[0];
        for needle in [
            "private_workspace seat_reclaim: the seat pass could not reach 13 seat(s) (#15968)",
            "`private-workspace seat-reclaim`",
            "update the session image",
            "[image] agent-1, agent-2, agent-3, agent-4, agent-5, agent-6, agent-7, agent-8, \
             agent-9, agent-10, agent-11, agent-12, agent-13 — ",
            "example/private-session:0.19.1313",
        ] {
            assert!(warning.contains(needle), "warning missing {needle:?}: {warning}");
        }
        // One stale image gives thirteen seats one reason: printed once.
        assert_eq!(warning.matches("Docker exec failed").count(), 1, "{warning}");
        assert!(!warning.contains('\n'), "one log record: {warning}");

        let infos = lines_at(&logs, log::Level::Info);
        assert_eq!(infos.len(), 1, "{logs:?}");
        let line = infos[0];
        assert!(
            line.contains(
                "off-tick walk from /origin finished in 9.0s — 13 seat(s): 0 \
                           worktree(s), 0 scratch entries, 0 tree(s), 0 clone(s), 0 build tree(s), 0 \
                           pytest tree(s) (0B) [agent-1=1.4s:skip(image), \
                           agent-2=0.8s:skip(image), "
            ),
            "{line}"
        );
        assert_eq!(line.matches(":skip(image)").count(), 13, "{line}");
        assert!(!line.contains(":skip,"), "no bare skip survives: {line}");
        assert!(!line.contains(":skip]"), "{line}");
        assert!(line.ends_with("(#14777)"), "{line}");
    }

    /// AC: benign skips stay quiet, and a walk that reached a seat keeps the
    /// "nothing to reclaim" verdict. The classes are still named per seat.
    #[test]
    fn benign_skips_and_seats_that_ran_never_warn() {
        let report = walk(vec![
            skipped("agent-1", 12, SeatSkip::Busy),
            skipped("agent-2", 0, SeatSkip::Stopped),
            skipped("agent-3", 1400, SeatSkip::NotIdle),
            ran("agent-4", 2100),
        ]);
        assert!(report.unusable_warning().is_none());
        assert!(report.unusable_cause().is_none());
        let logs = crate::test_log_capture::capture_logs(|| {
            report_walk(Path::new("/origin"), &report, std::time::Duration::from_secs(4));
        });
        assert!(lines_at(&logs, log::Level::Warn).is_empty(), "{logs:?}");
        let line = lines_at(&logs, log::Level::Info)[0];
        for token in [
            "agent-1=0.0s:skip(busy)",
            "agent-2=0.0s:skip(stopped)",
            "agent-3=1.4s:skip(not-idle)",
            "agent-4=2.1s:ran",
        ] {
            assert!(line.contains(token), "{line} is missing {token}");
        }

        // A busy seat beside an unreachable one: the warning names only the
        // seat nobody could reach — but a seat ran, so there is no cause.
        let mixed = walk(vec![
            skipped("agent-1", 12, SeatSkip::Busy),
            skipped(
                "agent-2",
                900,
                SeatSkip::EndpointUnusable("protocol mismatch; update session image".into()),
            ),
            ran("agent-4", 2100),
        ]);
        let warning = mixed
            .unusable_warning()
            .expect("the one unreachable seat warns");
        assert!(
            warning.contains("could not reach 1 seat(s)") && warning.contains("[image] agent-2 — "),
            "{warning}"
        );
        assert!(!warning.contains("agent-1") && !warning.contains("agent-4"), "{warning}");
        assert!(mixed.unusable_cause().is_none(), "a seat ran: nothing to reclaim");

        // Benign skips only, no seat ran: the pass retried, it did not fail.
        let all_busy = walk(vec![skipped("agent-1", 12, SeatSkip::Busy)]);
        assert!(all_busy.unusable_warning().is_none());
        assert!(all_busy.unusable_cause().is_none());

        // Other failures warn and redirect the alert without claiming the
        // cure is an image.
        let other = walk(vec![
            skipped(
                "agent-9",
                300,
                SeatSkip::failed(SeatFailure::ContainerIdentity, "container id unavailable"),
            ),
            skipped(
                "agent-8",
                300,
                SeatSkip::failed(SeatFailure::Inspect, "Docker unavailable: no such file"),
            ),
        ]);
        let warning = other.unusable_warning().unwrap();
        assert!(
            warning.contains(
                "[error] agent-9 — container id unavailable; [error] agent-8 — \
                              Docker unavailable: no such file"
            ),
            "{warning}"
        );
        assert!(!warning.contains("update the session image"), "{warning}");
        let cause = other.unusable_cause().unwrap();
        assert!(
            cause.starts_with("2 of 2 seat(s) could not be reached: [error] agent-9"),
            "{cause}"
        );
        assert!(!cause.contains("update the session image"), "{cause}");

        // No seat at all is an empty host, and a walk that did not run
        // carries nothing.
        assert!(walk(Vec::new()).unusable_cause().is_none());
        let not_run = SeatReclaimReport {
            skipped: Some("disabled".into()),
            seats: Vec::new(),
        };
        assert!(not_run.unusable_cause().is_none() && not_run.unusable_warning().is_none());
        assert!(crate::test_log_capture::capture_logs(|| {
            report_walk(Path::new("/origin"), &not_run, std::time::Duration::from_secs(4));
        })
        .is_empty());
    }

    /// The span's outcome is the completion line's class for every skip, and
    /// `reclaimed` for a seat that ran whether or not it freed anything
    /// (#17217). A skipped seat's attempt carries zeros for what it freed and
    /// no image of its own unless the walk inspected the container.
    #[test]
    fn the_span_outcome_is_the_completion_lines_class_per_seat() {
        for (skip, class) in [
            (SeatSkip::Busy, "skip(busy)"),
            (SeatSkip::Stopped, "skip(stopped)"),
            (SeatSkip::NotIdle, "skip(not-idle)"),
            (
                SeatSkip::EndpointUnusable(
                    "private workspace endpoint protocol mismatch; update session image".into(),
                ),
                "skip(image)",
            ),
            (
                SeatSkip::failed(SeatFailure::Inspect, "Docker unavailable: no such file"),
                "error",
            ),
        ] {
            assert_eq!(seat_outcome(&Err(skip.clone())), class);
            let seat = skipped("agent-1", 12, skip.clone());
            let attempt = seat.span_attempt(None);
            assert_eq!(attempt.outcome, class);
            assert_eq!(attempt.account, "agent-1");
            assert_eq!(attempt.image, None);
            assert_eq!(attempt.walk_unreachable, None);
            assert_eq!(
                (
                    attempt.bytes,
                    attempt.scratch_removed,
                    attempt.worktrees_removed,
                    attempt.trees_removed,
                    attempt.clones_removed,
                ),
                (0, 0, 0, 0, 0),
                "{class}: a skipped seat freed nothing"
            );
            assert_eq!(attempt.elapsed, std::time::Duration::from_millis(12));
            // Every skip class keeps the token the completion line prints.
            if !matches!(skip, SeatSkip::Other { .. }) {
                assert_eq!(class, format!("skip({})", skip.token()));
            }
        }
        assert_eq!(seat_outcome(&Ok(SeatReclaimOutcome::default())), "reclaimed");
        assert_eq!(
            seat_outcome(&Ok(SeatReclaimOutcome {
                bytes: 1,
                ..SeatReclaimOutcome::default()
            })),
            "reclaimed"
        );
        let seat = on_image(ran("agent-4", 2100), "example/private-session:0.20.59");
        let attempt = seat.span_attempt(Some((12, 13)));
        assert_eq!(attempt.outcome, "reclaimed");
        assert_eq!(attempt.image, Some("example/private-session:0.20.59"));
        assert_eq!(attempt.walk_unreachable, Some((12, 13)));
        assert_eq!(attempt.elapsed, std::time::Duration::from_millis(2100));
    }

    /// The `loom.seat_reclaim` spans one walk exports, through the test
    /// capture of the ops sink.
    fn exported_spans(report: &SeatReclaimReport) -> Vec<crate::telemetry::trace::SpanRecord> {
        crate::observability::ops::capture::capture(|| {
            report_walk(Path::new("/origin/loom"), report, std::time::Duration::from_secs(4));
        })
        .1
        .spans
    }

    /// AC (#17217): a walk over `{ran, skip(image), skip(busy)}` exports
    /// exactly three `loom.seat_reclaim` spans with the right outcome each,
    /// carrying the seat, the host, the image, the bytes, the four counts and
    /// the wall time — and neither the origin path nor a skip's wording.
    #[test]
    fn a_walk_exports_one_seat_reclaim_span_per_seat_ran_or_skipped() {
        use crate::telemetry::trace::{SpanName, SpanStatus};
        let image = "ghcr.io/2amlogic/loom-worker-session:0.20.59";
        let freed = SeatReclaimOutcome {
            worktrees_removed: 1,
            scratch_removed: 2,
            trees_removed: 3,
            clones_removed: 4,
            bytes: 4096,
            ..SeatReclaimOutcome::default()
        };
        let report = walk(vec![
            on_image(
                SeatWalkResult {
                    result: Ok(freed),
                    ..ran("agent-1", 2100)
                },
                image,
            ),
            on_image(
                skipped(
                    "agent-2",
                    1400,
                    SeatSkip::EndpointUnusable(
                        "private workspace endpoint failed; Docker exec failed; inspect the \
                         session with Docker locally"
                            .into(),
                    ),
                ),
                image,
            ),
            on_image(skipped("agent-3", 12, SeatSkip::Busy), image),
        ]);
        let spans = exported_spans(&report);
        assert_eq!(spans.len(), 3, "exactly one span per seat: {spans:?}");
        let host = crate::host_identity::host_identity();
        let counts = [
            "loom.seat_reclaim.scratch_removed",
            "loom.seat_reclaim.worktrees_removed",
            "loom.seat_reclaim.trees_removed",
            "loom.seat_reclaim.clones_removed",
        ];
        for (span, (seat, outcome, bytes, duration_ms)) in spans.iter().zip([
            ("agent-1", "reclaimed", "4096", "2100"),
            ("agent-2", "skip(image)", "0", "1400"),
            ("agent-3", "skip(busy)", "0", "12"),
        ]) {
            assert_eq!(span.name, SpanName::SeatReclaim);
            assert_eq!(span.status, SpanStatus::Ok, "a seat ran, so the walk is not an error");
            assert!(span.parent_span_id.is_none(), "its own root");
            assert!(span.validate().is_ok());
            // `.bounded()` is what the exporter keeps: every key must survive it.
            let bounded = span.clone().bounded();
            for (key, want) in [
                ("loom.seat_reclaim.seat", seat),
                ("loom.seat_reclaim.outcome", outcome),
                ("loom.seat_reclaim.host", host.as_str()),
                ("loom.seat_reclaim.image", image),
                ("loom.seat_reclaim.bytes", bytes),
                ("loom.seat_reclaim.duration_ms", duration_ms),
            ] {
                assert_eq!(
                    bounded.attributes.get(key).map(String::as_str),
                    Some(want),
                    "{key} on {span:?}"
                );
            }
            for key in counts {
                assert!(bounded.attributes.contains_key(key), "{key} is never omitted: {span:?}");
            }
            assert!(
                span.attributes.values().all(|v| !v.contains("/origin")),
                "never the origin path: {span:?}"
            );
            assert!(
                span.attributes
                    .values()
                    .all(|v| !v.contains("Docker exec failed")),
                "never a skip's wording: {span:?}"
            );
        }
        // The seat that ran carries what it freed; the skipped seats, zeros.
        for (key, want) in counts.iter().zip(["2", "1", "3", "4"]) {
            assert_eq!(spans[0].attributes[*key], want);
        }
        for span in &spans[1..] {
            for key in counts {
                assert_eq!(span.attributes[key], "0", "{key} on {span:?}");
            }
        }
        // One walk, three seats: three traces, one per seat.
        let traces: BTreeSet<String> = spans
            .iter()
            .map(|span| span.context.trace_id.as_str().to_owned())
            .collect();
        assert_eq!(traces.len(), 3);
    }

    /// AC (#17217): a walk where every seat is `skip(image)` exports its
    /// thirteen spans as errors with one fixed status message — the shape an
    /// alert rule matches. A walk where a seat ran, or whose skips were all
    /// benign, exports `ok` spans (the unreachable seat is still told apart
    /// by its outcome); a walk that did not run and an empty host export
    /// nothing.
    #[test]
    fn only_a_walk_that_reached_no_seat_exports_error_spans() {
        use crate::telemetry::trace::{SpanName, SpanStatus, STATUS_MESSAGE};
        let all_stale = exported_spans(&stale_image_walk());
        assert_eq!(all_stale.len(), 13);
        assert!(all_stale
            .iter()
            .all(|span| span.name == SpanName::SeatReclaim && span.status == SpanStatus::Error));
        let message = all_stale[0].attributes[STATUS_MESSAGE].clone();
        assert_eq!(
            message,
            "seat reclaim reached no seat: 13 of 13 seat(s) skipped, at least one for a reason \
             an operator must act on"
        );
        assert!(
            all_stale
                .iter()
                .all(|span| span.attributes[STATUS_MESSAGE] == message),
            "one message for the walk"
        );
        assert!(all_stale[0]
            .clone()
            .bounded()
            .attributes
            .contains_key(STATUS_MESSAGE));
        assert!(all_stale
            .iter()
            .all(|span| span.attributes["loom.seat_reclaim.outcome"] == "skip(image)"));
        // The stale image the alert has to name is on every span, as its own
        // attribute — never inside the skip's wording, which never exports.
        assert!(all_stale
            .iter()
            .all(|span| span.attributes["loom.seat_reclaim.image"]
                == "example/private-session:0.19.1313"));
        assert!(all_stale.iter().all(|span| !span
            .attributes
            .values()
            .any(|v| v.contains("Docker exec failed"))));

        // An unreachable seat beside one that ran: the walk is not an error,
        // and the seat's outcome still says it.
        let mixed = exported_spans(&walk(vec![
            skipped(
                "agent-1",
                900,
                SeatSkip::EndpointUnusable("protocol mismatch; update session image".into()),
            ),
            ran("agent-2", 2100),
        ]));
        assert_eq!(mixed.len(), 2);
        assert!(mixed.iter().all(|span| span.status == SpanStatus::Ok));
        assert!(mixed
            .iter()
            .all(|span| !span.attributes.contains_key(STATUS_MESSAGE)));
        assert_eq!(mixed[0].attributes["loom.seat_reclaim.outcome"], "skip(image)");
        assert_eq!(mixed[1].attributes["loom.seat_reclaim.outcome"], "reclaimed");
        assert!(
            mixed.iter().all(|span| !span
                .attributes
                .values()
                .any(|v| v.contains("protocol mismatch"))),
            "never the skip's wording"
        );

        // Benign skips only: the pass retried, it did not fail.
        let benign = exported_spans(&walk(vec![
            skipped("agent-1", 12, SeatSkip::Busy),
            skipped("agent-2", 0, SeatSkip::Stopped),
            skipped("agent-3", 1400, SeatSkip::NotIdle),
        ]));
        assert_eq!(benign.len(), 3);
        assert!(benign.iter().all(|span| span.status == SpanStatus::Ok));
        assert_eq!(benign[2].attributes["loom.seat_reclaim.outcome"], "skip(not-idle)");

        // A walk of `error` seats is just as unreachable, and just as clean.
        let errors = exported_spans(&walk(vec![skipped(
            "agent-9",
            300,
            SeatSkip::failed(SeatFailure::ContainerIdentity, "container id unavailable"),
        )]));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].status, SpanStatus::Error);
        assert_eq!(errors[0].attributes["loom.seat_reclaim.outcome"], "error");
        assert!(errors[0]
            .attributes
            .values()
            .all(|v| !v.contains("container id unavailable")));

        let not_run = SeatReclaimReport {
            skipped: Some("disabled".into()),
            seats: Vec::new(),
        };
        assert!(exported_spans(&not_run).is_empty(), "a walk that did not run");
        assert!(exported_spans(&walk(Vec::new())).is_empty(), "an empty host");
        assert_eq!(
            walk(Vec::new()).walk_unreachable(),
            None,
            "`unusable_cause` stays the one definition"
        );
        assert_eq!(stale_image_walk().walk_unreachable(), Some((13, 13)));
    }

    /// #17485: an `error` seat carries a bounded reason on its span even
    /// when another seat ran — the walk stays `ok` with no status message,
    /// as before — and a walk that reached no seat keeps its alert shape
    /// with the reason beside it. Two failure causes stay apart, and nothing
    /// of the free-text reason exports: it names host paths and containers.
    #[test]
    fn an_error_seat_exports_the_step_that_failed_it_in_every_walk() {
        use crate::telemetry::trace::{SpanStatus, STATUS_MESSAGE};

        let containment = skipped(
            "agent-9",
            300,
            SeatSkip::failed(
                SeatFailure::Containment,
                "session workspace/account/repository identity differs; stop the idle old \
                 session before migrating (never reuse or reset it): /srv/profiles/alice",
            ),
        );
        let identity = skipped(
            "agent-8",
            300,
            SeatSkip::failed(SeatFailure::ContainerIdentity, "container id unavailable"),
        );
        let reason_text = [
            "/srv/profiles/alice",
            "identity differs",
            "container id unavailable",
        ];

        // One seat ran: the walk is not an error and says nothing in its
        // status, as before — but each failed seat names its failing step.
        let mixed = exported_spans(&walk(vec![
            ran("agent-1", 2100),
            containment.clone(),
            identity.clone(),
        ]));
        assert_eq!(mixed.len(), 3);
        assert!(mixed.iter().all(|span| span.status == SpanStatus::Ok));
        assert!(mixed
            .iter()
            .all(|span| !span.attributes.contains_key(STATUS_MESSAGE)));
        assert!(!mixed[0].attributes.contains_key("loom.seat_reclaim.error"));
        for (at, error) in [(1, "containment"), (2, "container-identity")] {
            let span = &mixed[at];
            assert_eq!(span.attributes["loom.seat_reclaim.outcome"], "error");
            assert_eq!(span.attributes["loom.seat_reclaim.error"], error);
            let bounded = mixed[at].clone().bounded();
            assert_eq!(
                bounded
                    .attributes
                    .get("loom.seat_reclaim.error")
                    .map(String::as_str),
                Some(error)
            );
            assert!(span.validate().is_ok());
        }

        // No seat ran: the walk-level alert shape stands, the reason beside it.
        let unreachable = exported_spans(&walk(vec![containment.clone(), identity.clone()]));
        assert_eq!(unreachable.len(), 2);
        assert!(unreachable
            .iter()
            .all(|span| span.name.as_str() == "loom.seat_reclaim"
                && span.status == SpanStatus::Error
                && span.attributes[STATUS_MESSAGE]
                    == "seat reclaim reached no seat: 2 of 2 seat(s) skipped, at least one for \
                       a reason an operator must act on"));
        assert_eq!(unreachable[0].attributes["loom.seat_reclaim.error"], "containment");
        assert_eq!(unreachable[1].attributes["loom.seat_reclaim.error"], "container-identity");

        // Only the token exports: neither span set carries the reason.
        for span in mixed.iter().chain(&unreachable) {
            for text in reason_text {
                assert!(
                    span.attributes.values().all(|value| !value.contains(text)),
                    "{text} leaked into {span:?}"
                );
            }
        }

        // The outcome tokens are the completion line's, unchanged, and only
        // an `error` carries a reason.
        assert_eq!(seat_outcome(&containment.result), "error");
        assert_eq!(containment.result.as_ref().err().map(|skip| skip.token()), Some("error"));
        for (skip, class) in [
            (SeatSkip::Busy, "busy"),
            (SeatSkip::Stopped, "stopped"),
            (SeatSkip::NotIdle, "not-idle"),
            (SeatSkip::EndpointUnusable("protocol mismatch".into()), "image"),
        ] {
            assert_eq!(skip.failure_token(), None);
            assert_eq!(seat_outcome(&Err(skip.clone())), format!("skip({class})"));
        }
        for (class, token) in [
            (SeatFailure::StateDir, "state-dir"),
            (SeatFailure::Lease, "lease"),
            (SeatFailure::Inspect, "inspect"),
            (SeatFailure::Containment, "containment"),
            (SeatFailure::ContainerIdentity, "container-identity"),
            (SeatFailure::Idle, "idle"),
        ] {
            let skip = SeatSkip::failed(class, "the endpoint's own wording");
            assert_eq!(skip.failure_token(), Some(token));
            assert_eq!(skip.to_string(), "the endpoint's own wording");
            assert!(!skip.is_benign());
        }

        // The walk's warning and its alert cause keep the full reason, where
        // an operator with host access reads it.
        let report = walk(vec![containment, identity]);
        let warning = report.unusable_warning().unwrap();
        assert!(warning.contains("[error] agent-9 — session workspace/account"), "{warning}");
        assert!(
            report
                .unusable_cause()
                .is_some_and(|cause| cause.contains("2 of 2 seat(s) could not be reached")),
            "{:?}",
            report.unusable_cause()
        );
    }

    /// AC: at most one warning per host per cooldown. The warning rides the
    /// walk and the walk rides the cooldown: every trigger inside the window
    /// is declined without a second walk, so a host of stale seats is told
    /// once per cooldown — not once per seat per pass — and the next window
    /// gets exactly one more.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cooldown_window_holds_one_walk_and_so_one_warning() {
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let t0 = Utc::now();
        let walks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&walks);
        let body: WalkBody = Arc::new(move |_: PathBuf| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            stale_image_walk()
        });
        assert!(last_walk_cause().is_none(), "no walk has completed yet");

        assert_eq!(
            schedule_with(tmp.path(), t0, SeatWalkTrigger::EagerPass, Arc::clone(&body)),
            SeatScheduling::Pending
        );
        assert!(soon(|| {
            walks.load(std::sync::atomic::Ordering::SeqCst) == 1 && !walk_in_flight_for_test()
        }));
        assert!(
            last_walk_cause()
                .as_deref()
                .is_some_and(|cause| cause.starts_with("13 of 13 seat(s) could not be reached")),
            "the completed walk leaves its cause for the alert: {:?}",
            last_walk_cause()
        );

        // The rest of the window: declined, by either path, no body.
        for (secs, trigger) in [
            (60, SeatWalkTrigger::EagerPass),
            (600, SeatWalkTrigger::ReaperTick),
            (1_799, SeatWalkTrigger::EagerPass),
        ] {
            let scheduling = schedule_with(
                tmp.path(),
                t0 + chrono::Duration::seconds(secs),
                trigger,
                Arc::clone(&body),
            );
            assert!(
                matches!(&scheduling, SeatScheduling::Skipped(reason) if reason.contains("cooldown")),
                "{secs}s: {scheduling:?}"
            );
        }
        assert_eq!(walks.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The next window: exactly one more walk, hence one more warning.
        assert_eq!(
            schedule_with(
                tmp.path(),
                t0 + chrono::Duration::seconds(3_600),
                SeatWalkTrigger::EagerPass,
                body
            ),
            SeatScheduling::Pending
        );
        assert!(soon(|| {
            walks.load(std::sync::atomic::Ordering::SeqCst) == 2 && !walk_in_flight_for_test()
        }));
    }

    /// AC: the seat pass runs with free space above the floor. The reaper's
    /// binding schedules from the blocking pass `reap_repo` runs in, under
    /// the same enable gate and cooldown — and, owing no eager pass a
    /// verdict, leaves the eager ledger untouched — while a walk that could
    /// reach no seat still leaves the next alert its cause. A disabled
    /// `scratchReclaim` runs nothing from this path either.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_reaper_tick_schedules_the_walk_above_the_floor_and_folds_no_verdict() {
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();

        // `reap_repo`'s execution context: a `spawn_blocking` pass.
        let scheduled = tokio::task::spawn_blocking({
            let root = tmp.path().to_path_buf();
            move || schedule_from_reaper(&root)
        })
        .await
        .unwrap();
        assert_eq!(
            scheduled,
            SeatScheduling::Pending,
            "the reaper's blocking pass can schedule the walk"
        );
        assert!(soon(|| !walk_in_flight_for_test()), "the scheduled walk completes");
        assert_eq!(
            crate::eager_reclaim::ledger_for_test(tmp.path()),
            crate::eager_reclaim::PassLedger::default(),
            "a walk no eager pass deferred to moves nothing in the eager ledger"
        );
        assert!(
            matches!(schedule_from_reaper(tmp.path()), SeatScheduling::Skipped(reason) if reason.contains("cooldown")),
            "the reaper path shares the walk cooldown"
        );

        // A reaper-scheduled walk over stale seats owes no eager pass a
        // verdict either — yet the next empty pass's alert learns why the
        // seat pass could not run.
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        assert_eq!(
            schedule_with(
                tmp.path(),
                Utc::now(),
                SeatWalkTrigger::ReaperTick,
                Arc::new(|_| stale_image_walk()),
            ),
            SeatScheduling::Pending
        );
        assert!(soon(|| !walk_in_flight_for_test()), "the stale-seat walk completes");
        assert_eq!(
            crate::eager_reclaim::ledger_for_test(tmp.path()),
            crate::eager_reclaim::PassLedger::default(),
            "the reaper's walk folds no verdict"
        );
        assert!(
            last_walk_cause()
                .as_deref()
                .is_some_and(|cause| cause.starts_with("13 of 13 seat(s) could not be reached")),
            "{:?}",
            last_walk_cause()
        );

        std::env::set_var(crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV, "0");
        reset_state_for_test();
        let scheduling = schedule_from_reaper(tmp.path());
        std::env::remove_var(crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV);
        assert!(
            matches!(&scheduling, SeatScheduling::Skipped(reason) if reason.contains("disabled")),
            "{scheduling:?}"
        );
        assert!(!walk_in_flight_for_test());
    }

    // ===================================================================
    // Idle clone working-tree eviction (#16005)
    // ===================================================================

    impl Volume {
        /// Prepare an additional clone under `work/<slug>` from its own bare/
        /// initialized remote, returning `(clone_path, identity_record_path,
        /// remote_path)`.
        fn additional_clone(&self, slug: &str) -> (PathBuf, PathBuf, PathBuf) {
            let remote = self._temp.path().join(format!("remote-{slug}"));
            std::fs::create_dir(&remote).unwrap();
            raw_git(&remote, &["init", "-b", "main"]);
            configure(&remote);
            std::fs::create_dir_all(remote.join("src")).unwrap();
            std::fs::write(remote.join("fixture"), format!("payload-{slug}")).unwrap();
            std::fs::write(remote.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
            raw_git(&remote, &["add", "."]);
            raw_git(&remote, &["commit", "-m", "initial"]);
            let args = repository::PrepareArgs {
                account: "fixture".into(),
                repository: remote.to_string_lossy().into_owned(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: None,
                slug: Some(slug.into()),
                mirror_objects: None,
            };
            repository::prepare(&self.root, &args).unwrap();
            configure(&self.root.join("work").join(slug));
            (
                self.root.join("work").join(slug),
                self.root
                    .join("work/.identity")
                    .join(format!("{slug}.json")),
                remote,
            )
        }
    }

    /// Non-`.git` top-level entries currently materialized in `clone`.
    fn materialized_entries(clone: &Path) -> Vec<String> {
        std::fs::read_dir(clone)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (name != ".git").then_some(name)
            })
            .collect()
    }

    #[test]
    fn idle_clone_evicts_working_tree_keeps_git_and_prepare_restores_it() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, remote) = volume.additional_clone("acme-widget-01234567");
        assert!(clone.join("fixture").is_file());
        assert!(clone.join("src/lib.rs").is_file());

        let now = Utc::now();
        set_mtime(&record, now - Duration::days(10));

        let outcome = pass(
            &volume.root,
            &args_with_clone_age(24 * 3600, DEFAULT_CLONE_MAX_AGE_SECS, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();

        assert_eq!(outcome.trees_scanned, 1, "{outcome:?}");
        assert_eq!(outcome.trees_removed, 1, "{outcome:?}");
        assert_eq!(outcome.trees_failed, 0);
        assert!(outcome.tree_bytes > 0);
        assert_eq!(outcome.bytes, outcome.tree_bytes);
        assert!(outcome.trees_preserved.is_empty(), "{:?}", outcome.trees_preserved);
        assert!(
            materialized_entries(&clone).is_empty(),
            "working tree must be completely gone: {:?}",
            materialized_entries(&clone)
        );
        assert!(clone.join(".git").is_dir(), ".git stays intact");

        // Typed reaper record: kind="tree", volume-relative path, bytes.
        assert_eq!(
            outcome.removed,
            vec![RemovedItem {
                kind: "tree".into(),
                path: "work/acme-widget-01234567".into(),
                branch: None,
                tip: None,
                bytes: Some(outcome.tree_bytes),
            }]
        );
        let (_, captured) = crate::observability::ops::capture::capture(|| {
            report_seat("agent-2", &outcome, std::time::Duration::from_secs(1));
        });
        let removal = captured
            .spans
            .iter()
            .find(|s| s.name.as_str() == "reaper.removal")
            .expect("reaper.removal span exported for evicted tree");
        assert_eq!(removal.attributes["loom.reaper.removal.kind"], "tree");
        assert_eq!(removal.attributes["loom.reaper.removal.path"], "work/acme-widget-01234567");
        assert_eq!(removal.attributes["loom.reaper.removal.bytes"], outcome.tree_bytes.to_string());

        // `accounts session recover` sees an evicted clone as clean, not dirty.
        let recover_outcome = repository::recover(
            &volume.root,
            &repository::RecoverArgs {
                account: "fixture".into(),
                repository: remote.to_string_lossy().into_owned(),
                base: "main".into(),
                publish: false,
                discard: false,
                issue: None,
                branch: Vec::new(),
                worktree: Vec::new(),
                validate_worktrees: false,
                slug: Some("acme-widget-01234567".into()),
            },
        )
        .unwrap();
        assert!(recover_outcome.dirty_worktrees.is_empty(), "{recover_outcome:?}");
        assert!(recover_outcome.branches.is_empty());
        assert!(recover_outcome.detached.is_empty());

        // A second pass on an already-evicted clone is a quiet no-op.
        let second = pass(
            &volume.root,
            &args_with_clone_age(24 * 3600, DEFAULT_CLONE_MAX_AGE_SECS, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now + Duration::hours(1),
        )
        .unwrap();
        assert_eq!(second.trees_scanned, 0, "{second:?}");
        assert_eq!(second.trees_removed, 0);
        assert!(second.removed.is_empty());

        // Advance origin and prepare the clone again: the tree re-materializes
        // cleanly and picks up the new upstream commit.
        std::fs::write(remote.join("new_file.txt"), "after-eviction").unwrap();
        raw_git(&remote, &["add", "."]);
        raw_git(&remote, &["commit", "-m", "advance"]);
        let prepared = repository::prepare(
            &volume.root,
            &repository::PrepareArgs {
                account: "fixture".into(),
                repository: remote.to_string_lossy().into_owned(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: Some("feature/issue-99".into()),
                slug: Some("acme-widget-01234567".into()),
                mirror_objects: None,
            },
        )
        .unwrap();
        assert_eq!(prepared.revision.len(), 40);
        assert_eq!(
            std::fs::read_to_string(clone.join("fixture")).unwrap(),
            "payload-acme-widget-01234567"
        );
        assert_eq!(
            std::fs::read_to_string(clone.join("src/lib.rs")).unwrap(),
            "pub fn answer() -> u32 { 42 }\n"
        );
        assert_eq!(std::fs::read_to_string(clone.join("new_file.txt")).unwrap(), "after-eviction");
    }

    #[test]
    fn clones_with_dirty_unpublished_worktree_recent_skewed_or_primary_state_are_preserved() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();

        // Primary `repo` clone aged past threshold, carrying Loom's hook
        // provisioner that `bundle::observe` reads on every job: never evicted.
        std::fs::create_dir_all(volume.remote.join(".loom/scripts")).unwrap();
        std::fs::write(volume.remote.join(".loom/scripts/provision-codex-hooks.sh"), "#!/bin/sh\n")
            .unwrap();
        raw_git(&volume.remote, &["add", "."]);
        raw_git(&volume.remote, &["commit", "-m", "hooks"]);
        repository::prepare(
            &volume.root,
            &repository::PrepareArgs {
                account: "fixture".into(),
                repository: volume.remote.to_string_lossy().into_owned(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: None,
                slug: None,
                mirror_objects: None,
            },
        )
        .unwrap();
        set_mtime(&volume.root.join("identity.json"), now - Duration::days(30));

        // 1. Dirty clone (untracked file), aged past threshold.
        let (dirty, dirty_rec, _) = volume.additional_clone("dirty-clone-11111111");
        std::fs::write(dirty.join("wip.txt"), "uncommitted").unwrap();
        set_mtime(&dirty_rec, now - Duration::days(10));

        // 2. Unpublished branch, aged past threshold.
        let (unpub, unpub_rec, _) = volume.additional_clone("unpub-clone-22222222");
        raw_git(&unpub, &["switch", "-c", "feature/local-only"]);
        std::fs::write(unpub.join("local.txt"), "commit").unwrap();
        raw_git(&unpub, &["add", "."]);
        raw_git(&unpub, &["commit", "-m", "local"]);
        raw_git(&unpub, &["switch", "--detach", "origin/main"]);
        set_mtime(&unpub_rec, now - Duration::days(10));

        // 3. Stranded detached HEAD commit, aged past threshold.
        let (detached, detached_rec, _) = volume.additional_clone("detached-clone-33333333");
        std::fs::write(detached.join("stranded.txt"), "detached").unwrap();
        raw_git(&detached, &["add", "."]);
        raw_git(&detached, &["commit", "-m", "stranded"]);
        set_mtime(&detached_rec, now - Duration::days(10));

        // 4. Live linked worktree (open PR so worktree reap keeps it), aged past threshold.
        let (linked, linked_rec, linked_remote) = volume.additional_clone("linked-clone-44444444");
        let wt = linked.join(".loom/worktrees/issue-50");
        raw_git(
            &linked,
            &[
                "worktree",
                "add",
                "-b",
                "feature/issue-50",
                wt.to_string_lossy().as_ref(),
            ],
        );
        std::fs::write(wt.join("wt.txt"), "in-progress").unwrap();
        raw_git(&wt, &["add", "."]);
        raw_git(&wt, &["commit", "-m", "wt"]);
        raw_git(
            &wt,
            &[
                "push",
                linked_remote.to_string_lossy().as_ref(),
                "feature/issue-50",
            ],
        );
        raw_git(&wt, &["fetch", "origin"]);
        set_mtime(&linked_rec, now - Duration::days(10));

        // 5. Recently used clone (mtime 2 days ago < 7 day default).
        let (recent, recent_rec, _) = volume.additional_clone("recent-clone-55555555");
        set_mtime(&recent_rec, now - Duration::days(2));

        // 6. Clock-skewed clone (future mtime): never reclaimable even at 0s floor.
        let (skewed, skewed_rec, _) = volume.additional_clone("skewed-clone-66666666");
        set_mtime(&skewed_rec, now + Duration::hours(3));

        // 7. Empty/unborn clone (0 commits, no working tree files): skipped cleanly.
        let empty_clone = volume.root.join("work/empty-clone-77777777");
        std::fs::create_dir_all(&empty_clone).unwrap();
        raw_git(&empty_clone, &["init", "-b", "main"]);
        std::fs::write(
            volume.root.join("work/.identity/empty-clone-77777777.json"),
            serde_json::json!({
                "protocol": super::super::PROTOCOL,
                "account": "fixture",
                "repository": "https://github.com/acme/empty",
                "container_id": "test-container",
                "revision": "",
            })
            .to_string(),
        )
        .unwrap();
        set_mtime(
            &volume.root.join("work/.identity/empty-clone-77777777.json"),
            now - Duration::days(30),
        );

        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            if branch == "feature/issue-50" {
                PrAtHead::Open
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(
            &volume.root,
            &args_with_clone_age(24 * 3600, DEFAULT_CLONE_MAX_AGE_SECS, 3600),
            &lookup,
            now,
        )
        .unwrap();

        assert_eq!(outcome.trees_removed, 0, "{outcome:?}");
        assert_eq!(outcome.trees_scanned, 6, "{outcome:?}");
        assert!(volume
            .repo()
            .join(".loom/scripts/provision-codex-hooks.sh")
            .is_file());
        for kept in [&dirty, &unpub, &detached, &linked, &recent, &skewed] {
            assert!(kept.join("fixture").is_file(), "{} lost its tree", kept.display());
        }
        let reasons = outcome.trees_preserved.join("\n");
        assert!(
            reasons.contains("uncommitted changes in clone (work/dirty-clone-11111111)"),
            "{reasons}"
        );
        assert!(
            reasons.contains(
                "unpushed commits on branch feature/local-only (work/unpub-clone-22222222)"
            ),
            "{reasons}"
        );
        assert!(
            reasons.contains("unpushed commits on detached HEAD (work/detached-clone-33333333)"),
            "{reasons}"
        );
        assert!(
            reasons.contains("linked worktree in use (work/linked-clone-44444444)"),
            "{reasons}"
        );
        assert!(
            reasons.contains(
                "clone used recently, grace period not passed (work/recent-clone-55555555)"
            ),
            "{reasons}"
        );
        assert!(
            reasons.contains(
                "clone used recently, grace period not passed (work/skewed-clone-66666666)"
            ),
            "{reasons}"
        );

        // Even with a one-second floor, the future-dated clone is preserved.
        // (`0` is the off switch since #16145, not a zero floor; the
        // off switch itself is covered by `a_zero_window_disables_each_eviction`.)
        let zero_floor =
            pass(&volume.root, &args_with_clone_age(24 * 3600, 1, 3600), &lookup, now).unwrap();
        assert!(skewed.join("fixture").is_file(), "clock-skewed clone must stay");
        assert!(
            zero_floor
                .trees_preserved
                .iter()
                .any(|r| r.contains("skewed-clone-66666666")),
            "{:?}",
            zero_floor.trees_preserved
        );
    }

    #[test]
    fn steady_state_seat_volume_keeps_only_recently_used_clone_trees() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();

        let mut stale = Vec::new();
        for i in 0..5 {
            let (clone, record, remote) = volume.additional_clone(&format!("stale-repo-{i:08}"));
            // Also give one stale clone a merged-past-grace linked worktree:
            // `reap_merged_worktrees` removes it first so the same pass evicts
            // the now-idle clone's working tree too.
            if i == 0 {
                let wt = clone.join(".loom/worktrees/issue-1");
                raw_git(
                    &clone,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "feature/issue-1",
                        wt.to_string_lossy().as_ref(),
                    ],
                );
                std::fs::write(wt.join("done.txt"), "merged").unwrap();
                raw_git(&wt, &["add", "."]);
                raw_git(&wt, &["commit", "-m", "done"]);
                raw_git(&wt, &["push", remote.to_string_lossy().as_ref(), "feature/issue-1"]);
                raw_git(&wt, &["fetch", "origin"]);
            }
            set_mtime(&record, now - Duration::days(14));
            stale.push(clone);
        }

        let mut recent = Vec::new();
        for i in 0..2 {
            let (clone, record, _) = volume.additional_clone(&format!("recent-repo-{i:08}"));
            set_mtime(&record, now - Duration::days(1));
            recent.push(clone);
        }

        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            if branch == "feature/issue-1" {
                PrAtHead::Merged(merged_days_ago(30))
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(
            &volume.root,
            &args_with_clone_age(24 * 3600, DEFAULT_CLONE_MAX_AGE_SECS, 3600),
            &lookup,
            now,
        )
        .unwrap();

        assert_eq!(outcome.worktrees_removed, 1, "{outcome:?}");
        assert_eq!(outcome.trees_scanned, 7, "{outcome:?}");
        assert_eq!(outcome.trees_removed, 5, "{outcome:?}");
        assert_eq!(outcome.trees_preserved.len(), 2, "{:?}", outcome.trees_preserved);
        for clone in &stale {
            assert!(
                materialized_entries(clone).is_empty(),
                "stale clone {} still has working tree files",
                clone.display()
            );
            assert!(clone.join(".git").is_dir());
        }
        for clone in &recent {
            assert!(
                !materialized_entries(clone).is_empty(),
                "recent clone {} lost its working tree",
                clone.display()
            );
        }
    }

    // ===================================================================
    // Whole idle clone removal after the second window (#16145)
    // ===================================================================

    /// A tree-evicted clone aged past the second window loses `.git` and its
    /// identity record too, is reported as one `kind = "clone"` removal with
    /// its bytes, and the next preparation clones it again so a step runs
    /// normally.
    #[test]
    fn idle_evicted_clone_is_removed_whole_after_the_second_window_and_prepare_clones_again() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, remote) = volume.additional_clone("acme-widget-01234567");
        let now = Utc::now();

        // Day 10: past the 7d tree window, well inside the 30d clone window.
        set_mtime(&record, now - Duration::days(10));
        let first = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert_eq!(first.trees_removed, 1, "{first:?}");
        assert!(clone.join(".git").is_dir(), ".git stays until the second window");
        // Whole removal only looks at a clone that was already evicted when
        // the pass met it, so this pass did not evaluate it.
        assert_eq!(first.clones_scanned, 0, "{first:?}");
        assert_eq!(first.clones_removed, 0, "{first:?}");
        assert_eq!(first.clone_bytes, 0);

        // The next pass meets it evicted, 10 days idle: evaluated, kept.
        let held = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert_eq!(held.trees_scanned, 0, "{held:?}");
        assert_eq!(held.clones_scanned, 1, "{held:?}");
        assert_eq!(held.clones_removed, 0, "{held:?}");
        assert_eq!(
            held.clones_preserved,
            vec![
                "clone used recently, grace period not passed (work/acme-widget-01234567)"
                    .to_string()
            ],
            "{held:?}"
        );
        assert!(clone.join(".git").is_dir());

        // Day 31: the eviction marker is still there and the identity record
        // is now older than 30d — the whole clone goes.
        set_mtime(&record, now - Duration::days(31));
        let second = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert_eq!(second.trees_scanned, 0, "{second:?}");
        assert_eq!(second.clones_scanned, 1, "{second:?}");
        assert_eq!(second.clones_removed, 1, "{second:?}");
        assert_eq!(second.clones_failed, 0);
        assert!(second.clone_bytes > 0, ".git and the marker file have a size");
        assert_eq!(second.clone_bytes, second.bytes);
        assert!(second.clones_preserved.is_empty(), "{:?}", second.clones_preserved);
        assert!(!clone.exists(), "the whole clone is gone, .git included");
        assert!(!record.exists(), "the identity record goes with it");
        assert!(
            std::fs::read_dir(volume.root.join("work"))
                .unwrap()
                .flatten()
                .all(|e| e.file_name() != std::ffi::OsStr::new(".removing-acme-widget-01234567")),
            "no removal residue is left under work/"
        );
        assert_eq!(
            second.removed,
            vec![RemovedItem {
                kind: "clone".into(),
                path: "work/acme-widget-01234567".into(),
                branch: None,
                tip: None,
                bytes: Some(second.clone_bytes),
            }]
        );
        let (_, captured) = crate::observability::ops::capture::capture(|| {
            report_seat("agent-2", &second, std::time::Duration::from_secs(1));
        });
        let removal = captured
            .spans
            .iter()
            .find(|s| s.name.as_str() == "reaper.removal")
            .expect("reaper.removal span exported for removed clone");
        assert_eq!(removal.attributes["loom.reaper.removal.kind"], "clone");
        assert_eq!(removal.attributes["loom.reaper.removal.path"], "work/acme-widget-01234567");
        assert_eq!(removal.attributes["loom.reaper.removal.bytes"], second.clone_bytes.to_string());

        // A third pass has nothing left to look at: no record, no clone.
        let third = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
        )
        .unwrap();
        assert_eq!(third.clones_scanned, 0, "{third:?}");
        assert_eq!(third.clones_removed, 0);
        assert!(third.removed.is_empty());
        assert_eq!(third.bytes, 0);

        // The next preparation for that repository clones it again, from a
        // fresh identity record, and the step's branch checks out normally.
        std::fs::write(remote.join("new_file.txt"), "after-removal").unwrap();
        raw_git(&remote, &["add", "."]);
        raw_git(&remote, &["commit", "-m", "advance"]);
        let prepared = repository::prepare(
            &volume.root,
            &repository::PrepareArgs {
                account: "fixture".into(),
                repository: remote.to_string_lossy().into_owned(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: Some("feature/issue-99".into()),
                slug: Some("acme-widget-01234567".into()),
                mirror_objects: None,
            },
        )
        .unwrap();
        assert_eq!(prepared.revision.len(), 40);
        assert!(record.is_file(), "a fresh identity record is written");
        assert_eq!(
            std::fs::read_to_string(clone.join("fixture")).unwrap(),
            "payload-acme-widget-01234567"
        );
        assert_eq!(std::fs::read_to_string(clone.join("new_file.txt")).unwrap(), "after-removal");
        assert_eq!(raw_git(&clone, &["branch", "--show-current"]).trim(), "feature/issue-99");
    }

    /// A tree-evicted clone idle past the second window keeps everything a
    /// whole removal would destroy: a stash (the case #16005 did not check), an
    /// untracked file, an unpublished branch, a stranded detached commit and a
    /// linked worktree are each preserved with a named reason, as is a
    /// clock-skewed future record. The primary clone is never a candidate.
    #[test]
    fn evicted_clone_holding_unpublished_work_is_preserved_with_a_named_reason() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();

        // Primary `repo`, 60 days idle: never evicted, never removed.
        set_mtime(&volume.root.join("identity.json"), now - Duration::days(60));

        // Build each fixture as a clean clone, then apply the state, then
        // evict the tree directly — the shape a clone evicted before the
        // stash gate existed (#16005) has when this pass first meets it.
        let evicted = |slug: &str| -> (PathBuf, PathBuf, PathBuf) {
            let (clone, record, remote) = volume.additional_clone(slug);
            let entries = repository::working_tree_entries(&clone).unwrap();
            repository::evict_working_tree(&clone, &entries).unwrap();
            assert!(materialized_entries(&clone).is_empty(), "{slug}");
            (clone, record, remote)
        };

        // 1. Stash: a change stashed, so the tree is clean again.
        let (stashed, stashed_rec, _) = evicted("stash-clone-11111111");
        std::fs::write(stashed.join("fixture"), "changed").unwrap();
        raw_git(&stashed, &["stash"]);
        assert!(raw_git(&stashed, &["stash", "list"])
            .trim()
            .starts_with("stash@{0}"));
        let entries = repository::working_tree_entries(&stashed).unwrap();
        repository::evict_working_tree(&stashed, &entries).unwrap();

        // 2. Untracked file written after eviction.
        let (dirty, dirty_rec, _) = evicted("dirty-clone-22222222");
        std::fs::write(dirty.join("wip.txt"), "uncommitted").unwrap();

        // 3. Unpublished branch, created before eviction.
        let (unpub, unpub_rec, _) = volume.additional_clone("unpub-clone-33333333");
        raw_git(&unpub, &["switch", "-c", "feature/local-only"]);
        std::fs::write(unpub.join("local.txt"), "commit").unwrap();
        raw_git(&unpub, &["add", "."]);
        raw_git(&unpub, &["commit", "-m", "local"]);
        raw_git(&unpub, &["switch", "--detach", "origin/main"]);
        let entries = repository::working_tree_entries(&unpub).unwrap();
        repository::evict_working_tree(&unpub, &entries).unwrap();

        // 4. Stranded detached commit, created before eviction.
        let (detached, detached_rec, _) = volume.additional_clone("detached-clone-44444444");
        std::fs::write(detached.join("stranded.txt"), "detached").unwrap();
        raw_git(&detached, &["add", "."]);
        raw_git(&detached, &["commit", "-m", "stranded"]);
        let entries = repository::working_tree_entries(&detached).unwrap();
        repository::evict_working_tree(&detached, &entries).unwrap();

        // 5. Linked worktree added after eviction.
        let (linked, linked_rec, linked_remote) = evicted("linked-clone-55555555");
        let wt = linked.join(".loom/worktrees/issue-50");
        raw_git(
            &linked,
            &[
                "worktree",
                "add",
                "-b",
                "feature/issue-50",
                wt.to_string_lossy().as_ref(),
            ],
        );
        std::fs::write(wt.join("wt.txt"), "in-progress").unwrap();
        raw_git(&wt, &["add", "."]);
        raw_git(&wt, &["commit", "-m", "wt"]);
        raw_git(
            &wt,
            &[
                "push",
                linked_remote.to_string_lossy().as_ref(),
                "feature/issue-50",
            ],
        );
        raw_git(&wt, &["fetch", "origin"]);

        // 6. Clock-skewed future record.
        let (skewed, skewed_rec, _) = evicted("skewed-clone-66666666");

        // 7. Control: clean, evicted, 31 days idle — the one that goes.
        let (gone, gone_rec, _) = evicted("gone-clone-77777777");

        for record in [
            &stashed_rec,
            &dirty_rec,
            &unpub_rec,
            &detached_rec,
            &linked_rec,
            &gone_rec,
        ] {
            set_mtime(record, now - Duration::days(31));
        }
        set_mtime(&skewed_rec, now + Duration::hours(3));

        let lookup = |_: &Path, _: &str, branch: &str, _: &str| -> PrAtHead {
            if branch == "feature/issue-50" {
                PrAtHead::Open
            } else {
                PrAtHead::NoPr
            }
        };
        let outcome = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &lookup,
            now,
        )
        .unwrap();

        assert_eq!(outcome.clones_scanned, 7, "{outcome:?}");
        assert_eq!(outcome.clones_removed, 1, "{outcome:?}");
        assert_eq!(outcome.clones_failed, 0);
        // Every evicted clone, residue or not, is evaluated as a whole clone
        // and never as a tree to evict.
        assert_eq!(outcome.trees_scanned, 0, "{outcome:?}");
        assert!(outcome.trees_preserved.is_empty(), "{:?}", outcome.trees_preserved);
        assert!(!gone.exists(), "the clean 31d-idle evicted clone is removed");
        assert!(!gone_rec.exists());
        for (kept, rec) in [
            (&stashed, &stashed_rec),
            (&dirty, &dirty_rec),
            (&unpub, &unpub_rec),
            (&detached, &detached_rec),
            (&linked, &linked_rec),
            (&skewed, &skewed_rec),
        ] {
            assert!(kept.join(".git").is_dir(), "{} lost .git", kept.display());
            assert!(rec.is_file(), "{} lost its identity record", kept.display());
        }
        let reasons = outcome.clones_preserved.join("\n");
        for expected in [
            "stash in clone (work/stash-clone-11111111)",
            "uncommitted changes in clone (work/dirty-clone-22222222)",
            "unpushed commits on branch feature/local-only (work/unpub-clone-33333333)",
            "unpushed commits on detached HEAD (work/detached-clone-44444444)",
            "linked worktree in use (work/linked-clone-55555555)",
            "clone used recently, grace period not passed (work/skewed-clone-66666666)",
        ] {
            assert!(reasons.contains(expected), "missing {expected:?} in:\n{reasons}");
        }
        assert_eq!(outcome.clones_preserved.len(), 6, "{reasons}");

        // The primary keeps its tree, its `.git` and its record.
        assert!(volume.repo().join("fixture").is_file());
        assert!(volume.repo().join(".git").is_dir());
        assert!(volume.root.join("identity.json").is_file());

        // The stash survives and the clone still works: `recover` lists it as
        // clean (a stash is not uncommitted work) and nothing was dropped.
        assert!(raw_git(&stashed, &["stash", "list"])
            .trim()
            .starts_with("stash@{0}"));
    }

    /// `0` is the off switch for each window on its own (#16145): the tree
    /// window off leaves a 10d clone's tree alone while a 31d evicted clone
    /// still goes whole; the clone window off evicts the tree but never the
    /// clone; both off touch nothing. Each scenario gets its own volume.
    #[test]
    fn a_zero_window_disables_its_own_eviction() {
        let _fork = super::super::tests::fork_guard();
        let now = Utc::now();
        let lookup = |_: &Path, _: &str, _: &str, _: &str| -> PrAtHead { PrAtHead::NoPr };
        let evict_by_hand = |clone: &Path| {
            let entries = repository::working_tree_entries(clone).unwrap();
            repository::evict_working_tree(clone, &entries).unwrap();
            assert!(materialized_entries(clone).is_empty());
        };

        // Tree window off: the 10d clone keeps its tree; the 31d clone, evicted
        // by hand, still goes whole.
        let volume = Volume::new();
        let (keep_tree, keep_tree_rec, _) = volume.additional_clone("keep-tree-11111111");
        set_mtime(&keep_tree_rec, now - Duration::days(10));
        let (goes, goes_rec, _) = volume.additional_clone("goes-clone-22222222");
        evict_by_hand(&goes);
        set_mtime(&goes_rec, now - Duration::days(31));
        let outcome = pass(
            &volume.root,
            &args_with_windows(24 * 3600, 0, DEFAULT_CLONE_REMOVE_AFTER_SECS, 3600),
            &lookup,
            now,
        )
        .unwrap();
        assert_eq!(outcome.trees_scanned, 0, "{outcome:?}");
        assert_eq!(outcome.trees_removed, 0, "{outcome:?}");
        assert!(keep_tree.join("fixture").is_file(), "tree window off keeps the tree");
        assert_eq!(outcome.clones_scanned, 1, "{outcome:?}");
        assert_eq!(outcome.clones_removed, 1, "{outcome:?}");
        assert!(!goes.exists());

        // Clone window off: a 10d clone's tree is evicted, a 31d clone evicted
        // by hand keeps its `.git` and is not even evaluated.
        let volume = Volume::new();
        let (evicted, evicted_rec, _) = volume.additional_clone("evicted-clone-33333333");
        set_mtime(&evicted_rec, now - Duration::days(10));
        let (stays, stays_rec, _) = volume.additional_clone("stays-clone-44444444");
        evict_by_hand(&stays);
        set_mtime(&stays_rec, now - Duration::days(31));
        let outcome = pass(
            &volume.root,
            &args_with_windows(24 * 3600, DEFAULT_CLONE_MAX_AGE_SECS, 0, 3600),
            &lookup,
            now,
        )
        .unwrap();
        assert_eq!(outcome.trees_removed, 1, "{outcome:?}");
        assert!(materialized_entries(&evicted).is_empty());
        assert_eq!(outcome.clones_scanned, 0, "{outcome:?}");
        assert_eq!(outcome.clones_removed, 0);
        assert!(outcome.clones_preserved.is_empty(), "{:?}", outcome.clones_preserved);
        assert!(stays.join(".git").is_dir(), "clone window off keeps .git");
        assert!(stays_rec.is_file());

        // Both off: nothing is scanned or removed.
        let volume = Volume::new();
        let (untouched, untouched_rec, _) = volume.additional_clone("untouched-55555555");
        set_mtime(&untouched_rec, now - Duration::days(60));
        let outcome =
            pass(&volume.root, &args_with_windows(24 * 3600, 0, 0, 3600), &lookup, now).unwrap();
        assert_eq!(outcome.trees_scanned, 0, "{outcome:?}");
        assert_eq!(outcome.clones_scanned, 0, "{outcome:?}");
        assert_eq!(outcome.bytes, 0);
        assert!(untouched.join("fixture").is_file());
        assert!(untouched.join(".git").is_dir());
    }

    #[test]
    fn idle_clone_eviction_preserves_tracked_edits_hidden_by_the_index() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        let (materialized, tree_record, _) = volume.additional_clone("materialized");
        let (evicted, clone_record, _) = volume.additional_clone("evicted");
        let entries = repository::working_tree_entries(&evicted).unwrap();
        repository::evict_working_tree(&evicted, &entries).unwrap();
        for (path, record, flag) in [
            (&materialized, &tree_record, "--assume-unchanged"),
            (&evicted, &clone_record, "--skip-worktree"),
        ] {
            std::fs::write(path.join("fixture"), "local edit").unwrap();
            raw_git(path, &["update-index", flag, "--", "fixture"]);
            assert!(repository::worktree_status(path).unwrap().is_empty());
            set_mtime(record, now - Duration::days(60));
        }

        let outcome =
            pass_with_lookups(&volume.root, &args(0, 0), &|_, _, _, _| PrAtHead::NoPr, &no_pr, now)
                .unwrap();

        assert_eq!((outcome.trees_scanned, outcome.clones_scanned), (1, 1));
        assert_eq!((outcome.trees_removed, outcome.clones_removed), (0, 0));
        assert_eq!(outcome.trees_preserved, [format!("{INDEX_FLAGS_REASON} (work/materialized)")]);
        assert_eq!(outcome.clones_preserved, [format!("{INDEX_FLAGS_REASON} (work/evicted)")]);
        for path in [materialized, evicted] {
            assert_eq!(std::fs::read_to_string(path.join("fixture")).unwrap(), "local edit");
        }
        assert!(tree_record.is_file() && clone_record.is_file());
    }

    /// Reaping the last review checkout must not make the clone's only copy
    /// of a note, tag annotation, custom ref or blob eligible for deletion.
    #[test]
    fn evicted_clones_with_unpublished_non_branch_refs_survive() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        let mut saved = Vec::new();
        for (name, reference) in [
            ("note", "refs/notes/commits"),
            ("tag", "refs/tags/review"),
            ("changed-tag", "refs/tags/review"),
            ("blob", "refs/loom/saved"),
            ("custom", "refs/loom/saved"),
            ("published", "refs/tags/review"),
        ] {
            let (clone, record, remote) = volume.additional_clone(name);
            let tip = raw_git(&clone, &["rev-parse", "HEAD"]);
            assert!(!repository::has_unpublished_refs(&clone, true).unwrap());
            match name {
                "note" => {
                    raw_git(&clone, &["notes", "add", "-m", "only copy", "HEAD"]);
                }
                "tag" | "changed-tag" | "published" => {
                    if name == "changed-tag" {
                        raw_git(&remote, &["tag", "-a", "review", "-m", "remote annotation"]);
                    }
                    raw_git(&clone, &["tag", "-a", "review", "-m", "local annotation"]);
                    if name == "published" {
                        raw_git(&clone, &["push", "origin", reference]);
                    }
                }
                "blob" => {
                    let contents = volume._temp.path().join("unpublished-blob");
                    std::fs::write(&contents, "only in the local clone").unwrap();
                    let oid = raw_git(&clone, &["hash-object", "-w", contents.to_str().unwrap()]);
                    raw_git(&clone, &["update-ref", reference, &oid]);
                }
                "custom" => {
                    raw_git(&clone, &["update-ref", reference, &tip]);
                }
                _ => unreachable!(),
            }
            let oid = raw_git(&clone, &["rev-parse", reference]);
            if name == "published" {
                // Even a non-commit ref is recoverable when origin advertises
                // its exact name and object. Exercise a positive blob control.
                let blob = raw_git(&clone, &["rev-parse", "HEAD:fixture"]);
                raw_git(&clone, &["update-ref", "refs/loom/published-blob", &blob]);
                raw_git(&clone, &["push", "origin", "refs/loom/published-blob"]);
            }
            assert_eq!(
                repository::has_unpublished_refs(&clone, true).unwrap(),
                name != "published",
                "{name}"
            );
            // An older pass left the tree evicted. The next pass will reap
            // its last finished review, then another may remove it whole.
            let entries = repository::working_tree_entries(&clone).unwrap();
            repository::evict_working_tree(&clone, &entries).unwrap();
            ignore_locally(&clone, ".loom/worktrees/");
            let checkout = detached_review_checkout(&clone, "finished", &tip, 99);
            set_mtime(&record, now - Duration::days(60));
            saved.push((name, clone, record, reference, oid, checkout));
        }

        let first = pass_with_lookups(
            &volume.root,
            &args_with_windows(0, 0, 0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            now,
        )
        .unwrap();
        assert_eq!(first.worktrees_removed, saved.len(), "{first:?}");
        let second =
            pass_with_lookups(&volume.root, &args(0, 0), &|_, _, _, _| PrAtHead::NoPr, &no_pr, now)
                .unwrap();
        assert_eq!(second.clones_scanned, saved.len(), "{second:?}");
        assert_eq!(second.clones_removed, 1, "{second:?}");
        assert!(second.clone_inspection_error.is_none(), "{second:?}");
        for (name, clone, record, reference, oid, checkout) in saved {
            assert!(!checkout.exists());
            if name == "published" {
                assert!(!clone.exists() && !record.exists());
            } else {
                assert!(clone.join(".git").is_dir() && record.is_file(), "{name}");
                assert_eq!(raw_git(&clone, &["rev-parse", reference]), oid, "{name}");
                assert!(second
                    .clones_preserved
                    .contains(&format!("unpublished refs in clone (work/{name})")));
            }
        }
    }

    #[test]
    fn whole_clone_removal_rechecks_branch_and_detached_tips_against_live_origin() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        let mut clones = Vec::new();
        for name in ["branch", "detached", "reachable"] {
            let (clone, record, remote) = volume.additional_clone(name);
            raw_git(&remote, &["switch", "-c", "saved-review"]);
            raw_git(&remote, &["commit", "--allow-empty", "-m", "saved commit"]);
            let saved = raw_git(&remote, &["rev-parse", "HEAD"]);
            raw_git(&clone, &["fetch", "origin"]);
            if name == "detached" {
                raw_git(&clone, &["switch", "--detach", &saved]);
            } else {
                raw_git(&clone, &["branch", "keep-local", &saved]);
            }
            ignore_locally(&clone, ".loom/worktrees/");
            detached_review_checkout(&clone, "finished", &saved, 99);
            set_mtime(&record, now - Duration::days(60));
            clones.push((name, clone, record, remote, saved));
        }
        let reclaim = || {
            pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| PrAtHead::NoPr,
                &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
                now,
            )
            .unwrap()
        };
        let first = reclaim();
        assert_eq!((first.worktrees_removed, first.trees_removed), (3, 3), "{first:?}");
        for (name, clone, _, remote, saved) in &clones {
            if *name == "reachable" {
                // A different, live branch contains the older local tip.
                raw_git(remote, &["switch", "-c", "archive"]);
                raw_git(remote, &["commit", "--allow-empty", "-m", "later"]);
                raw_git(clone, &["fetch", "origin"]);
            } else {
                raw_git(remote, &["switch", "main"]);
            }
            raw_git(remote, &["branch", "-D", "saved-review"]);
            assert_eq!(raw_git(clone, &["rev-parse", "origin/saved-review"]), *saved);
        }
        let second = reclaim();
        assert_eq!(second.clones_removed, 1, "{second:?}");
        assert!(!second.clone_inspection_incomplete(), "{second:?}");
        for (name, clone, record, _, saved) in clones {
            if name == "reachable" {
                assert!(!clone.exists() && !record.exists());
            } else {
                assert!(record.is_file());
                let reference = if name == "detached" {
                    "HEAD"
                } else {
                    "refs/heads/keep-local"
                };
                assert_eq!(raw_git(&clone, &["rev-parse", reference]), saved);
            }
        }
    }

    /// #17513: whole-clone removal deletes the object store, so the clone's
    /// own root-level refs and reflogs get the read a worktree's do — each
    /// independent, with no linked checkout — and keep `.git`, the draft and
    /// the identity record through the removal window. An unrecognized entry
    /// keeps the clone as well; a tree eviction, which keeps `.git`, is not
    /// held back by any of them; and a clone naming published work only goes.
    #[test]
    fn whole_clone_removal_keeps_a_clone_whose_own_root_refs_or_reflogs_name_a_draft() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        let evict = |clone: &Path| {
            let entries = repository::working_tree_entries(clone).unwrap();
            repository::evict_working_tree(clone, &entries).unwrap();
            assert!(materialized_entries(clone).is_empty());
        };

        // An additional clone that committed a draft on `main` and reset
        // away from it; `keep` decides what still names the draft.
        let drafted = |slug: &str, keep: fn(&Path, &str)| -> (PathBuf, PathBuf, String) {
            let (clone, record, _) = volume.additional_clone(slug);
            let base = raw_git(&clone, &["rev-parse", "HEAD"]);
            raw_git(&clone, &["commit", "-q", "--allow-empty", "-m", "draft"]);
            let draft = raw_git(&clone, &["rev-parse", "HEAD"]);
            raw_git(&clone, &["reset", "-q", "--hard", &base]);
            keep(&clone.join(".git"), &draft);
            evict(&clone);
            (clone, record, draft)
        };
        let orig_only = drafted("orig-head-11111111", |git_dir, draft| {
            assert_eq!(
                std::fs::read_to_string(git_dir.join("ORIG_HEAD"))
                    .unwrap()
                    .trim(),
                draft
            );
            std::fs::remove_dir_all(git_dir.join("logs")).unwrap();
        });
        let saved_only = drafted("saved-head-22222222", |git_dir, draft| {
            std::fs::write(git_dir.join("SAVED_HEAD"), format!("{draft}\n")).unwrap();
            std::fs::remove_file(git_dir.join("ORIG_HEAD")).unwrap();
            std::fs::remove_dir_all(git_dir.join("logs")).unwrap();
        });
        let reflog_only = drafted("reflog-only-33333333", |git_dir, _| {
            std::fs::remove_file(git_dir.join("ORIG_HEAD")).unwrap();
        });
        // A prepared clone sits at a detached HEAD, so the reflog that
        // names the draft is HEAD's own.
        assert_eq!(raw_git(&reflog_only.0, &["rev-parse", "HEAD@{1}"]), reflog_only.2);

        // No draft at all, but an entry Git does not document.
        let (unrecognized, unrecognized_rec, _) = volume.additional_clone("unrecognized-44444444");
        std::fs::create_dir(unrecognized.join(".git/mystery")).unwrap();
        evict(&unrecognized);

        // The control: `ORIG_HEAD` and `FETCH_HEAD` naming published commits.
        let (control, control_rec, _) = volume.additional_clone("control-55555555");
        let base = raw_git(&control, &["rev-parse", "HEAD"]);
        std::fs::write(control.join(".git/ORIG_HEAD"), format!("{base}\n")).unwrap();
        std::fs::create_dir(control.join(".git/lost-found")).unwrap();
        std::fs::create_dir(control.join(".git/modules")).unwrap();
        raw_git(&control, &["fetch", "origin"]);
        evict(&control);

        // Ten days idle with a draft in its reflog and its tree still in
        // place: the tree goes, `.git` stays.
        let (tree, tree_rec, _) = volume.additional_clone("tree-evicted-66666666");
        raw_git(&tree, &["commit", "-q", "--allow-empty", "-m", "draft"]);
        let tree_draft = raw_git(&tree, &["rev-parse", "HEAD"]);
        let tree_base = raw_git(&tree, &["rev-parse", "HEAD@{1}"]);
        raw_git(&tree, &["reset", "-q", "--hard", &tree_base]);
        std::fs::remove_file(tree.join(".git/ORIG_HEAD")).unwrap();

        for record in [
            &orig_only.1,
            &saved_only.1,
            &reflog_only.1,
            &unrecognized_rec,
            &control_rec,
        ] {
            set_mtime(record, now - Duration::days(31));
        }
        set_mtime(&tree_rec, now - Duration::days(10));
        set_mtime(&volume.root.join("identity.json"), now - Duration::days(60));

        for removed in [1, 0] {
            let outcome = pass_with_lookups(
                &volume.root,
                &args_with_windows(
                    24 * 3600,
                    DEFAULT_CLONE_MAX_AGE_SECS,
                    DEFAULT_CLONE_REMOVE_AFTER_SECS,
                    3600,
                ),
                &|_, _, _, _| PrAtHead::NoPr,
                &no_pr,
                now,
            )
            .unwrap();

            assert_eq!(outcome.clones_removed, removed, "{outcome:?}");
            assert_eq!(outcome.trees_removed, if removed == 1 { 1 } else { 0 }, "{outcome:?}");
            assert!(!outcome.clone_inspection_incomplete(), "{outcome:?}");
            // The second pass meets the tree it evicted as a clone still
            // inside its removal window.
            assert_eq!(
                outcome.clones_preserved.len(),
                if removed == 1 { 4 } else { 5 },
                "{outcome:?}"
            );
            let reasons = outcome.clones_preserved.join("\n");
            for expected in [
                "unpublished work in clone root ref ORIG_HEAD (work/orig-head-11111111)",
                "unpublished work in clone root ref SAVED_HEAD (work/saved-head-22222222)",
                "unpublished work in clone reflog (work/reflog-only-33333333)",
                "clone metadata unreadable (mystery: an unrecognized directory) \
                 (work/unrecognized-44444444)",
            ] {
                assert!(reasons.contains(expected), "missing {expected:?} in:\n{reasons}");
            }
            assert!(!control.exists() && !control_rec.exists(), "the control went whole");
            for (clone, record, draft) in [
                (&orig_only.0, &orig_only.1, &orig_only.2),
                (&saved_only.0, &saved_only.1, &saved_only.2),
                (&reflog_only.0, &reflog_only.1, &reflog_only.2),
            ] {
                assert!(clone.join(".git").is_dir(), "{} lost .git", clone.display());
                assert!(record.is_file(), "{} lost its identity record", clone.display());
                assert_eq!(raw_git(clone, &["cat-file", "-t", draft]), "commit", "{clone:?}");
            }
            assert!(unrecognized.join(".git").is_dir() && unrecognized_rec.is_file());
            assert_eq!(raw_git(&orig_only.0, &["rev-parse", "ORIG_HEAD"]), orig_only.2);
            assert_eq!(raw_git(&saved_only.0, &["rev-parse", "SAVED_HEAD"]), saved_only.2);
            assert_eq!(raw_git(&reflog_only.0, &["rev-parse", "HEAD@{1}"]), reflog_only.2);
            // The tree eviction kept `.git`, the draft's only name.
            assert!(materialized_entries(&tree).is_empty());
            assert!(tree.join(".git").is_dir() && tree_rec.is_file());
            assert_eq!(raw_git(&tree, &["rev-parse", "HEAD@{1}"]), tree_draft);
        }
    }

    #[test]
    fn whole_clone_removal_preserves_lost_and_found_and_submodule_work() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        let (lost, lost_record, _) = volume.additional_clone("lost");
        let lost_draft = raw_git(
            &lost,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "lost draft",
            ],
        );
        raw_git(&lost, &["fsck", "--lost-found"]);
        let saved = lost.join(".git/lost-found/commit").join(lost_draft);
        assert!(saved.is_file());

        let (parent, parent_record, _) = volume.additional_clone("parent");
        raw_git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--",
                volume.remote.to_str().unwrap(),
                "nested",
            ],
        );
        raw_git(&parent, &["commit", "-m", "add submodule"]);
        raw_git(&parent, &["push", "origin", "HEAD:refs/heads/published"]);
        raw_git(&parent, &["fetch", "origin"]);
        let nested = parent.join("nested");
        let draft = raw_git(
            &nested,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "submodule draft",
            ],
        );
        raw_git(&nested, &["update-ref", "refs/heads/draft", &draft]);
        assert!(raw_git(&parent, &["status", "--porcelain"]).is_empty());

        for (clone, record) in [(&lost, &lost_record), (&parent, &parent_record)] {
            let entries = repository::working_tree_entries(clone).unwrap();
            repository::evict_working_tree(clone, &entries).unwrap();
            set_mtime(record, now - Duration::days(60));
        }
        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            &no_pr,
            now,
        )
        .unwrap();

        assert!(!outcome.clone_inspection_incomplete(), "{outcome:?}");
        assert_eq!((outcome.clones_scanned, outcome.clones_removed), (2, 0), "{outcome:?}");
        let reasons = outcome.clones_preserved.join("\n");
        assert!(
            reasons.contains("lost-found: a directory that may hold saved work"),
            "{reasons}"
        );
        assert!(reasons.contains("modules: a directory that may hold saved work"), "{reasons}");
        assert!(saved.is_file() && lost_record.is_file() && parent_record.is_file());
        let submodule_git = parent.join(".git/modules/nested");
        assert_eq!(
            raw_git(
                &parent,
                &[
                    "--git-dir",
                    submodule_git.to_str().unwrap(),
                    "--work-tree",
                    parent.to_str().unwrap(),
                    "rev-parse",
                    "refs/heads/draft"
                ]
            ),
            draft
        );
    }

    #[test]
    fn recent_clones_do_not_probe_an_unavailable_origin_in_either_window() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let now = Utc::now();
        for name in ["recent-tree", "recent-whole", "old-tree", "old-whole"] {
            let (clone, record, remote) = volume.additional_clone(name);
            raw_git(&clone, &["tag", "published"]);
            raw_git(&clone, &["push", "origin", "refs/tags/published"]);
            if name.ends_with("whole") {
                let entries = repository::working_tree_entries(&clone).unwrap();
                repository::evict_working_tree(&clone, &entries).unwrap();
            }
            if name.starts_with("old") {
                set_mtime(&record, now - Duration::days(60));
            } else {
                std::fs::rename(&remote, remote.with_extension("offline")).unwrap();
                set_mtime(&record, now - Duration::hours(1));
            }
        }
        let outcome =
            pass_with_lookups(&volume.root, &args(0, 0), &|_, _, _, _| PrAtHead::NoPr, &no_pr, now)
                .unwrap();
        assert!(!outcome.clone_inspection_incomplete(), "{outcome:?}");
        assert_eq!((outcome.trees_scanned, outcome.clones_scanned), (2, 2));
        assert_eq!((outcome.trees_removed, outcome.clones_removed), (1, 1));
        let work = volume.root.join("work");
        assert!(work.join("recent-tree/fixture").is_file());
        assert!(work.join("recent-whole/.git").is_dir());
        assert!(repository::is_tree_evicted(&work.join("old-tree")));
        assert!(!work.join("old-whole").exists());
    }

    #[test]
    fn whole_clone_removal_requires_ref_evidence_from_its_recorded_origin() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, remote) = volume.additional_clone("review");
        let now = Utc::now();
        raw_git(&clone, &["tag", "-a", "review", "-m", "annotation"]);
        raw_git(&clone, &["push", "origin", "refs/tags/review"]);
        let entries = repository::working_tree_entries(&clone).unwrap();
        repository::evict_working_tree(&clone, &entries).unwrap();
        set_mtime(&record, now - Duration::days(60));
        let moved = volume._temp.path().join("moved-remote");
        std::fs::rename(&remote, &moved).unwrap();

        let reclaim = || {
            pass_with_lookups(&volume.root, &args(0, 0), &|_, _, _, _| PrAtHead::NoPr, &no_pr, now)
                .unwrap()
        };
        let unreadable = reclaim();
        assert_eq!(unreadable.clones_removed, 0);
        assert!(unreadable.clone_inspection_error.is_some(), "{unreadable:?}");
        assert!(clone.join(".git").is_dir() && record.is_file());

        raw_git(&clone, &["remote", "set-url", "origin", moved.to_str().unwrap()]);
        let changed = reclaim();
        assert_eq!(changed.clones_removed, 0);
        assert_eq!(
            changed.clones_preserved,
            ["clone origin differs from its recorded repository (work/review)"]
        );
        assert!(clone.join(".git").is_dir() && record.is_file());
    }

    /// A top-level linked checkout belongs to its registered owner regardless
    /// of the directory name. Report each lock and reap a separate control.
    #[test]
    fn inventory_recognizes_owned_checkouts_before_clone_name_rules() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let repo = volume.repo();
        let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
        let mut locked = Vec::new();
        for name in [
            "review",
            "Review Project",
            ".review-cache",
            ".removing-review",
            ".removing-container/review",
        ] {
            let checkout = volume.root.join("work").join(name);
            raw_git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--lock",
                    "--detach",
                    checkout.to_str().unwrap(),
                ],
            );
            std::fs::write(checkout.join("draft"), "unpublished draft").unwrap();
            locked.push(checkout);
        }
        let control = detached_review_checkout(&repo, "finished", &tip, 99);
        let outcome = pass_with_lookups(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| panic!("unexpected branch lookup"),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            Utc::now(),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(outcome.worktrees_scanned, locked.len() + 1);
        assert_eq!(outcome.worktrees_removed, 1);
        assert!(!control.exists());
        let entries = repository::worktree_entries(&repo).unwrap();
        for checkout in locked {
            assert_eq!(
                std::fs::read_to_string(checkout.join("draft")).unwrap(),
                "unpublished draft"
            );
            assert!(entries
                .iter()
                .any(|entry| entry.path == checkout && entry.locked));
            assert!(outcome.checkouts.iter().any(|note| {
                note.path == relative(&volume.root, &checkout)
                    && note.reason == "worktree locked (in use)"
            }));
        }
    }

    /// A clone with any unsafe name can own a registered child. The parent
    /// must stay if the seat cannot verify the complete ownership inventory.
    #[test]
    fn inventory_stops_for_unrecorded_owners_regardless_of_name() {
        use std::os::unix::ffi::OsStringExt;
        let _fork = super::super::tests::fork_guard();
        for name in [
            "Review Project".into(),
            ".review-cache".into(),
            ".cloning-review".into(),
            ".removing-review".into(),
            std::ffi::OsString::from_vec(b"review-\xff".to_vec()),
        ] {
            let volume = Volume::new();
            let repo = volume.repo();
            let tip = raw_git(&repo, &["rev-parse", "HEAD"]);
            let (other, _, _) = volume.additional_clone("other");
            let hidden = volume.root.join("work").join(&name);
            std::fs::rename(other, &hidden).unwrap();
            ignore_locally(&repo, ".loom/worktrees/");
            let parent = detached_review_checkout(&repo, "parent", &tip, 99);
            let child = parent.join(".loom/worktrees/draft");
            raw_git(
                &hidden,
                &[
                    "worktree",
                    "add",
                    "--lock",
                    "--detach",
                    child.to_str().unwrap(),
                ],
            );
            std::fs::write(child.join("draft"), "unpublished draft").unwrap();
            assert!(raw_git(&parent, &["status", "--porcelain"]).is_empty());
            let registrations = raw_git(&hidden, &["worktree", "list", "--porcelain", "-z"]);
            let registered_child = format!("worktree {}\0", child.display());
            assert!(
                registrations
                    .split("\0\0")
                    .any(|entry| entry.starts_with(&registered_child)
                        && entry
                            .split('\0')
                            .any(|field| field == "locked" || field.starts_with("locked "))),
                "{name:?}: {registrations:?}"
            );

            let outcome = pass_with_lookups(
                &volume.root,
                &args(0, 0),
                &|_, _, _, _| panic!("unexpected branch lookup"),
                &|_, _, _, _| panic!("an incomplete inventory reached the forge"),
                Utc::now(),
            )
            .unwrap();
            assert!(outcome.inspection_incomplete(), "{name:?}: {outcome:?}");
            assert_eq!(outcome.worktrees_scanned, 0);
            assert_eq!(outcome.trees_scanned + outcome.clones_scanned, 0);
            assert_eq!(std::fs::read_to_string(child.join("draft")).unwrap(), "unpublished draft");
            assert!(repository::worktree_entries(&repo)
                .unwrap()
                .iter()
                .any(|entry| entry.path == parent));
            assert_eq!(raw_git(&hidden, &["worktree", "list", "--porcelain", "-z"]), registrations);
        }
    }

    #[test]
    fn checkout_ownership_refuses_unverified_or_unsafe_gitfiles() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let checkout = volume.root.join("work/review");
        let repo = volume.repo();
        raw_git(&repo, &["worktree", "add", "--detach", checkout.to_str().unwrap()]);
        let registration = repo.join(".git/worktrees/review");
        let back = registration.join("gitdir");
        let original = std::fs::read(&back).unwrap();
        let clones = volume_inventory(&volume.root, "fixture").unwrap().clones;
        assert!(gitfile_owner(&checkout, &clones).is_some());

        // A valid-looking registration outside a known clone must never be
        // opened. This FIFO would block an unbounded read of its back-pointer.
        let outside = volume._temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        assert!(Command::new("mkfifo")
            .arg(outside.join("gitdir"))
            .status()
            .unwrap()
            .success());
        let gitfile = checkout.join(".git");
        let original_gitfile = std::fs::read(&gitfile).unwrap();
        std::fs::write(&gitfile, format!("gitdir: {}\n", outside.display())).unwrap();
        assert!(gitfile_owner(&checkout, &clones).is_none());
        std::fs::write(&gitfile, &original_gitfile).unwrap();

        // The reciprocal file must be small, local, regular and exact even
        // when its containing registration belongs to a known clone.
        std::fs::write(&back, [original.as_slice(), &vec![b' '; 65536]].concat()).unwrap();
        assert!(gitfile_owner(&checkout, &clones).is_none());
        let saved = volume._temp.path().join("saved-gitdir");
        std::fs::rename(&back, &saved).unwrap();
        std::fs::write(&saved, &original).unwrap();
        std::os::unix::fs::symlink(&saved, &back).unwrap();
        assert!(gitfile_owner(&checkout, &clones).is_none());
        std::fs::remove_file(&back).unwrap();
        assert!(Command::new("mkfifo")
            .arg(&back)
            .status()
            .unwrap()
            .success());
        assert!(volume_inventory(&volume.root, "fixture").is_err());
    }

    /// A clone with a stash keeps its working tree too (#16145: the issue's
    /// "never touches a clone with … stashes"), where #16005 evicted it.
    #[test]
    fn a_stash_also_keeps_the_working_tree() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, _) = volume.additional_clone("stash-clone-11111111");
        std::fs::write(clone.join("fixture"), "changed").unwrap();
        raw_git(&clone, &["stash"]);
        set_mtime(&record, Utc::now() - Duration::days(10));

        let outcome = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.trees_removed, 0, "{outcome:?}");
        assert!(clone.join("fixture").is_file());
        assert_eq!(
            outcome.trees_preserved,
            vec!["stash in clone (work/stash-clone-11111111)".to_string()],
            "{outcome:?}"
        );
    }

    /// Residue of a removal whose last step failed is finished by the next
    /// pass with the removal enabled, and its bytes reported; with the
    /// removal off it is left alone.
    #[test]
    fn abandoned_removal_residue_is_finished_only_while_removal_is_enabled() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let residue = volume.root.join("work/.removing-acme-widget-01234567");
        std::fs::create_dir_all(residue.join(".git/objects")).unwrap();
        std::fs::write(residue.join(".git/objects/pack-1.pack"), vec![0u8; 4096]).unwrap();
        // A symlink of the same shape is not ours to follow.
        let elsewhere = volume._temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "keep").unwrap();
        std::os::unix::fs::symlink(&elsewhere, volume.root.join("work/.removing-link")).unwrap();

        let off = pass(
            &volume.root,
            &args_with_windows(24 * 3600, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(off.bytes, 0);
        assert!(residue.join(".git/objects/pack-1.pack").is_file(), "off leaves the residue");

        let on = pass(
            &volume.root,
            &args_with_windows(
                24 * 3600,
                DEFAULT_CLONE_MAX_AGE_SECS,
                DEFAULT_CLONE_REMOVE_AFTER_SECS,
                3600,
            ),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now(),
        )
        .unwrap();
        assert!(!residue.exists(), "the residue is finished");
        assert_eq!(on.clone_bytes, 4096, "{on:?}");
        assert_eq!(on.bytes, 4096);
        assert_eq!(on.clones_removed, 0, "no clone was removed this pass");
        assert!(
            volume
                .root
                .join("work/.removing-link")
                .symlink_metadata()
                .is_ok(),
            "a symlink is never followed or removed"
        );
        assert!(elsewhere.join("keep").is_file());
    }

    // ===================================================================
    // The deferral is per-root, the settlement host-wide (#15980)
    // ===================================================================

    use crate::eager_reclaim::PassLedger;

    /// A walk that removed one worktree from one seat.
    fn removed_one() -> SeatReclaimReport {
        walk(vec![SeatWalkResult {
            account: "seat-1".into(),
            result: Ok(SeatReclaimOutcome {
                worktrees_scanned: 1,
                worktrees_removed: 1,
                bytes: 1024,
                ..SeatReclaimOutcome::default()
            }),
            elapsed: std::time::Duration::from_secs(2),
            image: None,
        }])
    }

    fn ledger_of(root: &Path) -> PassLedger {
        crate::eager_reclaim::ledger_for_test(root)
    }

    /// Schedule a held walk from `root` at `now` and wait until its body has
    /// started, so the next trigger is guaranteed to find it in flight.
    fn start_held_walk(root: &Path, now: DateTime<Utc>, trigger: SeatWalkTrigger, held: &HeldWalk) {
        assert_eq!(schedule_with(root, now, trigger, held.body()), SeatScheduling::Pending);
        held.started
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the scheduled walk must start");
    }

    /// Open the gate and wait until the walk is no longer in flight — proof
    /// that its body ended, **not** that its verdicts were folded: the worker
    /// clears the in-flight marker in `settle_walk` *before* folding the
    /// verdicts it owes (#15980), so a caller about to read a ledger waits on
    /// that ledger's value ([`settled_ledger`], #16036).
    fn finish_held_walk(held: &mut HeldWalk) {
        held.open_the_gate();
        assert!(soon(|| !walk_in_flight_for_test()), "the walk must finish after release");
    }

    /// `root`'s ledger once its empty streak reads `streak`, for the caller
    /// to assert on: the wait is on the verdict the walk folds after it
    /// clears the in-flight marker (#16036). On timeout the ledger is
    /// returned as it is, for the assertion to report.
    fn settled_ledger(root: &Path, streak: u32) -> PassLedger {
        soon(|| ledger_of(root).empty_streak == streak);
        ledger_of(root)
    }

    /// AC: an eager pass that defers to a **reaper-started** walk is settled
    /// by that walk's completion. Before #15980 a `ReaperTick` walk folded
    /// nothing, so the increment the pass had deferred was silently dropped:
    /// the streak neither advanced nor alerted for that pass.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_eager_pass_deferring_to_a_reaper_walk_is_settled_by_its_completion() {
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("a");
        let reaper_root = tmp.path().join("reaper");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&reaper_root).unwrap();
        let t0 = Utc::now();

        let mut held = HeldWalk::new();
        start_held_walk(&reaper_root, t0, SeatWalkTrigger::ReaperTick, &held);
        assert_eq!(
            schedule_with(&root_a, t0, SeatWalkTrigger::EagerPass, held.body()),
            SeatScheduling::Pending,
            "the eager pass defers to the reaper's walk in flight"
        );
        assert_eq!(held.invocations.load(std::sync::atomic::Ordering::SeqCst), 1, "no second walk");
        assert_eq!(ledger_of(&root_a), PassLedger::default(), "held while the walk is in flight");
        finish_held_walk(&mut held);
        assert_eq!(
            settled_ledger(&root_a, 1).empty_streak,
            1,
            "the deferred increment is delivered by the reaper-started walk"
        );
        assert_eq!(
            ledger_of(&reaper_root),
            PassLedger::default(),
            "the reaper's own root is owed nothing"
        );

        crate::eager_reclaim::reset_state_for_test();
        crate::eager_reclaim::record_seat_verdict(&root_a, &walk(Vec::new()));
        assert_eq!(ledger_of(&root_a).empty_streak, 1, "a streak the reset can be seen against");
        let mut held = HeldWalk::returning(removed_one());
        // Past the cooldown the previous walk recorded at schedule time.
        let t1 = t0 + chrono::Duration::seconds(3600);
        start_held_walk(&reaper_root, t1, SeatWalkTrigger::ReaperTick, &held);
        assert_eq!(
            schedule_with(&root_a, t1, SeatWalkTrigger::EagerPass, held.body()),
            SeatScheduling::Pending
        );
        finish_held_walk(&mut held);
        assert_eq!(
            settled_ledger(&root_a, 0).empty_streak,
            0,
            "a walk that removed something resets the deferring root's streak"
        );
    }

    /// AC: the settlement is host-wide and once per root. Root B's eager
    /// pass, finding root A's `EagerPass` walk in flight, defers to it and is
    /// settled with A — one verdict per root, however many passes from that
    /// root deferred (set semantics). A `ReaperTick` trigger that finds the
    /// walk registers nothing: no eager pass deferred through it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_walk_settles_every_root_that_deferred_to_it_exactly_once() {
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("a");
        let root_b = tmp.path().join("b");
        let root_c = tmp.path().join("c");
        for root in [&root_a, &root_b, &root_c] {
            std::fs::create_dir_all(root).unwrap();
        }
        let t0 = Utc::now();

        let mut held = HeldWalk::new();
        start_held_walk(&root_a, t0, SeatWalkTrigger::EagerPass, &held);
        assert_eq!(
            schedule_with(&root_b, t0, SeatWalkTrigger::EagerPass, held.body()),
            SeatScheduling::Pending,
            "B's eager pass defers to A's walk"
        );
        assert_eq!(
            schedule_with(&root_b, t0, SeatWalkTrigger::EagerPass, held.body()),
            SeatScheduling::Pending,
            "a second pass from B defers to the same walk"
        );
        assert_eq!(
            schedule_with(&root_c, t0, SeatWalkTrigger::ReaperTick, held.body()),
            SeatScheduling::Pending,
            "the reaper's tick finds the walk and queues nothing"
        );
        assert_eq!(
            held.invocations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one walk absorbed every trigger"
        );
        finish_held_walk(&mut held);
        assert_eq!(settled_ledger(&root_a, 1).empty_streak, 1, "the origin");
        assert_eq!(
            settled_ledger(&root_b, 1).empty_streak,
            1,
            "exactly one verdict for the deferring root"
        );
        assert_eq!(
            ledger_of(&root_c),
            PassLedger::default(),
            "a ReaperTick trigger defers nothing"
        );
    }

    /// AC: a `ReaperTick` walk no eager pass deferred to still moves no
    /// streak and no flag in any root's ledger — the #15968 guarantee,
    /// checked against a ledger that already has a streak to lose.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_reaper_walk_no_eager_pass_deferred_to_leaves_every_ledger_untouched() {
        crate::eager_reclaim::reset_state_for_test();
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let reaper_root = tmp.path().join("reaper");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&reaper_root).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();

        let empty = walk(Vec::new());
        crate::eager_reclaim::record_seat_verdict(&elsewhere, &empty);
        crate::eager_reclaim::record_seat_verdict(&elsewhere, &empty);
        let before = ledger_of(&elsewhere);
        assert_eq!(before.empty_streak, 2);

        let mut held = HeldWalk::returning(removed_one());
        start_held_walk(&reaper_root, Utc::now(), SeatWalkTrigger::ReaperTick, &held);
        finish_held_walk(&mut held);
        assert_eq!(
            ledger_of(&elsewhere),
            before,
            "a removal by a walk nobody deferred to resets nothing"
        );
        assert_eq!(ledger_of(&reaper_root), PassLedger::default());
    }
    // ------------------------------------------------------------------------
    // The admission maintenance turn (#17486)
    // ------------------------------------------------------------------------

    /// A step-scratch entry under `cache/`, three days old.
    fn stale_scratch(root: &Path) -> PathBuf {
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let stale = cache.join("builder-1.old");
        std::fs::write(&stale, b"stale").unwrap();
        set_mtime(&stale, Utc::now() - Duration::days(3));
        stale
    }

    /// #17486: the verb handed no budget sweeps to completion — the periodic
    /// pass is exactly what it was — and handed a spent one it removes
    /// nothing, evaluates nothing past the first gate and says so, so a turn
    /// ends inside its window with an honest report instead of being cut off.
    #[test]
    fn a_spent_budget_stops_the_verb_before_its_first_removal() {
        let lookup = |_: &Path, _: &str, _: &str, _: &str| -> PrAtHead { PrAtHead::NoPr };
        let no_pr = |_: &Path, _: &str, _: u64, _: &str| -> PrAtHead { PrAtHead::NoPr };
        let volume = Volume::new();
        let tmp = tempfile::tempdir().unwrap();

        let stale = stale_scratch(&volume.root);
        let unbounded = reclaim(
            &volume.root,
            tmp.path(),
            &args(86_400, 3_600),
            &lookup,
            &no_pr,
            Utc::now(),
            &Budget::parse(None),
        )
        .unwrap();
        assert!(!unbounded.budget_exhausted, "the periodic pass is never budget-stopped");
        assert_eq!(unbounded.scratch_removed, 1);
        assert!(!stale.exists());

        let stale = stale_scratch(&volume.root);
        let outcome = reclaim(
            &volume.root,
            tmp.path(),
            &args(86_400, 3_600),
            &lookup,
            &no_pr,
            Utc::now(),
            &Budget::parse(Some("0")),
        )
        .unwrap();
        assert!(outcome.budget_exhausted, "{outcome:?}");
        assert_eq!(outcome.scratch_removed, 0);
        assert_eq!(outcome.scratch_scanned, 0, "not one candidate is evaluated");
        assert_eq!(outcome.worktrees_scanned, 0, "nothing past the scratch sweep runs");
        assert_eq!(outcome.trees_scanned + outcome.clones_scanned, 0);
        assert!(stale.is_file(), "a spent budget removes nothing");
        // The flag is part of the report an older host must still be able to
        // read a seat image's answer without.
        let wire = serde_json::to_value(&outcome).unwrap();
        assert_eq!(wire["budget_exhausted"], true);
        let legacy: SeatReclaimOutcome = serde_json::from_str(
            r#"{"worktrees_scanned":1,"worktrees_removed":0,"worktrees_failed":0,
                "preserved":[],"bytes":0,"scratch_removed":0,"scratch_scanned":0,
                "scratch_bytes":0}"#,
        )
        .unwrap();
        assert!(!legacy.budget_exhausted, "a report from an older image is never budget-stopped");
    }

    /// #17445 under #17486: a budget that runs out before a worktree's build
    /// trees are reached removes none of them, and the worktree reap hands
    /// back no surviving-path set, so no clone is evicted on a partial one.
    #[test]
    fn a_spent_budget_keeps_build_trees_and_yields_no_eviction_set() {
        let volume = Volume::new();
        let spent = Budget::parse(Some("0"));
        let now = Utc::now();
        let worktree = volume.root.join("cache/standalone");
        cargo_tree(&worktree.join("target"));
        age_tree(&worktree, now - chrono::Duration::hours(48));

        let mut outcome = SeatReclaimOutcome::default();
        reap_build_trees(&volume.root, &worktree, 86_400, now, &spent, &mut outcome);
        assert!(outcome.budget_exhausted);
        assert_eq!(outcome.build_trees_scanned, 0);
        assert!(worktree.join("target/debug/deps").is_dir());

        let other = Path::new("/elsewhere");
        let clone = VolumeClone {
            path: volume.root.join("repo"),
            repository: "example/repo".into(),
            identity_record: volume.root.join("identity.json"),
            is_primary: false,
            entries: repository::worktree_entries(&volume.root.join("repo")).unwrap(),
        };
        assert!(!clone.entries.is_empty(), "the fixture registers its own checkout");
        let inventory = VolumeInventory {
            clones: vec![clone],
            protected_paths: BTreeSet::from([other.to_path_buf()]),
        };
        let mut outcome = SeatReclaimOutcome::default();
        let surviving = reap_merged_worktrees(
            &volume.root,
            &inventory,
            &args(86_400, 3_600),
            &|_, _, _, _| PrAtHead::NoPr,
            &no_pr,
            now,
            &spent,
            &mut outcome,
        )
        .unwrap();
        assert!(surviving.is_none(), "an incomplete set is never handed to eviction");
        assert!(outcome.budget_exhausted);
    }

    /// A budget that runs out while a merged checkout is inspected starts no
    /// removal of it, and a spent one starts none either.
    #[test]
    fn a_budget_spent_during_inspection_starts_no_further_removal() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let worktree = volume.worktree("issue-50", true);
        let inventory = volume_inventory(&volume.root.canonicalize().unwrap(), "fixture").unwrap();
        let budget = Budget::parse(Some("3000"));
        let mut outcome = SeatReclaimOutcome::default();
        let surviving = reap_merged_worktrees(
            &volume.root.canonicalize().unwrap(),
            &inventory,
            &args(86_400, 3_600),
            &|_, _, _, _| {
                while !budget.exhausted() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                PrAtHead::Merged(merged_days_ago(30))
            },
            &no_pr,
            Utc::now(),
            &budget,
            &mut outcome,
        )
        .unwrap();
        assert!(worktree.is_dir(), "{outcome:?}");
        assert!(surviving.is_none(), "the inspected set is incomplete");
        assert!(outcome.budget_exhausted);
        assert_eq!((outcome.worktrees_scanned, outcome.worktrees_removed), (0, 0));

        // The first gate after the build scan stops too: no forge lookup.
        let spent = Budget::parse(Some("0"));
        let clone = inventory.clones.first().unwrap();
        let entry = &clone.entries[1];
        let checkout = RegisteredCheckout {
            id: "issue-50".into(),
            entry,
            canonical: entry.path.canonicalize().ok(),
        };
        let removed = inspect_entry(
            &CloneUnderInspection {
                root: &volume.root.canonicalize().unwrap(),
                path: &clone.path,
                repository: &clone.repository,
                checkout_ancestors: &BTreeSet::new(),
            },
            &checkout,
            &args(86_400, 3_600),
            &|_, _, _, _| panic!("a spent turn asks the forge nothing"),
            &no_pr,
            Utc::now(),
            &spent,
            &mut outcome,
        )
        .unwrap();
        assert!(!removed && worktree.is_dir());

        // Nor does an entry whose age walk outlasts the budget go.
        let stale = stale_scratch(&volume.root);
        let gone = remove_idle(&stale, ScratchKind::Step, 86_400, Utc::now(), &spent);
        assert!(gone.is_none() && stale.is_file());
    }

    /// #17486: the budget is milliseconds, and anything the verb cannot read
    /// as such bounds nothing — the periodic pass must never be stopped by a
    /// malformed value.
    #[test]
    fn a_budget_is_milliseconds_and_an_unreadable_one_bounds_nothing() {
        assert!(!Budget::parse(None).exhausted(), "no budget: the verb runs to completion");
        for unreadable in ["", "bogus", "-5", "1.5", "99999999999999999999"] {
            assert!(!Budget::parse(Some(unreadable)).exhausted(), "{unreadable:?}");
        }
        assert!(Budget::parse(Some("0")).exhausted(), "a zero budget is spent at once");
        assert!(Budget::parse(Some(" 0 ")).exhausted());
        assert!(!Budget::parse(Some("5000")).exhausted());
        let brief = Budget::parse(Some("5"));
        assert!(!brief.exhausted());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(brief.exhausted(), "the budget runs out");
    }

    /// #17486: a seat is due one turn per interval, a record it cannot make
    /// sense of keeps it from taking one, and the record is written without a
    /// staged file left behind.
    #[test]
    fn a_seat_is_due_one_turn_per_interval_and_never_on_a_record_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let now = Utc::now();
        let interval = std::time::Duration::from_secs(1_800);
        assert!(turn_due(path, now, interval), "no record: due");
        record_turn(path, now).unwrap();
        assert!(!turn_due(path, now, interval), "a turn just taken is not due again");
        assert!(!turn_due(path, now + Duration::seconds(1_799), interval));
        assert!(turn_due(path, now + Duration::seconds(1_800), interval), "due at the interval");
        assert!(turn_due(path, now + Duration::days(1), interval));
        assert!(
            !turn_due(path, now - Duration::days(1), interval),
            "a record from the future is never due"
        );
        assert!(
            !path.join(format!("{MAINTENANCE_RECORD}.tmp")).exists(),
            "the staged file never lingers"
        );
        std::fs::write(path.join(MAINTENANCE_RECORD), b"{not json").unwrap();
        assert!(!turn_due(path, now + Duration::days(30), interval), "an unreadable record");
        std::fs::write(path.join(MAINTENANCE_RECORD), br#"{"last_turn_at":"yesterday"}"#).unwrap();
        assert!(!turn_due(path, now + Duration::days(30), interval), "an undatable record");
        // A later turn replaces whatever was there.
        record_turn(path, now).unwrap();
        assert!(!turn_due(path, now, interval));
    }

    /// #17486: the window is off at zero, and never longer than one exec of
    /// the seat verb, so a turn can hold a job no longer than a periodic pass.
    #[test]
    fn a_window_is_off_at_zero_and_never_longer_than_the_verbs_exec_budget() {
        assert_eq!(maintenance_window(0), None);
        assert_eq!(maintenance_window(60), Some(std::time::Duration::from_secs(60)));
        assert_eq!(maintenance_window(10_000), Some(docker::EXEC_TIMEOUT));
    }

    /// #17486: a turn speaks the walk's outcome vocabulary, plus `abandoned`
    /// for a turn its window ended and `skip(recent)` for one its seat's
    /// interval deferred; `recent` is a benign skip for the walk alike.
    #[test]
    fn every_turn_speaks_the_walks_vocabulary_plus_its_own_two_tokens() {
        assert_eq!(MaintenanceTurn::Recent.token(), "skip(recent)");
        assert_eq!(MaintenanceTurn::Abandoned.token(), "abandoned");
        let ran = Box::new(SeatReclaimOutcome::default());
        assert_eq!(MaintenanceTurn::Ran(ran).token(), "reclaimed");
        let spent = SeatReclaimOutcome {
            budget_exhausted: true,
            ..SeatReclaimOutcome::default()
        };
        assert_eq!(MaintenanceTurn::Ran(Box::new(spent)).token(), "abandoned");
        let failed = MaintenanceTurn::Failed(SeatSkip::EndpointUnusable("refused".into()));
        assert_eq!(failed.token(), "skip(image)");
        assert!(!MaintenanceTurn::Recent.attempted());
        assert!(MaintenanceTurn::Abandoned.attempted());
        assert!(failed.attempted());

        assert_eq!(seat_outcome(&Err(SeatSkip::Recent)), "skip(recent)");
        assert_eq!(SeatSkip::Recent.token(), "recent");
        assert!(SeatSkip::Recent.is_benign());
        assert_eq!(SeatSkip::Recent.failure_token(), None);
    }
}
