//! Declared-cadence daemon liveness heartbeat (issue #4011).
//!
//! # Why
//!
//! On 2026-07-26 the `loom-daemon` launchd job took a SIGTERM two seconds after
//! starting and was left `bootout`-ed (unloaded) from launchd. Autonomous
//! dispatch silently stopped, and **nothing surfaced it** — no log line, no
//! forge signal, no notification. It was discovered hours later only because
//! someone happened to run `loom-daemon status` by hand.
//!
//! The fix (this issue's AC #1 / AC #2) is a *host-side* detector that lives
//! **outside** the daemon process — a dead daemon cannot report its own death,
//! which is why #3971's in-daemon watch loop is not reusable as the reporter.
//! That detector (`loom-daemon-watchdog.sh`, run as a second `StartInterval`
//! launchd job) needs a liveness signal it can read without talking to the
//! daemon. This module emits it: a heartbeat file the running daemon touches on
//! a **declared cadence**.
//!
//! # Why an explicit heartbeat, not an existing mtime
//!
//! The token-ranking refresh loop (#3969) already rewrites
//! `.loom/tokens/.ranking` on a ~10-minute cadence, so its mtime is an
//! *accidental* liveness signal. We deliberately do **not** build on it: it is a
//! side effect rather than a contract, and it is config-disableable
//! (`autonomous.tokenRankingRefresh`), so a detector keyed to it would silently
//! stop working when an operator turned that loop off. This module writes a file
//! whose *only* purpose is liveness, with a documented cadence the watchdog's
//! staleness threshold is derived from.
//!
//! # Where
//!
//! The heartbeat lives at `<loom_dir>/daemon.heartbeat`, where `<loom_dir>` is
//! resolved exactly like the daemon's socket/log paths: the parent of
//! `LOOM_SOCKET_PATH` when set (so a test daemon pointed at a tempdir socket
//! writes its heartbeat into that tempdir, never the operator's real
//! `~/.loom/daemon.heartbeat`), else `~/.loom` — via the shared
//! [`crate::autonomy_marker::resolve_loom_dir`] (#13833).
//!
//! # Default-on
//!
//! Like the token-ranking refresh (#3969) and watch-monitor (#3971) loops, and
//! unlike the dispatch-affecting work-finder / main-health-gate loops, this loop
//! is **default-on**: it only ever writes a small bookkeeping file with no
//! dispatch side effect, and an absent heartbeat is precisely the signal the
//! watchdog needs. An operator can still opt out
//! (`LOOM_DAEMON_HEARTBEAT=0` / `autonomous.heartbeat.enabled=false`); the
//! watchdog degrades to a liveness-only check when no heartbeat is present.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ============================================================================
// Constants
// ============================================================================

/// Environment variable controlling the heartbeat loop. Default-on (see module
/// docs): set to `0`/`false`/`no`/`off` (case-insensitive) to disable;
/// `1`/`true`/`yes`/`on` to force-enable even when config disables it.
pub const HEARTBEAT_ENABLE_ENV: &str = "LOOM_DAEMON_HEARTBEAT";

/// Environment variable overriding the heartbeat cadence (seconds).
pub const HEARTBEAT_INTERVAL_ENV: &str = "LOOM_DAEMON_HEARTBEAT_INTERVAL_SECS";

/// Default heartbeat cadence. The watchdog's default staleness threshold
/// (`loom-daemon-watchdog.sh`) is a comfortable multiple of this (5×), so a
/// single missed write never trips a false report.
pub const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 60;

/// Basename of the heartbeat file under the resolved loom dir.
pub const HEARTBEAT_FILENAME: &str = "daemon.heartbeat";

/// Leading part of the name [`write_heartbeat`] stages its temp file under.
const STAGING_PREFIX: &str = ".daemon-heartbeat.";

/// Length of the random suffix after [`STAGING_PREFIX`].
const STAGING_RAND_LEN: usize = 8;

// ============================================================================
// Path resolution
// ============================================================================

/// Resolve the heartbeat file path (`<loom_dir>/daemon.heartbeat`), or `None`
/// when no loom dir can be resolved (no home directory and no
/// `LOOM_SOCKET_PATH`).
#[must_use]
pub fn resolve_heartbeat_path() -> Option<PathBuf> {
    crate::autonomy_marker::resolve_loom_dir().map(|d| d.join(HEARTBEAT_FILENAME))
}

// ============================================================================
// Writing
// ============================================================================

/// Write one heartbeat record to `path` atomically (temp file + rename), so a
/// concurrent watchdog read never sees a torn line. The record is a single line
/// of `<unix_secs> pid=<pid> ts=<iso8601>` — the watchdog keys off the file's
/// **mtime** for staleness, but the content is human-legible for diagnostics.
///
/// Returns `Err` with a human-readable reason on any I/O failure; the caller
/// logs and continues (a failed heartbeat write is never fatal). Whatever the
/// failure, no staging file outlives the call.
pub fn write_heartbeat(path: &Path) -> Result<(), String> {
    // `tempfile_in` resolves a relative base against the current directory, so
    // a `path` with no directory component stages in `.` explicitly.
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err(format!("could not create {}: {e}", dir.display()));
    }
    let now = chrono::Utc::now();
    // Issue #8504: `Z`, not `+00:00` — every UTC stamp this crate writes uses
    // the same trailing-Z designator so a reader never has to special-case
    // chrono's default RFC 3339 offset spelling.
    let contents = format!(
        "{} pid={} ts={}\n",
        now.timestamp(),
        std::process::id(),
        now.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
    );
    // Temp file in the same dir so the rename is atomic (same filesystem).
    // Deliberately not `fs_util::write_atomic` (#14969, #15296, #15607,
    // #16512): a per-tick liveness record is not worth an fsync. The staged
    // file is owned by `tmp`, so every failure below removes it (#17134).
    let mut tmp = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .rand_bytes(STAGING_RAND_LEN)
        .tempfile_in(dir)
        .map_err(|e| format!("could not create temp heartbeat in {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // `tempfile` creates the file `0600`; the record is public state, so
        // it gets the `0644` `fs_util::write_atomic` gives non-private files.
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))
            .map_err(|e| {
                format!("could not set mode on temp heartbeat {}: {e}", tmp.path().display())
            })?;
    }
    tmp.write_all(contents.as_bytes())
        .map_err(|e| format!("could not write temp heartbeat {}: {e}", tmp.path().display()))?;
    tmp.persist(path).map_err(|e| {
        format!("could not rename heartbeat into place {}: {}", path.display(), e.error)
    })?;
    Ok(())
}

// ============================================================================
// Config (.loom/config.json → autonomous.heartbeat)
// ============================================================================

/// The subset of `.loom/config.json → autonomous.heartbeat` this module
/// consumes. Each field is `Option` so an absent key falls through to the
/// env-var / built-in-default resolution — precedence **env > config >
/// default**, matching every other `autonomous.*` surface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeartbeatConfig {
    /// `autonomous.heartbeat.enabled` — whether to run the loop. `None` when the
    /// key is absent (falls through to env / default(**true**) — default-on).
    pub enabled: Option<bool>,
    /// `autonomous.heartbeat.intervalSecs` — cadence in seconds (a zero/invalid
    /// value is dropped to `None`).
    pub interval_secs: Option<u64>,
}

/// Read `.loom/config.json → autonomous.heartbeat` through
/// [`crate::config_resolver`] (so the `.loom-project/` tier is honored like
/// every other migrated `autonomous.*` block, #4058/#4241), soft-failing every
/// field to `None` (env/default resolution) on a missing file, malformed
/// JSON, or a missing `autonomous` / `heartbeat` block. Shape copied from
/// [`crate::token_ranking_refresh::read_token_ranking_refresh_config`] (which
/// this module's doc comment already claimed to mirror).
#[must_use]
pub fn read_heartbeat_config(repo_root: &Path) -> HeartbeatConfig {
    let effective = crate::config_resolver::resolve_effective_config(repo_root);
    let Some(block) = crate::config_resolver::get_path(&effective, "autonomous.heartbeat") else {
        return HeartbeatConfig::default();
    };

    HeartbeatConfig {
        enabled: block.get("enabled").and_then(serde_json::Value::as_bool),
        interval_secs: block
            .get("intervalSecs")
            .and_then(serde_json::Value::as_u64)
            .filter(|&s| s > 0),
    }
}

/// Resolve whether the loop is enabled with precedence **env > config >
/// default(true)** — default-on (see module docs).
#[must_use]
pub fn resolve_enabled(config: &HeartbeatConfig) -> bool {
    crate::env_flag::env_flag(HEARTBEAT_ENABLE_ENV)
        .or(config.enabled)
        .unwrap_or(true)
}

/// Resolve the heartbeat cadence with precedence **env > config > default**. A
/// zero or unparseable env value falls through to `config`/the default rather
/// than producing a busy loop.
#[must_use]
pub fn resolve_interval(config: &HeartbeatConfig) -> Duration {
    crate::env_flag::env_positive(HEARTBEAT_INTERVAL_ENV)
        .or(config.interval_secs)
        .map_or_else(|| Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_SECS), Duration::from_secs)
}

// ============================================================================
// Runtime wiring
// ============================================================================

/// Spawn the heartbeat loop on the shared daemon runtime. The **first tick is
/// not skipped** — the heartbeat is written immediately at boot so the watchdog
/// has fresh data within one cadence of the daemon coming up, then every
/// `interval` thereafter. A write failure is logged and the loop continues (the
/// next tick retries); it is never fatal to the daemon.
///
/// Returns `None` (and logs a warning) when no heartbeat path can be resolved —
/// the daemon still runs, only without a heartbeat, and the watchdog degrades to
/// a liveness-only check.
#[must_use]
pub fn spawn_heartbeat_task(interval: Duration) -> Option<tokio::task::JoinHandle<()>> {
    let path = match resolve_heartbeat_path() {
        Some(p) => p,
        None => {
            log::warn!(
                "daemon_heartbeat: could not resolve a heartbeat path (no home dir / \
                 LOOM_SOCKET_PATH) — heartbeat disabled for this run"
            );
            return None;
        }
    };
    log::info!(
        "daemon_heartbeat: starting loop (path={}, interval={}s)",
        path.display(),
        interval.as_secs()
    );
    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match write_heartbeat(&path) {
                Ok(()) => log::debug!("daemon_heartbeat: wrote {}", path.display()),
                Err(reason) => log::warn!(
                    "daemon_heartbeat: write failed (logged, never fatal; will retry next tick): {reason}"
                ),
            }
        }
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs;
    use std::time::Instant;

    fn write_config(root: &Path, contents: &str) {
        fs::create_dir_all(root.join(".loom")).unwrap();
        fs::write(root.join(".loom").join("config.json"), contents).unwrap();
    }

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // ===================================================================
    // write_heartbeat
    // ===================================================================

    #[test]
    fn test_write_heartbeat_creates_file_with_expected_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.heartbeat");
        write_heartbeat(&path).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("pid="), "{contents:?}");
        assert!(contents.contains("ts="), "{contents:?}");
        // First token is a unix timestamp (all digits).
        let first = contents.split_whitespace().next().unwrap();
        assert!(first.chars().all(|c| c.is_ascii_digit()), "{first:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
        }
    }

    #[test]
    fn test_write_heartbeat_creates_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp
            .path()
            .join("nested")
            .join("dir")
            .join("daemon.heartbeat");
        write_heartbeat(&path).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn test_write_heartbeat_overwrites_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.heartbeat");
        write_heartbeat(&path).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        // Sleep a hair so the timestamp differs, then rewrite.
        std::thread::sleep(Duration::from_millis(1100));
        write_heartbeat(&path).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_ne!(first, second, "second write should carry a newer timestamp");
        // No stray temp files left behind.
        assert_eq!(entry_names(tmp.path()), vec!["daemon.heartbeat"]);
    }

    #[test]
    fn test_write_heartbeat_failed_rename_leaves_no_staging_file() {
        let tmp = tempfile::tempdir().unwrap();
        // A non-empty directory cannot be replaced by a file, so the rename fails.
        let path = tmp.path().join("occupied");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("occupant"), b"x").unwrap();
        let err = write_heartbeat(&path).unwrap_err();
        assert!(err.contains("could not rename heartbeat into place"), "{err}");
        assert_eq!(entry_names(tmp.path()), vec!["occupied"]);
        assert_eq!(entry_names(&path), vec!["occupant"]);
    }

    /// #17134: a write that fails *after* the staging file was created (ENOSPC
    /// on a full disk) must not leave that file behind. Reproduced without root
    /// the way `test-check-promotion-landed.sh` does it (#15253): a child
    /// process drops `RLIMIT_FSIZE` to zero and ignores `SIGXFSZ`, so creating
    /// a file still succeeds while every `write` to it fails with `EFBIG`.
    /// Both settings are process-wide, hence the child.
    #[cfg(unix)]
    #[test]
    fn test_write_heartbeat_failed_write_leaves_no_staging_file() {
        const CHILD: &str = "LOOM_TEST_HEARTBEAT_FAILED_WRITE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let test =
                format!("{module}::test_write_heartbeat_failed_write_leaves_no_staging_file");
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return;
        }

        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid, initialised `rlimit` to read into.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) }, 0);
        limit.rlim_cur = 0;
        // SAFETY: `&limit` is a valid `rlimit`; lowering only the soft limit
        // needs no privilege.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
        // SAFETY: `SIG_IGN` is a valid handler; ignoring `SIGXFSZ` turns the
        // over-limit signal into the `EFBIG` error instead of killing this process.
        unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.heartbeat");
        let result = write_heartbeat(&path);
        let err = result
            .expect_err("RLIMIT_FSIZE = 0 must fail the write, or nothing below is exercised");
        assert!(err.contains("could not write temp heartbeat"), "{err}");
        let left = entry_names(tmp.path());
        assert!(left.is_empty(), "the failed write left its staging file behind: {left:?}");
    }

    // ===================================================================
    // Path resolution
    // ===================================================================

    #[test]
    // #8077: shares the `loom_socket_path_env` named key with every other
    // `LOOM_SOCKET_PATH`-mutating test in the crate (`daemon_service.rs`'s
    // `resolve_paths_tests`, `watchdog_provisioning_guard.rs`) — a bare
    // `#[serial]` here would NOT exclude those (it is a different,
    // independent lock), the exact #6177 mismatch shape that lets two
    // "serialized" test groups race the same process-global env var.
    #[serial(loom_socket_path_env)]
    fn test_resolve_heartbeat_path_honors_socket_path_env() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("loom-daemon.sock");
        std::env::set_var("LOOM_SOCKET_PATH", &socket);
        let resolved = resolve_heartbeat_path().unwrap();
        assert_eq!(resolved, tmp.path().join(HEARTBEAT_FILENAME));
        std::env::remove_var("LOOM_SOCKET_PATH");
    }

    // ===================================================================
    // Config surface — autonomous.heartbeat
    // ===================================================================

    #[test]
    fn test_config_missing_file_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_heartbeat_config(tmp.path()), HeartbeatConfig::default());
    }

    #[test]
    fn test_config_malformed_json_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path(), "{not valid json");
        assert_eq!(read_heartbeat_config(tmp.path()), HeartbeatConfig::default());
    }

    #[test]
    fn test_config_missing_block_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path(), r#"{"autonomous": {"workFinder": {"enabled": true}}}"#);
        assert_eq!(read_heartbeat_config(tmp.path()), HeartbeatConfig::default());
    }

    #[test]
    fn test_config_reads_enabled_and_interval() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(
            tmp.path(),
            r#"{"autonomous": {"heartbeat": {"enabled": false, "intervalSecs": 30}}}"#,
        );
        assert_eq!(
            read_heartbeat_config(tmp.path()),
            HeartbeatConfig {
                enabled: Some(false),
                interval_secs: Some(30)
            }
        );
    }

    #[test]
    fn test_config_zero_interval_is_dropped_to_none() {
        let tmp = tempfile::tempdir().unwrap();
        write_config(tmp.path(), r#"{"autonomous": {"heartbeat": {"intervalSecs": 0}}}"#);
        assert_eq!(read_heartbeat_config(tmp.path()).interval_secs, None);
    }

    // ===================================================================
    // config_resolver migration (#4241) — tier precedence
    // ===================================================================

    fn write_project_config(root: &Path, contents: &str) {
        let full = root.join(crate::config_resolver::PROJECT_CONFIG_REL);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, contents).unwrap();
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_config_project_tier_only_is_honored_like_legacy() {
        std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
        let tmp = tempfile::tempdir().unwrap();
        write_project_config(
            tmp.path(),
            r#"{"autonomous": {"heartbeat": {"enabled": false, "intervalSecs": 45}}}"#,
        );
        let cfg = read_heartbeat_config(tmp.path());
        std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            cfg,
            HeartbeatConfig {
                enabled: Some(false),
                interval_secs: Some(45),
            }
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_config_project_tier_overrides_legacy_overlap_and_supplies_non_overlap() {
        std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
        let tmp = tempfile::tempdir().unwrap();
        write_config(
            tmp.path(),
            r#"{"autonomous": {"heartbeat": {"enabled": true, "intervalSecs": 60}}}"#,
        );
        write_project_config(tmp.path(), r#"{"autonomous": {"heartbeat": {"intervalSecs": 30}}}"#);
        let cfg = read_heartbeat_config(tmp.path());
        std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
        // Overlapping `intervalSecs` -> project tier wins.
        assert_eq!(cfg.interval_secs, Some(30));
        // Non-overlapping `enabled` still supplied by legacy tier.
        assert_eq!(cfg.enabled, Some(true));
    }

    // ===================================================================
    // Precedence — env > config > default
    // ===================================================================

    #[test]
    #[serial]
    fn test_resolve_enabled_default_is_true() {
        std::env::remove_var(HEARTBEAT_ENABLE_ENV);
        assert!(
            resolve_enabled(&HeartbeatConfig::default()),
            "absent config + unset env ⇒ default ON (default-on loop)"
        );
    }

    #[test]
    #[serial]
    fn test_resolve_enabled_config_can_disable() {
        std::env::remove_var(HEARTBEAT_ENABLE_ENV);
        assert!(!resolve_enabled(&HeartbeatConfig {
            enabled: Some(false),
            interval_secs: None
        }));
        assert!(resolve_enabled(&HeartbeatConfig {
            enabled: Some(true),
            interval_secs: None
        }));
    }

    #[test]
    #[serial]
    fn test_resolve_enabled_env_overrides_config() {
        std::env::set_var(HEARTBEAT_ENABLE_ENV, "0");
        assert!(!resolve_enabled(&HeartbeatConfig {
            enabled: Some(true),
            interval_secs: None
        }));
        std::env::set_var(HEARTBEAT_ENABLE_ENV, "1");
        assert!(resolve_enabled(&HeartbeatConfig {
            enabled: Some(false),
            interval_secs: None
        }));
        std::env::remove_var(HEARTBEAT_ENABLE_ENV);
    }

    #[test]
    #[serial]
    fn test_resolve_interval_default_config_and_env_precedence() {
        std::env::remove_var(HEARTBEAT_INTERVAL_ENV);
        assert_eq!(
            resolve_interval(&HeartbeatConfig::default()),
            Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_SECS)
        );
        assert_eq!(
            resolve_interval(&HeartbeatConfig {
                enabled: None,
                interval_secs: Some(30)
            }),
            Duration::from_secs(30)
        );
        std::env::set_var(HEARTBEAT_INTERVAL_ENV, "15");
        assert_eq!(
            resolve_interval(&HeartbeatConfig {
                enabled: None,
                interval_secs: Some(30)
            }),
            Duration::from_secs(15)
        );
        std::env::set_var(HEARTBEAT_INTERVAL_ENV, "0");
        assert_eq!(
            resolve_interval(&HeartbeatConfig {
                enabled: None,
                interval_secs: Some(30)
            }),
            Duration::from_secs(30)
        );
        std::env::remove_var(HEARTBEAT_INTERVAL_ENV);
    }

    // ===================================================================
    // Loop wiring
    // ===================================================================

    // #8077: this test previously carried NO `#[serial]` at all while mutating
    // the process-global `LOOM_SOCKET_PATH` AND spawning a real background
    // heartbeat-writer task via `spawn_heartbeat_task` — the widest-open
    // version of the #6177 race shape. Any concurrently running test that
    // `remove_var("LOOM_SOCKET_PATH")`s mid-flight (every case in
    // `daemon_service.rs`'s `resolve_paths_tests` does) makes that loop's
    // `resolve_heartbeat_path()` fall back to `$HOME/.loom` and write a real
    // `daemon.heartbeat` on the host running `cargo test` — the very file the
    // watchdog reads to decide whether the production daemon is alive.
    #[serial(loom_socket_path_env)]
    #[tokio::test]
    async fn test_loop_writes_immediately_and_refreshes_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("loom-daemon.sock");
        std::env::set_var("LOOM_SOCKET_PATH", &socket);
        let path = tmp.path().join(HEARTBEAT_FILENAME);

        let handle = spawn_heartbeat_task(Duration::from_millis(30)).unwrap();

        // Written within one interval (first tick is immediate).
        let deadline = Instant::now() + Duration::from_secs(2);
        while !path.exists() {
            assert!(Instant::now() < deadline, "heartbeat file never appeared");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let first = fs::metadata(&path).unwrap().modified().unwrap();

        // A later tick refreshes the mtime.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = fs::metadata(&path).unwrap().modified().unwrap();
            if now > first {
                break;
            }
            assert!(Instant::now() < deadline, "heartbeat mtime never advanced");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        handle.abort();
        std::env::remove_var("LOOM_SOCKET_PATH");
    }
}
