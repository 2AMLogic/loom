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
//!   a killed worker left behind, past the same floor.
//! - **Worktrees**: linked checkouts under `repo` and `work/<slug>` that are
//!   clean, fully published, and whose branch has a confirmed **merged** PR
//!   at that exact tip past the existing reaper grace
//!   (`autonomous.worktreeReaper.gracePeriodSecs`).
//! - **Clone working trees** (#16005): additional clones (`work/<slug>`)
//!   carrying no linked worktree, no dirty files, no unpublished branch,
//!   stranded detached commit, stash or in-progress Git operation, and unused past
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
//! # A maintenance turn for a seat that is never idle (#17486)
//!
//! A seat that is re-admitted job after job never qualifies for the pass
//! above: the lease is held, so every walk skips it `busy` and its volume
//! only grows (#17485). Per the operator ruling of 2026-12-18 the cure is
//! **opt-in and bounded** ([`maintenance_turn`]): with
//! `autonomous.worktreeReaper.scratchReclaim.maintenanceWindowSecs` set, a
//! job admission that has just taken the seat's lease and proven it running
//! and idle — the moment between two jobs, when nothing can be preempted —
//! takes one turn of the same leased, idle-only verb, then admits the job.
//! One deadline covers the maintenance lookup, exec, retry and idle proof,
//! including across candidate seats. A watchdog inside the container kills
//! and reaps the reclaim process tree before the host deadline; the turn is
//! `abandoned` and the job may start after a fresh idle proof. A seat takes at most one
//! turn per `scratchReclaim.minIntervalSecs`, whichever path maintained it,
//! so back-to-back jobs are not each delayed; the pass above counts as a
//! turn when it reaches the seat. Stopped seats stay out of reach: the
//! ruling kept their maintenance operator-triggered, and neither path here
//! starts a container or touches the volume of one that is down.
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
//! never reclaimable ([`crate::scratch_reclaim::is_reclaimable_age`]). The
//! admission-time turn (#17486) runs under the same two proofs — the
//! admission's own lease and idle check. Every uncertain exec result
//! requires a new proof before a retry or job preparation, since a lost
//! connection can leave a verb running inside the container.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::repository;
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
    /// Expiry on the container's boot clock, measured via `/proc/uptime`.
    #[arg(long, requires = "admission_target")]
    pub deadline_boot_ms: Option<u64>,
    /// Linux boot that owns the expiry. A request for another boot is expired.
    #[arg(long, requires = "deadline_boot_ms")]
    pub deadline_boot_id: Option<uuid::Uuid>,
    /// Relative path of the queued job's clone, kept materialized throughout
    /// its admission. The watchdog passes it on to the actual reclaim verb.
    #[arg(long)]
    pub admission_target: Option<PathBuf>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct MaintenanceClock {
    pub boot_id: String,
    pub boot_ms: u64,
}

/// Linux `/proc/uptime` starts with seconds and two decimal places.
pub(super) fn boot_millis(uptime: &str) -> Option<u64> {
    let (seconds, centis) = uptime.split_whitespace().next()?.split_once('.')?;
    if centis.len() != 2 {
        return None;
    }
    let centis: u64 = centis.parse().ok()?;
    seconds
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(centis * 10)
}

/// One item the pass removed (#14889): what the host logs per item and
/// exports as one `reaper.removal` span. `path` is relative to the seat
/// volume (`cache/judge-42`, `repo/.loom/worktrees/issue-7`, `work/<slug>`),
/// so an operator can tell a cached scratch entry from a top-level one without
/// ever seeing a host path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedItem {
    /// `worktree`, `scratch`, `tree`, or `clone`.
    pub kind: String,
    /// The item's path relative to the seat volume.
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
    /// Bytes freed by worktree removals, scratch removals, and clone
    /// working-tree evictions.
    pub bytes: u64,
    /// Step-scratch entries removed (cache and top-level).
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
    /// One record per successful removal, worktrees, scratch, trees and
    /// clones alike (#14889, #16005, #16145). Absent from a counts-only seat
    /// image (serde default), which still yields the summaries and counts
    /// above.
    #[serde(default)]
    pub removed: Vec<RemovedItem>,
    /// A Git error that stopped the worktree half's inspection (#14889).
    /// Inspection stops there exactly as before, but the removals already
    /// recorded are complete and stand: the host reports both the failure
    /// and every earlier removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_error: Option<String>,
}

/// The PR-state lookup the worktree half consults, injected so tests never
/// contact a forge: `(clone, repository, branch, tip) -> state`.
pub type PrLookup<'a> = dyn Fn(&Path, &str, &str, &str) -> PrAtHead + 'a;

/// One in-volume pass. `root` is the seat volume root (`/workspace`).
pub(super) fn seat_reclaim(
    root: &Path,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<SeatReclaimOutcome> {
    if args.account.is_empty() {
        anyhow::bail!("seat reclaim requires the account identity");
    }
    if let Some(target) = &args.admission_target {
        let additional = target.strip_prefix("work").ok().and_then(Path::to_str);
        anyhow::ensure!(
            target == Path::new("repo")
                || additional.is_some_and(|slug| super::safe_segment(slug) && !slug.contains("..")),
            "invalid admission target"
        );
    }
    let root = root.canonicalize()?;
    let mut outcome = SeatReclaimOutcome::default();
    reclaim_scratch(&root, args.max_age_secs, now, &mut outcome);
    if let Err(error) = repository::sweep_worktree_removals(&root) {
        outcome.inspection_error = Some(error.to_string());
        return Ok(outcome);
    }
    reap_merged_worktrees(&root, args, pr_at_head, now, &mut outcome);
    evict_idle_trees(&root, args, now, &mut outcome);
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
    let Some((role, rest)) = name.split_once('-') else {
        return false;
    };
    if role.is_empty() || !role.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    let remainder = &rest[digits..];
    remainder.is_empty() || remainder.starts_with('.') || remainder.starts_with('-')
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

fn reclaim_scratch(
    root: &Path,
    max_age_secs: i64,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) {
    // A checkout rooted at a scratch inventory directory owns its contents.
    if !matches!(metadata_if_present(&root.join(".git")), Ok(None)) {
        return;
    }
    let max_age_secs = max_age_secs.max(0);
    let mut candidates: Vec<PathBuf> = Vec::new();
    let cache = root.join("cache");
    if cache.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        && matches!(metadata_if_present(&cache.join(".git")), Ok(None))
    {
        if let Ok(entries) = std::fs::read_dir(&cache) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_step_scratch_name(&name) {
                    candidates.push(entry.path());
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_step_scratch_name(&name) || is_tmp_step_name(&name) {
                candidates.push(entry.path());
            }
        }
    }
    let mut worktrees = VolumeWorktrees::new(root);
    for path in candidates {
        outcome.scratch_scanned += 1;
        let Ok(metadata) = path.symlink_metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let modified: DateTime<Utc> = modified.into();
        let age_secs = (now - modified).num_seconds();
        if !crate::scratch_reclaim::is_reclaimable_age(age_secs, max_age_secs) {
            continue;
        }
        let directory = metadata.is_dir();
        if directory {
            match worktrees.preserve_reason(&path, RemovalRoot::Scratch) {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(error) => {
                    outcome
                        .inspection_error
                        .get_or_insert_with(|| error.to_string());
                    continue;
                }
            }
        }
        let bytes = if directory {
            crate::fs_util::dir_size_bytes(&path).unwrap_or(0)
        } else {
            metadata.len()
        };
        let removed = if directory {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if removed.is_ok() {
            outcome.scratch_removed += 1;
            outcome.scratch_bytes += bytes;
            outcome.bytes += bytes;
            outcome.removed.push(RemovedItem {
                kind: "scratch".into(),
                path: relative(root, &path),
                branch: None,
                tip: None,
                bytes: Some(bytes),
            });
        } else {
            log::debug!("seat_reclaim: could not remove {}: {:?}", path.display(), removed);
        }
    }
}

// ============================================================================
// Worktree reap (merged-only, clean-only, in-volume)
// ============================================================================

struct VolumeClone {
    path: PathBuf,
    repository: String,
    identity_record: PathBuf,
    is_primary: bool,
}

/// Missing entries are normal on a partially prepared volume. Any other
/// metadata failure leaves the inventory unproven.
fn metadata_if_present(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

/// Clone paths in the volume's primary and additional-clone layout, with
/// their expected identity record paths. Excludes transient clone staging.
/// A partial directory listing must never stand in for the full inventory.
fn volume_clone_paths(root: &Path) -> anyhow::Result<Vec<(PathBuf, PathBuf, bool)>> {
    let mut clones = Vec::new();
    let primary = root.join("repo");
    if let Some(metadata) = metadata_if_present(&primary)? {
        anyhow::ensure!(metadata.is_dir(), "invalid primary clone directory");
        clones.push((primary, root.join("identity.json"), true));
    }
    let work = root.join("work");
    let identities = work.join(".identity");
    if let Some(metadata) = metadata_if_present(&work)? {
        anyhow::ensure!(metadata.is_dir(), "invalid additional clone directory");
        for entry in std::fs::read_dir(&work).context("list additional clones")? {
            let entry = entry.context("read additional clone entry")?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !super::safe_segment(name) || name.contains("..") {
                continue;
            }
            let kind = entry
                .file_type()
                .context("inspect additional clone entry")?;
            anyhow::ensure!(!kind.is_symlink(), "additional clone path is a symlink");
            if kind.is_dir() {
                clones.push((entry.path(), identities.join(format!("{name}.json")), false));
            }
        }
    }
    Ok(clones)
}

/// Worktree reaping and clone eviction require a recorded repository
/// identity. Scratch protection can also use Git state from a clone whose
/// identity record is missing or unreadable.
fn volume_clones(root: &Path) -> anyhow::Result<Vec<VolumeClone>> {
    Ok(volume_clone_paths(root)?
        .into_iter()
        .filter_map(|(path, identity_record, is_primary)| {
            let (repository, _) = repository::recorded_identity(&identity_record).ok()??;
            Some(VolumeClone {
                path,
                repository,
                identity_record,
                is_primary,
            })
        })
        .collect())
}

fn resolve_missing(path: &Path) -> anyhow::Result<PathBuf> {
    let mut tail = Vec::new();
    let mut ancestor = path;
    loop {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                resolved.extend(tail.iter().rev());
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (ancestor.parent(), ancestor.file_name()) else {
                    return Ok(path.to_path_buf());
                };
                tail.push(name);
                ancestor = parent;
            }
            Err(error) => return Err(error).context("resolve registered worktree path"),
        }
    }
}

struct RegisteredWorktree {
    path: PathBuf,
    resolved: PathBuf,
}

impl RegisteredWorktree {
    fn spellings(&self) -> [&Path; 2] {
        [&self.path, &self.resolved]
    }
}

fn registered_worktree_paths(root: &Path) -> anyhow::Result<Vec<RegisteredWorktree>> {
    let mut paths = Vec::new();
    for (clone, identity, _) in volume_clone_paths(root)? {
        if metadata_if_present(&clone.join(".git"))?.is_none()
            && metadata_if_present(&identity)?.is_none()
        {
            continue;
        }
        for entry in repository::worktree_entries(&clone)? {
            let canonical = match entry.path.canonicalize() {
                Ok(canonical) => canonical,
                // A checkout that is definitively gone (a prunable
                // registration) must not block unrelated cleanup, but the
                // candidate overlap check still needs its resolved spelling:
                // canonicalize the deepest existing ancestor and re-append
                // the missing tail. Any other error stays conservative.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    resolve_missing(&entry.path)?
                }
                Err(error) => {
                    return Err(error).context("resolve registered worktree path");
                }
            };
            paths.push(RegisteredWorktree {
                path: entry.path,
                resolved: canonical,
            });
        }
    }
    Ok(paths)
}

pub(super) enum RemovalRoot<'a> {
    Scratch,
    Clone,
    /// Removing a linked checkout also removes its per-worktree Git directory.
    LinkedWorktree(&'a Path),
}

/// Git status in one checkout cannot see another clone's registrations in
/// ignored directories. Read the whole leased volume on the first removal
/// candidate. Under the lease, cleanup can only remove registrations.
pub(super) struct VolumeWorktrees<'a> {
    root: &'a Path,
    paths: Option<anyhow::Result<Vec<RegisteredWorktree>>>,
}

impl<'a> VolumeWorktrees<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self { root, paths: None }
    }

    /// Keep missing or aliased registrations as well as checkouts physically
    /// present under the candidate. A submodule or a repository outside the
    /// seat inventory has its own registrations. Only a known checkout's own
    /// Git marker is expected in a removal.
    pub(super) fn preserve_reason(
        &mut self,
        directory: &Path,
        kind: RemovalRoot<'_>,
    ) -> anyhow::Result<Option<&'static str>> {
        let paths = self
            .paths
            .get_or_insert_with(|| registered_worktree_paths(self.root))
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        let scratch = matches!(kind, RemovalRoot::Scratch);
        if paths
            .iter()
            .flat_map(RegisteredWorktree::spellings)
            .any(|path| {
                (path != directory && path.starts_with(directory))
                    || (scratch && directory.starts_with(path))
            })
        {
            return Ok(Some("contains another registered worktree"));
        }
        if matches!(kind, RemovalRoot::Clone) {
            if let Some(reason) =
                repository::git_state_preserve_reason(directory, &directory.join(".git"))?
            {
                return Ok(Some(reason));
            }
        }
        if repository::contains_other_checkout(directory, (!scratch).then_some(directory))? {
            return Ok(Some("contains another Git checkout"));
        }
        if let RemovalRoot::LinkedWorktree(admin) = kind {
            if repository::has_private_worktree_refs(admin)? {
                return Ok(Some("worktree contains private Git refs"));
            }
            if let Some(reason) = repository::git_state_preserve_reason(directory, admin)? {
                return Ok(Some(reason));
            }
            if repository::contains_other_checkout(admin, None)? {
                return Ok(Some("contains another Git checkout"));
            }
        }
        Ok(None)
    }

    pub(super) fn worktree_removed(&mut self, removed: &Path) {
        // Drop just the registration Git removed, including its resolved
        // spelling. A parent can now be eligible without a second Git walk.
        if let Some(Ok(paths)) = &mut self.paths {
            if let Some(index) = paths.iter().position(|entry| entry.path == removed) {
                paths.swap_remove(index);
            }
        }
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
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) {
    let clones = match volume_clones(root) {
        Ok(clones) => clones,
        Err(error) => {
            outcome.inspection_error = Some(error.to_string());
            return;
        }
    };
    let mut worktrees = VolumeWorktrees::new(root);
    'pass: for clone in clones {
        let entries = match repository::recover_worktree_removals(root, &clone.path)
            .and_then(|()| repository::worktree_entries(&clone.path))
        {
            Ok(entries) => entries,
            Err(error) => {
                outcome.inspection_error = Some(error.to_string());
                break 'pass;
            }
        };
        for entry in entries {
            if let Err(error) =
                inspect_entry(&mut worktrees, &clone, &entry, args, pr_at_head, now, outcome)
            {
                outcome.inspection_error = Some(error.to_string());
                break 'pass;
            }
        }
    }
}

/// One worktree's gates and, when every gate passes, its removal. Preserve
/// decisions land in `outcome.preserved`; an `Err` is a Git inspection
/// failure, which stops the whole pass.
fn inspect_entry(
    worktrees: &mut VolumeWorktrees<'_>,
    clone: &VolumeClone,
    entry: &repository::WorktreeEntry,
    args: &SeatReclaimArgs,
    pr_at_head: &PrLookup<'_>,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<()> {
    let (root, repo, path) = (worktrees.root, clone.path.as_path(), &entry.path);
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
    match pr_at_head(repo, &clone.repository, &branch, &tip) {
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
            let admin = repository::linked_worktree_admin(root, repo, &canonical)?;
            if let Some(reason) =
                worktrees.preserve_reason(&canonical, RemovalRoot::LinkedWorktree(&admin))?
            {
                outcome.preserved.push(reason.into());
                return Ok(());
            }
            let held = crate::fs_util::dir_size_bytes(&canonical).unwrap_or(0);
            let removed = if args.admission_target.is_some() {
                repository::reclaim_worktree(root, &canonical, &admin)
            } else {
                repository::remove_worktree(repo, path, false).map(|()| true)
            };
            if matches!(removed, Ok(true)) {
                worktrees.worktree_removed(path);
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
    let mut worktrees = VolumeWorktrees::new(root);
    if clone_window > 0 {
        sweep_abandoned_removals(&mut worktrees, outcome);
    }
    let clones = match volume_clones(root) {
        Ok(clones) => clones,
        Err(error) => {
            outcome.inspection_error = Some(error.to_string());
            return;
        }
    };
    for clone in clones {
        if clone.is_primary
            || clone.path.strip_prefix(root).ok() == args.admission_target.as_deref()
        {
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
        if let Err(error) = inspect_idle_clone(&mut worktrees, &clone, &entries, args, now, outcome)
        {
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

fn inspect_idle_clone(
    worktrees: &mut VolumeWorktrees<'_>,
    clone: &VolumeClone,
    entries: &[PathBuf],
    args: &SeatReclaimArgs,
    now: DateTime<Utc>,
    outcome: &mut SeatReclaimOutcome,
) -> anyhow::Result<()> {
    // Only a previous eviction marker makes a clone eligible for whole
    // removal. Both operations recursively delete the contents of a directory.
    let whole_clone = args.clone_remove_after_secs > 0 && repository::is_tree_evicted(&clone.path);
    let (window, preserved) = if whole_clone {
        outcome.clones_scanned += 1;
        (args.clone_remove_after_secs, &mut outcome.clones_preserved)
    } else if args.clone_max_age_secs > 0 && !entries.is_empty() {
        outcome.trees_scanned += 1;
        (args.clone_max_age_secs, &mut outcome.trees_preserved)
    } else {
        return Ok(());
    };
    let rel = relative(worktrees.root, &clone.path);
    let recent = recently_used_reason(&clone.identity_record, &rel, window, now);
    if let Some(reason) = clone_preserve_reason(worktrees, &clone.path, &rel, whole_clone, recent)?
    {
        preserved.push(reason);
    } else if whole_clone {
        remove_evicted_clone(&clone.path, &clone.identity_record, &rel, outcome);
    } else {
        evict_clone_tree(&clone.path, entries, &rel, outcome);
    }
    Ok(())
}

/// Recheck the same local work and publication evidence after a rename as
/// before it. Older workers could stage data this version would preserve.
fn clone_preserve_reason(
    worktrees: &mut VolumeWorktrees<'_>,
    path: &Path,
    rel: &str,
    whole_clone: bool,
    recent: Option<String>,
) -> anyhow::Result<Option<String>> {
    if let Some(reason) = unclean_reason(worktrees.root, path, rel)?.or(recent) {
        return Ok(Some(reason));
    }
    if let Some(reason) = worktrees.preserve_reason(path, RemovalRoot::Clone)? {
        return Ok(Some(format!("{reason} ({rel})")));
    }
    if whole_clone && repository::has_unpublished_ref_objects(path)? {
        return Ok(Some(format!("unpushed objects on local refs ({rel})")));
    }
    Ok(None)
}

fn sweep_abandoned_removals(worktrees: &mut VolumeWorktrees<'_>, outcome: &mut SeatReclaimOutcome) {
    let Ok(entries) = std::fs::read_dir(worktrees.root.join("work")) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(repository::REMOVING_PREFIX.as_bytes())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        // An interruption can leave an empty reservation before the rename.
        if std::fs::remove_dir(&path).is_ok() {
            continue;
        }
        let rel = relative(worktrees.root, &path);
        outcome.clones_scanned += 1;
        match staged_clone_preserve_reason(worktrees, &path, &rel) {
            Ok(None) => {
                let bytes = crate::fs_util::dir_size_bytes(&path).unwrap_or(0);
                if std::fs::remove_dir_all(&path).is_ok() {
                    outcome.clone_bytes += bytes;
                    outcome.bytes += bytes;
                } else {
                    outcome.clones_failed += 1;
                }
            }
            Ok(Some(reason)) => outcome.clones_preserved.push(reason),
            Err(_) => outcome
                .clones_preserved
                .push(format!("staged clone state unverified ({rel})")),
        }
    }
}

fn staged_clone_preserve_reason(
    worktrees: &mut VolumeWorktrees<'_>,
    path: &Path,
    rel: &str,
) -> anyhow::Result<Option<String>> {
    // Require the evicted checkout itself; never let Git discover a parent.
    anyhow::ensure!(
        path.join(".git").symlink_metadata()?.is_dir()
            && repository::is_tree_evicted(path)
            && repository::working_tree_entries(path)?.is_empty(),
        "incomplete staged clone"
    );
    repository::git(path, &["--git-dir=.git", "rev-parse", "--verify", "HEAD^{commit}"])?;
    if let Some(reason) = clone_preserve_reason(worktrees, path, rel, true, None)? {
        return Ok(Some(reason));
    }
    // Recursive deletion may already have unlinked a ref, leaving its commit
    // or blob recoverable only by object ID. Require intact, connected objects
    // before continuing a deletion whose original authorization is unknown.
    let dangling = repository::git(
        path,
        &[
            "--no-replace-objects",
            "--git-dir=.git",
            "fsck",
            "--connectivity-only",
            "--no-reflogs",
            "--dangling",
            "--no-progress",
        ],
    )?;
    Ok((!dangling.is_empty()).then(|| format!("staged clone has unreachable objects ({rel})")))
}

fn evict_clone_tree(
    canonical: &Path,
    entries: &[PathBuf],
    rel: &str,
    outcome: &mut SeatReclaimOutcome,
) {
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

fn remove_evicted_clone(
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeatSkip {
    /// The account lease is held by a job; the next pass retries.
    Busy,
    /// The session container is not listed; nothing to reclaim this pass.
    Stopped,
    /// Running, but not idle: a step session is live in the volume.
    NotIdle,
    /// Opt-in maintenance reached this seat within the shared cooldown.
    Recent,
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
            Self::Recent => "seat maintained within the minimum interval; retry next pass",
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
    result.map_err(|error| endpoint_skip_of(error, image))
}

/// The [`SeatSkip`] a failure to drive the verb maps to (#15968, #17166):
/// the endpoint's reason, and the `image` the container runs when it is
/// known. Pure.
fn endpoint_skip_of(error: anyhow::Error, image: Option<&str>) -> SeatSkip {
    if error.is::<super::AccountBusy>() {
        return SeatSkip::NotIdle;
    }
    SeatSkip::EndpointUnusable(match image {
        Some(image) => format!("{error:#} (session image {image})"),
        None => format!("{error:#}"),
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
        Ok(_) => crate::observability::ops::reaper::SEAT_OUTCOME_RECLAIMED,
        Err(skip) => skip_outcome(skip),
    }
}

/// [`seat_outcome`] for a skipped seat alone: the completion line's class
/// as its fixed span token. Pure.
#[must_use]
fn skip_outcome(skip: &SeatSkip) -> &'static str {
    match skip {
        SeatSkip::Busy => "skip(busy)",
        SeatSkip::Stopped => "skip(stopped)",
        SeatSkip::NotIdle => "skip(not-idle)",
        SeatSkip::Recent => "skip(recent)",
        SeatSkip::EndpointUnusable(_) => "skip(image)",
        SeatSkip::Other(_) => "error",
    }
}

/// What one attempt freed, as its span carries it: `(bytes, scratch,
/// worktrees, trees, clones)`, all zeros for an attempt with no report.
fn freed(outcome: Option<&SeatReclaimOutcome>) -> (u64, usize, usize, usize, usize) {
    outcome.map_or((0, 0, 0, 0, 0), |o| {
        (
            o.bytes,
            o.scratch_removed,
            o.worktrees_removed,
            o.trees_removed,
            o.clones_removed,
        )
    })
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
            freed(self.result.as_ref().ok());
        crate::observability::ops::reaper::SeatAttempt {
            account: &self.account,
            outcome: seat_outcome(&self.result),
            trigger: crate::observability::ops::reaper::SEAT_TRIGGER_WALK,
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

    /// Bytes freed across every seat that ran.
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
            "{} seat(s): {} worktree(s), {} scratch entries, {} tree(s), {} clone(s) ({})",
            self.seats.len(),
            self.worktrees_removed(),
            self.scratch_removed(),
            self.trees_removed(),
            self.clones_removed(),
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

enum SeatSpans<'a> {
    Ops,
    Journal(crate::telemetry::trace::journal::CompletedJournals<'a>),
}

impl SeatSpans<'_> {
    fn emit(
        &mut self,
        build: impl FnOnce() -> crate::telemetry::trace::SpanRecord,
    ) -> Option<crate::telemetry::trace::TraceId> {
        use crate::observability::ops;
        if matches!(self, Self::Ops) && !ops::spans_exported() {
            return None;
        }
        let span = build();
        let trace_id = span.context.trace_id.clone();
        match self {
            Self::Ops => ops::emit_span(span),
            Self::Journal(writer) => {
                if let Err(error) = writer.push(span) {
                    log::warn!("could not journal seat reclaim span: {error}");
                }
            }
        }
        Some(trace_id)
    }

    fn flush(&mut self) {
        if let Self::Journal(writer) = self {
            if let Err(error) = writer.flush() {
                log::warn!("could not journal seat reclaim spans: {error}");
            }
        }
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
    report_seat_with_spans(account, outcome, elapsed, &mut SeatSpans::Ops);
}

fn report_seat_with_spans(
    account: &str,
    outcome: &SeatReclaimOutcome,
    elapsed: std::time::Duration,
    spans: &mut SeatSpans<'_>,
) {
    use crate::observability::ops::reaper;

    // The span's repo label is the seat's account name: one path-shaped
    // carrier, never a host path (`reaper::pass_span` takes the final
    // component only).
    let seat = Path::new("/private-workspace-seats").join(account);
    let worktree_bytes = outcome
        .bytes
        .saturating_sub(outcome.scratch_bytes)
        .saturating_sub(outcome.tree_bytes)
        .saturating_sub(outcome.clone_bytes);
    let preserved: Vec<&str> = outcome.preserved.iter().map(String::as_str).collect();
    let trees_preserved: Vec<&str> = outcome.trees_preserved.iter().map(String::as_str).collect();
    let clones_preserved: Vec<&str> = outcome
        .clones_preserved
        .iter()
        .map(String::as_str)
        .collect();
    spans.emit(|| {
        reaper::pass_span(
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
            Utc::now(),
        )
    });
    spans.emit(|| {
        reaper::pass_span(
            &seat,
            &reaper::Pass {
                class: "seat",
                phase: reaper::PHASE_RECLAIM,
                scanned: outcome.scratch_scanned + outcome.trees_scanned + outcome.clones_scanned,
                removed: outcome.scratch_removed + outcome.trees_removed + outcome.clones_removed,
                failed: outcome.trees_failed + outcome.clones_failed,
                preserved: trees_preserved
                    .iter()
                    .copied()
                    .chain(clones_preserved.iter().copied())
                    .collect(),
                bytes: outcome.scratch_bytes + outcome.tree_bytes + outcome.clone_bytes,
                backed_up: 0,
                backup_refs: Vec::new(),
            },
            Utc::now(),
        )
    });
    // Commit the attempt and aggregate counts before writing any item detail.
    spans.flush();
    for item in &outcome.removed {
        let mut line = item.describe();
        let removal = item.removal();
        let trace_id = match spans {
            SeatSpans::Ops => reaper::publish_removal(&seat, &removal),
            SeatSpans::Journal(_) => {
                spans.emit(|| reaper::removal_span(&seat, &removal, Utc::now()))
            }
        };
        if let Some(trace_id) = trace_id {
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
        || outcome.bytes > 0
    {
        log::info!(
            "private_workspace seat_reclaim: seat {account} removed {} worktree(s), {} \
             scratch entries, {} tree(s), {} clone(s) ({}) — preserved worktrees={preserved:?} \
             trees={trees_preserved:?} clones={clones_preserved:?}",
            outcome.worktrees_removed,
            outcome.scratch_removed,
            outcome.trees_removed,
            outcome.clones_removed,
            crate::fs_util::human_size(outcome.bytes),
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

/// The windows the host hands the in-container verb, resolved from the
/// workspace's configuration: the scratch age floor and both clone windows
/// from `autonomous.worktreeReaper.scratchReclaim.*`, the post-merge grace
/// from `autonomous.worktreeReaper.gracePeriodSecs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerbWindows {
    max_age_secs: i64,
    clone_max_age_secs: i64,
    clone_remove_after_secs: i64,
    grace_secs: i64,
}

fn verb_windows(
    effective: &serde_json::Value,
    config: &crate::scratch_reclaim::ScratchReclaimConfig,
) -> VerbWindows {
    let secs = |hours: u64| i64::try_from(hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    VerbWindows {
        max_age_secs: secs(crate::scratch_reclaim::resolve_max_age_hours(config)),
        clone_max_age_secs: secs(crate::scratch_reclaim::resolve_clone_max_age_hours(config)),
        clone_remove_after_secs: secs(crate::scratch_reclaim::resolve_clone_remove_after_hours(
            config,
        )),
        grace_secs: crate::worktree_reaper::resolve_grace_period(
            &crate::worktree_reaper::from_effective_config(effective),
        ),
    }
}

/// The production walk body: the sequential seat walk with its existing
/// lease, running/idle and reporting behavior, on this blocking worker.
fn run_walk(workspace: &Path) -> SeatReclaimReport {
    let effective = crate::config_resolver::resolve_effective_config(workspace);
    let scratch = crate::scratch_reclaim::from_effective_config(&effective);
    let VerbWindows {
        max_age_secs,
        clone_max_age_secs,
        clone_remove_after_secs,
        grace_secs,
    } = verb_windows(&effective, &scratch);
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

// ============================================================================
// The admission-time maintenance turn (#17486)
// ============================================================================

/// When a seat was last maintained (#17486): the durable record in the
/// seat's state directory that keeps the minimum interval between turns —
/// at most one per seat per `scratchReclaim.minIntervalSecs`, whichever
/// path took it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatMaintenance {
    pub schema_version: u32,
    /// When the last turn that ran the verb began, in Unix milliseconds.
    pub last_turn_at_ms: u64,
    /// Earliest eligible time, reserved before launch and advanced at completion.
    #[serde(default)]
    pub next_eligible_at_ms: Option<u64>,
    /// A failed read-only admission probe backs off only other admissions.
    #[serde(default)]
    pub admission_probe_only: bool,
    /// That turn's outcome token ([`MaintenanceTurn::token`]).
    pub last_outcome: String,
}

/// The record's file, beside `job.json` in the seat's state directory.
pub(super) const MAINTENANCE: &str = "seat-maintenance.json";

/// What one admission-time maintenance turn did (#17486).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaintenanceTurn {
    /// `maintenanceWindowSecs` is off (the default): no turn was considered,
    /// and the admission is exactly what it was before #17486.
    Off,
    /// The seat was maintained within `minIntervalSecs` — by a walk or by an
    /// earlier turn — so back-to-back jobs are not each delayed.
    Recent,
    /// The verb ran to a usable report inside the window.
    Ran(Arc<SeatReclaimOutcome>),
    /// The maintenance budget elapsed first; no usable report is available.
    /// Admission requires a fresh idle proof after uncertain execution.
    Abandoned,
    /// The verb could not be driven — a session image that predates it, an
    /// engine that did not answer. Attempted, so not tried again until the
    /// interval passes.
    Failed(SeatSkip),
}

impl MaintenanceTurn {
    /// The outcome token the record, the log line and the span carry: the
    /// outcome vocabulary of a walk's seat, plus `abandoned`.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Recent => "skip(recent)",
            Self::Ran(_) => crate::observability::ops::reaper::SEAT_OUTCOME_RECLAIMED,
            Self::Abandoned => crate::observability::ops::reaper::SEAT_OUTCOME_ABANDONED,
            Self::Failed(skip) => skip_outcome(skip),
        }
    }

    /// The report of a turn that ran.
    fn ran(&self) -> Option<&SeatReclaimOutcome> {
        match self {
            Self::Ran(outcome) => Some(outcome.as_ref()),
            _ => None,
        }
    }

    /// The turn as the walk's own warning words it (#15968): `Some` for a
    /// turn whose verb could not be driven, `None` otherwise.
    fn unusable_warning(&self, account: &str) -> Option<String> {
        match self {
            Self::Failed(skip) => SeatReclaimReport {
                skipped: None,
                seats: vec![SeatWalkResult {
                    account: account.to_owned(),
                    result: Err(skip.clone()),
                    elapsed: Duration::ZERO,
                    image: None,
                }],
            }
            .unusable_warning(),
            _ => None,
        }
    }
}

/// Whether a seat is due a maintenance turn at `now_ms` (#17486). Pure: a
/// seat with no record is due; a record younger than the interval is not; a
/// future-dated one (clock skew) reads as fresh, so skew never adds a turn.
#[must_use]
pub fn turn_due(last: Option<&SeatMaintenance>, now_ms: u64, min_interval_secs: u64) -> bool {
    last.is_none_or(|record| {
        let eligible = record.next_eligible_at_ms.unwrap_or_else(|| {
            record
                .last_turn_at_ms
                .saturating_add(min_interval_secs.saturating_mul(1000))
        });
        now_ms >= eligible
    })
}

/// Only an absent record is eligible without a previous reservation.
pub(super) fn read_maintenance(dir: &Path) -> anyhow::Result<Option<SeatMaintenance>> {
    let path = dir.join(MAINTENANCE);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => anyhow::ensure!(meta.is_file(), "maintenance record is not a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let record: SeatMaintenance = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(record.schema_version == 1, "unknown maintenance record schema");
    Ok(Some(record))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnSource {
    Admission,
    Walk,
}

/// Reserve the seat's next eligible time before launching any work. Every
/// workspace uses the same record under the seat's exclusive account lease.
pub(super) fn reserve_turn(
    dir: &Path,
    min_interval_secs: u64,
    source: TurnSource,
) -> Result<SeatMaintenance, SeatSkip> {
    let record = read_maintenance(dir).map_err(|error| {
        SeatSkip::Other(format!("could not read seat maintenance record: {error}"))
    })?;
    let now = crate::tokens_pool::session_hold::now_unix_ms();
    let relevant = record
        .as_ref()
        .filter(|record| source == TurnSource::Admission || !record.admission_probe_only);
    if !turn_due(relevant, now, min_interval_secs) {
        return Err(SeatSkip::Recent);
    }
    let reservation = SeatMaintenance {
        schema_version: 1,
        last_turn_at_ms: now,
        next_eligible_at_ms: Some(now.saturating_add(min_interval_secs.saturating_mul(1000))),
        admission_probe_only: false,
        last_outcome: "started".into(),
    };
    super::save(&dir.join(MAINTENANCE), &reservation).map_err(|error| {
        SeatSkip::Other(format!("could not reserve seat maintenance turn: {error}"))
    })?;
    Ok(reservation)
}

pub(super) fn finish_turn(
    dir: &Path,
    mut record: SeatMaintenance,
    token: &str,
    min_interval_secs: u64,
) {
    let finished = crate::tokens_pool::session_hold::now_unix_ms().max(record.last_turn_at_ms);
    record.next_eligible_at_ms =
        Some(finished.saturating_add(min_interval_secs.saturating_mul(1000)));
    record.last_outcome = token.to_owned();
    if let Err(error) = super::save(&dir.join(MAINTENANCE), &record) {
        log::warn!(
            "private_workspace seat_reclaim: could not update the reserved turn ({error:#})"
        );
    }
}

/// Shared by settlement and every optional turn in a single admission.
pub(crate) type AdmissionBudget = std::cell::OnceCell<AdmissionWindow>;

pub(crate) struct AdmissionWindow {
    deadline: std::cell::OnceCell<Instant>,
    turn: Option<TurnSettings>,
    audit: std::cell::RefCell<AdmissionAudit>,
}

#[derive(Clone, Copy)]
struct TurnSettings {
    duration: Duration,
    min_interval_secs: u64,
    verb: VerbWindows,
}

impl AdmissionWindow {
    /// Begin timing on first use under a seat lease. Ordinary dispatch work
    /// before that lease cannot consume the proof budget on every retry.
    pub(super) fn deadline(&self) -> Instant {
        *self.deadline.get_or_init(|| {
            Instant::now() + self.duration().unwrap_or(super::docker::SETTLE_TIMEOUT)
        })
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.turn.map(|settings| settings.duration)
    }

    /// Old IPC clients expect one reply within their ordinary ack timeout.
    pub(crate) fn settlement_only() -> Self {
        Self {
            deadline: Default::default(),
            turn: None,
            audit: Default::default(),
        }
    }

    pub(crate) fn new(workspace: &Path) -> Self {
        use crate::observability;
        let effective = crate::config_resolver::resolve_effective_config(workspace);
        let mut window = Self::from_effective_config(&effective);
        // A direct launcher can prepare a seat and then exec, with no ops
        // sink of its own. A separate process journals its report for
        // daemon backfill, surviving that exec without delaying launch.
        if window.turn.is_some()
            && !observability::ops::spans_exported()
            && observability::tracing::enabled_for(&observability::from_effective_config(
                &effective,
            ))
        {
            window.audit.get_mut().delivery =
                AuditDelivery::TraceJournal(workspace.join(".loom/logs/trace-context"));
        }
        window
    }

    pub(super) fn from_effective_config(effective: &serde_json::Value) -> Self {
        let scratch = crate::scratch_reclaim::from_effective_config(effective);
        let turn = crate::scratch_reclaim::enabled_maintenance_window(&scratch).map(|duration| {
            TurnSettings {
                duration,
                min_interval_secs: crate::scratch_reclaim::resolve_min_interval_secs(&scratch),
                verb: verb_windows(effective, &scratch),
            }
        });
        Self {
            deadline: Default::default(),
            turn,
            audit: Default::default(),
        }
    }

    pub(crate) fn limit_turn(&mut self, seconds: u64) {
        if seconds == 0 {
            self.turn = None;
        } else if let Some(turn) = &mut self.turn {
            turn.duration = turn.duration.min(Duration::from_secs(seconds));
        }
    }

    /// Declare this before acquiring the account lease. The standalone
    /// process drains reports on exit, after all lease holders are dropped.
    pub(super) fn standalone(workspace: &Path, account: &str) -> Self {
        let effective = crate::config_resolver::resolve_effective_config(workspace);
        let mut window = Self::from_effective_config(&effective);
        if window.turn.is_some() {
            let export = crate::observability::standalone_ops::JobExport::register(
                crate::observability::from_effective_config(&effective),
                workspace,
                format!("session-job-{account}"),
            );
            window.audit.get_mut().delivery = AuditDelivery::Standalone(export.map(Box::new));
        }
        window
    }

    pub(super) fn report(&self, report: AdmissionReport) {
        self.audit.borrow_mut().start(report);
    }
}

/// The maintenance turn a job admission owes the seat (#17486), or why there
/// is none. Called by an admission that **holds the seat's exclusive lease
/// and has proven the container running and idle** — the walk's own two
/// proofs — so the verb runs with no job in the volume and no job is ever
/// preempted: an admission that finds the lease held never gets here.
///
/// [`MaintenanceTurn::Off`] (the default) and [`MaintenanceTurn::Recent`]
/// exec nothing and report nothing. Otherwise a shared deadline covers the
/// maintenance lookups, worker and idle proof. Exhausting it is
/// [`MaintenanceTurn::Abandoned`]. Every attempted turn is recorded and
/// exported as one `loom.seat_reclaim` span with trigger `admission`; a turn
/// that ran is reported seat by seat exactly as a walk reports one.
pub(super) fn maintenance_turn(
    workspace: &Path,
    config: &super::Config,
    target: &super::Target,
    dir: &Path,
    state: &serde_json::Value,
    admission: &AdmissionWindow,
    report: impl FnOnce(AdmissionReport),
) -> anyhow::Result<MaintenanceTurn> {
    let Some(TurnSettings {
        duration: window,
        min_interval_secs,
        verb,
    }) = admission.turn
    else {
        return Ok(MaintenanceTurn::Off);
    };
    let started = Instant::now();
    let deadline = admission.deadline();
    if started >= deadline {
        return Ok(MaintenanceTurn::Off);
    }
    let image = state["Config"]["Image"].as_str();
    let report_turn = |turn: &MaintenanceTurn, credential_spans| {
        report(AdmissionReport {
            account: config.account.clone(),
            image: image.map(str::to_owned),
            turn: turn.clone(),
            elapsed: started.elapsed(),
            window,
            credential_spans,
        });
    };
    let mut reservation = match reserve_turn(dir, min_interval_secs, TurnSource::Admission) {
        Ok(record) => record,
        Err(SeatSkip::Recent) => return Ok(MaintenanceTurn::Recent),
        Err(skip) => {
            let turn = MaintenanceTurn::Failed(skip);
            report_turn(&turn, Default::default());
            return Ok(turn);
        }
    };
    let VerbWindows {
        max_age_secs,
        clone_max_age_secs,
        clone_remove_after_secs,
        grace_secs,
    } = verb;
    let credential_spans = crate::gh_invocation::telemetry::DeferredSpans::default();
    let auth = super::forge_auth::ExecAuth::resolve_before(
        workspace,
        &config.repository,
        deadline,
        &credential_spans,
    );
    let result = super::docker::seat_reclaim(
        config,
        max_age_secs,
        clone_max_age_secs,
        clone_remove_after_secs,
        grace_secs,
        &auth,
        super::docker::SeatReclaimDrive::admission(state, deadline, target, dir),
    );
    reservation.admission_probe_only = result
        .as_ref()
        .is_err_and(|error| error.is::<super::docker::AdmissionClockUnavailable>());
    let (turn, refusal) = match result {
        Ok(outcome) => (MaintenanceTurn::Ran(Arc::new(outcome)), None),
        Err(error) => {
            let timed_out = error
                .downcast_ref::<crate::tokens_pool::docker_cli::DockerTimedOut>()
                .is_some();
            if error.is::<super::AccountBusy>() {
                let turn = if timed_out {
                    MaintenanceTurn::Abandoned
                } else {
                    MaintenanceTurn::Failed(SeatSkip::NotIdle)
                };
                (turn, Some(error))
            } else if timed_out {
                (MaintenanceTurn::Abandoned, None)
            } else {
                (MaintenanceTurn::Failed(endpoint_skip_of(error, image)), None)
            }
        }
    };
    finish_turn(dir, reservation, turn.token(), min_interval_secs);

    report_turn(&turn, credential_spans);
    if let Some(error) = refusal {
        return Err(error);
    }
    Ok(turn)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AdmissionReport {
    account: String,
    image: Option<String>,
    turn: MaintenanceTurn,
    elapsed: Duration,
    window: Duration,
    #[serde(skip)]
    credential_spans: crate::gh_invocation::telemetry::DeferredSpans,
}

impl AdmissionReport {
    fn publish(self, journal: Option<(&Path, Vec<crate::telemetry::trace::SpanRecord>)>) {
        use crate::observability::ops::reaper;
        let (mut spans, credentials) = match journal {
            Some((dir, records)) => (
                SeatSpans::Journal(crate::telemetry::trace::journal::CompletedJournals::new(
                    dir,
                    "seat-admission",
                )),
                Some(records),
            ),
            None => (SeatSpans::Ops, None),
        };

        let Self {
            account,
            image,
            turn,
            elapsed,
            window,
            credential_spans,
        } = self;
        if let Some(credentials) = credentials {
            for record in credentials {
                spans.emit(|| record);
            }
        } else {
            credential_spans.publish();
        }
        let (bytes, scratch_removed, worktrees_removed, trees_removed, clones_removed) =
            freed(turn.ran());
        spans.emit(|| {
            reaper::seat_reclaim_span(
                &reaper::SeatAttempt {
                    account: &account,
                    outcome: turn.token(),
                    trigger: reaper::SEAT_TRIGGER_ADMISSION,
                    image: image.as_deref(),
                    bytes,
                    scratch_removed,
                    worktrees_removed,
                    trees_removed,
                    clones_removed,
                    elapsed,
                    walk_unreachable: None,
                },
                &crate::host_identity::host_identity(),
                Utc::now(),
            )
        });
        let took = secs_fmt(elapsed);
        match &turn {
            MaintenanceTurn::Ran(outcome) => {
                report_seat_with_spans(&account, outcome, elapsed, &mut spans);
                log::info!(
                    "private_workspace seat_reclaim: maintenance turn for seat {account} ran in \
                     {took} within the {}s window, before its job admission (#17486)",
                    window.as_secs(),
                );
            }
            MaintenanceTurn::Abandoned => log::warn!(
                "private_workspace seat_reclaim: maintenance turn for seat {account} abandoned at \
                 the {}s window; no report is available. A verb that keeps outlasting the window \
                 wants a larger scratchReclaim.maintenanceWindowSecs (#17486)",
                window.as_secs(),
            ),
            MaintenanceTurn::Failed(_) => {
                if let Some(warning) = turn.unusable_warning(&account) {
                    log::warn!("{warning}");
                } else {
                    log::debug!(
                        "private_workspace seat_reclaim: maintenance turn for seat {account} \
                         skipped after {took} (#17486)"
                    );
                }
            }
            MaintenanceTurn::Off | MaintenanceTurn::Recent => unreachable!("no turn was taken"),
        }
        spans.flush();
    }
}

/// The private handoff contains only completed span records, not the
/// original destinations or live ops sink.
#[derive(Serialize, Deserialize)]
struct JournalAdmissionReport<T> {
    report: T,
    credentials: Vec<crate::telemetry::trace::SpanRecord>,
}

/// The direct launcher execs over itself, so a detached thread cannot
/// reliably deliver its report. Transfer only the already-sanitized report
/// through an anonymous file; the child owns all journal and log IO. Linux
/// uses a memory-backed file so that a slow journal filesystem cannot delay
/// the handoff. The file is never named on disk or passed in argv.
fn spawn_admission_publisher(
    report: &AdmissionReport,
    journal_dir: &Path,
) -> anyhow::Result<std::process::Child> {
    use std::io::{BufWriter, Seek, Write};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    #[cfg(target_os = "linux")]
    let mut input = std::fs::File::from(rustix::fs::memfd_create(
        "loom-seat-admission",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
    #[cfg(not(target_os = "linux"))]
    let mut input = tempfile::tempfile()?;
    {
        let mut writer = BufWriter::new(&mut input);
        let handoff = JournalAdmissionReport {
            report,
            credentials: report.credential_spans.clone().into_journal_records(),
        };
        serde_json::to_writer(&mut writer, &handoff)?;
        writer.flush()?;
    }
    input.rewind()?;
    let mut command = admission_publisher_command(journal_dir)?;
    Ok(command
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?)
}

#[cfg(not(test))]
fn admission_publisher_command(journal_dir: &Path) -> anyhow::Result<std::process::Command> {
    let binary = crate::daemon_bin_resolve::resolve_daemon_bin().map_err(anyhow::Error::msg)?;
    let mut command = std::process::Command::new(binary);
    command.args([
        "private-workspace",
        "publish-seat-admission",
        "--journal-dir",
    ]);
    command.arg(journal_dir);
    Ok(command)
}

#[cfg(test)]
fn admission_publisher_command(journal_dir: &Path) -> anyhow::Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args([
        "--exact",
        "tokens_pool::private_workspace::seat_reclaim::tests::admission_publisher_child",
        "--nocapture",
    ]);
    command.env("LOOM_TEST_ADMISSION_JOURNAL_DIR", journal_dir);
    Ok(command)
}

pub(super) fn publish_admission_from_stdin(journal_dir: &Path) -> anyhow::Result<()> {
    #[cfg(not(test))]
    {
        // The short-lived publisher shares the daemon's audit log, but the
        // daemon remains responsible for rotating that log.
        use std::io::Write;
        if let Some(file) = crate::health::resolve_daemon_log_path().and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        }) {
            let _ =
                env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                    .target(env_logger::Target::Pipe(Box::new(file)))
                    .format(|buf, record| {
                        writeln!(
                            buf,
                            "[{}] [{}] {}",
                            Utc::now().format(crate::health::DAEMON_LOG_STAMP_FORMAT),
                            record.level(),
                            record.args()
                        )
                    })
                    .try_init();
        }
    }
    let handoff: JournalAdmissionReport<AdmissionReport> =
        serde_json::from_reader(std::io::stdin().lock())?;
    handoff
        .report
        .publish(Some((journal_dir, handoff.credentials)));
    Ok(())
}

#[cfg(test)]
pub(super) fn install_slow_admission_logger() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SlowAuditLog(AtomicBool);
    impl log::Log for SlowAuditLog {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            if record.target().ends_with("seat_reclaim")
                && record.args().to_string().contains("seat alice removed")
                && !self.0.swap(true, Ordering::SeqCst)
            {
                std::thread::sleep(Duration::from_secs(2));
            }
        }

        fn flush(&self) {}
    }

    log::set_boxed_logger(Box::new(SlowAuditLog(AtomicBool::new(false)))).unwrap();
    log::set_max_level(log::LevelFilter::Info);
}

/// Reporting can write one durable record per removed item. Keep that IO
/// off preparation. Standalone session jobs drain their reporters on exit,
/// after the job and its lease have finished.
#[derive(Default)]
enum AuditDelivery {
    #[default]
    Background,
    Standalone(Option<Box<crate::observability::standalone_ops::JobExport>>),
    TraceJournal(PathBuf),
}

#[derive(Default)]
struct AdmissionAudit {
    delivery: AuditDelivery,
    workers: Vec<std::thread::JoinHandle<()>>,
    deferred: Vec<AdmissionReport>,
}

impl AdmissionAudit {
    fn start(&mut self, report: AdmissionReport) {
        if let AuditDelivery::TraceJournal(dir) = &self.delivery {
            match spawn_admission_publisher(&report, dir) {
                Ok(mut child) => {
                    // Reap the child when the host process lives long
                    // enough. An exec replaces only this waiting thread.
                    let _ = std::thread::Builder::new()
                        .name("seat-reclaim-audit-reap".into())
                        .spawn(move || {
                            if !child.wait().is_ok_and(|status| status.success()) {
                                log::warn!("seat reclaim publisher did not finish successfully");
                            }
                        });
                }
                Err(error) => log::warn!("could not hand off seat reclaim report: {error}"),
            }
            return;
        }

        let pending = report.clone();
        match std::thread::Builder::new()
            .name("seat-reclaim-audit".into())
            .spawn(move || pending.publish(None))
        {
            Ok(worker) if matches!(self.delivery, AuditDelivery::Standalone(_)) => {
                self.workers.push(worker);
            }
            Ok(_) => {}
            Err(error) => {
                if matches!(self.delivery, AuditDelivery::Standalone(_)) {
                    self.deferred.push(report);
                }
                log::warn!("could not start seat reclaim reporter: {error}");
            }
        }
    }
}

impl Drop for AdmissionAudit {
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                log::warn!("seat reclaim reporter panicked");
            }
        }
        for report in std::mem::take(&mut self.deferred) {
            report.publish(None);
        }
        if let AuditDelivery::Standalone(Some(export)) = std::mem::take(&mut self.delivery) {
            use crate::observability::standalone_ops::Delivery;
            match export.flush(Duration::from_secs(2)) {
                Ok(Delivery::Exported) => {}
                Ok(Delivery::Queued) => {
                    log::debug!("session job telemetry remains queued for export")
                }
                Err(error) => log::warn!("could not flush session job telemetry: {error}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git_helpers::{configure, run as raw_git};
    use crate::worktree_ops::clean_owner::pr_at_head_in_rows;
    use chrono::Duration;

    fn maintenance_turn(
        workspace: &Path,
        config: &super::super::Config,
        target: &super::super::Target,
        dir: &Path,
        state: &serde_json::Value,
        admission: &AdmissionWindow,
    ) -> anyhow::Result<MaintenanceTurn> {
        super::maintenance_turn(workspace, config, target, dir, state, admission, |report| {
            report.publish(None)
        })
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
            let volume = Self {
                _temp: temp,
                remote,
                root,
            };
            repository::prepare(&volume.root, &volume.primary_args()).unwrap();
            volume
        }

        fn primary_args(&self) -> repository::PrepareArgs {
            repository::PrepareArgs {
                account: "fixture".into(),
                repository: self.remote.to_str().unwrap().into(),
                base: "main".into(),
                container_id: "test-container".into(),
                branch: None,
                slug: None,
                mirror_objects: None,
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
            deadline_boot_ms: None,
            deadline_boot_id: None,
            admission_target: None,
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
            deadline_boot_ms: None,
            deadline_boot_id: None,
            admission_target: None,
        }
    }

    fn merged_days_ago(days: i64) -> String {
        (Utc::now() - Duration::days(days)).to_rfc3339()
    }

    #[test]
    fn admission_publisher_child() {
        let Some(dir) = std::env::var_os("LOOM_TEST_ADMISSION_JOURNAL_DIR") else {
            return;
        };
        if std::env::var_os("LOOM_TEST_SLOW_ADMISSION_AUDIT").is_some() {
            install_slow_admission_logger();
        }
        publish_admission_from_stdin(Path::new(&dir)).unwrap();
    }

    #[test]
    fn direct_admission_journal_rollover_preserves_the_attempt_and_each_removal() {
        use crate::telemetry::trace::journal::{Journal, MAX_JOURNAL_BYTES};
        use crate::telemetry::trace::SpanName;

        let dir = tempfile::tempdir().unwrap();
        let count = 50_000;
        let removed = (0..count)
            .map(|i| RemovedItem {
                kind: "scratch".into(),
                path: format!("cache/doctor-{i}"),
                branch: None,
                tip: None,
                bytes: Some(1),
            })
            .collect();
        let outcome = SeatReclaimOutcome {
            scratch_removed: count,
            scratch_scanned: count,
            scratch_bytes: count as u64,
            bytes: count as u64,
            removed,
            ..Default::default()
        };
        let report = AdmissionReport {
            account: "seat-a".into(),
            image: None,
            turn: MaintenanceTurn::Ran(Arc::new(outcome)),
            elapsed: std::time::Duration::from_millis(100),
            window: std::time::Duration::from_secs(1),
            credential_spans: Default::default(),
        };
        let status = spawn_admission_publisher(&report, dir.path())
            .unwrap()
            .wait()
            .unwrap();
        assert!(status.success(), "{status}");

        let mut attempts = 0;
        let mut passes = 0;
        let mut item_journals = 0;
        let mut seen = vec![false; count];
        for entry in dir.path().read_dir().unwrap() {
            let entry = entry.unwrap();
            assert!(entry.metadata().unwrap().len() <= MAX_JOURNAL_BYTES);
            let spans = Journal::from_path(entry.path()).completed().unwrap();
            if spans
                .iter()
                .any(|span| span.name == SpanName::ReaperRemoval)
            {
                item_journals += 1;
                assert!(spans
                    .iter()
                    .all(|span| span.name == SpanName::ReaperRemoval));
            }
            for span in spans {
                match span.name {
                    SpanName::SeatReclaim => {
                        attempts += 1;
                        assert_eq!(
                            span.attributes["loom.seat_reclaim.scratch_removed"],
                            count.to_string()
                        );
                        assert_eq!(span.attributes["loom.seat_reclaim.trigger"], "admission");
                    }
                    SpanName::ReaperPass => passes += 1,
                    SpanName::ReaperRemoval => {
                        let path = &span.attributes["loom.reaper.removal.path"];
                        let index: usize =
                            path.strip_prefix("cache/doctor-").unwrap().parse().unwrap();
                        assert!(!std::mem::replace(&mut seen[index], true), "duplicate {path}");
                    }
                    name => panic!("unexpected span {name:?}"),
                }
            }
        }
        assert_eq!((attempts, passes), (1, 2));
        assert!(item_journals > 1);
        assert!(seen.into_iter().all(|found| found));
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
        let outcome = seat_reclaim(&volume.root, &args(0, 3600), &lookup, Utc::now()).unwrap();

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
        let outcome = seat_reclaim(&volume.root, &args(0, 0), &lookup, Utc::now()).unwrap();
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
        let outcome = seat_reclaim(&volume.root, &args(0, 0), &lookup, Utc::now()).unwrap();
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
            set_mtime(&path, now - Duration::hours(48));
        }
        // Clock skew: an mtime in the future.
        set_mtime(&cache.join("skewed-8888.tar"), now + Duration::hours(2));

        let outcome =
            seat_reclaim(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now)
                .unwrap();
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
    fn scratch_reclaim_preserves_locked_worktrees_and_their_parent_directories() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let top_level = volume.root.join("issue-42");
        let parent = volume.root.join("cache/judge-43");
        let nested = parent.join("checkout");
        std::fs::create_dir_all(&parent).unwrap();
        for checkout in [&top_level, &nested] {
            raw_git(
                &volume.repo(),
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--lock",
                    checkout.to_str().unwrap(),
                ],
            );
            std::fs::write(checkout.join("draft"), "untracked work").unwrap();
        }

        let scratch = volume.root.join("cache/builder-44");
        let now = Utc::now();
        for path in [&top_level, &parent] {
            set_mtime(path, now - Duration::days(2));
        }
        for admission_target in [None, Some(PathBuf::from("repo"))] {
            std::fs::create_dir(&scratch).unwrap();
            set_mtime(&scratch, now - Duration::days(2));
            let mut settings = args(86_400, 3600);
            settings.admission_target = admission_target;
            let outcome = seat_reclaim(
                &volume.root,
                &settings,
                &|_, _, _, _| panic!("a locked checkout must never reach the PR lookup"),
                now,
            )
            .unwrap();
            assert_eq!(outcome.scratch_removed, 1, "{outcome:?}");
            assert_eq!(outcome.worktrees_removed, 0);
            assert_eq!(outcome.preserved, ["worktree locked (in use)"; 2]);
            assert!(!scratch.exists());
            for checkout in [&top_level, &nested] {
                assert_eq!(
                    std::fs::read_to_string(checkout.join("draft")).unwrap(),
                    "untracked work"
                );
            }
        }

        // Missing Loom metadata limits the Git-aware reap, but does not make
        // either registered checkout eligible as scratch.
        std::fs::rename(volume.root.join("identity.json"), volume.root.join("identity.saved"))
            .unwrap();
        let mut outcome = SeatReclaimOutcome::default();
        reclaim_scratch(&volume.root, 86_400, now, &mut outcome);
        assert_eq!(outcome.scratch_removed, 0);
        assert!(top_level.join("draft").is_file());
        assert!(nested.join("draft").is_file());
    }

    #[test]
    fn scratch_reclaim_preserves_directories_when_additional_clones_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, _, _) = volume.additional_clone("extra");
        let checkout = volume.root.join("issue-42");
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
        std::fs::write(checkout.join("draft"), "untracked work").unwrap();
        let directory = volume.root.join("cache/judge-43");
        std::fs::create_dir(&directory).unwrap();
        let now = Utc::now() + Duration::days(2);
        let work = volume.root.join("work");
        let original = work.metadata().unwrap().permissions();
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o111)).unwrap();
        // A privileged test runner can still list a traversal-only directory.
        // Exercise another unproven layout in that case, keeping the same
        // locked checkout and Git backreference reachable throughout.
        if work.read_dir().is_ok() {
            std::fs::set_permissions(&work, original.clone()).unwrap();
            let moved = volume.root.join("work-real");
            std::fs::rename(&work, &moved).unwrap();
            std::os::unix::fs::symlink(moved, &work).unwrap();
        }
        let mut outcomes = Vec::new();
        for admission_target in [None, Some(PathBuf::from("repo"))] {
            let scratch_file = volume.root.join("cache/builder-44");
            std::fs::write(&scratch_file, "scratch").unwrap();
            let mut settings = args(86_400, 3600);
            settings.admission_target = admission_target;
            outcomes.push(seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now));
        }
        std::fs::set_permissions(&work, original).unwrap();
        for outcome in outcomes {
            let outcome = outcome.unwrap();
            assert_eq!(outcome.scratch_removed, 1, "{outcome:?}");
            assert!(outcome.inspection_error.is_some(), "{outcome:?}");
        }
        assert_eq!(std::fs::read_to_string(checkout.join("draft")).unwrap(), "untracked work");
        assert!(directory.is_dir(), "an incomplete inventory must preserve directory candidates");
    }

    #[test]
    fn scratch_checkout_inspection_preserves_unreadable_directories_and_skips_symlink_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("volume");
        let protected = root.join("doctor-42/private");
        std::fs::create_dir_all(protected.join("checkout/.git")).unwrap();
        let permissions = protected.metadata().unwrap().permissions();
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o111)).unwrap();
        let unreadable = protected.read_dir().is_err();

        let scratch = root.join("builder-43");
        std::fs::create_dir(&scratch).unwrap();
        symlink(&protected, scratch.join("link")).unwrap();
        let mut outcome = SeatReclaimOutcome::default();
        reclaim_scratch(&root, 3600, Utc::now() + Duration::days(2), &mut outcome);

        std::fs::set_permissions(&protected, permissions).unwrap();
        assert_eq!(outcome.scratch_removed, 1, "{outcome:?}");
        assert!(!scratch.exists());
        assert!(protected.join("checkout/.git").is_dir());
        // Privileged runners can inspect the directory and see the marker.
        assert_eq!(outcome.inspection_error.is_some(), unreadable, "{outcome:?}");
    }

    #[test]
    fn a_prunable_registration_does_not_block_unrelated_scratch_cleanup() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let parent = volume.root.join("cache/judge-42");
        let missing = parent.join("checkout");
        let unrelated = volume.root.join("cache/builder-43");
        raw_git(&volume.repo(), &["worktree", "add", "--detach", missing.to_str().unwrap()]);
        std::fs::remove_dir_all(&missing).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        let mut settings = args(86_400, 0);
        settings.admission_target = Some("repo".into());
        let outcome = seat_reclaim(
            &volume.root,
            &settings,
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now() + Duration::days(2),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(outcome.scratch_removed, 1);
        assert!(parent.is_dir());
        assert!(!unrelated.exists());
    }

    #[test]
    fn scratch_reclaim_preserves_checkout_when_git_silently_omits_its_registration() {
        use std::os::unix::fs::PermissionsExt;

        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let checkout = volume.root.join("issue-42");
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                checkout.to_str().unwrap(),
            ],
        );
        std::fs::write(checkout.join("draft"), "untracked work").unwrap();
        let admin = volume.repo().join(".git/worktrees");
        let original = admin.metadata().unwrap().permissions();
        std::fs::set_permissions(&admin, std::fs::Permissions::from_mode(0o111)).unwrap();
        if admin.read_dir().is_ok() {
            // Root can list a traversal-only directory. A symlinked admin
            // directory is another layout whose registrations are unproven.
            std::fs::set_permissions(&admin, original.clone()).unwrap();
            let moved = volume.repo().join(".git/worktrees-real");
            std::fs::rename(&admin, &moved).unwrap();
            std::os::unix::fs::symlink(moved, &admin).unwrap();
        } else {
            let list = raw_git(&volume.repo(), &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("issue-42"), "Git silently omitted the registration");
        }
        let mut outcome = SeatReclaimOutcome::default();
        reclaim_scratch(&volume.root, 86_400, Utc::now() + Duration::days(2), &mut outcome);
        std::fs::set_permissions(&admin, original).unwrap();
        assert_eq!(outcome.scratch_removed, 0);
        assert!(outcome.inspection_error.is_some(), "{outcome:?}");
        assert_eq!(std::fs::read_to_string(checkout.join("draft")).unwrap(), "untracked work");
    }

    #[test]
    fn a_dirty_seat_still_reclaims_its_scratch() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        std::fs::write(volume.repo().join("stray"), "unfinished work").unwrap();
        let cache = volume.root.join("cache");
        std::fs::write(cache.join("sta-6421.tar"), "4 GB").unwrap();

        let outcome = seat_reclaim(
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
        set_mtime(&leftover, now - Duration::hours(48));

        let outcome =
            seat_reclaim(&volume.root, &args(24 * 3600, 3600), &|_, _, _, _| PrAtHead::NoPr, now)
                .unwrap();

        assert!(!leftover.exists(), "a leftover older than the floor is reclaimed");
        assert_eq!(outcome.scratch_removed, 1);
        assert_eq!(outcome.removed.len(), 1, "{:?}", outcome.removed);
        assert_eq!(outcome.removed[0].kind, "scratch");
        assert_eq!(outcome.removed[0].path, format!("cache/{leftover_name}"));
        assert!(fresh.exists(), "a directory younger than the floor is kept");
        assert!(uv.exists(), "a long-lived cache is never step scratch");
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
        let outcome = seat_reclaim(&volume.root, &args(24 * 3600, 3600), &lookup, now).unwrap();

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
    fn reclaim_removes_the_proven_non_utf8_checkout_and_preserves_its_display_twin() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let _fork = super::super::tests::fork_guard();
        for admission_target in [None, Some(PathBuf::from("repo"))] {
            let volume = Volume::new();
            let published = volume.worktree("published", true);
            let active = volume.worktree("active", true);
            let original = volume.root.join(OsStr::from_bytes(b"linked-\xff"));
            let twin = volume.root.join("linked-\u{fffd}");
            assert_eq!(original.to_string_lossy(), twin.to_string_lossy());
            for (from, to) in [(&published, &original), (&active, &twin)] {
                let output = crate::test_git_helpers::git_out(
                    &volume.repo(),
                    &[
                        OsStr::new("worktree"),
                        OsStr::new("move"),
                        from.as_os_str(),
                        to.as_os_str(),
                    ],
                );
                assert!(output.status.success(), "{:?}", output.stderr);
            }
            let mut settings = args(86_400, 3600);
            settings.admission_target = admission_target;
            let outcome = seat_reclaim(
                &volume.root,
                &settings,
                &|_, _, branch, _| {
                    if branch == "feature/published" {
                        PrAtHead::Merged(merged_days_ago(30))
                    } else {
                        PrAtHead::Open
                    }
                },
                Utc::now(),
            )
            .unwrap();
            assert_eq!(outcome.worktrees_removed, 1, "{outcome:?}");
            assert!(!original.exists());
            assert!(twin.join("active").is_file());
            assert!(repository::worktree_entries(&volume.repo())
                .unwrap()
                .iter()
                .any(|entry| entry.path == twin));
        }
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
        reclaim_scratch(volume.path(), 86_400, Utc::now() + Duration::days(2), &mut outcome);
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
        let unchecked_dir = cache.join("judge-6422");
        std::fs::create_dir(&unchecked_dir).unwrap();
        set_mtime(&unchecked_dir, Utc::now() - Duration::hours(48));
        // A recorded clone that is not a git repository: its registrations
        // cannot be checked, so file cleanup can proceed but directories stay.
        let work = volume.root.join("work");
        std::fs::create_dir_all(work.join(".identity")).unwrap();
        std::fs::create_dir_all(work.join("broken-clone")).unwrap();
        std::fs::write(
            work.join(".identity").join("broken-clone.json"),
            serde_json::json!({
                "protocol": super::super::PROTOCOL,
                "account": "fixture",
                "repository": volume.remote.to_string_lossy(),
                "container_id": "test-container",
                "revision": "0".repeat(40),
            })
            .to_string(),
        )
        .unwrap();

        let outcome = seat_reclaim(
            &volume.root,
            &args(24 * 3600, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.scratch_removed, 1, "{:?}", outcome);
        assert!(!cache.join("sta-6421").exists());
        assert!(unchecked_dir.exists());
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
            if let Some(output) = maintenance_idle_read(args) {
                return Ok((true, output));
            }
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

    fn maintenance_idle_read(args: &[&str]) -> Option<String> {
        match args.first().copied() {
            Some("exec") if matches!(args.get(2), Some(&"/usr/bin/mkdir" | &"/usr/bin/rm")) => {
                Some(String::new())
            }
            Some("exec") if args.ends_with(&["seat-reclaim-clock", "--with-boot-id"]) => Some(
                serde_json::json!({
                    "boot_id": super::super::docker::TEST_BOOT_ID,
                    "boot_ms": super::super::docker::fake_boot_millis(),
                })
                .to_string(),
            ),
            Some("inspect") => Some(serde_json::json!([maintenance_state()]).to_string()),
            Some("top") => Some(
                "PID COMMAND\n1 /usr/bin/tini -- /bin/sleep infinity\n2 /bin/sleep infinity\n"
                    .into(),
            ),
            _ => None,
        }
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
                docker::SeatReclaimDrive::walk(&maintenance_state(), workspace.path()),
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
            if let Some(output) = maintenance_idle_read(args) {
                return Ok(output);
            }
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
                docker::SeatReclaimDrive::walk(&maintenance_state(), workspace.path()),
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
            endpoint_skip(
                docker::seat_reclaim(
                    &config,
                    3600,
                    604_800,
                    2_592_000,
                    60,
                    &auth,
                    docker::SeatReclaimDrive::walk(&maintenance_state(), workspace.path()),
                ),
                image,
            )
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
                maintenance_state()["Id"].as_str().unwrap(),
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
            endpoint_skip(
                docker::seat_reclaim(
                    &config,
                    3600,
                    604_800,
                    2_592_000,
                    60,
                    &auth,
                    docker::SeatReclaimDrive::walk(&maintenance_state(), workspace.path()),
                ),
                image,
            )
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
            if let Some(output) = maintenance_idle_read(args) {
                return Ok((true, output));
            }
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
                docker::SeatReclaimDrive::walk(&maintenance_state(), workspace.path()),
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
                           worktree(s), 0 scratch entries, 0 tree(s), 0 clone(s) (0B) [agent-1=1.4s:skip(image), \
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

    #[test]
    fn admission_keeps_its_selected_clone_materialized_or_available_to_restore() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (target, target_record, _) = volume.additional_clone("selected");
        let (sibling, sibling_record, _) = volume.additional_clone("other");
        let now = Utc::now();
        for record in [&target_record, &sibling_record] {
            set_mtime(record, now - Duration::days(90));
        }
        let mut options = args(0, 0);
        options.admission_target = Some(PathBuf::from("work/selected"));
        let first =
            seat_reclaim(&volume.root, &options, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(first.trees_removed, 1);
        assert!(target.join("fixture").is_file());
        assert!(repository::is_tree_evicted(&sibling));

        // A prior walk could already have evicted the selected tree. Keep
        // its object store so normal preparation can restore it locally.
        repository::evict_working_tree(
            &target,
            &repository::working_tree_entries(&target).unwrap(),
        )
        .unwrap();
        for record in [&target_record, &sibling_record] {
            set_mtime(record, now - Duration::days(90));
        }
        let second =
            seat_reclaim(&volume.root, &options, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(second.clones_removed, 1);
        assert!(target.join(".git/objects").is_dir());
        assert!(!sibling.exists());
    }

    #[test]
    fn preparation_after_admission_eviction_preserves_worktree_and_index_edits() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, remote) = volume.additional_clone("sibling");
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(31));
        let mut options = args(0, 0);
        options.admission_target = Some("repo".into());
        let reclaim = |options: &SeatReclaimArgs| {
            seat_reclaim(&volume.root, options, &|_, _, _, _| PrAtHead::NoPr, now).unwrap()
        };
        assert_eq!(reclaim(&options).trees_removed, 1);

        std::fs::write(clone.join("fixture"), "staged draft").unwrap();
        raw_git(&clone, &["add", "fixture"]);
        std::fs::write(clone.join("fixture"), "more recent edit").unwrap();
        options.admission_target = Some("work/sibling".into());
        assert_eq!(reclaim(&options).clones_removed, 0);
        let prepare = repository::PrepareArgs {
            repository: remote.to_str().unwrap().into(),
            slug: Some("sibling".into()),
            ..volume.primary_args()
        };
        let result = repository::prepare(&volume.root, &prepare);
        assert_eq!(std::fs::read_to_string(clone.join("fixture")).unwrap(), "more recent edit");
        assert_eq!(raw_git(&clone, &["show", ":fixture"]), "staged draft");
        assert!(clone.join("src/lib.rs").is_file(), "missing indexed paths were restored");
        assert!(result.unwrap_err().to_string().contains("dirty"));
    }

    #[test]
    fn preparation_after_admission_eviction_retains_an_obstructing_parent() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, _, remote) = volume.additional_clone("sibling");
        repository::evict_working_tree(&clone, &repository::working_tree_entries(&clone).unwrap())
            .unwrap();
        // A new file occupies the directory Git needs to restore src/lib.rs.
        std::fs::write(clone.join("src"), "save this file").unwrap();
        let prepare = repository::PrepareArgs {
            repository: remote.to_str().unwrap().into(),
            slug: Some("sibling".into()),
            ..volume.primary_args()
        };
        let result = repository::prepare(&volume.root, &prepare);
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(clone.join("src")).unwrap(), "save this file");
        assert!(repository::is_tree_evicted(&clone), "incomplete restoration must be retried");
        std::fs::rename(clone.join("src"), volume.root.join("rescued")).unwrap();
        repository::prepare(&volume.root, &prepare).unwrap();
        assert!(clone.join("src/lib.rs").is_file());
    }

    #[test]
    fn bounded_admission_reaps_only_clean_finished_linked_worktrees() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let clean = volume.worktree("clean", true);
        let dirty = volume.worktree("dirty", true);
        std::fs::create_dir_all(dirty.join(".cache")).unwrap();
        std::fs::write(dirty.join(".cache/keep"), "untracked").unwrap();
        let mut options = args(0, 0);
        options.admission_target = Some(PathBuf::from("repo"));
        let outcome = seat_reclaim(
            &volume.root,
            &options,
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(10)),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.worktrees_removed, 1, "{outcome:?}");
        assert!(!clean.exists());
        assert!(dirty.join(".cache/keep").is_file());
    }

    // The enclosing checkout ignores this directory, so its own Git status
    // cannot reveal the other clone's registered worktree or its draft.
    fn nested_locked_checkout(owner: &Path, enclosing: &Path) -> PathBuf {
        let checkout = enclosing.join(".loom/worktrees/nested");
        raw_git(
            owner,
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                checkout.to_str().unwrap(),
            ],
        );
        std::fs::write(checkout.join("draft"), "unfinished work").unwrap();
        checkout
    }

    fn check_nested_checkout_during_clone_eviction(tree_evicted: bool) {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        std::fs::write(sibling.join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        if tree_evicted {
            repository::evict_working_tree(
                &sibling,
                &repository::working_tree_entries(&sibling).unwrap(),
            )
            .unwrap();
        }
        let nested = nested_locked_checkout(&volume.repo(), &sibling);
        assert!(repository::worktree_status(&sibling).unwrap().is_empty());
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(90));
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let outcome =
            seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!((outcome.trees_removed, outcome.clones_removed), (0, 0), "{outcome:?}");
        let reasons = if tree_evicted {
            &outcome.clones_preserved
        } else {
            &outcome.trees_preserved
        };
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("contains another registered worktree")),
            "{outcome:?}"
        );
        assert_eq!(repository::is_tree_evicted(&sibling), tree_evicted);
        assert!(record.is_file());
        assert_eq!(std::fs::read_to_string(nested.join("draft")).unwrap(), "unfinished work");
    }

    #[test]
    fn admission_preserves_a_nested_checkout_during_tree_eviction() {
        check_nested_checkout_during_clone_eviction(false);
    }

    #[test]
    fn admission_preserves_a_nested_checkout_during_whole_clone_removal() {
        check_nested_checkout_during_clone_eviction(true);
    }

    #[test]
    fn reclaim_retains_worktree_private_refs_and_their_object_database() {
        let _fork = super::super::tests::fork_guard();
        for admission in [true, false] {
            let volume = Volume::new();
            let (sibling, record, remote) = volume.additional_clone("sibling");
            let checkout = sibling.join(".loom/worktrees/private");
            raw_git(
                &sibling,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feature/private",
                    checkout.to_str().unwrap(),
                ],
            );
            raw_git(&checkout, &["push", "origin", "feature/private"]);
            raw_git(&sibling, &["fetch", "origin"]);
            std::fs::write(sibling.join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
            std::fs::write(checkout.join("draft"), "only copy of a private note").unwrap();
            let blob = raw_git(&checkout, &["hash-object", "-w", "draft"]);
            raw_git(&checkout, &["update-ref", "refs/worktree/saved-note", &blob]);
            std::fs::remove_file(checkout.join("draft")).unwrap();
            assert!(repository::worktree_status(&checkout).unwrap().is_empty());
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(&remote)
                .args(["cat-file", "-e", &blob])
                .output()
                .unwrap()
                .status
                .code()
                .is_some_and(|code| code != 0));

            let now = Utc::now();
            let mut settings = args(0, 0);
            if admission {
                settings.admission_target = Some("repo".into());
            }
            set_mtime(&record, now - Duration::days(35));
            for _ in 0..2 {
                let result = seat_reclaim(
                    &volume.root,
                    &settings,
                    &|_, _, _, _| PrAtHead::Merged((now - Duration::days(1)).to_rfc3339()),
                    now,
                )
                .unwrap();
                assert!(result.inspection_error.is_none(), "{result:?}");
                assert_eq!(
                    (result.worktrees_removed, result.trees_removed, result.clones_removed),
                    (0, 0, 0),
                    "{result:?}"
                );
                assert!(
                    result
                        .preserved
                        .iter()
                        .any(|r| r == "worktree contains private Git refs"),
                    "{result:?}"
                );
                assert_eq!(
                    raw_git(&checkout, &["cat-file", "blob", "refs/worktree/saved-note"]),
                    "only copy of a private note"
                );
            }

            // Once the named private work is explicitly cleared, ordinary
            // merged-worktree and clone reclamation can proceed.
            raw_git(&checkout, &["update-ref", "-d", "refs/worktree/saved-note"]);
            let result = seat_reclaim(
                &volume.root,
                &settings,
                &|_, _, _, _| PrAtHead::Merged((now - Duration::days(1)).to_rfc3339()),
                now,
            )
            .unwrap();
            assert_eq!(result.worktrees_removed, 1, "{result:?}");
            assert_eq!(result.trees_removed, 1, "{result:?}");
        }
    }

    #[test]
    fn interrupted_worktree_removal_preserves_private_refs_and_clone_objects() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        let checkout = sibling.join(".loom/worktrees/private");
        raw_git(
            &sibling,
            &[
                "worktree",
                "add",
                "-b",
                "feature/private",
                checkout.to_str().unwrap(),
            ],
        );
        raw_git(&checkout, &["push", "origin", "feature/private"]);
        raw_git(&sibling, &["fetch", "origin"]);
        std::fs::write(checkout.join("draft"), "only copy of the draft").unwrap();
        let blob = raw_git(&checkout, &["hash-object", "-w", "draft"]);
        raw_git(&checkout, &["update-ref", "refs/worktree/saved-note", &blob]);
        std::fs::remove_file(checkout.join("draft")).unwrap();

        // Simulate a crash just after an older worker detached the admin
        // directory, when the shared object database no longer sees its ref.
        let admin = repository::linked_worktree_admin(&volume.root, &sibling, &checkout).unwrap();
        std::fs::rename(&checkout, admin.join("loom-reclaimed-tree")).unwrap();
        let slot = volume
            .root
            .join(".loom-worktree-removals")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::File::create_new(slot.join("loom-worktree-removal-v1")).unwrap();
        std::fs::rename(admin, slot.join("detached")).unwrap();
        repository::evict_working_tree(
            &sibling,
            &repository::working_tree_entries(&sibling).unwrap(),
        )
        .unwrap();
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(35));
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());

        for _ in 0..2 {
            let result =
                seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
            assert_eq!(result.clones_removed, 0, "{result:?}");
            assert!(result
                .inspection_error
                .as_deref()
                .is_some_and(|e| e.contains("private Git refs")));
            assert_eq!(
                std::fs::read_to_string(slot.join("detached/refs/worktree/saved-note"))
                    .unwrap()
                    .trim(),
                blob
            );
            assert_eq!(raw_git(&sibling, &["cat-file", "blob", &blob]), "only copy of the draft");
        }
    }

    #[test]
    fn reclaim_removes_idle_clone_with_verified_origin_annotation() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, remote) = volume.additional_clone("sibling");
        raw_git(&remote, &["tag", "-a", "release", "-m", "published release"]);
        raw_git(&sibling, &["fetch", "origin", "--tags"]);
        let published = raw_git(&remote, &["rev-parse", "refs/tags/release"]);
        assert_eq!(raw_git(&sibling, &["rev-parse", "refs/tags/release"]), published);
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(35));
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let reclaim =
            || seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(reclaim().trees_removed, 1);

        // Without a readable origin advertisement, the fetched tag alone
        // does not prove that its annotation is currently published.
        let unavailable = remote.with_extension("unavailable");
        std::fs::rename(&remote, &unavailable).unwrap();
        let uncertain = reclaim();
        assert_eq!(uncertain.clones_removed, 0, "{uncertain:?}");
        assert!(uncertain.inspection_error.is_some(), "{uncertain:?}");
        assert!(sibling.is_dir());
        std::fs::rename(&unavailable, &remote).unwrap();

        // The same tag name and peeled commit do not publish a new annotation.
        raw_git(&sibling, &["tag", "-f", "-a", "release", "-m", "local annotation"]);
        assert_ne!(raw_git(&sibling, &["rev-parse", "refs/tags/release"]), published);
        let retained = reclaim();
        assert_eq!(retained.clones_removed, 0, "{retained:?}");
        assert_eq!(retained.clones_preserved, ["unpushed objects on local refs (work/sibling)"]);

        raw_git(&sibling, &["fetch", "origin", "+refs/tags/release:refs/tags/release"]);
        assert_eq!(raw_git(&sibling, &["rev-parse", "refs/tags/release"]), published);
        let removed = reclaim();
        assert_eq!(removed.clones_removed, 1, "{removed:?}");
        assert!(!sibling.exists());
    }

    #[test]
    fn admission_preserves_a_clone_with_an_unpublished_tagged_commit() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        raw_git(&sibling, &["switch", "--detach", "origin/main"]);
        let draft =
            crate::test_git_helpers::commit_file(&sibling, "draft", "unpublished work", "draft");
        raw_git(&sibling, &["tag", "-a", "draft", "-m", "keep the draft"]);
        raw_git(&sibling, &["switch", "--detach", "origin/main"]);
        let tagged_commit =
            || raw_git(&sibling, &["rev-parse", "--verify", "refs/tags/draft^{commit}"]);
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let now = Utc::now();
        let reclaim =
            || seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        set_mtime(&record, now - Duration::days(10));
        let first = reclaim();
        assert_eq!(first.trees_removed, 1, "{first:?}");
        assert_eq!(tagged_commit(), draft);

        set_mtime(&record, now - Duration::days(31));
        let second = reclaim();
        assert_eq!(second.clones_removed, 0, "{second:?}");
        assert_eq!(second.clones_preserved, ["unpushed objects on local refs (work/sibling)"]);
        assert_eq!(tagged_commit(), draft);
        assert!(record.is_file());

        raw_git(
            &sibling,
            &[
                "push",
                "origin",
                "refs/tags/draft^{commit}:refs/heads/saved-draft",
            ],
        );
        raw_git(&sibling, &["fetch", "origin"]);
        assert_eq!(reclaim().clones_removed, 0, "the local tag annotation is still unpublished");
        raw_git(&sibling, &["tag", "-d", "draft"]);
        let published = reclaim();
        assert_eq!(published.clones_removed, 1, "{published:?}");
    }

    #[test]
    fn whole_clone_reclaim_checks_blob_and_tree_tags_against_origin_objects() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (clone, record, remote) = volume.additional_clone("sibling");
        std::fs::write(clone.join("draft"), "only copy").unwrap();
        raw_git(&clone, &["add", "draft"]);
        let tree = raw_git(&clone, &["write-tree"]);
        let blob = raw_git(&clone, &["rev-parse", ":draft"]);
        raw_git(&clone, &["tag", "draft-blob", &blob]);
        raw_git(&clone, &["tag", "draft-tree", &tree]);
        raw_git(&clone, &["reset", "--", "draft"]);
        std::fs::remove_file(clone.join("draft")).unwrap();
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(31));
        let mut options = args(0, 0);
        options.admission_target = Some("repo".into());
        let reclaim =
            || seat_reclaim(&volume.root, &options, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert_eq!(reclaim().trees_removed, 1);
        assert_eq!(reclaim().clones_removed, 0);
        assert_eq!(raw_git(&clone, &["show", "draft-blob"]), "only copy");

        raw_git(&clone, &["tag", "-d", "draft-blob"]);
        raw_git(&clone, &["repack", "-adb"]);
        assert_eq!(reclaim().clones_removed, 0, "the tree tag alone retains the clone");
        assert_eq!(raw_git(&clone, &["show", "draft-tree:draft"]), "only copy");
        raw_git(&clone, &["tag", "draft-blob", &blob]);
        raw_git(&clone, &["tag", "-d", "draft-tree"]);
        assert_eq!(reclaim().clones_removed, 0, "the blob tag alone retains the clone");

        raw_git(&clone, &["tag", "draft-tree", &tree]);
        crate::test_git_helpers::commit_file(&remote, "draft", "only copy", "publish the draft");
        raw_git(&clone, &["fetch", "origin"]);
        assert_eq!(raw_git(&clone, &["rev-parse", "origin/main^{tree}"]), tree);
        assert_eq!(reclaim().clones_removed, 1, "origin now reaches both objects");
    }

    #[test]
    fn admission_preserves_a_paused_rebase_and_its_autostash() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        raw_git(&sibling, &["switch", "-c", "topic"]);
        crate::test_git_helpers::commit_file(&sibling, "topic", "published", "topic");
        raw_git(&sibling, &["push", "origin", "topic"]);
        raw_git(&sibling, &["fetch", "origin"]);
        let draft = b"uncommitted edit saved only by the rebase";
        std::fs::write(sibling.join("fixture"), draft).unwrap();
        raw_git(
            &sibling,
            &[
                "-c",
                "sequence.editor=sed -i.bak s/^pick/edit/",
                "rebase",
                "-i",
                "--autostash",
                "HEAD^",
            ],
        );
        let autostash = sibling.join(".git/rebase-merge/autostash");
        let saved = std::fs::read_to_string(&autostash).unwrap();
        assert_eq!(
            raw_git(&sibling, &["show", &format!("{}:fixture", saved.trim())]).as_bytes(),
            draft
        );
        assert!(raw_git(&sibling, &["status", "--porcelain"]).is_empty());
        assert!(raw_git(&sibling, &["stash", "list"]).is_empty());
        assert_eq!(repository::ahead_of_origin(&sibling, "HEAD").unwrap(), 0);

        let now = Utc::now();
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let reclaim =
            || seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        set_mtime(&record, now - Duration::days(10));
        let eviction = reclaim();
        assert_eq!(eviction.trees_removed, 0, "{eviction:?}");
        assert_eq!(eviction.trees_preserved, ["Git operation in progress (work/sibling)"]);
        assert!(sibling.join("fixture").is_file());

        // Model an older eviction interrupted after it wrote the marker.
        let marker = sibling.join(repository::TREE_EVICTED_MARKER);
        std::fs::write(&marker, "1\n").unwrap();
        set_mtime(&record, now - Duration::days(31));
        let removal = reclaim();
        assert_eq!(removal.clones_removed, 0, "{removal:?}");
        assert_eq!(removal.clones_preserved, ["Git operation in progress (work/sibling)"]);
        assert_eq!(std::fs::read_to_string(&autostash).unwrap(), saved);

        std::fs::remove_file(marker).unwrap();
        raw_git(&sibling, &["rebase", "--continue"]);
        assert_eq!(std::fs::read(sibling.join("fixture")).unwrap(), draft);
        assert!(!autostash.exists());
    }

    #[test]
    fn admission_removes_a_clean_clone_beside_an_unverifiable_prior_removal() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, remote) = volume.additional_clone("sibling");
        let draft = sibling.join("draft");
        std::fs::write(&draft, b"recoverable prior work").unwrap();
        let blob = raw_git(&sibling, &["hash-object", "-w", "draft"]);
        repository::evict_working_tree(
            &sibling,
            &repository::working_tree_entries(&sibling).unwrap(),
        )
        .unwrap();
        let staged = volume.root.join("work/.removing-sibling");
        std::fs::rename(&sibling, &staged).unwrap();
        std::fs::remove_file(staged.join(".git/HEAD")).unwrap();
        std::fs::remove_file(&record).unwrap();
        let object = staged
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        let saved = std::fs::read(&object).unwrap();

        repository::prepare(
            &volume.root,
            &repository::PrepareArgs {
                repository: remote.to_str().unwrap().into(),
                slug: Some("sibling".into()),
                ..volume.primary_args()
            },
        )
        .unwrap();
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(31));
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let reclaim =
            || seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();

        let eviction = reclaim();
        assert_eq!(eviction.trees_removed, 1, "{eviction:?}");
        let removal = reclaim();
        assert_eq!(removal.clones_removed, 1, "{removal:?}");
        assert!(!sibling.exists());
        assert!(!record.exists());
        assert_eq!(std::fs::read(object).unwrap(), saved);
    }

    #[test]
    fn admission_retains_staged_removal_with_an_unpublished_tag() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        raw_git(&sibling, &["switch", "--detach", "origin/main"]);
        let draft =
            crate::test_git_helpers::commit_file(&sibling, "draft", "unpublished work", "draft");
        raw_git(&sibling, &["tag", "saved-draft"]);
        raw_git(&sibling, &["checkout", "--detach", "origin/main"]);
        repository::evict_working_tree(
            &sibling,
            &repository::working_tree_entries(&sibling).unwrap(),
        )
        .unwrap();
        let staged = volume.root.join("work/.removing-sibling");
        std::fs::rename(&sibling, &staged).unwrap();
        std::fs::remove_file(record).unwrap();

        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let reclaim = || {
            seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, Utc::now()).unwrap()
        };
        reclaim();
        assert!(staged.is_dir(), "the only copy of a tagged draft was purged");
        assert_eq!(raw_git(&staged, &["rev-parse", "saved-draft"]), draft);

        // A partial removal can already have unlinked the tag itself.
        raw_git(&staged, &["tag", "-d", "saved-draft"]);
        let partial = reclaim();
        assert_eq!(
            partial.clones_preserved,
            ["staged clone has unreachable objects (work/.removing-sibling)"]
        );
        assert_eq!(raw_git(&staged, &["cat-file", "-t", &draft]), "commit");
        raw_git(&staged, &["tag", "saved-draft", &draft]);

        raw_git(&staged, &["push", "origin", "saved-draft:refs/heads/published"]);
        raw_git(&staged, &["fetch", "origin"]);
        let after = reclaim();
        assert!(!staged.exists(), "{after:?}");
        assert!(after.clone_bytes > 0);
    }

    #[test]
    fn admission_retains_tracked_edits_hidden_by_index_flags() {
        let _fork = super::super::tests::fork_guard();
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let volume = Volume::new();
            let (sibling, record, _) = volume.additional_clone("sibling");
            raw_git(&sibling, &["update-index", flag, "fixture"]);
            let edited = b"local work hidden from status";
            std::fs::write(sibling.join("fixture"), edited).unwrap();
            assert!(raw_git(&sibling, &["status", "--porcelain"]).is_empty());
            let now = Utc::now();
            set_mtime(&record, now - Duration::days(10));
            let mut settings = args(0, 0);
            settings.admission_target = Some("repo".into());
            let outcome =
                seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
            assert_eq!(outcome.trees_removed, 0, "{flag}: {outcome:?}");
            assert_eq!(std::fs::read(sibling.join("fixture")).unwrap(), edited);
        }
    }

    #[test]
    fn admission_preserves_the_bare_repository_of_a_locked_checkout() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        std::fs::write(sibling.join(".git/info/exclude"), "/ignored/\n").unwrap();
        raw_git(
            &sibling,
            &[
                "clone",
                "--bare",
                volume.remote.to_str().unwrap(),
                "ignored/store",
            ],
        );
        let bare = sibling.join("ignored/store");
        let checkout = volume.root.join("locked-checkout");
        raw_git(
            &bare,
            &[
                "worktree",
                "add",
                "--lock",
                "-b",
                "draft",
                checkout.to_str().unwrap(),
            ],
        );
        let draft =
            crate::test_git_helpers::commit_file(&checkout, "draft", "unpublished work", "draft");
        assert!(repository::worktree_status(&sibling).unwrap().is_empty());

        let now = Utc::now();
        set_mtime(&record, now - Duration::days(90));
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let outcome =
            seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(raw_git(&checkout, &["rev-parse", "--verify", "HEAD^{commit}"]), draft);
        assert!(raw_git(&bare, &["worktree", "list", "--porcelain"])
            .lines()
            .any(|line| line == "locked" || line.starts_with("locked ")));
        assert_eq!(outcome.trees_removed, 0, "{outcome:?}");
    }

    #[test]
    fn admission_preserves_submodule_drafts_and_git_data_during_clone_eviction() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (populated, populated_record, _) = volume.additional_clone("populated-submodule");
        let (evicted, evicted_record, _) = volume.additional_clone("evicted-submodule");
        let (empty, empty_record, _) = volume.additional_clone("empty-submodule");
        let module = "nested submodule";
        let now = Utc::now();
        for (clone, record) in [
            (&populated, &populated_record),
            (&evicted, &evicted_record),
            (&empty, &empty_record),
        ] {
            raw_git(clone, &["switch", "-c", "fixture-submodule"]);
            raw_git(
                clone,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    volume.remote.to_str().unwrap(),
                    module,
                ],
            );
            raw_git(
                clone,
                &[
                    "config",
                    "-f",
                    ".gitmodules",
                    &format!("submodule.{module}.ignore"),
                    "untracked",
                ],
            );
            raw_git(clone, &["add", ".gitmodules"]);
            raw_git(clone, &["commit", "-m", "register submodule"]);
            raw_git(clone, &["push", "origin", "HEAD"]);
            raw_git(clone, &["fetch", "origin"]);
            set_mtime(record, now - Duration::days(40));
        }
        // Match a genuinely uninitialized clone: checkout has an empty
        // gitlink directory and no local submodule Git data.
        raw_git(&empty, &["submodule", "deinit", "--", module]);
        std::fs::remove_dir_all(empty.join(".git/modules")).unwrap();
        // An old-form submodule stores its Git directory inside the checkout.
        // Exercise the gitlink check independently of the .git/modules gate.
        let populated_checkout = populated.join(module);
        let populated_admin = populated.join(".git/modules");
        raw_git(&populated_checkout, &["config", "--unset", "core.worktree"]);
        std::fs::remove_file(populated_checkout.join(".git")).unwrap();
        std::fs::rename(populated_admin.join(module), populated_checkout.join(".git")).unwrap();
        std::fs::remove_dir(populated_admin).unwrap();
        let draft = populated.join(module).join("draft.txt");
        std::fs::write(&draft, "local draft").unwrap();
        let module_checkout = evicted.join(module);
        raw_git(&module_checkout, &["switch", "-c", "local-draft"]);
        configure(&module_checkout);
        std::fs::write(module_checkout.join("draft.txt"), "local commit").unwrap();
        raw_git(&module_checkout, &["add", "draft.txt"]);
        raw_git(&module_checkout, &["commit", "-m", "unpublished draft"]);
        let tip = raw_git(&module_checkout, &["rev-parse", "HEAD"]);
        raw_git(&evicted, &["-c", "protocol.file.allow=always", "submodule", "update"]);
        for clone in [&populated, &evicted, &empty] {
            assert!(repository::worktree_status(clone).unwrap().is_empty());
        }
        // Simulate a tree evicted by an earlier daemon, leaving only .git.
        repository::evict_working_tree(
            &evicted,
            &repository::working_tree_entries(&evicted).unwrap(),
        )
        .unwrap();

        let mut options = args_with_windows(
            3600,
            DEFAULT_CLONE_MAX_AGE_SECS,
            DEFAULT_CLONE_REMOVE_AFTER_SECS,
            3600,
        );
        options.admission_target = Some(PathBuf::from("repo"));
        let reclaim =
            || seat_reclaim(&volume.root, &options, &|_, _, _, _| PrAtHead::NoPr, now).unwrap();
        let first = reclaim();
        assert_eq!(first.trees_removed, 1, "{first:?}");
        assert_eq!(first.trees_preserved, ["contains submodule data (work/populated-submodule)"]);
        assert!(repository::is_tree_evicted(&empty));
        assert_eq!(std::fs::read_to_string(&draft).unwrap(), "local draft");

        let second = reclaim();
        assert_eq!(second.clones_removed, 1, "{second:?}");
        assert_eq!(second.clones_preserved, ["contains submodule data (work/evicted-submodule)"]);
        assert!(!empty.exists());
        assert_eq!(
            raw_git(
                &evicted,
                &[
                    "--git-dir",
                    evicted.join(".git/modules").join(module).to_str().unwrap(),
                    "--work-tree",
                    ".",
                    "rev-parse",
                    "refs/heads/local-draft"
                ]
            ),
            tip,
        );
    }

    #[test]
    fn admission_and_preparation_preserve_a_nested_checkout_in_a_finished_worktree() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, _, _) = volume.additional_clone("sibling");
        let parent = volume.worktree("parent", true);
        let leaf = volume.worktree("leaf", true);
        std::fs::write(volume.repo().join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        let nested = nested_locked_checkout(&sibling, &parent);
        assert!(repository::worktree_status(&parent).unwrap().is_empty());

        let mut settings = args(0, 3600);
        settings.admission_target = Some("repo".into());
        let outcome = seat_reclaim(
            &volume.root,
            &settings,
            &|_, _, branch, _| {
                if branch == "feature/parent" {
                    PrAtHead::Merged(merged_days_ago(30))
                } else {
                    PrAtHead::Open
                }
            },
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.worktrees_removed, 0, "{outcome:?}");
        assert!(outcome
            .preserved
            .iter()
            .any(|r| r == "contains another registered worktree"));
        assert!(nested.join("draft").exists());

        let prepared = repository::prepare_with_pr_lookup(
            &volume.root,
            &volume.primary_args(),
            &|_, _, _, _| true,
            volume._temp.path(),
        )
        .unwrap();
        assert_eq!(prepared.reaped, [leaf.to_str().unwrap()]);
        assert!(!leaf.exists());
        assert_eq!(std::fs::read_to_string(nested.join("draft")).unwrap(), "unfinished work");
        assert!(repository::worktree_entries(&sibling)
            .unwrap()
            .iter()
            .any(|w| w.locked && w.path == nested));
    }

    #[test]
    fn admission_and_preparation_preserve_deinitialized_submodule_history() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        std::fs::write(volume.repo().join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        let parent = volume.worktree("finished", true);
        raw_git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                volume.remote.to_str().unwrap(),
                "module",
            ],
        );
        raw_git(&parent, &["commit", "-m", "register submodule"]);
        raw_git(&parent, &["push", "origin", "HEAD"]);
        let module = parent.join("module");
        let admin = raw_git(&module, &["rev-parse", "--absolute-git-dir"]);
        raw_git(&module, &["switch", "-c", "draft"]);
        let draft =
            crate::test_git_helpers::commit_file(&module, "draft", "unpublished work", "draft");
        raw_git(&parent, &["submodule", "deinit", "--force", "--", "module"]);
        assert!(repository::worktree_status(&parent).unwrap().is_empty());
        let read_draft = || {
            raw_git(
                &volume.repo(),
                &[
                    "--git-dir",
                    &admin,
                    "--work-tree",
                    ".",
                    "rev-parse",
                    "--verify",
                    "refs/heads/draft^{commit}",
                ],
            )
        };

        // The same gitlink in a never-initialized checkout owns no local data.
        let empty = volume.root.join("uninitialized");
        raw_git(
            &parent,
            &[
                "worktree",
                "add",
                "-b",
                "uninitialized",
                empty.to_str().unwrap(),
            ],
        );
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let outcome = seat_reclaim(
            &volume.root,
            &settings,
            &|_, _, branch, _| {
                if branch == "feature/finished" {
                    PrAtHead::Merged(merged_days_ago(30))
                } else {
                    PrAtHead::Open
                }
            },
            Utc::now(),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert_eq!(outcome.worktrees_removed, 0, "{outcome:?}");
        assert_eq!(read_draft(), draft);
        let prepared = repository::prepare_with_pr_lookup(
            &volume.root,
            &volume.primary_args(),
            &|_, _, _, _| true,
            volume._temp.path(),
        )
        .unwrap();
        assert_eq!(read_draft(), draft);
        assert_eq!(prepared.reaped, [empty.to_str().unwrap()]);
        assert!(parent.exists());
    }

    #[test]
    fn admission_and_preparation_preserve_checkouts_registered_by_a_submodule() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (owner, _, _) = volume.additional_clone("owner");
        raw_git(
            &owner,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                volume.remote.to_str().unwrap(),
                "module",
            ],
        );
        let module = owner.join("module");
        let scratch = volume.root.join("cache/judge-42");
        let (idle, idle_record, _) = volume.additional_clone("idle");
        let (evicted, evicted_record, _) = volume.additional_clone("evicted");
        let merged = volume.worktree("merged", true);
        let finished = volume.worktree("finished", true);
        for repo in [&volume.repo(), &idle, &evicted] {
            std::fs::write(repo.join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        }
        repository::evict_working_tree(
            &evicted,
            &repository::working_tree_entries(&evicted).unwrap(),
        )
        .unwrap();

        // Simulate interrupted removals staged by an older worker. Both
        // residue sweeps run in this same admission.
        let staged_clone = volume.root.join("work/.removing-old");
        let slot = volume
            .root
            .join(".loom-worktree-removals")
            .join(uuid::Uuid::new_v4().to_string());
        let staged_tree = slot.join("detached/loom-reclaimed-tree");
        std::fs::create_dir_all(staged_clone.join(".git")).unwrap();
        std::fs::create_dir_all(&staged_tree).unwrap();
        std::fs::write(slot.join("loom-worktree-removal-v1"), "").unwrap();

        let checkouts = [
            &scratch,
            &idle,
            &evicted,
            &merged,
            &finished,
            &staged_clone,
            &staged_tree,
        ]
        .map(|parent| nested_locked_checkout(&module, parent));
        let now = Utc::now();
        for path in [&scratch, &idle_record, &evicted_record] {
            set_mtime(path, now - Duration::days(90));
        }
        let mut settings = args(3600, 0);
        settings.admission_target = Some("repo".into());
        let outcome = seat_reclaim(
            &volume.root,
            &settings,
            &|_, _, branch, _| {
                if branch == "feature/merged" {
                    PrAtHead::Merged(merged_days_ago(30))
                } else {
                    PrAtHead::Open
                }
            },
            now,
        )
        .unwrap();

        let prepared = repository::prepare_with_pr_lookup(
            &volume.root,
            &volume.primary_args(),
            &|_, _, _, _| true,
            volume._temp.path(),
        )
        .unwrap();
        assert!(outcome.inspection_error.is_none(), "{outcome:?}");
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert!(prepared.reaped.is_empty(), "{prepared:?}");
        assert!(!repository::is_tree_evicted(&idle));
        assert!(evicted_record.is_file());
        for checkout in checkouts {
            assert_eq!(std::fs::read_to_string(checkout.join("draft")).unwrap(), "unfinished work");
        }
    }

    #[test]
    fn admission_reaps_an_eligible_parent_after_its_registered_child() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, _, _) = volume.additional_clone("sibling");
        let parent = volume.root.join("finished-parent");
        let child = parent.join("child");
        raw_git(&sibling, &["worktree", "add", "-b", "parent", parent.to_str().unwrap()]);
        // The pass visits the primary clone, which owns the child, first.
        raw_git(&volume.repo(), &["worktree", "add", "-b", "child", child.to_str().unwrap()]);
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let outcome = seat_reclaim(
            &volume.root,
            &settings,
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(30)),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.worktrees_removed, 2, "{outcome:?}");
        assert!(!parent.exists());
    }

    #[test]
    fn incomplete_volume_inventory_preserves_eviction_and_preparation_candidates() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let (sibling, record, _) = volume.additional_clone("sibling");
        let finished = volume.worktree("finished", true);
        std::fs::write(volume.repo().join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        let now = Utc::now();
        set_mtime(&record, now - Duration::days(90));
        // This unrecorded clone cannot itself be reclaimed, but could own
        // checkouts under either candidate. Its Git inventory is unreadable.
        let broken = volume.root.join("work/broken/.git");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("worktrees"), "invalid registration directory").unwrap();
        let mut settings = args(0, 0);
        settings.admission_target = Some("repo".into());
        let outcome =
            seat_reclaim(&volume.root, &settings, &|_, _, _, _| PrAtHead::Open, now).unwrap();
        assert!(outcome.inspection_error.is_some());
        assert_eq!(outcome.trees_removed, 0);
        assert!(sibling.join("fixture").is_file());

        let prepared = repository::prepare_with_pr_lookup(
            &volume.root,
            &volume.primary_args(),
            &|_, _, _, _| true,
            volume._temp.path(),
        )
        .unwrap();
        assert!(prepared.reaped.is_empty());
        assert!(finished.join("finished").is_file());
    }

    #[test]
    fn admission_and_periodic_reclaim_preserve_populated_submodules_only() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let _fork = super::super::tests::fork_guard();
        for admission in [false, true] {
            let volume = Volume::new();
            let empty = volume.worktree("uninitialized", false);
            let populated = volume.worktree("populated", false);
            let tip = raw_git(&volume.remote, &["rev-parse", "HEAD"]);
            let submodule = "nested submodule";
            let remote = volume.remote.to_str().unwrap();
            for checkout in [&empty, &populated] {
                raw_git(
                    checkout,
                    &[
                        "config",
                        "-f",
                        ".gitmodules",
                        "submodule.fixture.path",
                        submodule,
                    ],
                );
                raw_git(
                    checkout,
                    &[
                        "config",
                        "-f",
                        ".gitmodules",
                        "submodule.fixture.url",
                        remote,
                    ],
                );
                std::fs::write(checkout.join(OsStr::from_bytes(b"tracked-\xff")), "data").unwrap();
                raw_git(checkout, &["add", "--all"]);
                raw_git(
                    checkout,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("160000,{},{}", tip.trim(), submodule),
                    ],
                );
                raw_git(checkout, &["commit", "-m", "declare submodule"]);
                raw_git(checkout, &["push", "origin", "HEAD"]);
                raw_git(checkout, &["fetch", "origin"]);
            }
            std::fs::create_dir(empty.join(submodule)).unwrap();
            raw_git(
                &populated,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "update",
                    "--init",
                ],
            );
            assert!(repository::worktree_status(&empty).unwrap().is_empty());
            assert!(repository::worktree_status(&populated).unwrap().is_empty());

            let mut options = args(0, 0);
            options.admission_target = admission.then(|| PathBuf::from("repo"));
            let outcome = seat_reclaim(
                &volume.root,
                &options,
                &|_, _, _, _| PrAtHead::Merged(merged_days_ago(10)),
                Utc::now(),
            )
            .unwrap();
            assert_eq!(outcome.worktrees_removed, 1, "admission={admission}: {outcome:?}");
            assert_eq!(
                outcome.preserved,
                ["contains another Git checkout"],
                "admission={admission}: {outcome:?}"
            );
            assert!(!empty.exists());
            assert!(populated.join(submodule).join("fixture").is_file());
        }
    }

    #[test]
    fn periodic_reclaim_preserves_unmarked_worktrees_in_the_removal_directory() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let staging = volume.root.join(".loom-worktree-removals");
        std::fs::create_dir(&staging).unwrap();
        let existing = staging.join(uuid::Uuid::new_v4().to_string());
        raw_git(
            &volume.repo(),
            &[
                "worktree",
                "add",
                "--lock",
                "--detach",
                existing.to_str().unwrap(),
            ],
        );
        std::fs::write(existing.join("untracked"), "operator data").unwrap();

        let outcome = seat_reclaim(
            &volume.root,
            &args(0, 0),
            &|_, _, _, _| PrAtHead::Merged(merged_days_ago(10)),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(outcome.worktrees_removed, 0, "{outcome:?}");
        assert!(outcome
            .preserved
            .iter()
            .any(|reason| reason == "worktree locked (in use)"));
        assert_eq!(std::fs::read_to_string(existing.join("untracked")).unwrap(), "operator data");
    }

    #[test]
    fn interrupted_git_status_leaves_no_index_lock_for_real_preparation() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use std::time::Duration as StdDuration;

        const CHECKOUT: &str = "LOOM_TEST_CANCELLED_GIT_STATUS_CHECKOUT";
        if let Some(checkout) = std::env::var_os(CHECKOUT) {
            repository::worktree_status(Path::new(&checkout)).unwrap();
            panic!("the fsmonitor fixture should be interrupted");
        }
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let hook = volume._temp.path().join("fsmonitor");
        std::fs::write(
            &hook,
            r#"#!/bin/sh
printf '%s\n' "${GIT_OPTIONAL_LOCKS:-unset}" > "$0.seen"
exec sleep 15
"#,
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        raw_git(&volume.repo(), &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.env(CHECKOUT, volume.repo()).args([
            "--exact",
            "tokens_pool::private_workspace::seat_reclaim::tests::interrupted_git_status_leaves_no_index_lock_for_real_preparation",
        ]);
        assert!(matches!(
            crate::proc_exec::run_bounded(child, StdDuration::from_secs(1)).unwrap(),
            crate::proc_exec::Completion::TimedOut { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(hook.with_extension("seen"))
                .unwrap()
                .trim(),
            "0"
        );
        assert!(!volume.repo().join(".git/index.lock").exists());
        raw_git(&volume.repo(), &["config", "--unset", "core.fsmonitor"]);
        let prepare = repository::PrepareArgs {
            account: "fixture".into(),
            repository: volume.remote.to_string_lossy().into_owned(),
            base: "main".into(),
            container_id: "test-container".into(),
            branch: None,
            slug: None,
            mirror_objects: None,
        };
        repository::prepare(&volume.root, &prepare).unwrap();
    }

    #[test]
    fn preparation_recovers_an_interrupted_admission_worktree_removal() {
        let _fork = super::super::tests::fork_guard();
        let volume = Volume::new();
        let removed = volume.worktree("reclaimed", true);
        let preserved = volume.worktree("still-live", true);
        std::fs::write(volume.repo().join(".git/info/exclude"), "/.loom/worktrees/\n").unwrap();
        let git_dir = raw_git(&removed, &["rev-parse", "--absolute-git-dir"]);
        let admin = Path::new(git_dir.trim());
        // Crash just after the bounded worker's first atomic rename.
        std::fs::rename(&removed, admin.join("loom-reclaimed-tree")).unwrap();
        assert!(repository::worktree_entries(&volume.repo())
            .unwrap()
            .iter()
            .any(|entry| entry.path == removed));
        let prepare = repository::PrepareArgs {
            account: "fixture".into(),
            repository: volume.remote.to_string_lossy().into_owned(),
            base: "main".into(),
            container_id: "test-container".into(),
            branch: Some("feature/reclaimed".into()),
            slug: None,
            mirror_objects: None,
        };
        repository::prepare(&volume.root, &prepare).unwrap();
        assert!(!admin.exists());
        assert!(preserved.join("still-live").is_file());
        assert_eq!(
            repository::current_branch(&volume.repo())
                .unwrap()
                .as_deref(),
            Some("feature/reclaimed")
        );
        // Cancellation during the recursive delete can remove the Git
        // backreferences. The ownership marker outside the payload survives.
        let staging = volume.root.join(".loom-worktree-removals");
        let slot = staging.read_dir().unwrap().next().unwrap().unwrap().path();
        std::fs::remove_file(slot.join("detached/gitdir")).unwrap();
        std::fs::remove_file(slot.join("detached/loom-reclaimed-tree/.git")).unwrap();
        repository::sweep_worktree_removals(&volume.root).unwrap();
        assert_eq!(staging.read_dir().unwrap().count(), 0);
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

        let outcome = seat_reclaim(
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
        let second = seat_reclaim(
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
        let outcome = seat_reclaim(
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
            seat_reclaim(&volume.root, &args_with_clone_age(24 * 3600, 1, 3600), &lookup, now)
                .unwrap();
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
        let outcome = seat_reclaim(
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
        let first = seat_reclaim(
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
        let held = seat_reclaim(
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
        let second = seat_reclaim(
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
        let third = seat_reclaim(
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
        let outcome = seat_reclaim(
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
        let outcome = seat_reclaim(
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
        let outcome = seat_reclaim(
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
            seat_reclaim(&volume.root, &args_with_windows(24 * 3600, 0, 0, 3600), &lookup, now)
                .unwrap();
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

        let outcome = seat_reclaim(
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
        let (clone, _, _) = volume.additional_clone("old");
        repository::evict_working_tree(&clone, &repository::working_tree_entries(&clone).unwrap())
            .unwrap();
        let residue = volume.root.join("work/.removing-old");
        std::fs::rename(clone, &residue).unwrap();
        let bytes = crate::fs_util::dir_size_bytes(&residue).unwrap();
        // A partial Git database can still hold the only copy of local objects.
        let partial = volume.root.join("work/.removing-partial/.git/objects");
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("pack-1.pack"), vec![1u8; 4096]).unwrap();
        // A symlink of the same shape is not ours to follow.
        let elsewhere = volume._temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "keep").unwrap();
        std::os::unix::fs::symlink(&elsewhere, volume.root.join("work/.removing-link")).unwrap();

        let off = seat_reclaim(
            &volume.root,
            &args_with_windows(24 * 3600, 0, 0, 3600),
            &|_, _, _, _| PrAtHead::NoPr,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(off.bytes, 0);
        assert!(residue.is_dir(), "off leaves the residue");

        let on = seat_reclaim(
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
        assert!(partial.join("pack-1.pack").is_file(), "keep unverifiable objects");
        assert_eq!(on.clone_bytes, bytes, "{on:?}");
        assert_eq!(on.bytes, bytes);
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

    // ===================================================================
    // The admission-time maintenance turn (#17486)
    // ===================================================================

    /// A seat's state directory and a workspace whose
    /// `autonomous.worktreeReaper.scratchReclaim.maintenanceWindowSecs` is
    /// `window`; `None` leaves the setting absent, which is the default.
    fn maintenance_fixture(window: Option<u64>) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let dir = temp.path().join("state");
        std::fs::create_dir_all(workspace.join(".loom")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(secs) = window {
            super::super::save(
                &workspace.join(".loom/config.json"),
                &serde_json::json!({"autonomous": {"worktreeReaper": {"scratchReclaim": {
                    "maintenanceWindowSecs": secs,
                    "minIntervalSecs": 1800
                }}}}),
            )
            .unwrap();
        }
        (temp, workspace, dir)
    }

    const MAINTENANCE_IMAGE: &str = "example/private-session:0.20.146";

    fn maintenance_state() -> serde_json::Value {
        serde_json::json!({"Id": "a".repeat(64), "State": {"Running": true}, "Config": {"Image": MAINTENANCE_IMAGE}})
    }

    /// What an image that knows the verb answers: one scratch entry removed.
    fn a_report_that_freed_scratch() -> String {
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
        .to_string()
    }

    /// One turn, with the `loom.seat_reclaim` spans and the log lines it
    /// produced.
    fn a_turn(
        workspace: &Path,
        config: &super::super::Config,
        dir: &Path,
        state: &serde_json::Value,
    ) -> (
        MaintenanceTurn,
        Vec<crate::telemetry::trace::SpanRecord>,
        Vec<(log::Level, String)>,
    ) {
        use crate::observability::ops::capture::capture;
        let mut out = None;
        let logs = crate::test_log_capture::capture_logs(|| {
            out = Some(capture(|| {
                maintenance_turn(
                    workspace,
                    config,
                    &config.primary(),
                    dir,
                    state,
                    &AdmissionWindow::new(workspace),
                )
                .unwrap()
            }));
        });
        let (turn, spans) = out.unwrap();
        // Only the turn's own span: a turn that ran also publishes the
        // `reaper.pass` pair a walk publishes for the seat.
        let spans = spans
            .spans
            .into_iter()
            .filter(|span| span.name == crate::telemetry::trace::SpanName::SeatReclaim)
            .collect();
        (turn, spans, logs)
    }

    /// The environment override of the window, cleared: these tests set it
    /// through the config tier alone.
    fn no_window_env() -> crate::env_test_support::EnvGuard {
        crate::env_test_support::EnvGuard::clear(&[
            crate::scratch_reclaim::SCRATCH_RECLAIM_MAINTENANCE_WINDOW_SECS_ENV,
            crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV,
        ])
    }

    /// AC #17486: a seat is due a turn once per interval — never sooner, and
    /// never on a record dated in the future (clock skew reads as fresh).
    #[test]
    fn a_seat_is_due_one_turn_per_interval_and_never_on_a_future_record() {
        let now = 10_000_000;
        assert!(turn_due(None, now, 1800), "a seat never maintained is due");
        let record = |at_ms| SeatMaintenance {
            schema_version: 1,
            last_turn_at_ms: at_ms,
            next_eligible_at_ms: None,
            admission_probe_only: false,
            last_outcome: "reclaimed".into(),
        };
        assert!(!turn_due(Some(&record(now)), now, 1800));
        assert!(!turn_due(Some(&record(now - 1_799_000)), now, 1800));
        assert!(turn_due(Some(&record(now - 1_800_000)), now, 1800));
        assert!(
            !turn_due(Some(&record(now + 1)), now, 1800),
            "a future-dated record is fresh, so skew never adds a turn"
        );

        let mut reserved = record(now - 5000);
        reserved.next_eligible_at_ms = Some(now + 10_000);
        assert!(!turn_due(Some(&reserved), now, 1));
        let temp = tempfile::tempdir().unwrap();
        assert!(read_maintenance(temp.path()).unwrap().is_none());
        std::fs::write(temp.path().join(MAINTENANCE), "{not json").unwrap();
        assert!(read_maintenance(temp.path()).is_err());
        assert!(reserve_turn(temp.path(), 1800, TurnSource::Walk).is_err());
    }

    /// AC #17486: with the setting absent, an admission is exactly what it
    /// was — no turn, no Docker call, no record, no span, no log line.
    #[test]
    #[serial_test::serial]
    fn without_the_setting_an_admission_takes_no_turn() {
        use crate::observability::ops::capture::capture;
        let _env = no_window_env();
        let (_temp, workspace, dir) = maintenance_fixture(None);
        let config = seat_config();
        let state = maintenance_state();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = std::rc::Rc::clone(&calls);
        let _fake = super::super::docker::fake::install(Box::new(move |args| {
            seen.set(seen.get() + 1);
            anyhow::bail!("no Docker call is expected: {args:?}")
        }));
        let logs = crate::test_log_capture::capture_logs(|| {
            let (turn, spans) = capture(|| {
                maintenance_turn(
                    &workspace,
                    &config,
                    &config.primary(),
                    &dir,
                    &state,
                    &AdmissionWindow::new(&workspace),
                )
                .unwrap()
            });
            assert_eq!(turn, MaintenanceTurn::Off);
            assert!(spans.spans.is_empty(), "{:?}", spans.spans);
        });
        assert_eq!(calls.get(), 0);
        assert!(!dir.join(MAINTENANCE).exists());
        assert!(
            logs.iter()
                .all(|(_, line)| !line.contains("seat_reclaim") && !line.contains("maintenance")),
            "nothing about a turn is logged: {logs:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_config_cache_miss_after_the_idle_check_does_not_delay_the_turn() {
        use crate::env_test_support::EnvGuard;
        // The PATH shim is scoped to this child. Other real-Git tests in
        // the parent process must never see its temporary executable.
        const CHILD: &str = "LOOM_TEST_SLOW_CONFIG_GIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tokens_pool::private_workspace::seat_reclaim::tests::a_config_cache_miss_after_the_idle_check_does_not_delay_the_turn", "--nocapture"])
                .env(CHILD, "1")
                .output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let _env = no_window_env();
        let (temp, workspace, dir) = maintenance_fixture(Some(1));
        let admission = AdmissionWindow::new(&workspace);
        let git = crate::fs_util::find_executable_on_path("git").unwrap();
        let bin = temp.path().join("bin");
        crate::exec_test_support::write_executable(
            &bin.join("git"),
            r#"#!/bin/sh
if [ "$2" = "$LOOM_TEST_SLOW_CONFIG_ROOT" ] && [ "$3" = rev-parse ]; then
    touch "$2/slow-git"
    sleep 1.1
    exit 1
fi
exec "$LOOM_TEST_REAL_CONFIG_GIT" "$@"
"#,
        );
        let path =
            crate::agent_gh::prepend_path(&bin, std::env::var_os("PATH").as_deref()).unwrap();
        let _path = EnvGuard::set("PATH", path)
            .and_set("LOOM_TEST_SLOW_CONFIG_ROOT", Some(workspace.as_os_str()))
            .and_set("LOOM_TEST_REAL_CONFIG_GIT", Some(git.as_os_str()));
        // Replacing a watched tier invalidates the cached settings. A second
        // lookup under the lease would now spend the whole window in git.
        admission.deadline();
        super::super::save(&workspace.join(".loom/config.json"), &serde_json::json!({})).unwrap();
        let _fake = super::super::docker::fake::install(Box::new(|args| {
            if let Some(output) = maintenance_idle_read(args) {
                return Ok(output);
            }
            assert!(args.contains(&"seat-reclaim"), "{args:?}");
            Ok(a_report_that_freed_scratch())
        }));
        let config = seat_config();
        let turn = maintenance_turn(
            &workspace,
            &config,
            &config.primary(),
            &dir,
            &maintenance_state(),
            &admission,
        )
        .unwrap();
        assert!(matches!(turn, MaintenanceTurn::Ran(_)), "{turn:?}");
        assert!(!workspace.join("slow-git").exists());
    }

    /// AC #17486: a due seat gets one turn whose exec carries the window as
    /// its whole budget; the verb's report is the turn's, the record and the
    /// span say so, and a second admission inside the interval takes none.
    #[test]
    #[serial_test::serial]
    fn a_due_seat_gets_one_turn_bounded_by_the_window_then_none_until_the_interval_passes() {
        use crate::observability::ops::capture::capture;
        use crate::telemetry::trace::{SpanName, SpanStatus};
        let _env = no_window_env();
        let (_temp, workspace, dir) = maintenance_fixture(Some(45));
        let config = seat_config();
        let state = maintenance_state();
        let budgets = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = std::rc::Rc::clone(&budgets);
        let _fake = super::super::docker::fake::install_timed(Box::new(move |args, timeout| {
            if let Some(output) = maintenance_idle_read(args) {
                return Ok((true, output));
            }
            assert!(
                args.contains(&"seat-reclaim")
                    && args.contains(&"alice")
                    && args.contains(&"--deadline-boot-ms"),
                "{args:?}"
            );
            seen.borrow_mut().push(timeout);
            Ok((true, a_report_that_freed_scratch()))
        }));
        // One turn, with every span and log line it produced.
        let turn = |dir: &Path| {
            let mut out = None;
            let logs = crate::test_log_capture::capture_logs(|| {
                out = Some(capture(|| {
                    maintenance_turn(
                        &workspace,
                        &config,
                        &config.primary(),
                        dir,
                        &state,
                        &AdmissionWindow::new(&workspace),
                    )
                    .unwrap()
                }));
            });
            let (turn, spans) = out.unwrap();
            (turn, spans.spans, logs)
        };
        fn seat_spans(
            spans: &[crate::telemetry::trace::SpanRecord],
        ) -> Vec<&crate::telemetry::trace::SpanRecord> {
            spans
                .iter()
                .filter(|span| span.name == crate::telemetry::trace::SpanName::SeatReclaim)
                .collect()
        }

        let (first, spans, logs) = turn(&dir);
        assert!(
            matches!(&first, MaintenanceTurn::Ran(outcome) if outcome.scratch_removed == 1),
            "{first:?}"
        );
        assert_eq!(first.token(), "reclaimed");
        assert_eq!(budgets.borrow().len(), 1);
        assert!((std::time::Duration::from_secs(42)..std::time::Duration::from_secs(45))
            .contains(&budgets.borrow()[0]));
        let record = read_maintenance(&dir)
            .unwrap()
            .expect("the turn is recorded");
        assert_eq!(record.schema_version, 1);
        assert_eq!(record.last_outcome, "reclaimed");
        let own = seat_spans(&spans);
        assert_eq!(own.len(), 1, "one `loom.seat_reclaim` span per attempted turn");
        let span = own[0];
        assert_eq!(span.status, SpanStatus::Ok);
        for (key, want) in [
            ("loom.seat_reclaim.seat", "alice"),
            ("loom.seat_reclaim.outcome", "reclaimed"),
            ("loom.seat_reclaim.trigger", "admission"),
            ("loom.seat_reclaim.image", MAINTENANCE_IMAGE),
            ("loom.seat_reclaim.bytes", "512"),
            ("loom.seat_reclaim.scratch_removed", "1"),
            ("loom.seat_reclaim.worktrees_removed", "0"),
            ("loom.seat_reclaim.trees_removed", "0"),
            ("loom.seat_reclaim.clones_removed", "0"),
        ] {
            assert_eq!(span.clone().bounded().attributes[key], want, "{key}");
        }
        // What it freed is reported exactly as a walk reports the seat: the
        // `reaper.pass` pair, the per-item line and the per-seat summary.
        assert_eq!(spans.len() - own.len(), 2, "the two `reaper.pass` spans of a seat that ran");
        for pass in spans
            .iter()
            .filter(|span| span.name != SpanName::SeatReclaim)
        {
            assert_eq!(pass.attributes["loom.reaper.class"], "seat");
        }
        assert!(
            logs.iter().any(|(_, line)| line.contains(
                "seat alice removed 0 worktree(s), 1 scratch entries, 0 tree(s), 0 clone(s) (512B)"
            )),
            "the per-seat summary a walk logs: {logs:?}"
        );
        assert!(
            logs.iter().any(|(level, line)| *level == log::Level::Info
                && line.contains("maintenance turn for seat alice ran")
                && line.contains("within the 45s window")),
            "{logs:?}"
        );

        // The job right after is not delayed a second time.
        let (second, spans, logs) = turn(&dir);
        assert_eq!(second, MaintenanceTurn::Recent);
        assert_eq!(budgets.borrow().len(), 1, "no second exec");
        assert!(seat_spans(&spans).is_empty());
        assert!(logs.iter().all(|(level, _)| *level == log::Level::Debug));

        // Once the record is older than the interval, the seat is due again.
        let aged = SeatMaintenance {
            last_turn_at_ms: record.last_turn_at_ms - 1_801_000,
            next_eligible_at_ms: Some(record.next_eligible_at_ms.unwrap() - 1_801_000),
            ..record
        };
        super::super::save(&dir.join(MAINTENANCE), &aged).unwrap();
        let (third, spans, _) = turn(&dir);
        assert!(matches!(third, MaintenanceTurn::Ran(_)));
        assert_eq!(budgets.borrow().len(), 2);
        assert_eq!(seat_spans(&spans).len(), 1);
        assert_eq!(
            read_maintenance(&dir).unwrap().unwrap().last_outcome,
            "reclaimed",
            "the record is replaced, never accumulated"
        );
    }

    /// AC #17486: the window is a bounded maximum — a configured window above
    /// the verb's exec budget waits no longer than one bounded exec.
    #[test]
    #[serial_test::serial]
    fn a_window_above_the_exec_budget_is_clamped_to_it() {
        let _env = no_window_env();
        let (_temp, workspace, dir) = maintenance_fixture(Some(86_400));
        let config = seat_config();
        let state = maintenance_state();
        let budget = std::rc::Rc::new(std::cell::RefCell::new(std::time::Duration::ZERO));
        let seen = std::rc::Rc::clone(&budget);
        let _fake = super::super::docker::fake::install_timed(Box::new(move |args, timeout| {
            if let Some(output) = maintenance_idle_read(args) {
                return Ok((true, output));
            }
            assert!(args.contains(&"seat-reclaim"), "{args:?}");
            *seen.borrow_mut() = timeout;
            Ok((true, a_report_that_freed_scratch()))
        }));
        assert!(matches!(
            maintenance_turn(
                &workspace,
                &config,
                &config.primary(),
                &dir,
                &state,
                &AdmissionWindow::new(&workspace)
            )
            .unwrap(),
            MaintenanceTurn::Ran(_)
        ));
        assert!((std::time::Duration::from_secs(597)..std::time::Duration::from_secs(600))
            .contains(&*budget.borrow()));
        assert_eq!(
            crate::scratch_reclaim::MAX_MAINTENANCE_WINDOW_SECS,
            super::super::docker::EXEC_TIMEOUT.as_secs(),
            "the cap is the verb's own exec budget"
        );
    }

    /// AC #17486: a verb that outlasts the window is abandoned — the exec
    /// carried the window as its budget and was killed there — reported as
    /// such, and recorded, so the next admission inside the interval is not
    /// delayed again.
    #[test]
    #[serial_test::serial]
    fn a_turn_that_outlasts_its_window_is_abandoned_and_recorded() {
        use crate::observability::ops::capture::capture;
        use crate::telemetry::trace::SpanStatus;
        let _env = no_window_env();
        let (_temp, workspace, dir) = maintenance_fixture(Some(30));
        let config = seat_config();
        let state = maintenance_state();
        let budget = std::rc::Rc::new(std::cell::RefCell::new(std::time::Duration::ZERO));
        let seen = std::rc::Rc::clone(&budget);
        let _fake = super::super::docker::fake::install_timed(Box::new(move |args, timeout| {
            if let Some(output) = maintenance_idle_read(args) {
                return Ok((true, output));
            }
            assert!(args.contains(&"seat-reclaim"), "{args:?}");
            *seen.borrow_mut() = timeout;
            Ok((
                true,
                serde_json::json!({"protocol": super::super::PROTOCOL, "abandoned": true})
                    .to_string(),
            ))
        }));
        let (turn, spans, logs) = a_turn(&workspace, &config, &dir, &state);
        assert_eq!(turn, MaintenanceTurn::Abandoned);
        assert_eq!(turn.token(), "abandoned");
        assert!((std::time::Duration::from_secs(27)..std::time::Duration::from_secs(30))
            .contains(&*budget.borrow()));
        let record = read_maintenance(&dir)
            .unwrap()
            .expect("an abandoned turn is recorded");
        assert_eq!(record.last_outcome, "abandoned");
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.status, SpanStatus::Ok, "abandoned is a bounded delay, not an error");
        let bounded = span.clone().bounded();
        assert_eq!(bounded.attributes["loom.seat_reclaim.outcome"], "abandoned");
        assert_eq!(bounded.attributes["loom.seat_reclaim.trigger"], "admission");
        assert_eq!(bounded.attributes["loom.seat_reclaim.image"], MAINTENANCE_IMAGE);
        for key in [
            "loom.seat_reclaim.bytes",
            "loom.seat_reclaim.scratch_removed",
            "loom.seat_reclaim.worktrees_removed",
            "loom.seat_reclaim.trees_removed",
            "loom.seat_reclaim.clones_removed",
        ] {
            assert_eq!(bounded.attributes[key], "0", "{key}: no report arrived");
        }
        assert!(
            logs.iter().any(|(level, line)| *level == log::Level::Warn
                && line.contains("maintenance turn for seat alice abandoned at the 30s window")),
            "{logs:?}"
        );

        let (again, spans) = capture(|| {
            maintenance_turn(
                &workspace,
                &config,
                &config.primary(),
                &dir,
                &state,
                &AdmissionWindow::new(&workspace),
            )
            .unwrap()
        });
        assert_eq!(again, MaintenanceTurn::Recent);
        assert!(spans.spans.is_empty());
    }

    /// AC #17486: a verb the session image refuses is one failed turn in the
    /// walk's own skip class — its warning and cure included — recorded like
    /// any other, so a seat on a stale image is not probed at every
    /// admission.
    #[test]
    #[serial_test::serial]
    fn a_turn_the_image_refuses_is_recorded_and_not_retried_until_the_interval_passes() {
        use crate::observability::ops::capture::capture;
        let _env = no_window_env();
        let (_temp, workspace, dir) = maintenance_fixture(Some(1));
        let config = seat_config();
        let state = maintenance_state();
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
        let (turn, spans, logs) = a_turn(&workspace, &config, &dir, &state);
        assert!(
            matches!(turn, MaintenanceTurn::Failed(SeatSkip::EndpointUnusable(_))),
            "{turn:?}"
        );
        assert_eq!(turn.token(), "skip(image)");
        assert_eq!(read_maintenance(&dir).unwrap().unwrap().last_outcome, "skip(image)");
        assert_eq!(spans.len(), 1);
        let bounded = spans[0].clone().bounded();
        assert_eq!(bounded.attributes["loom.seat_reclaim.outcome"], "skip(image)");
        assert_eq!(bounded.attributes["loom.seat_reclaim.trigger"], "admission");
        assert!(
            logs.iter().any(|(level, line)| *level == log::Level::Warn
                && line.contains("could not reach 1 seat(s)")
                && line.contains("[image] alice")
                && line.contains("update the session image")),
            "the walk's own warning and cure: {logs:?}"
        );
        assert_eq!(argv.borrow().len(), 1, "admission does not probe the version or retry");

        let (again, spans) = capture(|| {
            maintenance_turn(
                &workspace,
                &config,
                &config.primary(),
                &dir,
                &state,
                &AdmissionWindow::new(&workspace),
            )
            .unwrap()
        });
        assert_eq!(again, MaintenanceTurn::Recent);
        assert!(spans.spans.is_empty());
        assert_eq!(argv.borrow().len(), 1, "no exec for the second admission");
    }

    /// #17486: the tokens of a turn are the walk's vocabulary plus the two
    /// the window adds, and no turn ever carries a skip's free text.
    #[test]
    fn a_turns_tokens_stay_walk_compatible() {
        assert_eq!(MaintenanceTurn::Off.token(), "off");
        assert_eq!(MaintenanceTurn::Recent.token(), "skip(recent)");
        assert_eq!(MaintenanceTurn::Abandoned.token(), "abandoned");
        assert_eq!(
            MaintenanceTurn::Ran(Arc::default()).token(),
            seat_outcome(&Ok(SeatReclaimOutcome::default()))
        );
        for skip in [
            SeatSkip::EndpointUnusable(
                "private workspace endpoint failed; Docker exec failed".into(),
            ),
            SeatSkip::Other("Docker unavailable".into()),
        ] {
            assert_eq!(MaintenanceTurn::Failed(skip.clone()).token(), seat_outcome(&Err(skip)));
        }
    }
}
