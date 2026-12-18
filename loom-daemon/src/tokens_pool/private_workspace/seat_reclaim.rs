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
//!   real `<role>-<n>.<rand>` directories with a known role and an
//!   eight-character scratch suffix qualify. Scratch sweeps require
//!   the newest descendant to be idle and preserve any path overlapping
//!   a registered clone or one of its linked worktrees.
//! - **Reproducible build and test caches** (#17445): in every in-volume,
//!   unlocked worktree the pass enumerates, a content-verified cargo build
//!   tree ([`crate::generated_artifact::build_tree`]) whose newest
//!   file is past the scratch floor is removed while the worktree, its
//!   checkout and every user file stay; `pytest-of-<user>/` trees under
//!   `cache/`, `work/` and the container's `/tmp` go the same way, nested
//!   fixture `.git` directories included; and with `uv` and `cache/uv`
//!   present, `uv cache prune` runs once per pass. Each is its own removal
//!   `kind` (`build-tree`, `pytest`), so an operator can tell a 3 GiB
//!   `target/` from the scratch beside it.
//! - **Worktrees**: linked checkouts under `repo` and `work/<slug>` that are
//!   clean, fully published, and whose branch has a confirmed **merged** PR
//!   at that exact tip past the existing reaper grace
//!   (`autonomous.worktreeReaper.gracePeriodSecs`).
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
//!   clone is never removed. Each window resolves to `0` = off.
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
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::repository;
use crate::fs_util::git_metadata_absent;
use crate::generated_artifact::build_tree::{
    checkout_git_dir, discover_build_roots, prove_build_tree, tracks_files_under,
};
use crate::proc_exec::run_bounded;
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

/// One pass's outcome, reported to the host as the protocol `outcome`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatReclaimOutcome {
    /// Linked worktrees evaluated (the main checkout is never a candidate).
    pub worktrees_scanned: usize,
    pub worktrees_removed: usize,
    pub worktrees_failed: usize,
    /// The preserve wording of every worktree left in place.
    pub preserved: Vec<String>,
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
    /// Idle cargo build trees removed from those worktrees, which stay
    /// (#17445).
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
    /// Bytes `uv cache prune` freed (#17445); `0` without `uv`, without
    /// `cache/uv`, or when the prune found nothing.
    #[serde(default)]
    pub uv_cache_bytes: u64,
    /// One record per successful removal, worktrees, scratch, trees and
    /// clones alike (#14889, #16005, #16145). Absent from a counts-only seat
    /// image (serde default), which still yields the summaries and counts
    /// above.
    #[serde(default)]
    pub removed: Vec<RemovedItem>,
    /// An error reading the initial checkout inventory or inspecting a
    /// worktree or clone. The host also reports every completed removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_error: Option<String>,
}

/// The PR-state lookup the worktree half consults, injected so tests never
/// contact a forge: `(clone, repository, branch, tip) -> state`.
pub type PrLookup<'a> = dyn Fn(&Path, &str, &str, &str) -> PrAtHead + 'a;

/// The container's temp dir: with the volume's `cache/` and `work/`, the
/// third place pytest's `pytest-of-<user>/` scratch root ends up (#17445).
/// Scanned for that name alone, so the long-lived `tmux-<uid>` socket dir
/// beside it is never a candidate.
const TMP_ROOT: &str = "/tmp";

/// How long `uv cache prune` may run before its process group is ended
/// (#17445). Generous for a multi-GiB cache; the host bounds the whole verb
/// at 600s.
const UV_PRUNE_TIMEOUT: Duration = Duration::from_secs(180);

/// One in-volume pass. `root` is the seat volume root (`/workspace`).
pub(super) fn seat_reclaim(
    root: &Path,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<SeatReclaimOutcome> {
    reclaim(root, Path::new(TMP_ROOT), Path::new("uv"), args, pr_at_head, now)
}

/// [`seat_reclaim`] with the two environment edges the verb depends on
/// named: the temp dir pytest's scratch root may sit under, and the `uv`
/// binary the cache prune runs.
fn reclaim(
    root: &Path,
    tmp: &Path,
    uv: &Path,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<SeatReclaimOutcome> {
    if args.account.is_empty() {
        anyhow::bail!("seat reclaim requires the account identity");
    }
    anyhow::ensure!(real_dir(root), "seat volume root must be a real directory");
    let root = root.canonicalize()?;
    let mut outcome = SeatReclaimOutcome::default();
    // Scratch names can also be the names of clones or the ancestors of
    // linked worktrees. Snapshot all registrations before removing anything.
    let inventory = match CheckoutInventory::read(&root) {
        Ok(inventory) => inventory,
        Err(error) => {
            outcome.inspection_error = Some(error.to_string());
            return Ok(outcome);
        }
    };
    reclaim_scratch(&root, &inventory.paths, args.max_age_secs, now, &mut outcome);
    reap_pytest_trees(&root, tmp, &inventory.paths, args.max_age_secs, now, &mut outcome);
    reap_merged_worktrees(&root, &inventory.clones, args, pr_at_head, now, &mut outcome);
    evict_idle_trees(&root, &inventory.clones, args, now, &mut outcome);
    prune_uv_cache(&root, uv, &inventory.paths, &mut outcome);
    Ok(outcome)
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
    outcome: &mut SeatReclaimOutcome,
) {
    let work = root.join("work");
    let cache = root.join("cache");
    for dir in [root, &cache, &work] {
        if !real_dir(dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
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
            reclaim_idle_entry(root, &path, ScratchKind::Step, max_age_secs, now, outcome);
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
fn has_pytest_layout(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let mut has_run = false;
    for entry in entries {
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

fn reclaim_idle_entry(
    root: &Path,
    path: &Path,
    kind: ScratchKind,
    max_age_secs: i64,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) {
    let Some(bytes) = removal_bytes(path, |entry, meta| {
        let Ok(modified) = meta.modified() else {
            return false;
        };
        let age = (now - DateTime::<Utc>::from(modified)).num_seconds();
        crate::scratch_reclaim::is_reclaimable_age(age, max_age_secs)
            && (kind != ScratchKind::BuildTree || !meta.is_dir() || git_metadata_absent(entry))
    }) else {
        return;
    };
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = result {
        log::debug!("seat_reclaim: could not remove {}: {error}", path.display());
        return;
    }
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
fn pytest_roots(root: &Path, tmp: &Path, protected: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> =
        [root.join("cache"), root.join("work"), tmp.to_path_buf()]
            .into_iter()
            .filter(|dir| real_dir(dir))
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
            if visited > PYTEST_DISCOVERY_MAX_ENTRIES {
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
                    && has_pytest_layout(&path)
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
    outcome: &mut SeatReclaimOutcome,
) {
    for path in pytest_roots(root, tmp, protected) {
        outcome.pytest_scanned += 1;
        reclaim_idle_entry(root, &path, ScratchKind::Pytest, max_age_secs, now, outcome);
    }
}

/// Reap the idle cargo build trees inside one in-volume, unlocked worktree
/// (#17445). A worktree the pass preserves — detached, unmerged, open PR,
/// dirty — keeps its `target/` forever otherwise, and a multi-GiB one is
/// most of what filled a seat. A tree goes only when it is found by
/// content ([`discover_build_roots`]), proven to hold nothing but cargo's
/// layout ([`prove_build_tree`]: mixed content is user work), has no files
/// tracked in either the index or HEAD, and is idle by its newest file. A
/// worktree about to be removed whole is swept first too, so its record
/// never counts the same bytes. Returns whether an ambiguous tree also
/// requires keeping the enclosing worktree.
fn reap_build_trees(
    root: &Path,
    worktree: &Path,
    max_age_secs: i64,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> bool {
    let mut mixed_or_unverified = false;
    for build_root in discover_build_roots(worktree) {
        if build_root.symlink {
            continue;
        }
        outcome.build_trees_scanned += 1;
        let path = worktree.join(&build_root.rel);
        if prove_build_tree(&path).is_err()
            || tracks_files_under(worktree, &build_root.rel) != Some(false)
        {
            mixed_or_unverified = true;
            continue;
        }
        reclaim_idle_entry(root, &path, ScratchKind::BuildTree, max_age_secs, now, outcome);
    }
    mixed_or_unverified
}

/// Prune the seat's uv cache (#17445). Only when `cache/uv` is a real
/// directory and the binary runs: no `uv`, no cache, a rejected or a hung
/// prune is a quiet no-op, never an error. The freed bytes are the size
/// before minus the size after, since `uv` reports none.
fn prune_uv_cache(root: &Path, uv: &Path, protected: &[PathBuf], outcome: &mut SeatReclaimOutcome) {
    let parent = root.join("cache");
    let cache = parent.join("uv");
    if !real_dir(&parent) || !real_dir(&cache) || overlaps_checkout(&cache, protected) {
        return;
    }
    let Some(before) = removal_bytes(&cache, |_, _| true) else {
        return;
    };
    let mut command = Command::new(uv);
    command
        .args(["cache", "prune", "--offline", "--cache-dir"])
        .arg(&cache)
        .stdin(Stdio::null());
    let ran = match run_bounded(command, UV_PRUNE_TIMEOUT) {
        Ok(completion) => completion
            .output()
            .is_some_and(|output| output.status.success()),
        Err(error) => {
            log::debug!("seat_reclaim: uv cache not pruned: {error}");
            false
        }
    };
    if !ran {
        log::debug!("seat_reclaim: uv cache prune did not complete for {}", cache.display());
        return;
    }
    let after = removal_bytes(&cache, |_, _| true).unwrap_or(before);
    outcome.uv_cache_bytes = before.saturating_sub(after);
    outcome.bytes += outcome.uv_cache_bytes;
}

// ============================================================================
// Worktree reap (merged-only, clean-only, in-volume)
// ============================================================================

struct VolumeClone {
    path: PathBuf,
    repository: String,
    identity_record: PathBuf,
    is_primary: bool,
    worktrees: Vec<repository::WorktreeEntry>,
}

/// Git registrations at the start of the idle pass. Scratch selection uses
/// resolved paths for containment. Git operations retain the registered names.
#[derive(Default)]
struct CheckoutInventory {
    paths: Vec<PathBuf>,
    clones: Vec<VolumeClone>,
}

impl CheckoutInventory {
    fn read(root: &Path) -> anyhow::Result<Self> {
        let mut inventory = Self::default();
        inventory.register(root, root.join("repo"), root.join("identity.json"), true)?;
        let work = root.join("work");
        let identities = work.join(".identity");
        for dir in [&work, &identities] {
            match dir.symlink_metadata() {
                Ok(m) => {
                    anyhow::ensure!(m.is_dir(), "{} is not a real directory", relative(root, dir))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(inventory),
                Err(e) => return Err(e.into()),
            }
        }
        for entry in std::fs::read_dir(&identities)? {
            let record = entry?.path();
            if record.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let slug = record
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|slug| super::safe_segment(slug) && !slug.contains(".."))
                .ok_or_else(|| anyhow::anyhow!("invalid clone identity filename"))?;
            inventory.register(root, work.join(slug), record, false)?;
        }
        Ok(inventory)
    }

    fn register(
        &mut self,
        root: &Path,
        path: PathBuf,
        identity_record: PathBuf,
        is_primary: bool,
    ) -> anyhow::Result<()> {
        // An interrupted whole-clone removal can leave a record for a path
        // that no longer exists.
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(meta) => {
                anyhow::ensure!(meta.is_dir(), "invalid clone directory {}", relative(root, &path))
            }
        }
        anyhow::ensure!(
            identity_record
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file()),
            "missing or unreadable clone identity for {}",
            relative(root, &path)
        );
        let (repository, _) = repository::recorded_identity(&identity_record)?
            .ok_or_else(|| anyhow::anyhow!("clone identity disappeared during inspection"))?;
        anyhow::ensure!(
            real_dir(&path.join(".git")),
            "recorded clone {} is not a real checkout",
            relative(root, &path)
        );
        let worktrees = repository::worktree_entries(&path)?;
        anyhow::ensure!(
            worktrees.iter().any(|entry| entry.path == path),
            "Git did not list the recorded clone {}",
            relative(root, &path)
        );
        for entry in &worktrees {
            let resolved = match entry.path.canonicalize() {
                Ok(canonical) => {
                    if entry.path != path && canonical.starts_with(root) {
                        let registry = path.join(".git/worktrees");
                        anyhow::ensure!(
                            entry.path == canonical
                                && checkout_git_dir(&canonical)
                                    .as_deref()
                                    .and_then(Path::parent)
                                    == Some(registry.as_path()),
                            "worktree registration mismatch for {}",
                            relative(root, &canonical)
                        );
                    }
                    canonical
                }
                // Git can retain registrations for missing worktrees.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => entry.path.clone(),
                Err(e) => return Err(e.into()),
            };
            self.paths.push(resolved);
        }
        self.clones.push(VolumeClone {
            path,
            repository,
            identity_record,
            is_primary,
            worktrees,
        });
        Ok(())
    }
}

/// The merged-only reap. A Git error no longer aborts the verb past the
/// accumulated outcome (#14889): inspection stops at the first error exactly
/// as before — never guessing at unreadable state — but the error is
/// recorded in [`SeatReclaimOutcome::inspection_error`] so the host reports
/// both it and every removal already completed (scratch included, which the
/// old `?` propagated away).
fn reap_merged_worktrees(
    root: &Path,
    clones: &[VolumeClone],
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) {
    'pass: for recorded in clones {
        let clone = CloneUnderInspection {
            root,
            path: &recorded.path,
            repository: &recorded.repository,
        };
        for entry in &recorded.worktrees {
            if let Err(error) = inspect_entry(&clone, entry, args, pr_at_head, now, outcome) {
                outcome.inspection_error = Some(error.to_string());
                break 'pass;
            }
        }
    }
}

/// One enumerated clone under inspection: the volume root it belongs to
/// (for the containment gate and relative record paths), the clone's path
/// and its recorded repository.
struct CloneUnderInspection<'a> {
    root: &'a Path,
    path: &'a Path,
    repository: &'a str,
}

/// One worktree's gates and, when every gate passes, its removal. Preserve
/// decisions land in `outcome.preserved`; an `Err` is a Git inspection
/// failure, which stops the whole pass.
fn inspect_entry(
    clone: &CloneUnderInspection<'_>,
    entry: &repository::WorktreeEntry,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<()> {
    let (root, repo, path) = (clone.root, clone.path, &entry.path);
    outcome.worktrees_scanned += 1;
    let Some(canonical) = path.canonicalize().ok() else {
        outcome.preserved.push("worktree state unreadable".into());
        return Ok(());
    };
    if canonical == repo {
        // The main checkout is what the seat IS; never a candidate.
        outcome.worktrees_scanned -= 1;
        return Ok(());
    }
    if entry.locked {
        outcome.preserved.push("worktree locked (in use)".into());
        return Ok(());
    }
    if !canonical.starts_with(root) {
        outcome
            .preserved
            .push("worktree outside the private volume".into());
        return Ok(());
    }
    // In-volume and unlocked: whatever the gates below decide for the
    // checkout, its idle build output is reproducible scratch (#17445).
    if reap_build_trees(root, &canonical, args.max_age_secs, now, outcome) {
        // Git status omits ignored files. Removing a clean, merged checkout
        // whole must not bypass a failed content or ownership check.
        outcome
            .preserved
            .push("mixed or unverified Cargo build tree".into());
        return Ok(());
    }
    let Some(branch) = repository::current_branch(path)? else {
        outcome
            .preserved
            .push("detached HEAD (unnamed work)".into());
        return Ok(());
    };
    if repository::ahead_of_origin(path, "HEAD")? > 0 {
        outcome.preserved.push("unpushed commits on HEAD".into());
        return Ok(());
    }
    if !repository::worktree_status(path)?.is_empty() {
        outcome
            .preserved
            .push("uncommitted changes in worktree".into());
        return Ok(());
    }
    let tip = repository::git(path, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    match pr_at_head(repo, clone.repository, &branch, &tip) {
        PrAtHead::Open => outcome.preserved.push("PR still open".into()),
        PrAtHead::ClosedNoMerge => outcome
            .preserved
            .push("PR closed without merging (not merged)".into()),
        PrAtHead::NoPr => outcome
            .preserved
            .push("no merged PR for the branch at this tip".into()),
        PrAtHead::Unknown => outcome.preserved.push("PR status unknown".into()),
        PrAtHead::Merged(merged_at) => {
            let Ok(merged) = DateTime::parse_from_rfc3339(&merged_at) else {
                outcome
                    .preserved
                    .push("PR status unknown (unparseable merge time)".into());
                return Ok(());
            };
            let (past, _) = check_grace_period(merged.with_timezone(&Utc), args.grace_secs, now);
            if !past {
                outcome
                    .preserved
                    .push("merged PR grace period not passed".into());
                return Ok(());
            }
            let held = removal_bytes(&canonical, |_, _| true).unwrap_or(0);
            if repository::git(repo, &["worktree", "remove", &path.display().to_string()]).is_ok() {
                outcome.worktrees_removed += 1;
                outcome.bytes += held;
                outcome.removed.push(RemovedItem {
                    kind: "worktree".into(),
                    path: relative(root, &canonical),
                    branch: Some(branch),
                    tip: Some(tip),
                    bytes: Some(held),
                });
            } else {
                outcome.worktrees_failed += 1;
            }
        }
    }
    Ok(())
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
    args: &SeatReclaimArgs,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) {
    if outcome.inspection_error.is_some() {
        return;
    }
    let tree_window = args.clone_max_age_secs;
    let clone_window = args.clone_remove_after_secs;
    if tree_window <= 0 && clone_window <= 0 {
        return;
    }
    // Off means off: the residue of a whole-clone removal is only ever
    // touched while the removal itself is enabled.
    if clone_window > 0 {
        // A removal whose last step failed left `work/.removing-<slug>`
        // behind (#16145); finish it first, so what this pass frees is
        // reported with everything else.
        let swept = repository::sweep_abandoned_removals(&root.join("work"));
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
        if !canonical.join(".git").is_dir() {
            outcome.inspection_error =
                Some(format!("clone {} is missing .git directory", relative(root, &canonical)));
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
        let rel = relative(root, &canonical);
        // Tree-evicted by an earlier pass — the marker, not an empty
        // directory, is what says so, since a tool may have left an
        // untracked file or a `.loom/` directory behind since: a candidate
        // for whole removal once idle past the second window. With that
        // window off it falls through to the tree path, which only ever
        // evicts what the same gates let past.
        if clone_window > 0 && repository::is_tree_evicted(&canonical) {
            outcome.clones_scanned += 1;
            let candidate = CloneRemovalCandidate {
                root,
                canonical: &canonical,
                identity_record: &clone.identity_record,
                rel: &rel,
            };
            if let Err(error) = inspect_evicted_clone(&candidate, clone_window, now, outcome) {
                outcome.inspection_error = Some(error.to_string());
                break;
            }
            continue;
        }
        if entries.is_empty() {
            // An empty or unborn clone without the eviction marker was never
            // evicted and is not ours to remove.
            continue;
        }
        if tree_window <= 0 {
            continue;
        }
        outcome.trees_scanned += 1;
        let candidate = CloneTreeCandidate {
            root,
            canonical: &canonical,
            identity_record: &clone.identity_record,
            entries: &entries,
            rel: &rel,
        };
        if let Err(error) = inspect_clone_tree(&candidate, tree_window, now, outcome) {
            outcome.inspection_error = Some(error.to_string());
            break;
        }
    }
}

/// The cleanliness gates a clone must pass before the pass removes any part
/// of it, its working tree (#16005) or the whole clone (#16145): no linked
/// worktree, no dirty files, no unpublished branch, no stranded detached
/// commit and no stash — a stash lives only in `.git`, so it would be lost
/// with the clone. `Ok(Some(reason))` preserves the clone with that wording;
/// `Err` is a Git inspection failure, which stops the whole pass.
fn unclean_reason(root: &Path, canonical: &Path, rel: &str) -> anyhow::Result<Option<String>> {
    let worktrees = repository::worktree_entries(canonical)?;
    if worktrees
        .iter()
        .any(|w| w.path.canonicalize().ok().as_ref() != Some(&canonical.to_path_buf()))
    {
        return Ok(Some(format!("linked worktree in use ({rel})")));
    }
    let work = repository::inspect_recoverable_work(root, canonical)?;
    if !work.dirty_worktrees.is_empty() {
        return Ok(Some(format!("uncommitted changes in clone ({rel})")));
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
    Ok(None)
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

struct CloneTreeCandidate<'a> {
    root: &'a Path,
    canonical: &'a Path,
    identity_record: &'a Path,
    entries: &'a [PathBuf],
    rel: &'a str,
}

fn inspect_clone_tree(
    candidate: &CloneTreeCandidate<'_>,
    clone_max_age_secs: i64,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<()> {
    let CloneTreeCandidate {
        root,
        canonical,
        identity_record,
        entries,
        rel,
    } = *candidate;
    if let Some(reason) = unclean_reason(root, canonical, rel)? {
        outcome.trees_preserved.push(reason);
        return Ok(());
    }
    if let Some(reason) = recently_used_reason(identity_record, rel, clone_max_age_secs, now) {
        outcome.trees_preserved.push(reason);
        return Ok(());
    }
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
    Ok(())
}

/// One tree-evicted additional clone under inspection for whole removal
/// (#16145): the volume root for the cleanliness gates, the clone's canonical
/// path, its identity record and its volume-relative path.
struct CloneRemovalCandidate<'a> {
    root: &'a Path,
    canonical: &'a Path,
    identity_record: &'a Path,
    rel: &'a str,
}

/// A tree-evicted clone's gates and, when every gate passes, its whole
/// removal (#16145). The same cleanliness gates as the working-tree eviction
/// — a stash included, since it lives only in the `.git` this removes — then
/// the second, longer idle window on the same identity-record timestamp.
/// Preserve decisions land in `outcome.clones_preserved`; an `Err` is a Git
/// inspection failure, which stops the whole pass.
fn inspect_evicted_clone(
    candidate: &CloneRemovalCandidate<'_>,
    clone_remove_after_secs: i64,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<()> {
    let CloneRemovalCandidate {
        root,
        canonical,
        identity_record,
        rel,
    } = *candidate;
    if let Some(reason) = unclean_reason(root, canonical, rel)? {
        outcome.clones_preserved.push(reason);
        return Ok(());
    }
    if let Some(reason) = recently_used_reason(identity_record, rel, clone_remove_after_secs, now) {
        outcome.clones_preserved.push(reason);
        return Ok(());
    }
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
    Ok(())
}

/// The production lookup the verb binds: resolves the GitHub host/slug of
/// the clone's own repository URL, then asks
/// [`crate::worktree_ops::clean_owner::pr_at_head`] with the clone as the
/// probe's working directory. A repository on any other forge answers
/// [`PrAtHead::Unknown`] — preserved, never removed on a guess.
pub(super) fn github_pr_at_head(
    repo: &Path,
    repository: &str,
    branch: &str,
    tip: &str,
) -> PrAtHead {
    let host = std::env::var("GH_HOST").unwrap_or_else(|_| "github.com".into());
    let Some(slug) = super::forge_auth::github_slug(repository, &host) else {
        return PrAtHead::Unknown;
    };
    crate::worktree_ops::clean_owner::pr_at_head(repo, &host, &slug, branch, tip)
}

// ============================================================================
// The host-side pass (leased, idle-only, no preparation)
// ============================================================================

/// Why a seat contributed no outcome to a walk. The first three are the pass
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
    /// The in-container `private-workspace seat-reclaim` verb could not be
    /// driven to a usable report: the session image predates the verb,
    /// answers in another protocol, or the exec failed. Carries the
    /// endpoint's own reason, naming the image the container runs and —
    /// after a rejected exec — the daemon the probe read inside it (#17166).
    EndpointUnusable(String),
    /// Any other failure on the way to the verb — containment validation,
    /// lease recovery, a state-dir or container-identity error.
    Other(String),
}

impl SeatSkip {
    /// Whether this skip is the pass working as designed, with nothing for
    /// an operator to fix.
    #[must_use]
    pub fn is_benign(&self) -> bool {
        matches!(self, Self::Busy | Self::Stopped | Self::NotIdle)
    }

    /// The class the completion line prints for a skipped seat.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Stopped => "stopped",
            Self::NotIdle => "not-idle",
            Self::EndpointUnusable(_) => "image",
            Self::Other(_) => "error",
        }
    }
}

impl std::fmt::Display for SeatSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "seat busy; a job holds the account lease (retry next pass)",
            Self::Stopped => "session is stopped; nothing to reclaim this pass",
            Self::NotIdle => "seat is not running and idle; retry next pass",
            Self::EndpointUnusable(reason) | Self::Other(reason) => reason,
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
/// completion line already prints. Never the skip's free-text reason. Pure.
#[must_use]
pub fn seat_outcome(result: &Result<SeatReclaimOutcome, SeatSkip>) -> &'static str {
    match result {
        Ok(_) => "reclaimed",
        Err(SeatSkip::Busy) => "skip(busy)",
        Err(SeatSkip::Stopped) => "skip(stopped)",
        Err(SeatSkip::NotIdle) => "skip(not-idle)",
        Err(SeatSkip::EndpointUnusable(_)) => "skip(image)",
        Err(SeatSkip::Other(_)) => "error",
    }
}

impl SeatWalkResult {
    /// The attempt as its `loom.seat_reclaim` span carries it (#17217). A
    /// skipped seat freed nothing, so its bytes and counts are zeros rather
    /// than absent attributes. `walk_unreachable` is the walk's
    /// [`SeatReclaimReport::walk_unreachable`], which decides the severity.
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
            image: self.image.as_deref(),
            bytes,
            scratch_removed,
            worktrees_removed,
            trees_removed,
            clones_removed,
            elapsed: self.elapsed,
            walk_unreachable,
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
/// before), one `reaper.removal` span and one info line per removed item,
/// and a warning when a Git error stopped the worktree half mid-pass — the
/// removals recorded before it stand and are each reported once. A whole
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
    let cache_bytes = outcome.build_tree_bytes + outcome.pytest_bytes + outcome.uv_cache_bytes;
    let worktree_bytes = outcome
        .bytes
        .saturating_sub(outcome.scratch_bytes)
        .saturating_sub(outcome.tree_bytes)
        .saturating_sub(outcome.clone_bytes)
        .saturating_sub(cache_bytes);
    let preserved: Vec<&str> = outcome.preserved.iter().map(String::as_str).collect();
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
    if let Some(error) = &outcome.inspection_error {
        log::warn!(
            "private_workspace seat_reclaim: seat {account} stopped at a Git inspection error \
             after {} completed removal(s); the removals above stand: {error}",
            outcome.removed.len()
        );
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
             scratch entries, {} tree(s), {} clone(s), {} build tree(s), {} pytest tree(s); \
             uv cache prune freed {} ({} on volume, {} on tmpfs) — preserved worktrees={preserved:?} \
             trees={trees_preserved:?} clones={clones_preserved:?}",
            outcome.worktrees_removed,
            outcome.scratch_removed,
            outcome.trees_removed,
            outcome.clones_removed,
            outcome.build_trees_removed,
            outcome.pytest_removed,
            crate::fs_util::human_size(outcome.uv_cache_bytes),
            crate::fs_util::human_size(outcome.bytes),
            crate::fs_util::human_size(outcome.tmp_pytest_bytes),
        );
    } else {
        log::debug!(
            "private_workspace seat_reclaim: seat {account} (took {:?}s) nothing to reclaim — \
             preserved worktrees={preserved:?} trees={trees_preserved:?} clones={clones_preserved:?}",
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
    let config = crate::scratch_reclaim::read_scratch_reclaim_config(workspace);
    let max_age_secs =
        i64::try_from(crate::scratch_reclaim::resolve_max_age_hours(&config).saturating_mul(3600))
            .unwrap_or(i64::MAX);
    let clone_max_age_secs = i64::try_from(
        crate::scratch_reclaim::resolve_clone_max_age_hours(&config).saturating_mul(3600),
    )
    .unwrap_or(i64::MAX);
    let clone_remove_after_secs = i64::try_from(
        crate::scratch_reclaim::resolve_clone_remove_after_hours(&config).saturating_mul(3600),
    )
    .unwrap_or(i64::MAX);
    let grace_secs = crate::worktree_reaper::resolve_grace_period(
        &crate::worktree_reaper::read_worktree_reaper_config(workspace),
    );
    let seats = super::lifecycle::seat_reclaim(
        workspace,
        max_age_secs,
        clone_max_age_secs,
        clone_remove_after_secs,
        grace_secs,
    );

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated_artifact::build_tree::tests::{
        cargo_tree, mixed_tree, write as build_file, SIG,
    };
    use crate::test_git_helpers::{configure, run as raw_git};
    use crate::worktree_ops::clean_owner::pr_at_head_in_rows;
    use chrono::Duration;
    use std::os::unix::fs::PermissionsExt;

    /// [`seat_reclaim`] as the tests drive it: an empty temp dir where the
    /// verb scans the container's `/tmp`, and no `uv` — the real binary on a
    /// test host would otherwise prune a real cache.
    fn pass(
        root: &Path,
        args: &SeatReclaimArgs,
        pr_at_head: &PrLookup<'_>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<SeatReclaimOutcome> {
        let tmp = tempfile::tempdir().unwrap();
        reclaim(root, tmp.path(), Path::new("__no_uv__"), args, pr_at_head, now)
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

    /// An executable shell script `dir/<name>` whose body is `body`.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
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

    /// #17445: a worktree the pass preserves — here a detached `pr-<N>`
    /// checkout — keeps its checkout and every user file while its idle,
    /// content-verified `target/` goes, recorded under its own kind.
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

        assert!(!pr.join("target").exists(), "the idle target is reaped");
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

    /// A build tree goes only on proof: a bare or fake `CACHEDIR.TAG` is
    /// not a build tree, one holding a hand-written file is mixed content,
    /// one git tracks is not ours to delete, a fresh one is in use, and a
    /// symlink to one is never followed.
    #[test]
    fn build_trees_are_reaped_only_when_proven_untracked_and_idle() {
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
        raw_git(&docs, &["init", "-q", "-b", "main"]);
        raw_git(&docs, &["add", "index.html"]);
        let fresh = pr.join("target-fresh");
        cargo_tree(&fresh);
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
        assert_eq!(std::fs::read(field_notes).unwrap(), b"unpublished notes");
        assert_eq!(outcome.build_trees_scanned, 5, "the fake target has no valid marker");
        assert_eq!(outcome.build_trees_removed, 0);
        assert!(outcome.removed.is_empty(), "{:?}", outcome.removed);
        assert_eq!(outcome.bytes, 0);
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
        raw_git(&vendor, &["add", "target/doc/x/index.html"]);
        raw_git(&vendor, &["commit", "-m", "track documentation fixture"]);
        let html = target.join("doc/x/index.html");
        std::fs::write(&html, "unpublished edit").unwrap();
        let now = Utc::now();
        age_tree(&target, now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(outcome.build_trees_removed, 0);
        assert_eq!(std::fs::read_to_string(html).unwrap(), "unpublished edit");
    }

    #[test]
    fn build_reclaim_requires_the_linked_worktree_index() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = detached_pr(&volume, "pr-10");
        let target = pr.join("target");
        cargo_tree(&target);
        raw_git(&pr, &["add", "target/doc/x/index.html"]);
        raw_git(&pr, &["commit", "-m", "track documentation fixture"]);
        let html = target.join("doc/x/index.html");
        std::fs::write(&html, "unpublished edit").unwrap();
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
        assert_eq!(std::fs::read_to_string(html).unwrap(), "unpublished edit");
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
        raw_git(&pr, &["add", "target/doc/x/index.html"]);
        raw_git(&pr, &["commit", "-m", "track documentation fixture"]);
        raw_git(&pr, &["rm", "--cached", "target/doc/x/index.html"]);
        let html = target.join("doc/x/index.html");
        std::fs::write(&html, "unpublished edit").unwrap();
        let now = Utc::now();
        age_tree(&target, now - Duration::hours(48));

        let outcome =
            pass(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(std::fs::read_to_string(html).unwrap(), "unpublished edit");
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
        assert_eq!(outcome.build_trees_removed, 0);
        for path in [&reference, &foreign_triple] {
            assert_eq!(
                std::fs::read(path.join("doc/field-notes.md")).unwrap(),
                b"unpublished notes"
            );
        }
    }

    #[test]
    fn mixed_cargo_output_preserves_unpublished_files_in_each_namespace() {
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
            "debug/build/x-1/out/handwritten.rs",
            "debug/deps/field-notes.md",
            "debug/incremental/field-notes.md",
            "debug/.fingerprint/x-1/field-notes.md",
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
    fn ignored_mixed_output_also_protects_a_merged_checkout() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let pr = volume.worktree("issue-44", false);
        build_file(&pr.join(".gitignore"), b"/target/\n");
        raw_git(&pr, &["add", ".gitignore"]);
        raw_git(&pr, &["commit", "-m", "ignore build output"]);
        raw_git(&pr, &["push", volume.remote.to_str().unwrap(), "HEAD"]);
        raw_git(&pr, &["fetch", "origin"]);
        let target = pr.join("target");
        cargo_tree(&target);
        let notes = target.join("doc/notes.md");
        build_file(&notes, b"unpublished");
        assert!(raw_git(&pr, &["status", "--porcelain"]).is_empty());
        let outcome = pass(
            &volume.root,
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(std::fs::read(notes).unwrap(), b"unpublished");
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
    /// recorded; an idle one is reaped and recorded first, and the
    /// checkout's own record then measures what is left. An untracked
    /// `target/` is no longer what keeps a merged, otherwise clean
    /// checkout pinned once it is idle.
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

        // Idle, and untracked: reaped first, which leaves the checkout
        // clean, so the merged reap takes it in the same pass.
        let untracked = volume.worktree("issue-41", true);
        cargo_tree(&untracked.join("target"));
        age_tree(&untracked.join("target"), now - Duration::hours(48));
        let outcome = pass(
            &volume.root,
            &args(24 * 3600, 3600),
            &|_: &Path, _: &str, branch: &str, _: &str| merged(branch),
            now,
        )
        .unwrap();
        assert!(!untracked.exists());
        let kinds: Vec<&str> = outcome
            .removed
            .iter()
            .map(|item| item.kind.as_str())
            .collect();
        assert_eq!(kinds, ["build-tree", "worktree"], "{:?}", outcome.removed);
        assert_eq!(outcome.build_trees_removed, 1);
        assert_eq!(outcome.worktrees_removed, 1);
        assert_eq!(outcome.removed[0].bytes, Some(outcome.build_tree_bytes));
        assert_eq!(outcome.bytes, outcome.build_tree_bytes + outcome.removed[1].bytes.unwrap());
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
        let unrecorded = work.join("builder-7.P9aBC923");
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
        for dir in [&idle, &legacy, &active, &unrecorded, &bare] {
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
            Path::new("__no_uv__"),
            &args(24 * 3600, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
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
            Path::new("__no_uv__"),
            &args(86_400, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            now,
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
            for item in [
                "judge-9.AbC1x2y3/note",
                "pytest-of-loom/pytest-0/note",
                "uv/wheels-v1/note",
            ] {
                build_file(&outside.path().join(item), b"keep");
            }
            let now = Utc::now();
            age_tree(outside.path(), now - Duration::days(2));
            let called = volume._temp.path().join("uv-called");
            let uv = script(volume._temp.path(), "uv", &format!("touch '{}'", called.display()));
            let outcome = reclaim(
                &volume.root,
                &tmp,
                &uv,
                &args(86_400, 3600),
                &|_, _, _, _| PrAtHead::NoPr,
                now,
            )
            .unwrap();
            assert!(outcome.removed.is_empty(), "{name}: {outcome:?}");
            assert!(!called.exists(), "{name}: uv ran");
            for item in [
                "judge-9.AbC1x2y3/note",
                "pytest-of-loom/pytest-0/note",
                "uv/wheels-v1/note",
            ] {
                assert!(outside.path().join(item).is_file(), "{name}/{item}");
            }
        }
    }

    /// #17445: the uv cache is pruned only when both `cache/uv` and the
    /// binary exist. A missing binary, a cache that is not there or a prune
    /// that fails are quiet no-ops; one that frees bytes has them counted
    /// and is driven at the seat's own cache, offline.
    #[test]
    fn the_uv_cache_is_pruned_only_with_the_cache_and_the_binary_present() {
        let volume = Volume::new();
        let scratch = volume._temp.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let cache = volume.root.join("cache/uv");
        let args = args(24 * 3600, 3600);
        let lookup = |_: &Path, _: &str, _: &str, _: &str| PrAtHead::NoPr;
        let now = Utc::now();
        let run = |uv: &Path| reclaim(&volume.root, &scratch, uv, &args, &lookup, now).unwrap();

        let none = run(Path::new("uv"));
        assert_eq!(none.uv_cache_bytes, 0, "no cache: nothing to prune");

        std::fs::create_dir_all(cache.join("wheels-v1")).unwrap();
        std::fs::write(cache.join("wheels-v1/pkg.whl"), [0u8; 4096]).unwrap();
        std::fs::hard_link(cache.join("wheels-v1/pkg.whl"), cache.join("wheels-v1/alias")).unwrap();
        build_file(&cache.join("wheels-v1/shared"), b"linked outside the cache");
        let installed = volume.root.join("installed-file");
        std::fs::hard_link(cache.join("wheels-v1/shared"), &installed).unwrap();
        let absent = run(Path::new("__no_such_uv__"));
        assert_eq!(absent.uv_cache_bytes, 0, "no uv: nothing to prune");
        assert_eq!(absent.bytes, 0);
        assert!(cache.join("wheels-v1/pkg.whl").is_file());

        let failing = run(&script(&scratch, "failing-uv", "exit 3\n"));
        assert_eq!(failing.uv_cache_bytes, 0, "a failed prune frees nothing");
        assert!(cache.join("wheels-v1/pkg.whl").is_file());

        let argv = scratch.join("argv");
        let pruning = script(
            &scratch,
            "pruning-uv",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nrm -rf \"{}/wheels-v1\"\n",
                argv.display(),
                cache.canonicalize().unwrap().display()
            ),
        );
        let outcome = run(&pruning);
        assert_eq!(std::fs::read(installed).unwrap(), b"linked outside the cache");
        assert_eq!(outcome.uv_cache_bytes, 4096);
        assert_eq!(outcome.bytes, 4096);
        assert!(!cache.join("wheels-v1/pkg.whl").exists());
        assert!(cache.is_dir(), "the cache itself stays");
        assert!(outcome.removed.is_empty(), "a prune is not a removal record");
        assert_eq!(
            std::fs::read_to_string(&argv).unwrap(),
            format!(
                "cache\nprune\n--offline\n--cache-dir\n{}\n",
                cache.canonicalize().unwrap().display()
            )
        );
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
            uv_cache_bytes: 25,
            bytes: 375,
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
        assert_eq!(passes, [("reap", "0", "0", "0"), ("reclaim", "6", "5", "375")]);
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
        reclaim_scratch(volume.path(), &[], 86_400, Utc::now() + Duration::days(2), &mut outcome);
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
            inspection_error: None,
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
        assert_eq!(SeatSkip::Other("x".into()).token(), "error");
        assert!(SeatSkip::Busy.is_benign());
        assert!(!SeatSkip::Other("x".into()).is_benign());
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
            skipped("agent-9", 300, SeatSkip::Other("container id unavailable".into())),
            skipped("agent-8", 300, SeatSkip::Other("Docker unavailable: no such file".into())),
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
            (SeatSkip::Other("Docker unavailable: no such file".into()), "error"),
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
            if !matches!(skip, SeatSkip::Other(_)) {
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
            SeatSkip::Other("container id unavailable".into()),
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
}
