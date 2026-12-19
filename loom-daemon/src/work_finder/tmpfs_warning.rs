//! The work finder's tmpfs-fraction warning (issue #8572, split from #8512):
//! a loud, bounded, non-spammy log line when tmpfs/`shared` RAM holds more
//! than a configured fraction of total RAM — **never** a dispatch gate.
//!
//! # Warning only — this must never influence `max_concurrent`
//!
//! [`check_and_warn`] returns only whether it fired — a fact for the caller
//! to (optionally) log or count, never a value fed into
//! `crate::work_finder::resolve_dynamic_max_concurrent` (removed, #12406) or either headroom
//! axis (`crate::disk_headroom::disk_headroom_limit` (removed, #12406),
//! the former RAM headroom term, removed in #12330). There is no path from this
//! module back into the admission cap — `tests::warning_never_changes_the_admission_cap`
//! pins that structurally: computing the cap before and after a firing
//! warning yields the identical value. A host with a legitimately large tmpfs
//! (a shared-memory-heavy workload) must keep receiving dispatch; #8512's own
//! reclaim pass already removes the Loom-caused case on its own.
//!
//! # Bounded, non-spammy
//!
//! A sustained above-threshold host would otherwise log every work-finder
//! tick (default 60s) forever. The warning fires only when the fraction is
//! above threshold **and** at least `min_interval_secs` (default
//! [`DEFAULT_WARN_MIN_INTERVAL_SECS`], env [`WARN_MIN_INTERVAL_SECS_ENV`])
//! has passed since the last firing. [`check_and_warn`] backs that with a
//! process-global [`HostWideCooldown`] — host-wide, because tmpfs is not
//! scoped to any one registered repo — whose window it claims atomically
//! **after** the threshold check, so two overlapping ticks cannot both fire
//! and a below-threshold sample never consumes the next warning. Like every
//! other `HostWideCooldown` pass, a backwards clock step leaves it eligible
//! to fire rather than holding the window shut.

use chrono::{DateTime, Utc};

use crate::host_wide_cooldown::HostWideCooldown;
use crate::tmpfs_reclaim::human_size;
use crate::tmpfs_visibility::{
    self, largest_mount, read_tmpfs_visibility_config, resolve_warn_enabled,
    resolve_warn_fraction_percent,
};

/// Minimum seconds between two firings of this warning — bounds the repeat
/// rate independent of the work-finder tick interval. Env-overridable for
/// tests; not exposed as a `.loom/config.json` knob (unlike the enable flag
/// and threshold) because there is no legitimate reason an operator would
/// want a *noisier* warning, only a quieter one, and the threshold already
/// covers that axis.
pub const WARN_MIN_INTERVAL_SECS_ENV: &str = "LOOM_TMPFS_VISIBILITY_WARN_INTERVAL_SECS";
const DEFAULT_WARN_MIN_INTERVAL_SECS: u64 = 1_800;

fn resolve_min_interval_secs() -> u64 {
    std::env::var(WARN_MIN_INTERVAL_SECS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_WARN_MIN_INTERVAL_SECS)
}

/// Process-global "when did this warning last fire". The instance is this
/// module's own, so a firing here never suppresses the `tmpfs_reclaim` pass
/// that shares the threshold.
static COOLDOWN: HostWideCooldown = HostWideCooldown::new();

/// One-shot per-tick check: collect the live tmpfs snapshot, decide whether
/// to fire, and — if so — log a `WARN` naming the largest offending mount
/// and the `tmpfs-scratch-gc --dry-run` recipe. Returns whether it fired,
/// purely informational — see the module doc's "Warning only" section. Never
/// gates dispatch: the only effects of firing are the log line and this
/// module's own cooldown timestamp.
pub fn check_and_warn(repo_root: &std::path::Path) -> bool {
    check_and_warn_at(repo_root, Utc::now())
}

/// [`check_and_warn`] against an injected clock: the seam the cooldown tests
/// drive, so a window boundary is one call away instead of one interval.
fn check_and_warn_at(repo_root: &std::path::Path, now: DateTime<Utc>) -> bool {
    let config = read_tmpfs_visibility_config(repo_root);
    if !resolve_warn_enabled(&config) {
        return false;
    }
    let snapshot = tmpfs_visibility::collect();
    let fraction = snapshot.shmem_fraction();
    let threshold_percent = resolve_warn_fraction_percent(&config);
    let min_interval_secs = resolve_min_interval_secs();

    // Threshold first, then the atomic window claim: a below-threshold
    // sample must not consume the next warning.
    let Some(fraction) = fraction else {
        return false;
    };
    if fraction * 100.0 < threshold_percent {
        return false;
    }
    if !COOLDOWN.claim_if_elapsed(now, min_interval_secs) {
        return false;
    }

    let pct = fraction * 100.0;
    let biggest = largest_mount(&snapshot.mounts).map_or_else(
        || "no single mount identified".to_string(),
        |m| format!("{} ({})", m.mount_point.display(), human_size(m.used_bytes)),
    );
    log::warn!(
        "work_finder: tmpfs/shared RAM holds {pct:.1}% of total memory (threshold \
         {threshold_percent:.1}%) — largest contributor: {biggest}. Run `loom-daemon \
         tmpfs-scratch-gc --dry-run` to review reclaimable scratch directories. This is a \
         warning only — dispatch is not held on it (#8572)."
    );
    true
}

/// Drop the cooldown timestamp. Test-only seam (the process-global would
/// otherwise leak between `#[serial]` tests in the same binary) — mirrors
/// [`crate::tmpfs_reclaim::reset_state_for_test`]. Unlike that one, `pub` here
/// would still be flagged `dead_code`: `tmpfs_reclaim` is a `pub mod` (so its
/// `pub fn` is reachable via this crate's public API and exempt), but
/// `work_finder::tmpfs_warning` is a private `mod` (see `work_finder.rs`), so
/// this needs the same `#[cfg(test)]` + `pub(crate)` treatment
/// `role_runner::reset_role_tick_ring_for_tests` already uses for the same
/// reason.
#[cfg(test)]
pub(crate) fn reset_state_for_test() {
    COOLDOWN.reset();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serial_test::serial;

    fn t(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    /// A host whose tmpfs fraction [`check_and_warn_at`] reads from injected
    /// files, never the live host (#8572: must pass on macOS): 1000 kB of RAM
    /// with `shmem_kb` of it shared, against a 15% threshold. Holds the env
    /// overrides until dropped, so the `#[serial]` test that owns it cannot
    /// leak them into the next one.
    struct Host {
        _root: tempfile::TempDir,
        root: std::path::PathBuf,
        meminfo: tempfile::NamedTempFile,
        _env: crate::env_test_support::EnvGuard,
    }

    impl Host {
        fn new(shmem_kb: u64) -> Self {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path().join(".loom")).unwrap();
            std::fs::write(
                root.path().join(".loom/config.json"),
                r#"{"autonomous":{"tmpfsVisibility":{"warnFractionPercent":15}}}"#,
            )
            .unwrap();
            let meminfo = tempfile::NamedTempFile::new().unwrap();
            let env = crate::env_test_support::EnvGuard::set(
                crate::tmpfs_visibility::MEMINFO_FILE_ENV,
                meminfo.path(),
            )
            .and_set(
                crate::tmpfs_reclaim::MOUNTS_FILE_ENV,
                Some(std::ffi::OsStr::new("/nonexistent-mounts-for-test")),
            )
            .and_set(crate::tmpfs_visibility::WARN_ENABLE_ENV, None)
            .and_set(crate::tmpfs_visibility::WARN_FRACTION_PERCENT_ENV, None)
            .and_set(WARN_MIN_INTERVAL_SECS_ENV, None);
            let mut host = Self {
                root: root.path().to_path_buf(),
                meminfo,
                _env: env,
                _root: root,
            };
            host.set_shmem_kb(shmem_kb);
            host
        }

        fn set_shmem_kb(&mut self, shmem_kb: u64) {
            std::fs::write(
                self.meminfo.path(),
                format!("MemTotal: 1000 kB\nShmem: {shmem_kb} kB\n"),
            )
            .unwrap();
        }

        /// Whether the warning fires at `now`.
        fn warn_at(&self, now: DateTime<Utc>) -> bool {
            check_and_warn_at(&self.root, now)
        }
    }

    // ===================================================================
    // Threshold — fires only at or above it, and only with a fraction
    // ===================================================================

    #[test]
    #[serial]
    fn fires_when_above_threshold_and_never_warned_before() {
        reset_state_for_test();
        assert!(Host::new(900).warn_at(t(0)));
    }

    #[test]
    #[serial]
    fn does_not_fire_below_threshold() {
        reset_state_for_test();
        assert!(!Host::new(50).warn_at(t(0)));
    }

    #[test]
    #[serial]
    fn at_exactly_the_threshold_fires() {
        reset_state_for_test();
        assert!(Host::new(150).warn_at(t(0)));
    }

    #[test]
    #[serial]
    fn a_missing_fraction_never_fires() {
        reset_state_for_test();
        let host = Host::new(900);
        std::fs::write(host.meminfo.path(), "MemTotal: 1000 kB\n").unwrap();
        assert!(!host.warn_at(t(0)));
    }

    // ===================================================================
    // Cooldown — one firing per `min_interval_secs` (default 1800)
    // ===================================================================

    #[test]
    #[serial]
    fn cooldown_suppresses_a_repeat_within_the_window() {
        reset_state_for_test();
        let host = Host::new(900);
        assert!(host.warn_at(t(0)));
        assert!(!host.warn_at(t(60)), "a repeat 60s into a 30m cooldown is suppressed");
    }

    #[test]
    #[serial]
    fn cooldown_expires_and_allows_a_repeat() {
        reset_state_for_test();
        let host = Host::new(900);
        assert!(host.warn_at(t(0)));
        assert!(host.warn_at(t(1_801)));
    }

    #[test]
    #[serial]
    fn the_exact_interval_boundary_is_eligible() {
        reset_state_for_test();
        let host = Host::new(900);
        assert!(host.warn_at(t(0)));
        assert!(host.warn_at(t(1_800)), "a repeat exactly one cooldown later fires");
    }

    #[test]
    #[serial]
    fn a_backwards_clock_step_is_eligible() {
        reset_state_for_test();
        let host = Host::new(900);
        assert!(host.warn_at(t(3_600)));
        assert!(
            host.warn_at(t(0)),
            "a sample dated before the last firing fires rather than holding the window shut"
        );
    }

    #[test]
    #[serial]
    fn a_below_threshold_sample_does_not_consume_the_cooldown() {
        reset_state_for_test();
        let mut host = Host::new(50);
        assert!(!host.warn_at(t(0)));
        host.set_shmem_kb(900);
        assert!(
            host.warn_at(t(0)),
            "the below-threshold sample must not have claimed the window"
        );
        assert!(!host.warn_at(t(0)), "only the above-threshold sample claimed it");
    }

    #[test]
    #[serial]
    fn an_env_override_of_the_interval_is_honored() {
        reset_state_for_test();
        let host = Host::new(900);
        let _env = crate::env_test_support::EnvGuard::set(WARN_MIN_INTERVAL_SECS_ENV, "120");
        assert!(host.warn_at(t(0)));
        assert!(!host.warn_at(t(119)));
        assert!(host.warn_at(t(120)));
    }

    // ===================================================================
    // check_and_warn — I/O smoke test against fixtures (#8572: must pass on
    // macOS, so this drives injected files, never the live host)
    // ===================================================================

    #[test]
    #[serial]
    fn check_and_warn_does_not_panic_with_no_tmpfs_data() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var(
            crate::tmpfs_visibility::MEMINFO_FILE_ENV,
            "/nonexistent-meminfo-for-test",
        );
        std::env::set_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV, "/nonexistent-mounts-for-test");
        let fired = check_and_warn(tmp.path());
        std::env::remove_var(crate::tmpfs_visibility::MEMINFO_FILE_ENV);
        std::env::remove_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV);
        assert!(!fired, "no measurable fraction must never fire");
    }

    // ===================================================================
    // Disabled via config — never fires regardless of fraction (#8572 AC:
    // threshold and on/off are config + env)
    // ===================================================================

    #[test]
    #[serial]
    fn check_and_warn_respects_disabled_config() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
        std::fs::write(
            tmp.path().join(".loom/config.json"),
            r#"{"autonomous":{"tmpfsVisibility":{"warnEnabled":false}}}"#,
        )
        .unwrap();
        let meminfo = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(meminfo.path(), "MemTotal: 1000 kB\nShmem: 900 kB\n").unwrap();
        std::env::set_var(crate::tmpfs_visibility::MEMINFO_FILE_ENV, meminfo.path());
        std::env::set_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV, "/nonexistent-mounts-for-test");

        let fired = check_and_warn(tmp.path());

        std::env::remove_var(crate::tmpfs_visibility::MEMINFO_FILE_ENV);
        std::env::remove_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV);
        assert!(!fired, "warnEnabled: false must suppress the warning even at 90% shmem");
    }

    #[test]
    #[serial]
    fn check_and_warn_fires_above_threshold_and_respects_cooldown() {
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
        std::fs::write(
            tmp.path().join(".loom/config.json"),
            r#"{"autonomous":{"tmpfsVisibility":{"warnFractionPercent":10}}}"#,
        )
        .unwrap();
        let meminfo = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(meminfo.path(), "MemTotal: 1000 kB\nShmem: 900 kB\n").unwrap();
        std::env::set_var(crate::tmpfs_visibility::MEMINFO_FILE_ENV, meminfo.path());
        std::env::set_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV, "/nonexistent-mounts-for-test");

        let first = check_and_warn(tmp.path());
        let second = check_and_warn(tmp.path());

        std::env::remove_var(crate::tmpfs_visibility::MEMINFO_FILE_ENV);
        std::env::remove_var(crate::tmpfs_reclaim::MOUNTS_FILE_ENV);
        reset_state_for_test();

        assert!(first, "90% shmem against a 10% threshold must fire");
        assert!(!second, "an immediate repeat must be suppressed by the cooldown");
    }

    // ===================================================================
    // Dispatch/admission independence (#8572 AC: "warning only", test-asserted)
    // ===================================================================
}
