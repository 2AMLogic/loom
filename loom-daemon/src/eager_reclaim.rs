//! Eager, out-of-cycle reclaim pass triggered from the 60s dispatch loop
//! (#7512) — closes the ~14-minute gap between "free space on the worktree
//! volume is below the floor" and "the worktree reaper's own reclaim passes
//! next run" ([`crate::worktree_reaper`]'s 15-minute cadence).
//!
//! # The gap this closes
//!
//! Three reclaim passes already ship — the merged-PR worktree reap, the
//! pressure-triggered [`crate::deep_clean`] (#5919), and
//! [`crate::docker_image_clean`] (#7332) — but all three run on the **worktree
//! reaper's** `DEFAULT_WORKTREE_REAPER_INTERVAL_SECS = 900` ticker, a different
//! `tokio::time::interval` from the dispatch loop's
//! `DEFAULT_WORK_FINDER_INTERVAL_SECS = 60`. Nothing coupled the two, so free
//! space could sit below the floor for up to ~14 minutes before reclaim was
//! even attempted, on a host with gigabytes of its own reclaimable garbage.
//!
//! # What this is, and is not
//!
//! This is **not** a new reclaim mechanism. It calls exactly the same three
//! entry points the scheduled reaper already calls, in the same order
//! ([`crate::worktree_reaper::reap_worktrees_only`],
//! [`crate::deep_clean::run_for`], [`crate::docker_image_clean::run_for`]),
//! plus the one genuinely-new pass this issue introduces
//! ([`crate::scratch_reclaim::run_for`]), the per-ticket scratch-root pass
//! ([`crate::scratch_root_reaper::schedule`], #14952), and the aborted-fetch
//! `.git/objects` temp-file pass ([`crate::git_tmp_reclaim::run_for`],
//! #10995, 10m cooldown, also called by the reaper). Every sub-pass still
//! honors its own
//! existing cooldown ([`crate::deep_clean`]'s 6h,
//! [`crate::docker_image_clean`]'s 30m, [`crate::scratch_reclaim`]'s 30m)
//! —
//! calling them eagerly only makes an *already-due* pass run promptly instead
//! of waiting for the reaper's next tick; it never bypasses or shortens a
//! cooldown, because the cooldown state each sub-pass consults is theirs, and
//! this module neither reads nor resets it.
//!
//! # Trigger: the free-disk floor, plus a cooldown of this pass's own
//!
//! [`pass_due`] (in `level_trigger.rs`) asks for a pass on every tick
//! while free space is below the floor (`diskWarnFreeGb`). Since #12406 that
//! is the only trigger: the disk term it used to watch ("the disk axis binds
//! the dispatch cap down") is gone from admission. [`run_pass`] enforces a
//! cooldown of its own ([`DEFAULT_EAGER_MIN_INTERVAL_SECS`]), and every
//! sub-pass its own, so a level that stays true runs at most one pass per
//! cooldown window. That matters for one sub-pass: the merged-PR worktree
//! reap has **no cooldown of its own** and makes real REST calls to the forge
//! per candidate worktree.
//!
//! #14678 adds the private-workspace seat pass
//! ([`crate::tokens_pool::private_workspace::seat_reclaim`]) to tier 1: the
//! scratch and finished-work debris inside seat volumes is exactly the "Loom
//! debris nobody is using" this tier exists for, and no other sub-pass can
//! reach it. Since #14777 that walk is **scheduled, not awaited**: each
//! seat's exec is bounded by a 600s timeout, so a synchronous walk could
//! hold the tick for `seats × 600s`. The tier-1 trigger schedules the
//! sequential walk on a blocking worker and returns immediately; at most one
//! walk is in flight host-wide, and the walk's verdict is folded into the
//! originating root's ledger on completion.
//!
//! # The disk admission hold (#18036)
//!
//! [`crate::disk_floor`] holds new dispatch while any probed volume is below
//! its floor. A pass is then due on every tick too, whatever the worktree
//! volume reads, and the tiers escalate while the hold stands, so a full `/`
//! or Docker data root reaches the later tiers. **Entering** the hold runs a
//! pass at once: it bypasses this pass's own cooldown and the empty-pass
//! backoff, once. Every sub-pass still keeps its own cooldown. Only one pass
//! runs at a time, the scheduled reaper's included
//! ([`lock_reclaim_pass`]): a request that finds one running is kept for the
//! next tick.
//!
//! # Tiers, safest first (#11192)
//!
//! [`run_pass`] escalates through three tiers and re-probes free space
//! between them, moving to the next tier only while free space is still
//! below the floor (or cannot be measured, which leaves the decision to the
//! sub-passes' own gates):
//!
//! 1. **Loom debris nobody is using**: merged-PR worktrees, aborted-fetch
//!    `.git` temp files, agent scratch, per-ticket scratch roots (#14952),
//!    seat-volume scratch and merged-PR worktrees (#14678), orphaned cargo
//!    target dirs.
//! 2. **Idle build caches of kept worktrees**, across every registered root
//!    (#11071). Costs a rebuild if the worktree is resumed.
//! 3. **The primary checkout's own build cache** (deep clean) and **docker
//!    images**. The most invasive tier.
//!
//! # Empty passes alert and back off (#11192)
//!
//! A pass that reclaimed nothing logs its own `ALERT` line at `error`, so an
//! operator sees that the automatic passes have run out of things to remove,
//! rather than inferring it from a falling free-space figure. While passes
//! keep coming back empty, the one forge-polling sub-pass (the merged-PR
//! worktree reap) backs off exponentially (2x, 4x, 8x the cooldown). The
//! local sub-passes keep running once per cooldown window.
//!
//! #15968 narrows that claim: when the seat walk reached no seat — every
//! one skipped because its in-container endpoint could not be driven — the
//! pass did not run out of candidates, and the alert says the seat pass
//! could not run and why, instead of pointing away from a stale session
//! image. That cause belongs to the walk, which is host-wide, so it lives
//! with the walk's state (`seat_reclaim::last_walk_cause`) rather than in
//! one root's ledger: the walk the scheduled reaper starts is not always
//! the probe root's.
//!
//! # Scope: the probed root only
//!
//! The dispatch loop probes free space once, against its primary workspace
//! (`fallback_root`). This module reclaims from that same root rather than
//! fanning out to every registered root. The scheduled reaper still walks every registered
//! root on its own cadence, unchanged.
//!
//! One exception (#11071): the idle kept-worktree artifact sub-pass
//! ([`crate::worktree_reaper::reclaim_idle_targets_below_floor`]) walks every
//! registered root. On a fleet host the probe root is the daemon's own
//! checkout, which has no worktrees, so a probe-root-only pass could never
//! reach the multi-GB `target/` dirs actually filling the volume. It makes no
//! forge calls and removes no worktree, and it stops as soon as free space is
//! back above the floor, so the fan-out costs local probes only.
//!
//! # Docker eager default (product decision, #7512)
//!
//! [`crate::docker_image_clean::run_for`] is called unconditionally here, same
//! as the reaper's scheduled pass. #7512's original filing sketched docker
//! prune as opt-in, but it has shipped **default-on**
//! (`autonomous.dockerImageRetention.enabled`) since #7332 and self-gates via
//! its own 30-minute cooldown. Giving the eager path a separate opt-in knob
//! would create a second, drifting on/off surface for one pass; the one knob
//! that already exists governs both call sites.
//!
//! # Safety
//!
//! Every "never touch" guarantee is inherited unchanged from the reused
//! functions — dirty worktrees, worktrees backing open PRs, `safe: true` /
//! `force: false` clean semantics, the machine build slot, and images backing
//! running containers are all gated inside the sub-passes, not here. This
//! module adds no removal code of its own; it only decides *when* to ask.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};

use crate::deep_clean::DeepCleanReport;
use crate::docker_image_clean::DockerRetentionReport;
use crate::git_tmp_reclaim::GitTmpReclaimReport;
use crate::scratch_reclaim::ScratchReclaimReport;
use crate::target_orphan_reclaim::TargetOrphanReport;
use crate::worktree_reaper::ReclaimReport;

mod idle_schedule;
mod level_trigger;
mod single_flight;

pub use idle_schedule::{
    idle_pass_due, reset_idle_state_for_test, run_idle_targets_if_due, scheduled_idle_pass_with,
    scheduled_pressure_tier,
};
pub use level_trigger::{pass_due, tick, TickReading};
pub(crate) use single_flight::lock_reclaim_pass;

#[cfg(test)]
mod level_tests;

// ============================================================================
// Constants
// ============================================================================

/// Master on/off env override. Default-on: `0`/`false`/`no`/`off` disables,
/// `1`/`true`/`yes`/`on` force-enables even when config disables it. Disabling
/// leaves reclaim to the scheduled reaper's own 15-minute cadence.
pub const EAGER_RECLAIM_ENABLE_ENV: &str = "LOOM_EAGER_RECLAIM";

/// Env override for this pass's own anti-thrash cooldown (seconds).
pub const EAGER_RECLAIM_MIN_INTERVAL_ENV: &str = "LOOM_EAGER_RECLAIM_MIN_INTERVAL_SECS";

/// Default cooldown between eager passes for one root: 10 minutes. Shorter
/// than the reaper's own 15-minute cadence (otherwise this could never be the
/// thing that runs first, which is the entire point), long enough that a disk
/// pinned below the floor cannot re-run the uncooled merged-PR worktree reap
/// every couple of dispatch ticks.
pub const DEFAULT_EAGER_MIN_INTERVAL_SECS: u64 = 600;

/// Cap on the empty-pass backoff exponent: the merged-PR worktree reap is
/// spaced at most `cooldown * 2^3` (80 minutes at the default) apart while
/// passes keep reclaiming nothing (#11192).
pub const MAX_EMPTY_BACKOFF_SHIFT: u32 = 3;

/// The log-line fragment naming the trigger. Since #12406 the floor is the
/// only trigger, so this is a constant rather than a per-pass value (#13837).
/// Operators and 2am's DISK-HEADROOM instrument read these lines: the phrase
/// must stay byte-identical.
const TRIGGER_PHRASE: &str = "free space is below the floor";

// ============================================================================
// Config (.loom/config.json → autonomous.worktreeReaper.eagerReclaim)
// ============================================================================

/// The subset of `.loom/config.json →
/// autonomous.worktreeReaper.eagerReclaim` this module consumes. Every field
/// is `Option` so an absent key falls through to the env-var /
/// built-in-default resolution — precedence **env > config > default**,
/// matching [`crate::deep_clean::DeepCleanConfig`] and every other
/// `autonomous.*` surface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EagerReclaimConfig {
    /// `…eagerReclaim.enabled` (default **true**).
    pub enabled: Option<bool>,
    /// `…eagerReclaim.minIntervalSecs` — cooldown between eager passes for one
    /// root (a zero/invalid value drops to `None`).
    pub min_interval_secs: Option<u64>,
}

/// Read `.loom/config.json → autonomous.worktreeReaper.eagerReclaim`,
/// soft-failing every field to `None` (env/default resolution) on a missing
/// file, malformed JSON, or a missing block.
#[must_use]
pub fn read_eager_reclaim_config(repo_root: &Path) -> EagerReclaimConfig {
    let effective = crate::config_resolver::resolve_effective_config(repo_root);
    let Some(block) =
        crate::config_resolver::get_path(&effective, "autonomous.worktreeReaper.eagerReclaim")
    else {
        return EagerReclaimConfig::default();
    };
    EagerReclaimConfig {
        enabled: block.get("enabled").and_then(serde_json::Value::as_bool),
        min_interval_secs: block
            .get("minIntervalSecs")
            .and_then(serde_json::Value::as_u64)
            .filter(|&s| s > 0),
    }
}

/// Resolve whether the eager trigger runs — precedence **env > config >
/// default(true)**.
#[must_use]
pub fn resolve_enabled(config: &EagerReclaimConfig) -> bool {
    crate::env_flag::env_flag(EAGER_RECLAIM_ENABLE_ENV)
        .or(config.enabled)
        .unwrap_or(true)
}

/// Resolve the cooldown (seconds) — precedence **env > config > default**. A
/// zero or unparseable env value falls through rather than disabling the
/// anti-thrash gate.
#[must_use]
pub fn resolve_min_interval_secs(config: &EagerReclaimConfig) -> u64 {
    crate::env_flag::env_positive(EAGER_RECLAIM_MIN_INTERVAL_ENV)
        .or(config.min_interval_secs)
        .unwrap_or(DEFAULT_EAGER_MIN_INTERVAL_SECS)
}

// ============================================================================
// Report
// ============================================================================

/// One eager-reclaim pass's outcome — bundles every sub-pass report plus the
/// free-GB reading from immediately before and immediately after, so a single
/// log line can name what every sub-pass did (#7512 AC4).
#[derive(Debug, Clone)]
pub struct EagerReclaimReport {
    /// The repo root this pass reclaimed from (the same root the dispatch
    /// loop's disk term was probed against).
    pub repo_root: PathBuf,
    /// `Some(reason)` when **no sub-pass ran at all** (disabled, or this
    /// pass's own cooldown had not elapsed). `None` on a pass that ran.
    pub skipped: Option<String>,
    /// The floor (`diskWarnFreeGb`) this crossing is measured against, carried
    /// so the log line can report free-GB *versus* the floor.
    pub floor_gb: u64,
    /// Free GB on the worktree-root volume immediately before this pass,
    /// `None` if unmeasurable (unknown != zero, #4164).
    pub free_gb_before: Option<u64>,
    /// Free GB immediately after, for the log line and tests.
    pub free_gb_after: Option<u64>,
    /// The highest tier this pass reached (1–3; 0 when skipped, #11192).
    pub tiers_run: u8,
    /// Whether the merged-PR worktree reap ran, or was held back by the
    /// empty-pass backoff (#11192).
    pub worktree_reap_ran: bool,
    /// How many `issue-<N>` worktrees the merged-PR reap sub-pass removed.
    pub worktrees_removed: usize,
    /// The [`crate::deep_clean`] sub-pass's own report — `None` when tier 3
    /// was not reached.
    pub deep_clean: Option<DeepCleanReport>,
    /// The [`crate::docker_image_clean`] sub-pass's own report (tier 3).
    pub docker: Option<DockerRetentionReport>,
    /// The `/tmp`-shaped scratch sub-pass's own report (#7512 item 3).
    pub scratch: Option<ScratchReclaimReport>,

    /// A per-ticket scratch scan was queued or already in flight. Its worker
    /// publishes the outcome separately.
    pub scratch_roots_pending: bool,
    /// The private-workspace seat-volume sub-pass's own report (#14678):
    /// step scratch and merged-PR worktrees inside seat volumes the other
    /// sub-passes cannot reach. Since #14777 the walk runs off the dispatch
    /// tick, so this is the scheduling disposition, never the walk's result —
    /// `seats_pending` carries the in-flight marker.
    pub seats: Option<crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport>,
    /// A seat walk was in flight when this pass ran — scheduled by this pass
    /// or already running from any root (#14777): the pass has no empty-pass
    /// verdict yet, so neither the alert nor the backoff streak moves until
    /// the walk completes and folds its verdict into the originating root's
    /// ledger.
    pub seats_pending: bool,
    /// The orphaned cargo target dir sub-pass's own report (#8370).
    pub target_orphans: Option<TargetOrphanReport>,
    /// When this pass ran.
    pub at: DateTime<Utc>,
    /// The aborted-fetch `.git/objects` temp-file sub-pass's report (#10995).
    pub git_tmp: Option<GitTmpReclaimReport>,
    /// The idle kept-worktree artifact sub-pass's report: every registered
    /// root, largest first, stopping above the floor (#11071). `None` when
    /// tier 2 was not reached, or the cross-root pass already ran inside the
    /// shared window (from either path, #11192).
    pub idle_targets: Option<ReclaimReport>,
}

fn gb_or_unknown(free_gb: Option<u64>) -> String {
    free_gb.map_or_else(|| "unknown".to_string(), |gb| format!("{gb}G"))
}

impl EagerReclaimReport {
    /// A report in which nothing has run yet.
    fn empty(repo_root: &Path, floor_gb: u64, at: DateTime<Utc>) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            skipped: None,
            floor_gb,
            free_gb_before: None,
            free_gb_after: None,
            tiers_run: 0,
            worktree_reap_ran: false,
            worktrees_removed: 0,
            deep_clean: None,
            docker: None,
            scratch: None,
            scratch_roots_pending: false,
            seats: None,
            seats_pending: false,
            target_orphans: None,
            at,
            git_tmp: None,
            idle_targets: None,
        }
    }

    /// Whether any sub-pass removed anything (#11192). Counts removals, not
    /// the free-space delta, because in-flight builds grow while a pass runs.
    #[must_use]
    pub fn reclaimed_anything(&self) -> bool {
        self.worktrees_removed > 0
            || self.git_tmp.as_ref().is_some_and(|r| r.totals.files > 0)
            || self.scratch.as_ref().is_some_and(|r| r.removed_count > 0)
            || self
                .seats
                .as_ref()
                .is_some_and(
                    crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport::reclaimed_anything,
                )
            || self
                .target_orphans
                .as_ref()
                .is_some_and(|r| !r.removed.is_empty())
            || self
                .idle_targets
                .as_ref()
                .is_some_and(|r| !r.removed.is_empty())
            || self
                .deep_clean
                .as_ref()
                .is_some_and(|r| !r.reclaimed.is_empty())
            || self.docker.as_ref().is_some_and(|r| !r.removed.is_empty())
    }

    /// [`TRIGGER_PHRASE`], saying so when it is not this volume that is short:
    /// the pass was asked for by the disk admission hold (#18036).
    fn trigger(&self) -> String {
        if self.free_gb_before.is_some_and(|gb| gb >= self.floor_gb) {
            format!("{TRIGGER_PHRASE} on another volume (disk admission hold, #18036)")
        } else {
            TRIGGER_PHRASE.to_string()
        }
    }

    /// One human-readable line naming what every sub-pass did and the
    /// resulting free-GB vs. the floor (#7512 AC4). Deliberately prefixed
    /// `eager_reclaim:` so it can never be confused with `worktree_reaper:`'s
    /// own scheduled-pass lines — an operator (or 2am's fleet-check
    /// DISK-HEADROOM instrument) can tell "the daemon already tried, promptly"
    /// apart from "the 15-minute reaper happened to run".
    #[must_use]
    pub fn log_line(&self) -> String {
        if let Some(reason) = &self.skipped {
            return format!(
                "eager_reclaim: {} {TRIGGER_PHRASE} but no pass ran: {reason} (#7512)",
                self.repo_root.display()
            );
        }
        let not_reached = |tier: u8| {
            if self.tiers_run < tier {
                "not needed (above the floor)".to_string()
            } else {
                "n/a".to_string()
            }
        };
        let deep = self
            .deep_clean
            .as_ref()
            .map_or_else(|| not_reached(3), DeepCleanReport::reclaimed_summary);
        let docker = self
            .docker
            .as_ref()
            .map_or_else(|| not_reached(3), |d| format!("{} image(s)", d.removed.len()));
        let scratch = self
            .scratch
            .as_ref()
            .map_or_else(|| "n/a".to_string(), ScratchReclaimReport::removed_human);
        let scratch_roots = if self.scratch_roots_pending {
            "pending"
        } else {
            "not scheduled"
        };
        let seats = self.seats.as_ref().map_or_else(
            || "n/a".to_string(),
            crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport::summary,
        );
        let git_tmp = self
            .git_tmp
            .as_ref()
            .map_or_else(|| "n/a".to_string(), GitTmpReclaimReport::removed_human);
        let target_orphans = self
            .target_orphans
            .as_ref()
            .map_or_else(|| "n/a".to_string(), TargetOrphanReport::summary);
        let idle = match &self.idle_targets {
            Some(r) => format!(
                "{} dir(s) ({})",
                r.removed.len(),
                crate::tmpfs_reclaim::human_size(r.bytes_freed())
            ),
            None if self.tiers_run >= 2 => "skipped (the cross-root pass ran recently)".to_string(),
            None => not_reached(2),
        };
        let worktrees = if self.worktree_reap_ran {
            format!("{} removed", self.worktrees_removed)
        } else {
            "held back (empty-pass backoff)".to_string()
        };
        format!(
            "eager_reclaim: {} {} ({} free) — ran an out-of-cycle pass (tier {} of 3) now \
             instead of waiting up to 15m for worktree_reaper's own scheduled pass: worktrees \
             {worktrees}, git-tmp {git_tmp}, scratch {scratch}, scratch-roots {scratch_roots}, \
             seat volumes {seats}, \
             cargo-target orphans {target_orphans}, idle worktree targets {idle}, deep-clean \
             {deep}, docker {docker} — now {} free vs. floor {}G (#7512, #11192)",
            self.repo_root.display(),
            self.trigger(),
            gb_or_unknown(self.free_gb_before),
            self.tiers_run,
            gb_or_unknown(self.free_gb_after),
            self.floor_gb,
        )
    }

    /// The alert line for a pass that ran and reclaimed nothing (#11192), or
    /// `None`. `ledger` is the root's history once this pass was recorded;
    /// its `empty_streak` is how many passes in a row came back empty, this
    /// one included. A pass with a seat walk still in flight has no verdict
    /// yet (#14777) — its result is deferred to the walk's completion, so it
    /// neither alerts here nor advances the streak. `seat_walk_cause` is why
    /// the most recent host walk reached no seat
    /// (`crate::tokens_pool::private_workspace::seat_reclaim::last_walk_cause`):
    /// when there is one, the alert names it (#15968) instead of claiming
    /// every tier ran out of candidates.
    #[must_use]
    pub fn empty_pass_alert(
        &self,
        ledger: &PassLedger,
        seat_walk_cause: Option<&str>,
    ) -> Option<String> {
        if self.skipped.is_some() || self.seats_pending || self.reclaimed_anything() {
            return None;
        }
        let head = format!(
            "eager_reclaim: ALERT {} pass reclaimed nothing ({} in a row; {}; {} -> {} free vs. \
             floor {}G).",
            self.repo_root.display(),
            ledger.empty_streak,
            self.trigger(),
            gb_or_unknown(self.free_gb_before),
            gb_or_unknown(self.free_gb_after),
            self.floor_gb,
        );
        Some(match seat_walk_cause {
            Some(cause) => format!(
                "{head} The seat pass could not run ({cause}). The other reclaim tiers found \
                 nothing to remove: see `loom-daemon clean --dry-run` and `du` on the volume \
                 (#11192, #15968)"
            ),
            None => format!(
                "{head} Every automatic reclaim tier ran out of candidates, so what fills this \
                 disk is not something the daemon removes on its own: see `loom-daemon clean \
                 --dry-run` and `du` on the volume (#11192)"
            ),
        })
    }
}

/// Log one pass. A pass that ran logs at `warn` (an operator investigating a
/// starved dispatch queue must see that the daemon tried, and what it got); a
/// skipped pass logs at `debug`. A pass that ran and reclaimed nothing also
/// logs its own `ALERT` at `error` (#11192). `ledger` is the root's history
/// once this pass was recorded; `seat_walk_cause` is
/// `crate::tokens_pool::private_workspace::seat_reclaim::last_walk_cause`.
pub fn log_report(report: &EagerReclaimReport, ledger: &PassLedger, seat_walk_cause: Option<&str>) {
    if report.skipped.is_some() {
        log::debug!("{}", report.log_line());
        return;
    }
    log::warn!("{}", report.log_line());
    if let Some(alert) = report.empty_pass_alert(ledger, seat_walk_cause) {
        log::error!("{alert}");
    }
}

// ============================================================================
// The pass (injected seams)
// ============================================================================

/// The reclaim sub-passes plus the free-space probe, injected so
/// [`run_pass`] is unit-testable without a git repo, a forge, `docker`, or a
/// host under genuine disk pressure — the same pure-core/IO-shell split
/// [`crate::deep_clean::run_pass`] and [`crate::docker_image_clean::run_pass`]
/// already use.
///
/// The production wiring ([`run_for`]) binds each of these to the *existing*
/// entry point it corresponds to; nothing here reimplements a reclaim.
pub struct SubPasses<'a> {
    /// Merged-PR worktree reap — returns how many `issue-<N>` worktrees it
    /// removed.
    pub reap_worktrees: &'a dyn Fn(&Path) -> usize,
    /// [`crate::deep_clean::run_for`], curried with the resolved floor.
    pub deep_clean: &'a dyn Fn(&Path) -> DeepCleanReport,
    /// [`crate::docker_image_clean::run_for`].
    pub docker: &'a dyn Fn(&Path) -> DockerRetentionReport,
    /// [`crate::scratch_reclaim::run_for`].
    pub scratch: &'a dyn Fn(&Path) -> ScratchReclaimReport,

    /// Per-ticket scratch roots (`loom-<ticket>-<role>.<random>`) on the
    /// worktree volume / `$HOME` / `$TMPDIR` (#14952):
    /// [`crate::scratch_root_reaper::schedule`].
    pub scratch_roots: &'a dyn Fn(&Path) -> bool,
    /// [`crate::tokens_pool::private_workspace::seat_reclaim::schedule_from_tick`]
    /// (#14678; off the dispatch tick since #14777): decides eligibility
    /// against the existing enable/cooldown gates and schedules the
    /// sequential seat walk on a blocking worker — it returns the
    /// scheduling disposition, never the walk's result.
    pub seats:
        &'a dyn Fn(&Path) -> crate::tokens_pool::private_workspace::seat_reclaim::SeatScheduling,
    /// [`crate::target_orphan_reclaim::run_for`] (#8370).
    pub target_orphans: &'a dyn Fn(&Path) -> TargetOrphanReport,
    /// Free GB on the worktree-root volume, sampled before, between tiers,
    /// and after.
    pub free_gb: &'a dyn Fn(&Path) -> Option<u64>,
    /// [`crate::git_tmp_reclaim::run_for`] (#10995).
    pub git_tmp: &'a dyn Fn(&Path) -> GitTmpReclaimReport,
    /// Whether the disk admission hold is still warranted
    /// ([`crate::disk_floor::still_held`], #18036): it keeps the tiers
    /// escalating even when the worktree volume is above the floor.
    pub hold_engaged: &'a dyn Fn(&Path) -> bool,
    /// [`crate::worktree_reaper::reclaim_idle_targets_below_floor`], curried
    /// with the floor (#11071) and gated by the window it shares with the
    /// scheduled reaper ([`run_idle_targets_if_due`], #11192). `None` when
    /// that window had not elapsed.
    pub idle_targets: &'a dyn Fn(&Path) -> Option<ReclaimReport>,
}

/// Per-root history the pass-level gates read (#11192): when a pass last
/// ran, when the merged-PR worktree reap last ran, and how many passes in a
/// row reclaimed nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassLedger {
    /// When an eager pass last ran for this root.
    pub last_run: Option<DateTime<Utc>>,
    /// When the merged-PR worktree reap sub-pass last ran for this root.
    pub last_worktree_reap: Option<DateTime<Utc>>,
    /// Consecutive passes that reclaimed nothing.
    pub empty_streak: u32,
    /// A pass that ran while a seat walk was in flight reclaimed something
    /// elsewhere (#14777): the walk's completion must not deliver the
    /// deferred empty-pass increment over that definite verdict.
    pub seat_walk_pass_reclaimed: bool,
}

impl PassLedger {
    /// Fold one report in. A skipped pass changes nothing. A pass with a
    /// seat walk still in flight holds the streak where it is: the walk's
    /// verdict is deferred to its completion ([`record_seat_verdict`],
    /// #14777), which delivers the reset-or-advance exactly once.
    pub fn record(&mut self, report: &EagerReclaimReport) {
        if report.skipped.is_some() {
            return;
        }
        self.last_run = Some(report.at);
        if report.worktree_reap_ran {
            self.last_worktree_reap = Some(report.at);
        }
        // A definite non-empty verdict wins immediately, even with a walk in
        // flight; only the empty-pass increment is deferred to the walk.
        self.empty_streak = if report.reclaimed_anything() {
            0
        } else if report.seats_pending {
            self.empty_streak
        } else {
            self.empty_streak.saturating_add(1)
        };
        self.seat_walk_pass_reclaimed = if report.seats_pending {
            self.seat_walk_pass_reclaimed || report.reclaimed_anything()
        } else {
            false
        };
    }
}

/// Everything one [`run_pass`] needs besides its injected seams.
#[derive(Debug, Clone, Copy)]
pub struct EagerReclaimInputs {
    /// Resolved `eagerReclaim.enabled`.
    pub enabled: bool,
    /// Resolved anti-thrash cooldown for this pass itself.
    pub min_interval_secs: u64,
    /// This root's pass history (cooldown and empty-pass backoff).
    pub ledger: PassLedger,
    /// The reaper's resolved `diskWarnFreeGb`: the tier-escalation target,
    /// reported in the log line and handed to the deep-clean sub-pass by
    /// [`run_for`].
    pub floor_gb: u64,
    /// Evaluation timestamp.
    pub now: DateTime<Utc>,
}

/// Whether the merged-PR worktree reap is due (#11192): always, unless the
/// last passes came back empty, in which case it waits `cooldown *
/// 2^min(streak, MAX_EMPTY_BACKOFF_SHIFT)` since it last ran. This is the
/// one sub-pass that polls the forge and has no cooldown of its own.
#[must_use]
pub fn worktree_reap_due(ledger: &PassLedger, now: DateTime<Utc>, min_interval_secs: u64) -> bool {
    if ledger.empty_streak == 0 {
        return true;
    }
    let Some(last) = ledger.last_worktree_reap else {
        return true;
    };
    let shift = ledger.empty_streak.min(MAX_EMPTY_BACKOFF_SHIFT);
    let backoff = min_interval_secs.saturating_mul(1u64 << shift);
    let since = (now - last).num_seconds();
    since < 0 || since >= i64::try_from(backoff).unwrap_or(i64::MAX)
}

/// Run one eager pass over `repo_root`, escalating through the three tiers
/// in the module docs: tier 1 always, each later tier only while a fresh
/// probe still reads free space below the floor (or unmeasurable), or the
/// disk admission hold still stands.
///
/// Within the tiers the order is inherited from
/// [`crate::worktree_reaper::reap_repo`]: the cheap sweeps run first so that
/// the expensive, pressure-gated deep pass re-probes free space *after* them
/// and correctly declines to touch a developer's build cache when the cheap
/// passes already freed enough.
///
/// Returns a report with `skipped: Some(..)` and **no sub-pass invoked** when
/// disabled or inside this pass's own cooldown. It never records cooldown
/// state itself — [`run_for`] owns that, so this stays a pure function of its
/// inputs.
#[must_use]
pub fn run_pass(
    repo_root: &Path,
    inputs: &EagerReclaimInputs,
    passes: &SubPasses<'_>,
) -> EagerReclaimReport {
    let mut report = EagerReclaimReport::empty(repo_root, inputs.floor_gb, inputs.now);

    if !inputs.enabled {
        report.skipped = Some(
            "disabled (autonomous.worktreeReaper.eagerReclaim.enabled=false or \
             LOOM_EAGER_RECLAIM unset-falsy) — the scheduled worktree_reaper pass still applies"
                .to_string(),
        );
        return report;
    }

    if let Some(last) = inputs.ledger.last_run {
        let since_secs = (inputs.now - last).num_seconds();
        let min = i64::try_from(inputs.min_interval_secs).unwrap_or(i64::MAX);
        if since_secs >= 0 && since_secs < min {
            report.skipped = Some(format!(
                "an eager pass ran {since_secs}s ago (cooldown {}s)",
                inputs.min_interval_secs
            ));
            return report;
        }
    }

    let still_short = |free: Option<u64>| {
        free.is_none_or(|gb| gb < inputs.floor_gb) || (passes.hold_engaged)(repo_root)
    };
    report.free_gb_before = (passes.free_gb)(repo_root);

    // Tier 1: Loom debris nobody is using.
    report.tiers_run = 1;
    report.worktree_reap_ran =
        worktree_reap_due(&inputs.ledger, inputs.now, inputs.min_interval_secs);
    if report.worktree_reap_ran {
        report.worktrees_removed = (passes.reap_worktrees)(repo_root);
    }
    // #10995: cheap and precise, so before the pressure-gated deep pass, which
    // then re-probes free space after it — as in `reap_repo`.
    report.git_tmp = Some((passes.git_tmp)(repo_root));
    report.scratch = Some((passes.scratch)(repo_root));
    report.scratch_roots_pending = (passes.scratch_roots)(repo_root);
    // #14777: the seat walk runs off the dispatch tick. Scheduling never
    // blocks the pass; a walk in flight defers this pass's empty-pass
    // verdict to the walk's completion (folded into the originating root's
    // ledger), while the remaining tiers below run as before.
    report.seats = Some(match (passes.seats)(repo_root) {
        crate::tokens_pool::private_workspace::seat_reclaim::SeatScheduling::Pending => {
            report.seats_pending = true;
            crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport {
                skipped: Some(
                    "walk in flight (off the dispatch tick); the verdict is folded into the \
                     originating root's ledger on completion"
                        .into(),
                ),
                seats: Vec::new(),
            }
        }
        crate::tokens_pool::private_workspace::seat_reclaim::SeatScheduling::Skipped(reason) => {
            crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport {
                skipped: Some(reason),
                seats: Vec::new(),
            }
        }
    });
    report.target_orphans = Some((passes.target_orphans)(repo_root));

    // Tier 2 (#11071): kept worktrees' idle build caches, largest first, until
    // free space is back above the floor.
    if still_short((passes.free_gb)(repo_root)) {
        report.tiers_run = 2;
        report.idle_targets = (passes.idle_targets)(repo_root);
        // Tier 3: the primary checkout's own build cache, then docker images.
        if still_short((passes.free_gb)(repo_root)) {
            report.tiers_run = 3;
            report.deep_clean = Some((passes.deep_clean)(repo_root));
            report.docker = Some((passes.docker)(repo_root));
        }
    }

    report.free_gb_after = (passes.free_gb)(repo_root);
    report
}

// ============================================================================
// Process-global per-repo pass history
// ============================================================================

static LEDGERS: OnceLock<Mutex<BTreeMap<PathBuf, PassLedger>>> = OnceLock::new();

fn ledger_slot() -> &'static Mutex<BTreeMap<PathBuf, PassLedger>> {
    LEDGERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn ledger_for(repo_root: &Path) -> PassLedger {
    ledger_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(repo_root)
        .copied()
        .unwrap_or_default()
}

/// Fold `report` into `repo_root`'s ledger and return the updated ledger.
fn record_report(repo_root: &Path, report: &EagerReclaimReport) -> PassLedger {
    let mut map = ledger_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ledger = map.entry(repo_root.to_path_buf()).or_default();
    ledger.record(report);
    *ledger
}

/// Fold one completed off-tick seat walk's verdict into `repo_root`'s ledger
/// (#14777), exactly once, from the walk worker's completion path: a walk
/// that removed something resets the empty-pass streak (the pass that
/// deferred to it was not empty after all); a walk that removed nothing
/// delivers the increment that pass deferred. Called once per root that
/// deferred to the walk — its origin, or any root whose eager pass found it
/// in flight (#15980). A walk that never ran (a skipped report) carries no
/// verdict. Why a walk could not run is not the ledger's to keep — it is
/// host-wide, with the walk (#15968).
pub(crate) fn record_seat_verdict(
    repo_root: &Path,
    report: &crate::tokens_pool::private_workspace::seat_reclaim::SeatReclaimReport,
) {
    if report.skipped.is_some() {
        return;
    }
    let removed = report.reclaimed_anything();
    let mut map = ledger_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ledger = map.entry(repo_root.to_path_buf()).or_default();
    ledger.empty_streak = if removed {
        0
    } else if ledger.seat_walk_pass_reclaimed {
        // A pass during this walk already reset the streak for a real
        // reclaim; an empty walk must not push it back to 1.
        ledger.empty_streak
    } else {
        ledger.empty_streak.saturating_add(1)
    };
    ledger.seat_walk_pass_reclaimed = false;
}

/// [`ledger_for`] for the seat-walk scheduling tests, which live beside the
/// walk they check folds (or does not fold) a verdict.
#[cfg(test)]
#[doc(hidden)]
pub(crate) fn ledger_for_test(repo_root: &Path) -> PassLedger {
    ledger_for(repo_root)
}

/// Drop cooldown state. Test-only seam (the process-global would otherwise
/// leak between tests in the same binary).
#[doc(hidden)]
pub fn reset_state_for_test() {
    ledger_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

// ============================================================================
// Production wiring
// ============================================================================

/// Run one production eager-reclaim pass for `repo_root` and log it.
///
/// **Blocking** — it shells to `df`/`git`/`docker` and may probe the forge over
/// REST, so callers must be on the blocking pool, exactly like the reaper's own
/// `spawn_blocking(move || reap_repo(..))`. The dispatch loop `await`s it
/// through [`tick`].
pub fn run_for(repo_root: &Path) -> EagerReclaimReport {
    run_for_with(repo_root, false)
}

/// The ledger one pass is gated on: entering the disk admission hold ignores
/// the pass cooldown and the empty-pass backoff, once (#18036).
fn gating_ledger(recorded: PassLedger, hold_entry: bool) -> PassLedger {
    if hold_entry {
        PassLedger {
            last_run: None,
            empty_streak: 0,
            ..recorded
        }
    } else {
        recorded
    }
}

/// [`run_for`], as the pass requested on entering the disk admission hold when
/// `hold_entry` is set.
fn run_for_with(repo_root: &Path, hold_entry: bool) -> EagerReclaimReport {
    let config = read_eager_reclaim_config(repo_root);
    let reaper_config = crate::worktree_reaper::read_worktree_reaper_config(repo_root);
    let floor_gb = crate::worktree_reaper::resolve_disk_warn_free_gb(&reaper_config);
    let min_interval_secs = resolve_min_interval_secs(&config);
    let inputs = EagerReclaimInputs {
        enabled: resolve_enabled(&config),
        min_interval_secs,
        ledger: gating_ledger(ledger_for(repo_root), hold_entry),
        floor_gb,
        now: Utc::now(),
    };
    let Some(_running) = single_flight::try_reclaim_pass() else {
        let mut busy = EagerReclaimReport::empty(repo_root, floor_gb, inputs.now);
        busy.skipped = Some(single_flight::PASS_RUNNING.to_string());
        return busy;
    };

    let reap_worktrees = |root: &Path| {
        crate::worktree_reaper::reap_worktrees_only(root, &reaper_config)
            .removed
            .len()
    };
    let deep_clean = |root: &Path| crate::deep_clean::run_for(root, floor_gb);
    let docker = crate::docker_image_clean::run_for;
    let scratch = crate::scratch_reclaim::run_for;
    let scratch_roots = crate::scratch_root_reaper::schedule;
    let seats = crate::tokens_pool::private_workspace::seat_reclaim::schedule_from_tick;
    let target_orphans = crate::target_orphan_reclaim::run_for;
    let free_gb = crate::disk_headroom::worktree_root_free_gb;
    let git_tmp = crate::git_tmp_reclaim::run_for;
    let idle_targets = |root: &Path| {
        let report = run_idle_targets_if_due(
            root,
            floor_gb,
            Utc::now(),
            min_interval_secs,
            &crate::worktree_reaper::reclaim_idle_targets_below_floor,
        )?;
        crate::worktree_reaper::log_idle_target_report(root, &report);
        Some(report)
    };
    let passes = SubPasses {
        reap_worktrees: &reap_worktrees,
        deep_clean: &deep_clean,
        docker: &docker,
        scratch: &scratch,
        scratch_roots: &scratch_roots,
        seats: &seats,
        target_orphans: &target_orphans,
        free_gb: &free_gb,
        git_tmp: &git_tmp,
        idle_targets: &idle_targets,
        hold_engaged: &|_| crate::disk_floor::still_held(),
    };

    let report = run_pass(repo_root, &inputs, &passes);
    let ledger = record_report(repo_root, &report);
    // #15968: why the seat pass could not run is the host walk's to say, and
    // the walk may have been started by any root's scheduled-reaper tick.
    let seat_walk_cause = crate::tokens_pool::private_workspace::seat_reclaim::last_walk_cause();
    log_report(&report, &ledger, seat_walk_cause.as_deref());
    report
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::cell::{Cell, RefCell};

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
    }

    // ===================================================================
    // run_pass — sub-pass invocation, cooldown, disabled
    // ===================================================================

    struct Counters {
        order: RefCell<Vec<&'static str>>,
    }

    impl Counters {
        fn new() -> Self {
            Self {
                order: RefCell::new(Vec::new()),
            }
        }
        fn total(&self) -> usize {
            self.order.borrow().len()
        }
    }

    fn stub_deep_report(root: &Path, now: DateTime<Utc>) -> DeepCleanReport {
        DeepCleanReport {
            repo_root: root.to_path_buf(),
            trigger: crate::deep_clean::DeepCleanTrigger::AboveFloor {
                free_gb: 99,
                floor_gb: 20,
            },
            deferred: None,
            reclaimed: Vec::new(),
            kept: Vec::new(),
            free_gb: Some(99),
            at: now,
        }
    }

    fn stub_docker_report(now: DateTime<Utc>) -> DockerRetentionReport {
        DockerRetentionReport {
            enabled: true,
            plan: None,
            removed: Vec::new(),
            deferred: None,
            inventory_error: None,
            at: now,
        }
    }

    fn stub_scratch_report(root: &Path, now: DateTime<Utc>) -> ScratchReclaimReport {
        ScratchReclaimReport {
            repo_root: root.to_path_buf(),
            enabled: true,
            removed_count: 0,
            removed_bytes: 0,
            deferred: None,
            at: now,
        }
    }

    fn stub_git_tmp_report(root: &Path, now: DateTime<Utc>) -> GitTmpReclaimReport {
        GitTmpReclaimReport {
            repo_root: root.to_path_buf(),
            enabled: true,
            dry_run: false,
            totals: crate::git_tmp_reclaim::SweepTotals::default(),
            skipped: None,
            at: now,
        }
    }

    fn stub_target_orphan_report(root: &Path) -> TargetOrphanReport {
        TargetOrphanReport {
            repo_root: root.to_path_buf(),
            enabled: true,
            ..TargetOrphanReport::default()
        }
    }

    fn stub_idle_target_report() -> ReclaimReport {
        ReclaimReport {
            removed: vec![crate::worktree_reaper::ArtifactDir {
                class: "issue",
                num: 9243,
                worktree: std::path::PathBuf::from("/repo/.loom/worktrees/issue-9243"),
                name: "target".to_string(),
                bytes: 23 * 1024 * 1024 * 1024,
            }],
            ..ReclaimReport::default()
        }
    }

    fn run_with_counters(inputs: &EagerReclaimInputs, counters: &Counters) -> EagerReclaimReport {
        let now = inputs.now;
        let reap = |_: &Path| {
            counters.order.borrow_mut().push("worktrees");
            2usize
        };
        let deep = |root: &Path| {
            counters.order.borrow_mut().push("deep");
            stub_deep_report(root, now)
        };
        let docker = |_: &Path| {
            counters.order.borrow_mut().push("docker");
            stub_docker_report(now)
        };
        let scratch = |root: &Path| {
            counters.order.borrow_mut().push("scratch");
            stub_scratch_report(root, now)
        };
        let scratch_roots = |_: &Path| {
            counters.order.borrow_mut().push("scratch_roots");
            true
        };
        let target_orphans = |root: &Path| {
            counters.order.borrow_mut().push("target_orphans");
            stub_target_orphan_report(root)
        };
        let free_gb = |_: &Path| Some(3u64);
        let git_tmp = |root: &Path| {
            counters.order.borrow_mut().push("git_tmp");
            stub_git_tmp_report(root, now)
        };
        let idle_targets = |_: &Path| {
            counters.order.borrow_mut().push("idle_targets");
            Some(stub_idle_target_report())
        };
        let seats = |_: &Path| {
            counters.order.borrow_mut().push("seats");
            crate::tokens_pool::private_workspace::seat_reclaim::SeatScheduling::Skipped(
                "stub: seats not under test".into(),
            )
        };
        let passes = SubPasses {
            hold_engaged: &|_| false,
            reap_worktrees: &reap,
            deep_clean: &deep,
            docker: &docker,
            scratch: &scratch,
            scratch_roots: &scratch_roots,
            seats: &seats,
            target_orphans: &target_orphans,
            free_gb: &free_gb,
            git_tmp: &git_tmp,
            idle_targets: &idle_targets,
        };
        run_pass(Path::new("/repo"), inputs, &passes)
    }

    fn base_inputs(now: DateTime<Utc>) -> EagerReclaimInputs {
        EagerReclaimInputs {
            enabled: true,
            min_interval_secs: 600,
            ledger: PassLedger::default(),
            floor_gb: 20,
            now,
        }
    }

    #[test]
    fn test_run_pass_invokes_every_sub_pass_in_the_reapers_order() {
        let counters = Counters::new();
        let report = run_with_counters(&base_inputs(t(0)), &counters);
        assert!(report.skipped.is_none());
        assert_eq!(report.worktrees_removed, 2);
        assert_eq!(
            *counters.order.borrow(),
            vec![
                "worktrees",
                "git_tmp",
                "scratch",
                "scratch_roots",
                "seats",
                "target_orphans",
                "idle_targets",
                "deep",
                "docker"
            ],
            "below the floor every tier runs, safest first (#11192)"
        );
        assert!(report.git_tmp.is_some());
        assert_eq!(report.idle_targets.as_ref().unwrap().removed.len(), 1);
        assert!(report.deep_clean.is_some());
        assert!(report.docker.is_some());
        assert!(report.scratch.is_some());
        assert!(report.scratch_roots_pending);
        assert!(report.seats.is_some());
        assert!(report.target_orphans.is_some());
        assert_eq!(report.free_gb_before, Some(3));
        assert_eq!(report.free_gb_after, Some(3));
    }

    #[test]
    fn test_run_pass_inside_its_own_cooldown_invokes_no_sub_pass() {
        let counters = Counters::new();
        let mut inputs = base_inputs(t(300));
        inputs.ledger.last_run = Some(t(0)); // 300s ago, cooldown 600s
        let report = run_with_counters(&inputs, &counters);
        assert!(report.skipped.as_deref().unwrap().contains("cooldown"));
        assert_eq!(counters.total(), 0, "a cooldown-skipped pass must not touch the forge/docker");
        assert!(report.deep_clean.is_none());
    }

    #[test]
    fn test_run_pass_past_its_own_cooldown_runs_again() {
        let counters = Counters::new();
        let mut inputs = base_inputs(t(601));
        inputs.ledger.last_run = Some(t(0));
        let report = run_with_counters(&inputs, &counters);
        assert!(report.skipped.is_none());
        assert_eq!(counters.total(), 9);
    }

    #[test]
    fn test_run_pass_disabled_invokes_no_sub_pass() {
        let counters = Counters::new();
        let mut inputs = base_inputs(t(0));
        inputs.enabled = false;
        let report = run_with_counters(&inputs, &counters);
        assert!(report.skipped.as_deref().unwrap().contains("disabled"));
        assert_eq!(counters.total(), 0);
    }

    // ===================================================================
    // #14777: a seat walk in flight defers the empty-pass verdict
    // ===================================================================

    use crate::tokens_pool::private_workspace::seat_reclaim::{SeatReclaimReport, SeatScheduling};

    /// One below-the-floor pass where every synchronous sub-pass is empty and
    /// the seat trigger returns `scheduling`. All tiers run, so the pass has
    /// a real empty/non-empty verdict to defer.
    fn empty_tiered_pass(now: DateTime<Utc>, scheduling: SeatScheduling) -> EagerReclaimReport {
        let reap = |_: &Path| 0usize;
        let deep = |root: &Path| stub_deep_report(root, now);
        let docker = |_: &Path| stub_docker_report(now);
        let scratch = |root: &Path| stub_scratch_report(root, now);
        let scratch_roots = |_: &Path| false;
        let seats = move |_: &Path| scheduling.clone();
        let target_orphans = |root: &Path| stub_target_orphan_report(root);
        let free_gb = |_: &Path| Some(1u64);
        let git_tmp = |root: &Path| stub_git_tmp_report(root, now);
        let idle_targets = |_: &Path| None;
        let passes = SubPasses {
            hold_engaged: &|_| false,
            reap_worktrees: &reap,
            deep_clean: &deep,
            docker: &docker,
            scratch: &scratch,
            scratch_roots: &scratch_roots,
            seats: &seats,
            target_orphans: &target_orphans,
            free_gb: &free_gb,
            git_tmp: &git_tmp,
            idle_targets: &idle_targets,
        };
        run_pass(Path::new("/repo"), &base_inputs(now), &passes)
    }

    /// A completed off-tick walk's report: `worktrees` removed worktrees and
    /// `scratch` removed scratch entries from one seat that ran.
    fn seat_walk_verdict(worktrees: usize, scratch: usize) -> SeatReclaimReport {
        seat_walk_verdict_with_trees(worktrees, scratch, 0)
    }

    fn seat_walk_verdict_with_trees(
        worktrees: usize,
        scratch: usize,
        trees: usize,
    ) -> SeatReclaimReport {
        use crate::tokens_pool::private_workspace::seat_reclaim::{
            SeatReclaimOutcome, SeatWalkResult,
        };
        SeatReclaimReport {
            skipped: None,
            seats: vec![SeatWalkResult {
                account: "seat-1".into(),
                result: Ok(SeatReclaimOutcome {
                    worktrees_scanned: worktrees,
                    worktrees_removed: worktrees,
                    worktrees_failed: 0,
                    preserved: Vec::new(),
                    bytes: 1024 * u64::try_from(worktrees + scratch + trees).unwrap_or(u64::MAX),
                    scratch_removed: scratch,
                    scratch_scanned: scratch,
                    scratch_bytes: 1024 * u64::try_from(scratch).unwrap_or(u64::MAX),
                    trees_scanned: trees,
                    trees_removed: trees,
                    trees_failed: 0,
                    tree_bytes: 1024 * u64::try_from(trees).unwrap_or(u64::MAX),
                    trees_preserved: Vec::new(),
                    clones_scanned: 0,
                    clones_removed: 0,
                    clones_failed: 0,
                    clone_bytes: 0,
                    clones_preserved: Vec::new(),
                    removed: Vec::new(),
                    ..SeatReclaimOutcome::default()
                }),
                elapsed: std::time::Duration::from_secs(2),
                image: None,
            }],
        }
    }

    /// AC: while the walk is pending, the tick's pass neither alerts nor
    /// advances the empty-pass streak; the walk's completion folds the
    /// verdict into the originating root's ledger exactly once (a
    /// seat-only removal resets the streak, an empty walk delivers the one
    /// deferred increment), and only that root's ledger moves. A pass with
    /// no walk pending completes its verdict as before.
    #[test]
    #[serial]
    fn a_pending_seat_walk_defers_the_empty_pass_verdict_to_the_walk() {
        reset_state_for_test();
        let root = Path::new("/seat-origin");
        let other = Path::new("/other-root");

        // A completed pass with no seat walk (trigger declined) and nothing
        // reclaimed: the streak advances and the alert fires — the
        // pre-#14777 behavior an all-empty host must still see.
        let completed = empty_tiered_pass(t(0), SeatScheduling::Skipped("cooldown".into()));
        assert!(!completed.seats_pending);
        let alert = completed
            .empty_pass_alert(&PassLedger::default(), None)
            .expect("an empty completed pass alerts");
        assert!(alert.contains("reclaim"), "{alert}");
        assert_eq!(record_report(root, &completed).empty_streak, 1);

        // Two passes while a walk is in flight: neither alerts at any streak
        // nor advances it.
        let mut streak = ledger_for(root).empty_streak;
        for _ in 0..2 {
            let pending = empty_tiered_pass(t(601), SeatScheduling::Pending);
            assert!(pending.seats_pending);
            let history = PassLedger {
                empty_streak: streak,
                ..PassLedger::default()
            };
            assert!(
                pending.empty_pass_alert(&history, None).is_none(),
                "a pending walk holds the alert"
            );
            streak = record_report(root, &pending).empty_streak;
            assert_eq!(streak, 1, "a pending walk holds the streak");
        }

        // The other root carries its own streak, unaffected by this root's
        // verdicts.
        let other_completed = empty_tiered_pass(t(0), SeatScheduling::Skipped("cooldown".into()));
        assert_eq!(record_report(other, &other_completed).empty_streak, 1);

        // A seat-only removal resets the originating root's streak.
        record_seat_verdict(root, &seat_walk_verdict(1, 0));
        assert_eq!(ledger_for(root).empty_streak, 0, "a removal resets the streak");
        assert_eq!(ledger_for(other).empty_streak, 1, "credit lands on the origin only");

        // A later pending pass holds the reset; an empty walk then delivers
        // exactly one increment — the one that pass deferred.
        let pending = empty_tiered_pass(t(1202), SeatScheduling::Pending);
        assert_eq!(record_report(root, &pending).empty_streak, 0);
        record_seat_verdict(root, &seat_walk_verdict(0, 0));
        assert_eq!(
            ledger_for(root).empty_streak,
            1,
            "an empty walk advances the streak by exactly one"
        );
        assert_eq!(ledger_for(other).empty_streak, 1);

        // #16005: a tree-only eviction in a seat walk also counts as a real
        // reclaim and resets the originating root's empty-pass streak.
        record_seat_verdict(root, &seat_walk_verdict_with_trees(0, 0, 1));
        assert_eq!(ledger_for(root).empty_streak, 0);
    }

    /// A pass that reclaimed elsewhere while a walk is pending resets the
    /// streak at once, and the walk's empty completion does not push it
    /// back up (#14777 review).
    #[test]
    #[serial]
    fn a_pending_pass_that_reclaimed_elsewhere_resets_and_survives_an_empty_walk() {
        reset_state_for_test();
        let root = Path::new("/seat-origin");
        let empty = empty_tiered_pass(t(0), SeatScheduling::Skipped("cooldown".into()));
        record_report(root, &empty);
        assert_eq!(ledger_for(root).empty_streak, 1);

        let mut pending = empty_tiered_pass(t(601), SeatScheduling::Pending);
        pending.worktrees_removed = 1;
        assert!(pending.reclaimed_anything() && pending.seats_pending);
        assert_eq!(record_report(root, &pending).empty_streak, 0);

        record_seat_verdict(root, &seat_walk_verdict(0, 0));
        assert_eq!(ledger_for(root).empty_streak, 0, "empty walk adds nothing");

        // The flag is spent: a later empty walk after an empty pending pass
        // delivers its one increment.
        record_report(root, &empty_tiered_pass(t(1202), SeatScheduling::Pending));
        record_seat_verdict(root, &seat_walk_verdict(0, 0));
        assert_eq!(ledger_for(root).empty_streak, 1);
    }

    /// #15968: a walk that reached no seat — every one skipped because its
    /// in-container endpoint could not be driven — keeps its cause with the
    /// host walk, and the next empty pass's alert names it instead of
    /// claiming every tier ran out of candidates; the increment the pass
    /// deferred is still delivered. A walk whose seats `ran`, or one that
    /// skipped only benignly, leaves no cause and the alert keeps its wording.
    #[test]
    #[serial]
    fn an_unreachable_seat_walk_redirects_the_next_empty_pass_alert_to_its_cause() {
        use crate::tokens_pool::private_workspace::seat_reclaim::{
            self as seat_walk, SeatSkip, SeatWalkResult,
        };
        reset_state_for_test();
        seat_walk::reset_state_for_test();
        let root = Path::new("/seat-origin");

        let skipped = |account: &str, skip: SeatSkip| SeatWalkResult {
            account: account.into(),
            result: Err(skip),
            elapsed: std::time::Duration::from_millis(12),
            image: None,
        };
        let stale = |account: &str| {
            skipped(
                account,
                SeatSkip::EndpointUnusable(
                    "private workspace endpoint protocol mismatch; update session image (session \
                     image example/private-session:old)"
                        .into(),
                ),
            )
        };
        let unreachable = SeatReclaimReport {
            skipped: None,
            seats: vec![stale("agent-1"), stale("agent-2")],
        };

        // The eager pass that scheduled the walk deferred its verdict; the
        // walk delivers the increment and keeps its cause host-wide, and the
        // next pass — the seat trigger now in cooldown — names the cause.
        assert_eq!(
            record_report(root, &empty_tiered_pass(t(0), SeatScheduling::Pending)).empty_streak,
            0
        );
        seat_walk::record_walk_cause(&unreachable);
        record_seat_verdict(root, &unreachable);
        let cause = seat_walk::last_walk_cause();
        assert!(
            cause.as_deref().is_some_and(|cause| cause
                .contains("2 of 2 seat(s) could not be reached")
                && cause.contains("[image] agent-1, agent-2")
                && cause.contains("example/private-session:old")
                && cause.contains("update the session image")),
            "{cause:?}"
        );

        let later = empty_tiered_pass(t(601), SeatScheduling::Skipped("cooldown".into()));
        let ledger = record_report(root, &later);
        assert_eq!(ledger.empty_streak, 2, "the deferred increment is still delivered");
        let alert = later
            .empty_pass_alert(&ledger, cause.as_deref())
            .expect("an empty pass alerts");
        assert!(alert.contains("2 in a row"), "{alert}");
        assert!(
            alert.contains("The seat pass could not run (2 of 2 seat(s) could not be reached"),
            "{alert}"
        );
        assert!(!alert.contains("ran out of candidates"), "{alert}");
        let logs =
            crate::test_log_capture::capture_logs(|| log_report(&later, &ledger, cause.as_deref()));
        assert!(
            logs.iter()
                .any(|(level, line)| *level == log::Level::Error && line.contains("could not run")),
            "{logs:?}"
        );

        // The same pass after a walk that reached its seats keeps the
        // honest "ran out of candidates".
        let plain = later
            .empty_pass_alert(&ledger, None)
            .expect("still an empty pass");
        assert!(plain.contains("ran out of candidates"), "{plain}");
        assert!(!plain.contains("could not run"), "{plain}");

        // Benign skips alone are the pass working as designed: no cause, and
        // the deferred increment is still delivered.
        let busy = SeatReclaimReport {
            skipped: None,
            seats: vec![
                skipped("agent-1", SeatSkip::Busy),
                skipped("agent-2", SeatSkip::NotIdle),
            ],
        };
        assert!(busy.unusable_cause().is_none());
        record_seat_verdict(root, &busy);
        seat_walk::record_walk_cause(&busy);
        assert!(seat_walk::last_walk_cause().is_none());

        // A walk that reached its seats and found nothing to reclaim clears
        // the cause; one that never ran carries nothing.
        seat_walk::record_walk_cause(&unreachable);
        assert!(seat_walk::last_walk_cause().is_some());
        seat_walk::record_walk_cause(&seat_walk_verdict(0, 0));
        assert!(seat_walk::last_walk_cause().is_none());
        seat_walk::record_walk_cause(&SeatReclaimReport {
            skipped: Some("disabled".into()),
            seats: Vec::new(),
        });
        assert!(seat_walk::last_walk_cause().is_none());
    }

    /// #17166: a walk whose every seat skipped `image` while the disk sits
    /// below the floor is one ALERT naming the daemon inside the containers
    /// and the release the seat pass is written against — the operator-facing
    /// failure the walk's own `warn`, which went unread for hours, was not.
    #[test]
    #[serial]
    fn an_all_image_seat_walk_alerts_with_the_in_container_and_the_required_versions() {
        use crate::tokens_pool::private_workspace::seat_reclaim::{
            self as seat_walk, SeatReclaimReport, SeatSkip, SeatWalkResult,
        };
        reset_state_for_test();
        seat_walk::reset_state_for_test();
        let root = Path::new("/seat-origin");

        // The skip the host builds for an image too old for the verb.
        let stale = |account: &str| SeatWalkResult {
            account: account.into(),
            result: Err(SeatSkip::EndpointUnusable(
                "private workspace endpoint failed; use a current session image supporting \
                 private-workspace protocol: Docker exec failed; inspect the session with \
                 Docker locally; in-container loom-daemon 0.20.9 (session image \
                 example/private-session:0.20.9)"
                    .into(),
            )),
            elapsed: std::time::Duration::from_millis(300),
            image: None,
        };
        let report = SeatReclaimReport {
            skipped: None,
            seats: vec![stale("agent-1"), stale("agent-2")],
        };

        // The eager pass that scheduled the walk deferred its verdict to it;
        // the walk keeps its cause for the next pass below the floor.
        assert_eq!(
            record_report(root, &empty_tiered_pass(t(0), SeatScheduling::Pending)).empty_streak,
            0
        );
        seat_walk::record_walk_cause(&report);
        record_seat_verdict(root, &report);
        let cause = seat_walk::last_walk_cause().expect("no seat ran");

        // The next empty pass is one ALERT at `error`, naming both versions.
        let later = empty_tiered_pass(t(601), SeatScheduling::Skipped("cooldown".into()));
        let ledger = record_report(root, &later);
        let alert = later
            .empty_pass_alert(&ledger, Some(&cause))
            .expect("an empty pass below the floor alerts");
        for needle in ["in-container loom-daemon 0.20.9", "0.20.14", "0.20.67"] {
            assert!(alert.contains(needle), "alert missing {needle:?}: {alert}");
        }
        let logs = crate::test_log_capture::capture_logs(|| {
            log_report(&later, &ledger, Some(&cause));
        });
        let alerts: Vec<&str> = logs
            .iter()
            .filter(|(level, _)| *level == log::Level::Error)
            .map(|(_, line)| line.as_str())
            .collect();
        assert_eq!(alerts.len(), 1, "one ALERT per empty pass: {logs:?}");
        for needle in [
            "eager_reclaim: ALERT",
            "free vs. floor 20G",
            "The seat pass could not run (2 of 2 seat(s) could not be reached",
            "in-container loom-daemon 0.20.9",
            "update the session image",
        ] {
            assert!(alerts[0].contains(needle), "ALERT missing {needle:?}: {alerts:?}");
        }
    }

    // ===================================================================
    // Cooldown pass-through: the eager trigger must NOT shorten or bypass
    // any sub-pass's own cooldown (#7512 AC1).
    // ===================================================================

    #[test]
    fn test_eager_pass_does_not_bypass_deep_cleans_six_hour_cooldown() {
        // The deep-clean seam here is the REAL `deep_clean::run_pass` — the
        // decision half of the exact entry point `run_for` binds — told that a
        // pass fired 1h ago under a 6h cooldown, on a host genuinely below its
        // floor. It must decline, and must never reach the (injected, counted)
        // removal step.
        let swept = Cell::new(0usize);
        let sweep = |_: &Path| {
            swept.set(swept.get() + 1);
            crate::deep_clean::SweepOutcome::Swept(Vec::new())
        };
        let opts = crate::deep_clean::deep_clean_options(
            crate::worktree_ops::clean::DEFAULT_GRACE_PERIOD_SECS,
        );
        let now = t(0);
        let deep_inputs = crate::deep_clean::DeepCleanInputs {
            opts: &opts,
            enabled: true,
            floor_gb: 20,
            min_interval_secs: 6 * 3600,
            last_fired: Some(now - chrono::Duration::hours(1)),
            now,
        };
        let deep =
            |root: &Path| crate::deep_clean::run_pass(root, &deep_inputs, &|_| Some(1u64), &sweep);

        let reap = |_: &Path| 0usize;
        let docker = |_: &Path| stub_docker_report(now);
        let scratch = |root: &Path| stub_scratch_report(root, now);
        let seats = |_: &Path| {
            crate::tokens_pool::private_workspace::seat_reclaim::SeatScheduling::Skipped(
                "stub: seats not under test".into(),
            )
        };
        let target_orphans = |root: &Path| stub_target_orphan_report(root);
        let free_gb = |_: &Path| Some(1u64);
        let git_tmp = |root: &Path| stub_git_tmp_report(root, now);
        let idle_targets = |_: &Path| Some(ReclaimReport::default());
        let scratch_roots_stub = |_: &Path| false;
        let passes = SubPasses {
            hold_engaged: &|_| false,
            reap_worktrees: &reap,
            deep_clean: &deep,
            docker: &docker,
            scratch: &scratch,
            scratch_roots: &scratch_roots_stub,
            seats: &seats,
            target_orphans: &target_orphans,
            free_gb: &free_gb,
            git_tmp: &git_tmp,
            idle_targets: &idle_targets,
        };
        let report = run_pass(Path::new("/repo"), &base_inputs(now), &passes);

        let deep_report = report.deep_clean.unwrap();
        assert!(
            matches!(deep_report.trigger, crate::deep_clean::DeepCleanTrigger::Cooldown { .. }),
            "eager trigger must inherit deep_clean's own cooldown verdict, got {:?}",
            deep_report.trigger
        );
        assert_eq!(swept.get(), 0, "a cooled-down deep clean must not remove anything");
    }

    #[test]
    #[serial]
    fn test_eager_pass_does_not_bypass_dockers_thirty_minute_cooldown() {
        // `docker_image_clean::run_for` is the exact seam the production
        // wiring binds. With its host-wide cooldown freshly armed it must
        // short-circuit — returning a cooldown-marked report WITHOUT shelling
        // out to `docker` at all (which is also why this test is safe to run
        // on a developer machine that has real images).
        crate::docker_image_clean::reset_state_for_test();
        crate::docker_image_clean::record_evaluated_for_test(Utc::now());
        let tmp = tempfile::tempdir().unwrap();
        let report = crate::docker_image_clean::run_for(tmp.path());
        assert!(
            report
                .deferred
                .as_deref()
                .unwrap_or_default()
                .contains("cooldown"),
            "expected a cooldown-marked report, got {report:?}"
        );
        assert!(report.plan.is_none());
        assert!(report.removed.is_empty());
        crate::docker_image_clean::reset_state_for_test();
    }

    #[test]
    #[serial]
    fn test_run_for_records_its_own_cooldown_and_the_second_call_is_a_noop() {
        // End-to-end through the production `run_for`, but with the eager pass
        // DISABLED so no sub-pass shells out: proves the skip path is taken
        // and nothing is recorded. The enabled/cooldown-recording half is
        // covered by `run_pass`'s injected-seam tests above, which can assert
        // sub-pass invocation counts without touching a real host.
        reset_state_for_test();
        std::env::set_var(EAGER_RECLAIM_ENABLE_ENV, "0");
        let tmp = tempfile::tempdir().unwrap();
        let report = run_for(tmp.path());
        std::env::remove_var(EAGER_RECLAIM_ENABLE_ENV);
        assert!(report.skipped.as_deref().unwrap().contains("disabled"));
        assert!(
            ledger_for(tmp.path()).last_run.is_none(),
            "a skipped pass must not arm the cooldown"
        );
    }

    // ===================================================================
    // Config resolution
    // ===================================================================

    #[test]
    #[serial]
    fn test_resolve_enabled_defaults_true() {
        std::env::remove_var(EAGER_RECLAIM_ENABLE_ENV);
        assert!(resolve_enabled(&EagerReclaimConfig::default()));
    }

    #[test]
    #[serial]
    fn test_resolve_enabled_config_false() {
        std::env::remove_var(EAGER_RECLAIM_ENABLE_ENV);
        assert!(!resolve_enabled(&EagerReclaimConfig {
            enabled: Some(false),
            min_interval_secs: None,
        }));
    }

    #[test]
    #[serial]
    fn test_resolve_enabled_env_overrides_config() {
        std::env::set_var(EAGER_RECLAIM_ENABLE_ENV, "0");
        assert!(!resolve_enabled(&EagerReclaimConfig {
            enabled: Some(true),
            min_interval_secs: None,
        }));
        std::env::remove_var(EAGER_RECLAIM_ENABLE_ENV);
    }

    #[test]
    #[serial]
    fn test_resolve_min_interval_precedence() {
        std::env::remove_var(EAGER_RECLAIM_MIN_INTERVAL_ENV);
        assert_eq!(
            resolve_min_interval_secs(&EagerReclaimConfig::default()),
            DEFAULT_EAGER_MIN_INTERVAL_SECS
        );
        let config = EagerReclaimConfig {
            enabled: None,
            min_interval_secs: Some(120),
        };
        assert_eq!(resolve_min_interval_secs(&config), 120);
        std::env::set_var(EAGER_RECLAIM_MIN_INTERVAL_ENV, "45");
        assert_eq!(resolve_min_interval_secs(&config), 45);
        // A zero env value falls through rather than disabling the gate.
        std::env::set_var(EAGER_RECLAIM_MIN_INTERVAL_ENV, "0");
        assert_eq!(resolve_min_interval_secs(&config), 120);
        std::env::remove_var(EAGER_RECLAIM_MIN_INTERVAL_ENV);
    }

    // ===================================================================
    // Log line (#7512 AC4)
    // ===================================================================

    #[test]
    fn test_log_line_names_every_sub_pass_and_the_floor() {
        let counters = Counters::new();
        let report = run_with_counters(&base_inputs(t(0)), &counters);
        let line = report.log_line();
        assert!(
            line.starts_with("eager_reclaim:"),
            "must not be confusable with worktree_reaper:'s scheduled-pass line"
        );
        for needle in [
            "worktrees",
            "deep-clean",
            "docker",
            "scratch",
            "scratch-roots",
            "git-tmp",
            "cargo-target orphans",
            "idle worktree targets 1 dir(s) (23.0G)",
            "floor 20G",
        ] {
            assert!(line.contains(needle), "log line missing {needle}: {line}");
        }
    }

    #[test]
    fn test_log_line_for_a_skipped_pass_says_why() {
        let counters = Counters::new();
        let mut inputs = base_inputs(t(10));
        inputs.ledger.last_run = Some(t(0));
        let report = run_with_counters(&inputs, &counters);
        assert!(report.log_line().contains("cooldown"));
    }
}
