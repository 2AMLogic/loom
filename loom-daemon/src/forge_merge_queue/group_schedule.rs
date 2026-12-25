//! When the daemon authorizes live merge groups (#17666).
//!
//! A group whose required checks turn green just after an evaluation waits for
//! the next one. That wait used to be the stale-claim reconciliation interval,
//! so an operator who lengthened claim cleanup also delayed every
//! `loom/merge-authorization` success. This pass has its own interval, and it
//! is the daemon's only caller of [`super::group_run::tick_groups`]: one
//! evaluation at a time, so an older `pending` never lands on a newer
//! `success`.
//!
//! A group that turned green is authorized within one interval plus one pass.
//! [`MAX_GROUP_INTERVAL_SECS`] is the documented limit on the interval
//! (`defaults/docs/merge-queue-ci.md`, step 7); a longer one is honored but
//! warned about while any workspace is in queue mode.
//!
//! What the pass shares with claim reconciliation: the workspace roots, the
//! `LOOM_STALE_CLAIM_RECONCILE` kill switch, the write-scope gate and the
//! rate-limit breaker. A direct-mode workspace costs no forge call.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::mode::{resolve_merge_mode, MergeMode};
use crate::claim_reconciliation::{reconciliation_enabled, spawn_periodic, RECONCILE_ENABLED_ENV};

/// Env override of the interval, in seconds (highest precedence).
pub const GROUP_INTERVAL_ENV: &str = "LOOM_MERGE_GROUP_INTERVAL_SECS";

/// Config key of the interval, read from the daemon's startup workspace.
pub const GROUP_INTERVAL_KEY: &str = "forge.mergeQueue.groupIntervalSecs";

/// Default interval. Half the limit, which leaves the pass itself room to
/// finish inside [`MAX_GROUP_INTERVAL_SECS`] of a group turning green.
pub const DEFAULT_GROUP_INTERVAL_SECS: u64 = 300;

/// The longest interval that meets the documented bound.
pub const MAX_GROUP_INTERVAL_SECS: u64 = 600;

/// Floor: a shorter configured interval is raised to this, so a typo cannot
/// turn the pass into a forge-API busy loop.
pub const MIN_GROUP_INTERVAL_SECS: u64 = 60;

/// The group authorization interval for the daemon started at `root`:
/// [`GROUP_INTERVAL_ENV`], then [`GROUP_INTERVAL_KEY`], then
/// [`DEFAULT_GROUP_INTERVAL_SECS`]. Zero and unparseable values are ignored.
/// The claim-reconciliation interval is not an input.
#[must_use]
pub fn resolve_group_interval(root: &Path) -> Duration {
    let secs = crate::env_flag::env_positive::<u64>(GROUP_INTERVAL_ENV)
        .or_else(|| {
            let config = crate::config_resolver::resolve_effective_config(root);
            crate::config_resolver::get_path(&config, GROUP_INTERVAL_KEY)
                .and_then(serde_json::Value::as_u64)
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_GROUP_INTERVAL_SECS);
    Duration::from_secs(secs.max(MIN_GROUP_INTERVAL_SECS))
}

/// The warning for an interval past the limit, `None` when it is within it.
fn over_limit(interval: Duration) -> Option<String> {
    let secs = interval.as_secs();
    (secs > MAX_GROUP_INTERVAL_SECS).then(|| {
        format!(
            "merge-queue: group authorization interval {secs}s exceeds the documented limit of \
             {MAX_GROUP_INTERVAL_SECS}s; a green merge group can wait that long for \
             `loom/merge-authorization` and time out of the queue. Lower {GROUP_INTERVAL_ENV} or \
             `{GROUP_INTERVAL_KEY}` (#17666)"
        )
    })
}

/// Start the pass for the life of the daemon. The first one runs at once, so
/// an interval past the limit is warned about at startup.
pub fn spawn(fallback_root: PathBuf) -> tokio::task::JoinHandle<()> {
    let interval = resolve_group_interval(&fallback_root);
    log::info!(
        "merge-queue: group pass enabled (interval={}s, limit={MAX_GROUP_INTERVAL_SECS}s, #17666)",
        interval.as_secs()
    );
    spawn_periodic("merge-queue group pass", tokio::time::Instant::now(), interval, move || {
        let roots =
            crate::workspace_registry::WorkspaceRegistry::load_effective_roots(&fallback_root);
        let gh = PathBuf::from(crate::gh_invocation::gh_bin());
        run_pass(&roots, &gh, interval, || {
            crate::rate_limit_breaker::global_skip_pass("merge_queue_group")
        });
    })
}

/// One pass over `roots`: evaluate every live group of each queue-mode
/// workspace. `is_suppressed` is asked before each workspace, so a rate-limit
/// trip stops the rest of the pass too. Returns the over-limit warning it
/// logged, if any.
fn run_pass(
    roots: &[PathBuf],
    gh: &Path,
    interval: Duration,
    is_suppressed: impl Fn() -> bool,
) -> Option<String> {
    // Mode first: it is config only, so a direct-mode workspace reaches
    // neither the write-scope probe nor any other forge call.
    let queue_roots: Vec<&PathBuf> = roots
        .iter()
        .filter(|root| match resolve_merge_mode(root) {
            Ok(m) => m.mode == MergeMode::Queue,
            Err(e) => {
                log::warn!("merge-queue: group pass skipped for {}: {e}", root.display());
                false
            }
        })
        .collect();
    if queue_roots.is_empty() {
        return None;
    }
    // Every pass, not once: a workspace can switch to queue mode while the
    // daemon runs, and an interval this long keeps the line rare.
    let warning = over_limit(interval);
    if let Some(w) = &warning {
        log::warn!("{w}");
    }
    if !reconciliation_enabled() {
        log::info!("merge-queue: group pass disabled ({RECONCILE_ENABLED_ENV}=0)");
        return warning;
    }
    for root in &queue_roots {
        if is_suppressed() {
            log::info!(
                "merge-queue: group pass skipped from {} on: shared GitHub API rate limit \
                 exhausted (#4429)",
                root.display()
            );
            return warning;
        }
        // #9548: the pass writes commit statuses.
        if crate::write_scope::gate_root_with(root, gh, "merge-group authorization") {
            super::gh_lifecycle::group_tick(gh, root);
        }
    }
    log::debug!("merge-queue: group pass checked {} queue-mode workspace(s)", queue_roots.len());
    warning
}

#[cfg(all(test, unix))]
#[path = "group_schedule_tests.rs"]
mod tests;
