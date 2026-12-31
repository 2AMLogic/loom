//! Reclaim of the daemon's own `/tmp`-shaped per-agent scratch under
//! `<repo_root>/.loom/claude-config/<agent>/tmp` (#7512, item 3).
//!
//! # Why this convention, not bare `/tmp`
//!
//! #7512's curation pass grepped `loom-daemon/src` for a `/tmp/<sweep>*` or
//! pytest-`basetemp` convention the way #5919's `deep_clean` module found for
//! `target/`/`node_modules/`, and found none — the daemon does not itself
//! create sweep-scoped scratch directly under the OS `/tmp`. What it *does*
//! create, and own outright, is `TMPDIR` for every spawned agent session:
//! [`crate::agent_session::spawn`] sets `TMPDIR='<config_dir>/tmp'` where
//! `config_dir` is `<repo_root>/.loom/claude-config/<agent-name>` (see
//! [`crate::terminal`]'s `MUTABLE_DIRS`, which lists `"tmp"` as one of the
//! per-agent directories re-provisioned on every terminal/session init).
//! Every file a Claude Code session writes via its own `$TMPDIR` — which
//! includes exactly the ad hoc scratch a sweep creates mid-run — lands there,
//! not in the shared OS `/tmp`. That directory is therefore the daemon's real,
//! already-established "sweep scratch" convention; this module is what
//! reclaims it, rather than inventing a new naming scheme nobody writes to.
//!
//! The Observed section's "~1.8G of sweep scratch under `/tmp` (`*-review`,
//! `*-check`, `wave-spike`)" most likely came from ad hoc shell commands typed
//! *during* an agent session (a `mktemp -d` or similar) rather than a
//! daemon-tracked path — those are outside the daemon's ownership scope and
//! stay an operator's call, per CLAUDE.md's guard-hooks doctrine of never
//! touching a cache the daemon did not create. This module reclaims what the
//! daemon actually owns and can attribute: agent `TMPDIR` contents.
//!
//! # Safety: age + strict path scoping, no new mechanism for the removal itself
//!
//! [`is_scoped_scratch_path`] refuses anything that is not literally
//! `<repo_root>/.loom/claude-config/<agent>/tmp/...` — never a sibling mutable
//! dir (`projects/`, `session-env/`, ...), never anything outside
//! `.loom/claude-config` at all. [`is_reclaimable_age`] is the only other
//! gate: an entry younger than the configured floor (default 24h) is left
//! alone regardless of size, since a live or recently-finished sweep's scratch
//! is expected to be far younger than that. There is no liveness probe here
//! (unlike the worktree reaper's "is a process still using this?" check) —
//! the age floor is the entire safety boundary, which is why it defaults
//! generously above any plausible single-sweep duration.
//!
//! # Cadence
//!
//! Wired into [`crate::eager_reclaim::run_for`] (#7512) rather than the
//! scheduled 15-minute [`crate::worktree_reaper`] tick — it is new, so there
//! is no existing cadence to preserve, and running it opportunistically
//! alongside the eager disk-pressure trigger is simplest. It has its own
//! process-global, per-repo cooldown ([`DEFAULT_SCRATCH_MIN_INTERVAL_SECS`])
//! so a disk that stays below the floor for many consecutive dispatch ticks
//! does not re-walk `.loom/claude-config/*/tmp` every 60 seconds.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::fs_util::human_size;
use crate::host_wide_cooldown::PerRepoCooldown;

// ============================================================================
// Constants
// ============================================================================

/// Master on/off env override. Default-on: `0`/`false`/`no`/`off` disables,
/// `1`/`true`/`yes`/`on` force-enables even when config disables it.
pub const SCRATCH_RECLAIM_ENABLE_ENV: &str = "LOOM_SCRATCH_RECLAIM";

/// Env override for the reclaim age floor (hours).
pub const SCRATCH_RECLAIM_MAX_AGE_HOURS_ENV: &str = "LOOM_SCRATCH_RECLAIM_MAX_AGE_HOURS";

/// Env override for the idle private-clone working-tree eviction age floor
/// (hours, #16005). `0` disables the eviction.
pub const SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV: &str =
    "LOOM_SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS";

/// Env override for the whole-clone removal idle window (hours, #16145):
/// an additional clone whose tree was already evicted and whose last
/// preparation is at least this old is removed, `.git` included. `0`
/// disables the removal.
pub const SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV: &str =
    "LOOM_SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS";

/// Env override for the cooldown between passes (seconds).
pub const SCRATCH_RECLAIM_MIN_INTERVAL_ENV: &str = "LOOM_SCRATCH_RECLAIM_MIN_INTERVAL_SECS";

/// Env override for the scratch-**root** pass's dry-run mode (#14952). `1`
/// plans removals and reports them without deleting; `0` runs live.
pub const SCRATCH_RECLAIM_DRY_RUN_ENV: &str = "LOOM_SCRATCH_RECLAIM_DRY_RUN";

/// Env override for the bounded maintenance window a job admission gives a
/// busy private-workspace seat before the job begins (seconds, #17486).
/// Absent or `0` keeps the window off.
pub const SCRATCH_RECLAIM_MAINTENANCE_WINDOW_ENV: &str =
    "LOOM_SCRATCH_RECLAIM_MAINTENANCE_WINDOW_SECS";

/// Env override for the minimum interval between two maintenance turns of one
/// seat (seconds, #17486).
pub const SCRATCH_RECLAIM_MAINTENANCE_MIN_INTERVAL_ENV: &str =
    "LOOM_SCRATCH_RECLAIM_MAINTENANCE_MIN_INTERVAL_SECS";

/// Env override for the interval between two walks the scheduled reaper's
/// tick starts over the seat volumes (seconds, #17497).
pub const SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV: &str =
    "LOOM_SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_SECS";

/// Default age floor: 24 hours. Comfortably above any single sweep's
/// wall-clock duration, so a live or just-finished session's `TMPDIR`
/// contents are never in the blast radius.
pub const DEFAULT_SCRATCH_MAX_AGE_HOURS: u64 = 24;

/// Default age floor for evicting an idle private-workspace clone's working
/// tree (#16005): 168 hours (7 days). Keeps `.git` intact so the next
/// preparation re-materializes the working tree from local/mirrored objects.
/// A configured `0` disables the eviction.
pub const DEFAULT_CLONE_MAX_AGE_HOURS: u64 = 7 * 24;

/// Default idle window after which an already tree-evicted private-workspace
/// clone is removed whole, `.git` included (#16145): 720 hours (30 days).
/// Longer than [`DEFAULT_CLONE_MAX_AGE_HOURS`] so a clone loses its tree
/// first and its object store only after a second, longer idle stretch. A
/// configured `0` disables the removal.
pub const DEFAULT_CLONE_REMOVE_AFTER_HOURS: u64 = 30 * 24;

/// Default cooldown between passes: 30 minutes. This is a pure local
/// filesystem walk (no forge/`docker` shell-out), so the cooldown exists only
/// to keep the eager trigger's log line from repeating every 60s while a disk
/// stays below the floor, not to protect a scarce resource.
pub const DEFAULT_SCRATCH_MIN_INTERVAL_SECS: u64 = 1_800;

/// Default interval between two seat walks the scheduled reaper's tick
/// starts (#17497): 6 hours. Unlike the scratch-root pass above, a seat walk
/// is not cheap: it runs Git's status over every linked checkout of every
/// seat volume on the host, back to back, and on a 14-seat crew host that
/// kept the disk busy for 351–1,178 s per walk, 38% of the day at the
/// 30-minute pass cooldown. An eligible item now waits at most one interval
/// past its floor — small against scratch's 24 h and the clone windows'
/// 7 d and 30 d — and a disk below the free-space floor still gets a walk
/// per [`DEFAULT_SCRATCH_MIN_INTERVAL_SECS`] from the eager pass.
pub const DEFAULT_SEAT_WALK_INTERVAL_SECS: u64 = 6 * 60 * 60;

/// The longest seat-walk interval a configuration can ask for: 7 days. A
/// periodic walk never silently stops because of a typo; the eager pass
/// below the free-space floor is unaffected either way.
pub const MAX_SEAT_WALK_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

// ============================================================================
// Config (.loom/config.json → autonomous.worktreeReaper.scratchReclaim)
// ============================================================================

/// The subset of `.loom/config.json →
/// autonomous.worktreeReaper.scratchReclaim` this module consumes. Every
/// field is `Option` so an absent key falls through to the env-var /
/// built-in-default resolution — precedence **env > config > default**,
/// matching [`crate::deep_clean::DeepCleanConfig`] and every other
/// `autonomous.*` surface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScratchReclaimConfig {
    /// `…scratchReclaim.enabled` (default **true**).
    pub enabled: Option<bool>,
    /// `…scratchReclaim.maxAgeHours` — reclaim entries at least this old.
    pub max_age_hours: Option<u64>,
    /// `…scratchReclaim.cloneMaxAgeHours` — evict idle private-clone working
    /// trees unused for at least this many hours (#16005, default 168 = 7d).
    /// `Some(0)` disables the eviction.
    pub clone_max_age_hours: Option<u64>,
    /// `…scratchReclaim.cloneRemoveAfterHours` — remove an already
    /// tree-evicted private clone whole, `.git` included, unused for at least
    /// this many hours (#16145, default 720 = 30d). `Some(0)` disables it.
    pub clone_remove_after_hours: Option<u64>,
    /// `…scratchReclaim.minIntervalSecs` — cooldown between passes (a
    /// zero/invalid value drops to `None`).
    pub min_interval_secs: Option<u64>,
    /// `…scratchReclaim.dryRun` defaults to **true**. The scratch-root
    /// reaper ([`crate::scratch_root_reaper`]) reports eligible roots in
    /// preview mode. An explicit false enables removal. The TMPDIR pass
    /// ignores this field.
    pub dry_run: Option<bool>,
    /// `…scratchReclaim.maintenanceWindowSecs` — the bounded window a job
    /// admission gives its seat for one maintenance turn before the job
    /// begins (#17486). Absent or `0` keeps it off.
    pub maintenance_window_secs: Option<u64>,
    /// `…scratchReclaim.maintenanceMinIntervalSecs` — the minimum interval
    /// between two maintenance turns of one seat (#17486); falls back to the
    /// pass cooldown `minIntervalSecs`.
    pub maintenance_min_interval_secs: Option<u64>,
    /// `…scratchReclaim.seatWalkIntervalSecs` — the interval between two seat
    /// walks the scheduled reaper's tick starts (#17497); never shorter than
    /// the pass cooldown `minIntervalSecs` (a zero/invalid value drops to
    /// `None`).
    pub seat_walk_interval_secs: Option<u64>,
}

/// Read `.loom/config.json → autonomous.worktreeReaper.scratchReclaim`,
/// soft-failing every field to `None` (env/default resolution) on a missing
/// file, malformed JSON, or a missing block.
#[must_use]
pub fn read_scratch_reclaim_config(repo_root: &Path) -> ScratchReclaimConfig {
    scratch_reclaim_config_in(&crate::config_resolver::resolve_effective_config(repo_root))
}

/// The reclaim knobs of an already resolved effective config.
#[must_use]
pub fn scratch_reclaim_config_in(effective: &serde_json::Value) -> ScratchReclaimConfig {
    let Some(block) =
        crate::config_resolver::get_path(effective, "autonomous.worktreeReaper.scratchReclaim")
    else {
        return ScratchReclaimConfig::default();
    };

    ScratchReclaimConfig {
        enabled: block.get("enabled").and_then(serde_json::Value::as_bool),
        max_age_hours: block.get("maxAgeHours").and_then(serde_json::Value::as_u64),
        clone_max_age_hours: block
            .get("cloneMaxAgeHours")
            .and_then(serde_json::Value::as_u64),
        clone_remove_after_hours: block
            .get("cloneRemoveAfterHours")
            .and_then(serde_json::Value::as_u64),
        min_interval_secs: block
            .get("minIntervalSecs")
            .and_then(serde_json::Value::as_u64)
            .filter(|&s| s > 0),
        dry_run: block.get("dryRun").and_then(serde_json::Value::as_bool),
        maintenance_window_secs: block
            .get("maintenanceWindowSecs")
            .and_then(serde_json::Value::as_u64),
        maintenance_min_interval_secs: block
            .get("maintenanceMinIntervalSecs")
            .and_then(serde_json::Value::as_u64)
            .filter(|&s| s > 0),
        seat_walk_interval_secs: block
            .get("seatWalkIntervalSecs")
            .and_then(serde_json::Value::as_u64)
            .filter(|&s| s > 0),
    }
}

/// Resolve whether the pass runs — precedence **env > config > default(true)**.
#[must_use]
pub fn resolve_enabled(config: &ScratchReclaimConfig) -> bool {
    crate::env_flag::env_flag(SCRATCH_RECLAIM_ENABLE_ENV)
        .or(config.enabled)
        .unwrap_or(true)
}

/// Resolve the age floor (hours) — precedence **env > config > default**.
#[must_use]
pub fn resolve_max_age_hours(config: &ScratchReclaimConfig) -> u64 {
    std::env::var(SCRATCH_RECLAIM_MAX_AGE_HOURS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(config.max_age_hours)
        .unwrap_or(DEFAULT_SCRATCH_MAX_AGE_HOURS)
}

/// Resolve the idle private-clone working-tree eviction age floor (hours,
/// #16005) — precedence **env > config > default(168)**. A resolved `0`
/// disables the eviction (#16145): the env and config forms both accept it,
/// and an unparseable env value falls through to config rather than silently
/// switching the pass off.
#[must_use]
pub fn resolve_clone_max_age_hours(config: &ScratchReclaimConfig) -> u64 {
    std::env::var(SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(config.clone_max_age_hours)
        .unwrap_or(DEFAULT_CLONE_MAX_AGE_HOURS)
}

/// Resolve the idle window (hours) after which an already tree-evicted
/// private clone is removed whole, `.git` included (#16145) — precedence
/// **env > config > default(720)**. A resolved `0` disables the removal.
#[must_use]
pub fn resolve_clone_remove_after_hours(config: &ScratchReclaimConfig) -> u64 {
    std::env::var(SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(config.clone_remove_after_hours)
        .unwrap_or(DEFAULT_CLONE_REMOVE_AFTER_HOURS)
}

/// Resolve the cooldown (seconds) — precedence **env > config > default**. A
/// zero or unparseable env value falls through rather than disabling the
/// anti-thrash gate.
#[must_use]
pub fn resolve_min_interval_secs(config: &ScratchReclaimConfig) -> u64 {
    crate::env_flag::env_positive(SCRATCH_RECLAIM_MIN_INTERVAL_ENV)
        .or(config.min_interval_secs)
        .unwrap_or(DEFAULT_SCRATCH_MIN_INTERVAL_SECS)
}

/// Resolve the maintenance window a job admission gives its seat (seconds,
/// #17486) — precedence **env > config > off**. `0` is off; anything above
/// the seat verb's own exec budget is clamped to it, so a window can never
/// hold a job longer than one periodic pass could.
#[must_use]
pub fn resolve_maintenance_window_secs(config: &ScratchReclaimConfig) -> u64 {
    crate::env_flag::env_positive(SCRATCH_RECLAIM_MAINTENANCE_WINDOW_ENV)
        .or(config.maintenance_window_secs)
        .unwrap_or(0)
}

/// Resolve the interval between two seat walks the scheduled reaper's tick
/// starts (seconds, #17497) — precedence **env > config > default**, never
/// shorter than the pass cooldown [`resolve_min_interval_secs`] (both paths
/// start at most one walk per cooldown, host-wide) and never longer than
/// [`MAX_SEAT_WALK_INTERVAL_SECS`]. A zero, negative, fractional or
/// unparseable value falls through to the next tier.
#[must_use]
pub fn resolve_seat_walk_interval_secs(config: &ScratchReclaimConfig) -> u64 {
    crate::env_flag::env_positive(SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV)
        .or(config.seat_walk_interval_secs)
        .unwrap_or(DEFAULT_SEAT_WALK_INTERVAL_SECS)
        .min(MAX_SEAT_WALK_INTERVAL_SECS)
        .max(resolve_min_interval_secs(config))
}

/// Resolve the minimum interval between two maintenance turns of one seat
/// (seconds, #17486) — precedence **env > config > the pass cooldown**.
#[must_use]
pub fn resolve_maintenance_min_interval_secs(config: &ScratchReclaimConfig) -> u64 {
    crate::env_flag::env_positive(SCRATCH_RECLAIM_MAINTENANCE_MIN_INTERVAL_ENV)
        .or(config.maintenance_min_interval_secs)
        .unwrap_or_else(|| resolve_min_interval_secs(config))
}

/// Resolve dry-run mode for [`crate::scratch_root_reaper::run_for`].
/// The environment overrides config and the default is preview. An invalid
/// environment value also selects preview.
#[must_use]
pub fn resolve_dry_run(config: &ScratchReclaimConfig) -> bool {
    match std::env::var(SCRATCH_RECLAIM_DRY_RUN_ENV) {
        Ok(v) => !crate::env_flag::parse_falsy(&v),
        Err(std::env::VarError::NotPresent) => config.dry_run.unwrap_or(true),
        Err(std::env::VarError::NotUnicode(_)) => true,
    }
}

// ============================================================================
// Pure gates
// ============================================================================

/// Whether an entry whose modification time is `age_secs` old is eligible for
/// removal at the `max_age_secs` floor. Pure so the age gate is unit-testable
/// in compressed time — no real 24-hour-old file needed.
///
/// A negative `age_secs` (clock skew, or a file whose mtime is in the future)
/// is never reclaimable — `max_age_secs` is floored at `0` so a misconfigured
/// `0`-hour floor cannot turn this into "reclaim everything including brand
/// new files" via a negative comparison quirk.
#[must_use]
pub fn is_reclaimable_age(age_secs: i64, max_age_secs: i64) -> bool {
    age_secs >= 0 && age_secs >= max_age_secs.max(0)
}

/// Whether `path` sits inside `<repo_root>/.loom/claude-config/<agent>/tmp/…`
/// — the *only* shape this pass is ever allowed to touch (#7512). Refuses a
/// sibling mutable dir under the same agent (`projects/`, `session-env/`,
/// `shell-snapshots/`, …), the agent directory itself, and anything outside
/// `.loom/claude-config` entirely — including a bare OS `/tmp` path, which
/// this module never scans in the first place (see module docs for why).
#[must_use]
pub fn is_scoped_scratch_path(repo_root: &Path, path: &Path) -> bool {
    let base = repo_root.join(".loom").join("claude-config");
    let Ok(rel) = path.strip_prefix(&base) else {
        return false;
    };
    let mut components = rel.components();
    // First component: the agent name (must be present, any name).
    if components.next().is_none() {
        return false;
    }
    // Second component must be literally "tmp".
    matches!(components.next(), Some(std::path::Component::Normal(c)) if c == "tmp")
}

// ============================================================================
// I/O
// ============================================================================

/// Enumerate every `<repo_root>/.loom/claude-config/<agent>/tmp` directory
/// that currently exists. Missing `.loom/claude-config` (no agents ever
/// spawned here) resolves to an empty list, not an error.
fn candidate_tmp_dirs(repo_root: &Path) -> Vec<PathBuf> {
    let base = repo_root.join(".loom").join("claude-config");
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&base) else {
        return out;
    };
    for entry in entries.flatten() {
        let agent_dir = entry.path();
        if agent_dir.is_dir() {
            let tmp = agent_dir.join("tmp");
            if tmp.is_dir() {
                out.push(tmp);
            }
        }
    }
    out
}

/// Age of `path` in seconds relative to `now`, or `None` if its metadata /
/// modification time is unreadable (treated as "not reclaimable", never as
/// "infinitely old").
fn entry_age_secs(path: &Path, now: DateTime<Utc>) -> Option<i64> {
    let modified: DateTime<Utc> = std::fs::metadata(path).ok()?.modified().ok()?.into();
    Some((now - modified).num_seconds())
}

/// Sweep every candidate `tmp/` directory's top-level entries, removing every
/// one at least `max_age_secs` old, injected with `now` so this is testable
/// in compressed time. Returns `(entries_removed, bytes_freed)`.
///
/// Every candidate this walks is, by construction of [`candidate_tmp_dirs`],
/// already `<repo_root>/.loom/claude-config/<agent>/tmp/<entry>` — the
/// [`is_scoped_scratch_path`] check below is a defensive re-assertion of that
/// invariant, not the only thing enforcing it, so a future refactor of the
/// enumeration cannot silently widen the blast radius without this also
/// tripping.
fn sweep_scratch(repo_root: &Path, max_age_secs: i64, now: DateTime<Utc>) -> (usize, u64) {
    let mut removed_count = 0usize;
    let mut removed_bytes = 0u64;
    for tmp_dir in candidate_tmp_dirs(repo_root) {
        let Ok(entries) = std::fs::read_dir(&tmp_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_scoped_scratch_path(repo_root, &path) {
                continue;
            }
            let Some(age_secs) = entry_age_secs(&path, now) else {
                continue;
            };
            if !is_reclaimable_age(age_secs, max_age_secs) {
                continue;
            }
            let is_dir = path.is_dir();
            let size = if is_dir {
                crate::fs_util::dir_size_bytes(&path).unwrap_or(0)
            } else {
                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
            };
            let result = if is_dir {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            match result {
                Ok(()) => {
                    removed_count += 1;
                    removed_bytes += size;
                }
                Err(e) => {
                    log::debug!("scratch_reclaim: could not remove {}: {e}", path.display());
                }
            }
        }
    }
    (removed_count, removed_bytes)
}

// ============================================================================
// The pass
// ============================================================================

/// One scratch-reclaim pass's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchReclaimReport {
    /// The repo whose `.loom/claude-config/*/tmp` was evaluated.
    pub repo_root: PathBuf,
    /// Whether the pass was enabled for this evaluation.
    pub enabled: bool,
    /// How many entries were removed.
    pub removed_count: usize,
    /// Total bytes freed.
    pub removed_bytes: u64,
    /// Present when the cooldown skipped this evaluation.
    pub deferred: Option<String>,
    /// When this evaluation ran.
    pub at: DateTime<Utc>,
}

impl ScratchReclaimReport {
    /// Human-readable freed size, e.g. `"1.8G"` or `"nothing"`.
    #[must_use]
    pub fn removed_human(&self) -> String {
        if self.removed_count == 0 {
            return "nothing".to_string();
        }
        human_size(self.removed_bytes)
    }
}

/// Log one pass's outcome. A pass that actually removed something logs at
/// `info` (an operator should see multi-hundred-MB scratch reclaims); a
/// no-op, disabled, or cooldown-skipped pass logs at `debug`.
pub fn log_report(report: &ScratchReclaimReport) {
    if !report.enabled {
        log::debug!(
            "scratch_reclaim: {} disabled (autonomous.worktreeReaper.scratchReclaim.enabled=false \
             or LOOM_SCRATCH_RECLAIM unset-falsy)",
            report.repo_root.display()
        );
        return;
    }
    if let Some(reason) = &report.deferred {
        log::debug!("scratch_reclaim: {} skipped: {reason}", report.repo_root.display());
        return;
    }
    if report.removed_count > 0 {
        log::info!(
            "scratch_reclaim: {} removed {} stale entr{} ({}) from .loom/claude-config/*/tmp",
            report.repo_root.display(),
            report.removed_count,
            if report.removed_count == 1 {
                "y"
            } else {
                "ies"
            },
            report.removed_human()
        );
    } else {
        log::debug!("scratch_reclaim: {} nothing to reclaim", report.repo_root.display());
    }
}

// ============================================================================
// Process-global per-repo cooldown state
// ============================================================================

static COOLDOWN: PerRepoCooldown = PerRepoCooldown::new();

/// Drop cooldown state. Test-only seam (the process-global would otherwise
/// leak between `#[serial]` tests in the same binary).
#[doc(hidden)]
pub fn reset_state_for_test() {
    COOLDOWN.reset();
}

/// Run one production scratch-reclaim pass for `repo_root`, honoring its own
/// cooldown, and log the result.
#[must_use]
pub fn run_for(repo_root: &Path) -> ScratchReclaimReport {
    let config = read_scratch_reclaim_config(repo_root);
    let enabled = resolve_enabled(&config);
    let now = Utc::now();

    if !enabled {
        let report = ScratchReclaimReport {
            repo_root: repo_root.to_path_buf(),
            enabled: false,
            removed_count: 0,
            removed_bytes: 0,
            deferred: None,
            at: now,
        };
        log_report(&report);
        return report;
    }

    let min_interval_secs = resolve_min_interval_secs(&config);
    if let Some(reason) = COOLDOWN.deferred_reason(repo_root, now, min_interval_secs) {
        let report = ScratchReclaimReport {
            repo_root: repo_root.to_path_buf(),
            enabled: true,
            removed_count: 0,
            removed_bytes: 0,
            deferred: Some(reason),
            at: now,
        };
        log_report(&report);
        return report;
    }

    let max_age_secs =
        i64::try_from(resolve_max_age_hours(&config).saturating_mul(3600)).unwrap_or(i64::MAX);
    let (removed_count, removed_bytes) = sweep_scratch(repo_root, max_age_secs, now);
    COOLDOWN.record(repo_root, now);

    let report = ScratchReclaimReport {
        repo_root: repo_root.to_path_buf(),
        enabled: true,
        removed_count,
        removed_bytes,
        deferred: None,
        at: now,
    };
    log_report(&report);
    report
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serial_test::serial;

    // ===================================================================
    // is_reclaimable_age
    // ===================================================================

    #[test]
    fn test_is_reclaimable_age_below_floor_kept() {
        assert!(!is_reclaimable_age(3600, 86_400)); // 1h old, 24h floor
    }

    #[test]
    fn test_is_reclaimable_age_at_floor_reclaimed() {
        assert!(is_reclaimable_age(86_400, 86_400));
    }

    #[test]
    fn test_is_reclaimable_age_above_floor_reclaimed() {
        assert!(is_reclaimable_age(200_000, 86_400));
    }

    #[test]
    fn test_is_reclaimable_age_negative_never_reclaimed() {
        // Clock skew / future mtime — never reclaim, regardless of floor.
        assert!(!is_reclaimable_age(-10, 0));
    }

    // ===================================================================
    // is_scoped_scratch_path
    // ===================================================================

    #[test]
    fn test_is_scoped_scratch_path_direct_child_of_tmp() {
        let repo = Path::new("/repo");
        let path = Path::new("/repo/.loom/claude-config/builder-1/tmp/scratch-file");
        assert!(is_scoped_scratch_path(repo, path));
    }

    #[test]
    fn test_is_scoped_scratch_path_nested_under_tmp() {
        let repo = Path::new("/repo");
        let path = Path::new("/repo/.loom/claude-config/builder-1/tmp/nested/deep/file");
        assert!(is_scoped_scratch_path(repo, path));
    }

    #[test]
    fn test_is_scoped_scratch_path_rejects_sibling_mutable_dir() {
        let repo = Path::new("/repo");
        let path = Path::new("/repo/.loom/claude-config/builder-1/projects/foo");
        assert!(!is_scoped_scratch_path(repo, path));
    }

    #[test]
    fn test_is_scoped_scratch_path_rejects_agent_dir_itself() {
        let repo = Path::new("/repo");
        let path = Path::new("/repo/.loom/claude-config/builder-1");
        assert!(!is_scoped_scratch_path(repo, path));
    }

    #[test]
    fn test_is_scoped_scratch_path_rejects_outside_claude_config() {
        let repo = Path::new("/repo");
        assert!(!is_scoped_scratch_path(repo, Path::new("/repo/.loom/worktrees/issue-1")));
        assert!(!is_scoped_scratch_path(repo, Path::new("/tmp/some-scratch-dir")));
        assert!(!is_scoped_scratch_path(
            repo,
            Path::new("/other-repo/.loom/claude-config/a/tmp/f")
        ));
    }

    // ===================================================================
    // sweep_scratch — real filesystem, injected `now` for compressed time
    // ===================================================================

    #[test]
    fn test_sweep_scratch_removes_old_entries_keeps_young_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path();
        let agent_tmp = repo_root.join(".loom/claude-config/builder-1/tmp");
        std::fs::create_dir_all(&agent_tmp).unwrap();
        std::fs::write(agent_tmp.join("stale.log"), b"stale content").unwrap();
        std::fs::write(agent_tmp.join("fresh.log"), b"fresh content").unwrap();

        // "now" is far enough in the future that both files' real (just-now)
        // mtimes look 48h old relative to it; the fresh one is written with a
        // "now" only seconds ahead so it looks brand new.
        let far_future = Utc::now() + chrono::Duration::hours(48);
        let (removed, bytes) =
            sweep_scratch(repo_root, /* max_age_secs = */ 24 * 3600, far_future);
        assert_eq!(removed, 2, "both entries are >= 48h old relative to far_future");
        assert!(bytes > 0);
        assert!(!agent_tmp.join("stale.log").exists());
        assert!(!agent_tmp.join("fresh.log").exists());

        // Re-create and sweep with "now" == actual now: both are seconds old,
        // well under the 24h floor, so nothing is removed.
        std::fs::write(agent_tmp.join("stale.log"), b"stale content").unwrap();
        let (removed2, bytes2) = sweep_scratch(repo_root, 24 * 3600, Utc::now());
        assert_eq!(removed2, 0);
        assert_eq!(bytes2, 0);
        assert!(agent_tmp.join("stale.log").exists());
    }

    #[test]
    fn test_sweep_scratch_never_touches_sibling_mutable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path();
        let agent_dir = repo_root.join(".loom/claude-config/builder-1");
        let tmp_dir = agent_dir.join("tmp");
        let projects_dir = agent_dir.join("projects");
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::write(tmp_dir.join("scratch"), b"x").unwrap();
        std::fs::write(projects_dir.join("state.json"), b"{}").unwrap();

        let far_future = Utc::now() + chrono::Duration::hours(48);
        let (removed, _bytes) = sweep_scratch(repo_root, 24 * 3600, far_future);
        assert_eq!(removed, 1, "only the tmp/ entry is ever a candidate");
        assert!(!tmp_dir.join("scratch").exists());
        assert!(projects_dir.join("state.json").exists(), "sibling mutable dir is untouched");
    }

    #[test]
    fn test_sweep_scratch_missing_claude_config_is_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let (removed, bytes) = sweep_scratch(tmp.path(), 24 * 3600, Utc::now());
        assert_eq!(removed, 0);
        assert_eq!(bytes, 0);
    }

    // ===================================================================
    // Config resolution
    // ===================================================================

    #[test]
    fn test_resolve_defaults() {
        let config = ScratchReclaimConfig::default();
        assert!(resolve_enabled(&config));
        assert_eq!(resolve_max_age_hours(&config), DEFAULT_SCRATCH_MAX_AGE_HOURS);
        assert_eq!(resolve_clone_max_age_hours(&config), DEFAULT_CLONE_MAX_AGE_HOURS);
        assert_eq!(resolve_clone_remove_after_hours(&config), DEFAULT_CLONE_REMOVE_AFTER_HOURS);
        assert_eq!(resolve_min_interval_secs(&config), DEFAULT_SCRATCH_MIN_INTERVAL_SECS);
        assert_eq!(resolve_seat_walk_interval_secs(&config), DEFAULT_SEAT_WALK_INTERVAL_SECS);
    }

    /// #17497: the reaper's seat walk is disk-heavy, so it has its own,
    /// slower interval — env > config > default, floored at the pass
    /// cooldown, capped so a typo cannot stop the periodic walk.
    #[test]
    #[serial]
    fn test_resolve_seat_walk_interval_is_floored_at_the_pass_cooldown() {
        let _env = crate::env_test_support::EnvGuard::clear(&[
            SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV,
            SCRATCH_RECLAIM_MIN_INTERVAL_ENV,
        ]);
        assert_eq!(DEFAULT_SEAT_WALK_INTERVAL_SECS, 6 * 60 * 60, "the default is six hours");
        const {
            assert!(
                DEFAULT_SEAT_WALK_INTERVAL_SECS > DEFAULT_SCRATCH_MIN_INTERVAL_SECS
                    && DEFAULT_SEAT_WALK_INTERVAL_SECS <= MAX_SEAT_WALK_INTERVAL_SECS
            );
        }

        let configured = ScratchReclaimConfig {
            seat_walk_interval_secs: Some(7_200),
            ..ScratchReclaimConfig::default()
        };
        assert_eq!(resolve_seat_walk_interval_secs(&configured), 7_200);

        // Never shorter than the pass cooldown both paths share.
        let eager = ScratchReclaimConfig {
            seat_walk_interval_secs: Some(600),
            min_interval_secs: Some(3_600),
            ..ScratchReclaimConfig::default()
        };
        assert_eq!(resolve_seat_walk_interval_secs(&eager), 3_600);
        assert_eq!(resolve_min_interval_secs(&eager), 3_600, "the eager cooldown is untouched");

        // A value past the cap is held at it, never able to stop the walk.
        let unbounded = ScratchReclaimConfig {
            seat_walk_interval_secs: Some(u64::MAX),
            ..ScratchReclaimConfig::default()
        };
        assert_eq!(resolve_seat_walk_interval_secs(&unbounded), MAX_SEAT_WALK_INTERVAL_SECS);

        // The environment wins over config; zero and garbage fall through.
        std::env::set_var(SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV, " 10800 ");
        assert_eq!(resolve_seat_walk_interval_secs(&configured), 10_800);
        for value in ["0", "-600", "1.5", "soon"] {
            std::env::set_var(SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV, value);
            assert_eq!(
                resolve_seat_walk_interval_secs(&configured),
                7_200,
                "env {value:?} falls through to config"
            );
            assert_eq!(
                resolve_seat_walk_interval_secs(&ScratchReclaimConfig::default()),
                DEFAULT_SEAT_WALK_INTERVAL_SECS,
                "env {value:?} falls through to the default"
            );
        }
        std::env::remove_var(SCRATCH_RECLAIM_SEAT_WALK_INTERVAL_ENV);

        // Config: read from the block, and only a positive whole number counts.
        // A fresh root per case: the resolver caches per repository root.
        let read = |member: &str| {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
            std::fs::write(
                tmp.path().join(".loom/config.json"),
                format!(
                    r#"{{"autonomous":{{"worktreeReaper":{{"scratchReclaim":{{{member}}}}}}}}}"#
                ),
            )
            .unwrap();
            read_scratch_reclaim_config(tmp.path())
        };
        for (member, expected) in [
            (r#""seatWalkIntervalSecs":7200"#, Some(7_200)),
            (r#""seatWalkIntervalSecs":0"#, None),
            (r#""seatWalkIntervalSecs":-1"#, None),
            (r#""seatWalkIntervalSecs":3600.5"#, None),
            (r#""seatWalkIntervalSecs":"7200""#, None),
            (r#""seatWalkIntervalSecs":14400"#, Some(14_400)),
        ] {
            let parsed = read(member);
            assert_eq!(parsed.seat_walk_interval_secs, expected, "{member}");
        }
        let parsed = read(r#""seatWalkIntervalSecs":14400"#);
        assert_eq!(resolve_seat_walk_interval_secs(&parsed), 14_400);
        assert_eq!(
            resolve_min_interval_secs(&parsed),
            DEFAULT_SCRATCH_MIN_INTERVAL_SECS,
            "the seat-walk interval leaves the eager cooldown alone"
        );
    }

    #[test]
    #[serial]
    fn test_resolve_config_overrides_defaults() {
        let config = ScratchReclaimConfig {
            enabled: Some(false),
            max_age_hours: Some(6),
            clone_max_age_hours: Some(72),
            clone_remove_after_hours: Some(48),
            min_interval_secs: Some(60),
            dry_run: None,
            maintenance_window_secs: None,
            maintenance_min_interval_secs: None,
            seat_walk_interval_secs: None,
        };
        assert!(!resolve_enabled(&config));
        assert_eq!(resolve_max_age_hours(&config), 6);
        assert_eq!(resolve_clone_max_age_hours(&config), 72);
        assert_eq!(resolve_clone_remove_after_hours(&config), 48);
        assert_eq!(resolve_min_interval_secs(&config), 60);
        assert_eq!(resolve_seat_walk_interval_secs(&config), DEFAULT_SEAT_WALK_INTERVAL_SECS);

        std::env::set_var(SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV, "24");
        assert_eq!(resolve_clone_max_age_hours(&config), 24);
        std::env::remove_var(SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV);

        std::env::set_var(SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV, " 96 ");
        assert_eq!(resolve_clone_remove_after_hours(&config), 96);
        std::env::remove_var(SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV);

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
        std::fs::write(
            tmp.path().join(".loom/config.json"),
            r#"{"autonomous":{"worktreeReaper":{"scratchReclaim":{"cloneMaxAgeHours":48,"cloneRemoveAfterHours":240}}}}"#,
        )
        .unwrap();
        let parsed = read_scratch_reclaim_config(tmp.path());
        assert_eq!(parsed.clone_max_age_hours, Some(48));
        assert_eq!(resolve_clone_max_age_hours(&parsed), 48);
        assert_eq!(parsed.clone_remove_after_hours, Some(240));
        assert_eq!(resolve_clone_remove_after_hours(&parsed), 240);
    }

    /// #16145: `0` is the off switch for both clone windows, through config
    /// and through the environment alike — never folded back to the default.
    #[test]
    #[serial]
    fn test_resolve_zero_disables_each_clone_window() {
        let _env = crate::env_test_support::EnvGuard::clear(&[
            SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV,
            SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV,
        ]);
        let config = ScratchReclaimConfig {
            clone_max_age_hours: Some(0),
            clone_remove_after_hours: Some(0),
            ..ScratchReclaimConfig::default()
        };
        assert_eq!(resolve_clone_max_age_hours(&config), 0);
        assert_eq!(resolve_clone_remove_after_hours(&config), 0);

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
        std::fs::write(
            tmp.path().join(".loom/config.json"),
            r#"{"autonomous":{"worktreeReaper":{"scratchReclaim":{"cloneMaxAgeHours":0,"cloneRemoveAfterHours":0}}}}"#,
        )
        .unwrap();
        let parsed = read_scratch_reclaim_config(tmp.path());
        assert_eq!(resolve_clone_max_age_hours(&parsed), 0);
        assert_eq!(resolve_clone_remove_after_hours(&parsed), 0);

        let defaults = ScratchReclaimConfig::default();
        std::env::set_var(SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV, "0");
        std::env::set_var(SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV, "0");
        assert_eq!(resolve_clone_max_age_hours(&defaults), 0);
        assert_eq!(resolve_clone_remove_after_hours(&defaults), 0);
        std::env::remove_var(SCRATCH_RECLAIM_CLONE_MAX_AGE_HOURS_ENV);
        std::env::remove_var(SCRATCH_RECLAIM_CLONE_REMOVE_AFTER_HOURS_ENV);
    }

    #[test]
    #[serial]
    fn test_resolve_dry_run_env_overrides_config() {
        let _env = crate::env_test_support::EnvGuard::clear(&[SCRATCH_RECLAIM_DRY_RUN_ENV]);
        let preview = ScratchReclaimConfig::default();
        let live = ScratchReclaimConfig {
            dry_run: Some(false),
            ..ScratchReclaimConfig::default()
        };
        assert!(resolve_dry_run(&preview));
        assert!(!resolve_dry_run(&live));

        for value in ["0", " FaLsE ", "no", "off"] {
            std::env::set_var(SCRATCH_RECLAIM_DRY_RUN_ENV, value);
            assert!(!resolve_dry_run(&preview), "explicit live override {value:?}");
        }
        for value in ["1", "true", "yes", "on", "", "invalid"] {
            std::env::set_var(SCRATCH_RECLAIM_DRY_RUN_ENV, value);
            assert!(resolve_dry_run(&live), "preview with override {value:?}");
        }
    }

    // ===================================================================
    // run_for — cooldown, end to end
    // ===================================================================

    #[test]
    #[serial]
    fn test_run_for_disabled_removes_nothing() {
        reset_state_for_test();
        std::env::set_var(SCRATCH_RECLAIM_ENABLE_ENV, "0");
        let tmp = tempfile::tempdir().unwrap();
        let report = run_for(tmp.path());
        std::env::remove_var(SCRATCH_RECLAIM_ENABLE_ENV);
        assert!(!report.enabled);
        assert_eq!(report.removed_count, 0);
    }

    #[test]
    #[serial]
    fn test_run_for_respects_its_own_cooldown() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path();
        let agent_tmp = repo_root.join(".loom/claude-config/builder-1/tmp");
        std::fs::create_dir_all(&agent_tmp).unwrap();
        std::fs::write(agent_tmp.join("scratch"), b"x").unwrap();

        // Force everything to look ancient by setting the age floor to 0h —
        // any mtime, however fresh, is >= a 0-second floor.
        std::env::set_var(SCRATCH_RECLAIM_MAX_AGE_HOURS_ENV, "0");
        let first = run_for(repo_root);
        assert_eq!(first.removed_count, 1, "first call past cooldown reclaims the entry");

        // Recreate the entry and call again immediately: the cooldown must
        // suppress a second pass even though a fresh candidate exists.
        std::fs::write(agent_tmp.join("scratch2"), b"y").unwrap();
        let second = run_for(repo_root);
        assert_eq!(second.removed_count, 0, "cooldown suppresses the second call");
        assert!(second.deferred.is_some());
        assert!(agent_tmp.join("scratch2").exists(), "cooldown-skipped entry is untouched");

        std::env::remove_var(SCRATCH_RECLAIM_MAX_AGE_HOURS_ENV);
    }
}
