//! Measure Codex rollout history across machine-level profiles (#12966).
//!
//! The reaper tick counts old `rollout-*.jsonl` files in `sessions/` and
//! `archived_sessions/`. Shared history trees count once. The walker skips
//! hidden directories, symlinks inside a tree, and history targets outside
//! the profile root and the default Codex home.
//!
//! The enable switch defaults to off. An explicit opt-in reports a refusal
//! until the daemon can verify an S3 archive copy for each rollout. Both
//! settings preserve all files and directories.
//!
//! Environment variables override host-scoped configuration for both the
//! enable switch and the measurement age (default 30 days).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Env var overriding `autonomous.codexSessionReaper.enabled`.
pub const CODEX_SESSION_REAPER_ENABLE_ENV: &str = "LOOM_CODEX_SESSION_REAPER";
/// Env var overriding `autonomous.codexSessionReaper.retentionDays`.
pub const CODEX_SESSION_RETENTION_DAYS_ENV: &str = "LOOM_CODEX_SESSION_RETENTION_DAYS";
/// Default age floor for a rollout file.
pub const DEFAULT_RETENTION_DAYS: u64 = 30;

/// History trees inside a profile that hold rollout files.
const HISTORY_DIRS: [&str; 2] = ["sessions", "archived_sessions"];

/// The subset of the host-scoped `autonomous.codexSessionReaper` block (see
/// [`read_config`]) consumed here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexSessionReaperConfig {
    /// Whether the host has requested deletion (default false).
    pub enabled: Option<bool>,
    /// `autonomous.codexSessionReaper.retentionDays` (default 30, must be > 0).
    pub retention_days: Option<u64>,
}

/// Read the config block from **host-scoped tiers only**: the private
/// defaults file, the per-repo fleet tier (`.loom-local/fleet-repo.json`)
/// and the host-local override (`.loom-local/local.json`) — never the
/// repo-committed `.loom/config.json` / `.loom-project/project.json`. The
/// measurement covers machine-level profiles. Missing fields resolve to `None`.
#[must_use]
pub fn read_config(repo_root: &Path) -> CodexSessionReaperConfig {
    let effective = read_host_scoped_config(repo_root);
    let Some(block) = crate::config_resolver::get_path(&effective, "autonomous.codexSessionReaper")
    else {
        return CodexSessionReaperConfig::default();
    };
    CodexSessionReaperConfig {
        enabled: block.get("enabled").and_then(serde_json::Value::as_bool),
        retention_days: block
            .get("retentionDays")
            .and_then(serde_json::Value::as_u64)
            .filter(|&d| d > 0),
    }
}

/// The host-scoped half of
/// [`config_resolver::resolve_effective_config`]: private defaults <
/// per-repo fleet tier < host-local override, with the repo-committed tiers
/// (`.loom/config.json`, `.loom-project/project.json`) deliberately absent —
/// these settings apply to history shared by all registered repositories.
#[must_use]
fn read_host_scoped_config(repo_root: &Path) -> serde_json::Value {
    use crate::config_resolver::{
        deep_merge, private_defaults_path, soft_read_json_object, FLEET_REPO_CONFIG_REL,
        LOCAL_CONFIG_REL,
    };
    let mut effective = serde_json::Value::Object(serde_json::Map::new());
    if let Some(defaults) = private_defaults_path() {
        effective = deep_merge(&effective, &soft_read_json_object(&defaults));
    }
    effective =
        deep_merge(&effective, &soft_read_json_object(&repo_root.join(FLEET_REPO_CONFIG_REL)));
    effective = deep_merge(&effective, &soft_read_json_object(&repo_root.join(LOCAL_CONFIG_REL)));
    effective
}

/// Resolve whether the host requested deletion (default off).
#[must_use]
pub fn resolve_enabled(config: &CodexSessionReaperConfig) -> bool {
    let env = std::env::var(CODEX_SESSION_REAPER_ENABLE_ENV).ok();
    resolve_enabled_from(env.as_deref(), config)
}

/// [`resolve_enabled`] with the env value passed in. A set env var wins and
/// enables only on an explicit truthy value; unset falls to the config key,
/// and an unset config key means **off**.
#[must_use]
pub fn resolve_enabled_from(env: Option<&str>, config: &CodexSessionReaperConfig) -> bool {
    if let Some(v) = env {
        return matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
    }
    config.enabled.unwrap_or(false)
}

/// Resolve the retention floor in days — env > config > default(30).
#[must_use]
pub fn resolve_retention_days(config: &CodexSessionReaperConfig) -> u64 {
    std::env::var(CODEX_SESSION_RETENTION_DAYS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&d| d > 0)
        .or(config.retention_days)
        .unwrap_or(DEFAULT_RETENTION_DAYS)
}

/// Rollout history observed in one measurement pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CodexSessionReapOutcome {
    /// Rollout files older than the measurement floor.
    pub files_eligible: usize,
    /// Bytes held by those files.
    pub bytes_eligible: u64,
    /// History dirs skipped because their real target is outside the allowed roots.
    pub skipped_outside_root: usize,
}

fn is_rollout(name: &str) -> bool {
    name.starts_with("rollout-")
        && Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
}

/// Count old rollouts without following symlinks inside the history tree.
fn measure_tree(dir: &Path, cutoff: SystemTime, out: &mut CodexSessionReapOutcome) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        if kind.is_dir() && !name.to_string_lossy().starts_with('.') {
            measure_tree(&entry.path(), cutoff, out);
        } else if kind.is_file() && is_rollout(&name.to_string_lossy()) {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.modified().is_ok_and(|t| t < cutoff) {
                out.files_eligible += 1;
                out.bytes_eligible += meta.len();
            }
        }
    }
}

/// Measure each distinct history tree under the profile root or default Codex home.
#[must_use]
pub fn measure_profiles(
    profile_root: &Path,
    default_home: Option<&Path>,
    cutoff: SystemTime,
) -> CodexSessionReapOutcome {
    let mut out = CodexSessionReapOutcome::default();
    let Ok(root) = profile_root.canonicalize() else {
        return out;
    };
    let mut allowed = vec![root.clone()];
    allowed.extend(default_home.and_then(|h| h.canonicalize().ok()));
    let Ok(profiles) = std::fs::read_dir(&root) else {
        return out;
    };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for profile in profiles.flatten() {
        let name = profile.file_name();
        let is_dir = profile.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir || name.to_string_lossy().starts_with('.') {
            continue;
        }
        for history in HISTORY_DIRS {
            let Ok(real) = profile.path().join(history).canonicalize() else {
                continue;
            };
            if !real.is_dir() {
                continue;
            }
            let mut relative_paths = allowed
                .iter()
                .filter_map(|a| real.strip_prefix(a).ok())
                .peekable();
            if relative_paths.peek().is_none() {
                out.skipped_outside_root += 1;
                continue;
            }
            // A top-level history symlink can also point into a hidden directory.
            // Check below the allowed root, since the default Codex home is itself hidden.
            let visible = relative_paths.any(|relative| {
                relative
                    .iter()
                    .all(|part| !part.to_string_lossy().starts_with('.'))
            });
            if visible && seen.insert(real.clone()) {
                measure_tree(&real, cutoff, &mut out);
            }
        }
    }
    out
}

fn default_codex_home() -> Option<PathBuf> {
    match std::env::var("CODEX_HOME") {
        Ok(v) if !v.trim().is_empty() => Some(PathBuf::from(v.trim())),
        _ => dirs::home_dir().map(|h| h.join(".codex")),
    }
}

/// Skip measurement when the age floor cannot be represented.
fn cutoff_from_days(now: SystemTime, days: u64) -> Option<SystemTime> {
    let secs = days.checked_mul(86_400)?;
    now.checked_sub(Duration::from_secs(secs))
}

/// Report old rollout counts and bytes once per tick across registered roots.
/// An explicit deletion request is refused until archive verification exists.
pub async fn reap_codex_sessions_for(root: &Path, reported: &mut bool) {
    let config = read_config(root);
    if resolve_enabled(&config) {
        log::warn!(
            "codex_session_reaper: deletion requested for {}. Refusing deletion until an S3 \
             archive copy can be verified for each rollout.",
            root.display()
        );
    }
    if *reported {
        return;
    }
    let Some(profile_root) = crate::tokens_pool::paths::codex_profile_root() else {
        return;
    };
    let days = resolve_retention_days(&config);
    let Some(cutoff) = cutoff_from_days(SystemTime::now(), days) else {
        log::warn!(
            "codex_session_reaper: retention {days}d overflows the age floor; skipping this \
             pass — fix {CODEX_SESSION_RETENTION_DAYS_ENV} / \
             autonomous.codexSessionReaper.retentionDays"
        );
        return;
    };
    let default_home = default_codex_home();
    let joined = tokio::task::spawn_blocking(move || {
        measure_profiles(&profile_root, default_home.as_deref(), cutoff)
    })
    .await;
    match joined {
        Ok(out) => {
            *reported = true;
            log::info!(
                "codex_session_reaper: measured {} rollout(s) ({} bytes) older than {days}d. \
                 Skipped {} history dir(s) outside the allowed roots.",
                out.files_eligible,
                out.bytes_eligible,
                out.skipped_outside_root
            );
        }
        Err(e) => log::error!("codex_session_reaper: pass failed ({e})"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn age(path: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 86_400);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn rollout(dir: &Path, name: &str, days: u64) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, b"{}\n").unwrap();
        age(&p, days);
        p
    }

    fn cutoff() -> SystemTime {
        SystemTime::now() - Duration::from_secs(30 * 86_400)
    }

    #[test]
    fn counts_only_old_rollouts_and_preserves_protected_files() {
        let tmp = tempfile::tempdir().unwrap();
        let prof = tmp.path().join("alice");
        let day = prof.join("sessions/2026/01/02");
        let old = rollout(&day, "rollout-a.jsonl", 90);
        let new = rollout(&prof.join("sessions/2026/10/20"), "rollout-b.jsonl", 1);
        let mut protected = vec![];
        for f in [
            "auth.json",
            "config.toml",
            "hooks.json",
            ".loom-profile.json",
            ".session-managed.json",
            "thread_history_1.sqlite",
        ] {
            let p = prof.join(f);
            fs::write(&p, f).unwrap();
            age(&p, 365);
            protected.push((p, f));
        }
        let dot = prof.join(".tmp/sessions");
        let dotfile = rollout(&dot, "rollout-c.jsonl", 365);
        let other = rollout(&prof.join("sessions"), "notes.txt", 365);

        let out = measure_profiles(tmp.path(), None, cutoff());
        assert_eq!(out.files_eligible, 1);
        assert!(old.exists());
        assert!(day.is_dir());
        assert!(new.exists() && dotfile.exists() && other.exists());
        for (p, f) in protected {
            assert_eq!(fs::read_to_string(p).unwrap(), f);
        }
        assert!(prof.join("sessions").is_dir(), "tree root kept");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_sessions_measured_once_at_real_target() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profiles");
        let default_home = tmp.path().join(".codex");
        let old = rollout(&default_home.join("sessions/2026/01/01"), "rollout-x.jsonl", 90);
        for p in ["alice", "bob"] {
            fs::create_dir_all(root.join(p)).unwrap();
            symlink(default_home.join("sessions"), root.join(p).join("sessions")).unwrap();
        }
        let out = measure_profiles(&root, Some(&default_home), cutoff());
        assert_eq!(out.files_eligible, 1);
        assert!(old.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_outside_allowed_roots_is_skipped() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profiles");
        let elsewhere = tmp.path().join("elsewhere");
        let old = rollout(&elsewhere.join("sessions"), "rollout-x.jsonl", 90);
        fs::create_dir_all(root.join("alice")).unwrap();
        symlink(elsewhere.join("sessions"), root.join("alice/sessions")).unwrap();
        let out = measure_profiles(&root, None, cutoff());
        assert_eq!(out.files_eligible, 0);
        assert_eq!(out.skipped_outside_root, 1);
        assert!(old.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_tree_is_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profiles");
        let outside = tmp.path().join("outside");
        let victim = rollout(&outside, "rollout-v.jsonl", 90);
        fs::create_dir_all(root.join("alice/sessions")).unwrap();
        symlink(&outside, root.join("alice/sessions/link")).unwrap();
        let out = measure_profiles(&root, None, cutoff());
        assert_eq!(out.files_eligible, 0);
        assert!(victim.exists());
    }

    #[test]
    fn missing_root_measures_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out = measure_profiles(&tmp.path().join("nope"), None, cutoff());
        assert_eq!(out, CodexSessionReapOutcome::default());
    }

    #[test]
    fn disabled_by_default_and_enabled_only_explicitly() {
        let unset = CodexSessionReaperConfig::default();
        assert!(!resolve_enabled_from(None, &unset), "unset env + unset config is off");
        let on = CodexSessionReaperConfig {
            enabled: Some(true),
            retention_days: None,
        };
        assert!(resolve_enabled_from(None, &on));
        for v in ["1", "true", "YES", " on "] {
            assert!(resolve_enabled_from(Some(v), &unset), "{v}");
        }
        // A set env var wins over the config key, and only a truthy value enables.
        for v in ["0", "false", "", "maybe"] {
            assert!(!resolve_enabled_from(Some(v), &on), "{v:?}");
        }
    }

    /// Every path under `dir`, sorted, with file sizes — a before/after
    /// fingerprint proving a pass changed nothing.
    fn listing(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut out = vec![];
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    stack.push(p.clone());
                }
                out.push((
                    p,
                    if ft.is_file() {
                        e.metadata().unwrap().len()
                    } else {
                        0
                    },
                ));
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tick_preserves_rollouts_and_directories_even_with_explicit_opt_in() {
        use crate::env_test_support::EnvGuard;
        use crate::tokens_pool::profile_root_env::ProfileRootEnv;

        let repo = tempfile::tempdir().unwrap();
        let profiles = tempfile::tempdir().unwrap();
        let _profiles = ProfileRootEnv::set(profiles.path());
        let _days = EnvGuard::set(CODEX_SESSION_RETENTION_DAYS_ENV, "30");
        for history in HISTORY_DIRS {
            let tree = profiles.path().join("alice").join(history);
            rollout(&tree.join("2026/01/02"), "rollout-unarchived.jsonl", 90);
            fs::create_dir_all(tree.join("2026/01/03")).unwrap();
        }
        let before = listing(profiles.path());
        for enabled in [None, Some("1")] {
            let _setting = match enabled {
                Some(value) => EnvGuard::set(CODEX_SESSION_REAPER_ENABLE_ENV, value),
                None => EnvGuard::clear(&[CODEX_SESSION_REAPER_ENABLE_ENV]),
            };
            let mut reported = false;
            reap_codex_sessions_for(repo.path(), &mut reported).await;
            assert!(reported);
            assert_eq!(listing(profiles.path()), before, "enable switch {enabled:?}");
        }
    }

    #[test]
    fn disabled_pass_reports_and_leaves_every_file_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let prof = tmp.path().join("alice");
        let old_a = rollout(&prof.join("sessions/2026/01/02"), "rollout-a.jsonl", 90);
        let old_b = rollout(&prof.join("archived_sessions/2025/12/31"), "rollout-b.jsonl", 400);
        rollout(&prof.join("sessions/.hold"), "rollout-hidden.jsonl", 90);
        rollout(&prof.join("archived_sessions/2025/.hold/01"), "rollout-hidden.jsonl", 400);
        fs::write(&old_b, b"0123456789").unwrap();
        age(&old_b, 400);
        rollout(&prof.join("sessions/2026/10/20"), "rollout-new.jsonl", 1);
        rollout(&prof.join("sessions"), "notes.txt", 365);
        let before = listing(tmp.path());

        let out = measure_profiles(tmp.path(), None, cutoff());

        assert_eq!(listing(tmp.path()), before, "nothing on disk changed");
        // The two visible old rollouts account for the entire report.
        assert_eq!(out.files_eligible, 2);
        let expect = fs::metadata(&old_a).unwrap().len() + fs::metadata(&old_b).unwrap().len();
        assert_eq!(out.bytes_eligible, expect);
    }

    #[cfg(unix)]
    #[test]
    fn disabled_pass_counts_a_shared_symlink_target_once_and_skips_outside_roots() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profiles");
        let default_home = tmp.path().join(".codex");
        let elsewhere = tmp.path().join("elsewhere");
        let shared = rollout(&default_home.join("sessions/2026/01/01"), "rollout-x.jsonl", 90);
        let outside = rollout(&elsewhere.join("sessions"), "rollout-y.jsonl", 90);
        for p in ["alice", "bob"] {
            fs::create_dir_all(root.join(p)).unwrap();
            symlink(default_home.join("sessions"), root.join(p).join("sessions")).unwrap();
        }
        let hidden = default_home.join(".hold");
        rollout(&hidden, "rollout-hidden.jsonl", 90);
        symlink(&hidden, root.join("alice/archived_sessions")).unwrap();
        fs::create_dir_all(root.join("carol")).unwrap();
        symlink(elsewhere.join("sessions"), root.join("carol/sessions")).unwrap();

        let out = measure_profiles(&root, Some(&default_home), cutoff());

        assert_eq!(out.files_eligible, 1, "shared target counted once, outside root not at all");
        assert_eq!(out.skipped_outside_root, 1);
        assert!(shared.exists() && outside.exists());
    }

    #[test]
    #[serial_test::serial]
    fn retention_defaults() {
        let cfg = CodexSessionReaperConfig::default();
        let _env = crate::env_test_support::EnvGuard::clear(&[CODEX_SESSION_RETENTION_DAYS_ENV]);
        assert_eq!(resolve_retention_days(&cfg), DEFAULT_RETENTION_DAYS);
        let cfg = CodexSessionReaperConfig {
            retention_days: Some(7),
            ..cfg
        };
        assert_eq!(resolve_retention_days(&cfg), 7);
    }

    /// Unrepresentable age floors skip the report.
    #[test]
    fn retention_overflow_fails_closed() {
        let now = SystemTime::now();
        assert_eq!(cutoff_from_days(now, 30), now.checked_sub(Duration::from_secs(30 * 86_400)));
        // `days * 86_400` overflows u64.
        assert_eq!(cutoff_from_days(now, u64::MAX), None);
        // Subtraction can also overflow on platforms with a narrower time range.
        let days = u64::MAX / 86_400;
        assert_eq!(
            cutoff_from_days(now, days),
            now.checked_sub(Duration::from_secs(days * 86_400))
        );
    }

    /// Only host-scoped tiers supply settings for shared rollout history.
    #[test]
    fn repo_committed_config_is_ignored_for_shared_history() {
        let tmp = tempfile::tempdir().unwrap();
        for rel in [".loom/config.json", ".loom-project/project.json"] {
            let p = tmp.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(
                &p,
                serde_json::json!({"autonomous": {"codexSessionReaper": {
                    "enabled": true, "retentionDays": 1,
                }}})
                .to_string(),
            )
            .unwrap();
        }
        assert_eq!(
            read_config(tmp.path()),
            CodexSessionReaperConfig::default(),
            "repo-committed tiers are not consulted"
        );

        let fleet = tmp.path().join(".loom-local/fleet-repo.json");
        fs::create_dir_all(fleet.parent().unwrap()).unwrap();
        fs::write(
            &fleet,
            serde_json::json!({"autonomous": {"codexSessionReaper": {"retentionDays": 7}}})
                .to_string(),
        )
        .unwrap();
        let local = tmp.path().join(".loom-local/local.json");
        fs::write(
            &local,
            serde_json::json!({"autonomous": {"codexSessionReaper": {"enabled": true}}})
                .to_string(),
        )
        .unwrap();
        let cfg = read_config(tmp.path());
        assert_eq!(cfg.enabled, Some(true), "host-local override enables");
        assert_eq!(cfg.retention_days, Some(7), "fleet tier supplies retention");
        assert!(resolve_enabled_from(None, &cfg));
    }
}
