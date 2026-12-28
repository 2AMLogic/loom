//! The bound on a private seat's shared Cargo target (issue #18035).
//!
//! Every step of a seat builds into the one `CARGO_TARGET_DIR` its session
//! names, [`TARGET_DIR`], and nothing removed it, so it grew with every step.
//! At step end, once the step's processes are reaped and while the seat's
//! lease still excludes any other step:
//!
//! * with a shared compile cache active ([`compile_cache_shared`]) it is
//!   removed: the next step rebuilds warm from that cache;
//! * without one, a removal would cost every step a full rebuild, so it is
//!   kept until it holds more than the cap ([`DEFAULT_MAX_GIB`]), then removed.
//!
//! A cancelled invocation skips this: the host waits only a few seconds for its
//! cleanup acknowledgement. The next step's end applies the same bound.
//!
//! The workspace settings are resolved on the host, which sees the config
//! tiers a seat does not ([`host_env`]).

use std::path::Path;

use serde_json::Value;

use crate::step_scratch::{removal_enabled, REMOVAL_ENV};

/// The seat's shared target (`private_workspace/docker.rs` `session_env`).
pub const TARGET_DIR: &str = "/workspace/cache/target";
/// Where a cache that survives the container lives on a seat.
const CACHE_VOLUME: &str = "/workspace/cache";
/// The cap on a target no compile cache backs.
pub const DEFAULT_MAX_GIB: u64 = 16;
/// Carries the cap into the seat.
pub const MAX_GIB_ENV: &str = "LOOM_SEAT_TARGET_MAX_GIB";
/// Workspace or fleet config key for the cap.
pub const MAX_GIB_KEY: &str = "stepScratch.seatTargetMaxGib";
/// `sccache` settings that name a backend outside the container.
const REMOTE_BACKENDS: [&str; 8] = [
    "SCCACHE_BUCKET",
    "SCCACHE_REDIS",
    "SCCACHE_REDIS_ENDPOINT",
    "SCCACHE_MEMCACHED",
    "SCCACHE_MEMCACHED_ENDPOINT",
    "SCCACHE_GCS_BUCKET",
    "SCCACHE_AZURE_CONNECTION_STRING",
    "SCCACHE_WEBDAV_ENDPOINT",
];

type Var<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Whether builds with this environment read a compile cache that outlives the
/// step: `sccache` as the rustc wrapper, backed by a remote store or by a
/// directory on the seat's cache volume. `sccache` with its default local
/// directory inside the container does not count.
#[must_use]
pub fn compile_cache_shared(var: Var<'_>) -> bool {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    let wrapper = set("RUSTC_WRAPPER").or_else(|| set("CARGO_BUILD_RUSTC_WRAPPER"));
    let is_sccache = wrapper
        .as_deref()
        .and_then(|w| Path::new(w).file_name())
        .is_some_and(|name| name == "sccache");
    is_sccache
        && (REMOTE_BACKENDS.iter().any(|name| set(name).is_some())
            || set("SCCACHE_DIR").is_some_and(|dir| Path::new(&dir).starts_with(CACHE_VOLUME)))
}

/// What [`bound_at_step_end`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No target to bound.
    Absent,
    /// The workspace keeps step output.
    Disabled,
    /// Under the cap with no compile cache.
    Kept { bytes: u64 },
    /// Removed.
    Removed { bytes: u64, cached: bool },
    /// Left alone, with why.
    Failed(String),
}

impl Outcome {
    /// The line for the step log, when there is something to say.
    #[must_use]
    pub fn log_line(&self, target: &Path) -> Option<String> {
        let target = target.display();
        match self {
            Self::Removed { bytes, cached } => Some(format!(
                "removed the seat target {target} ({bytes} bytes; {})",
                if *cached {
                    "a shared compile cache is active"
                } else {
                    "over the size cap"
                }
            )),
            Self::Failed(why) => Some(format!("seat target {target} left in place: {why}")),
            Self::Absent | Self::Disabled | Self::Kept { .. } => None,
        }
    }
}

/// Apply the bound to `target`. The caller holds the seat: no other step may
/// be building into it. A symlink is never followed.
#[must_use]
pub fn bound_at_step_end(target: &Path, var: Var<'_>) -> Outcome {
    if var(REMOVAL_ENV).is_some_and(|v| crate::env_flag::parse_falsy(&v)) {
        return Outcome::Disabled;
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Outcome::Failed("it is not a real directory".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Outcome::Absent,
        Err(e) => return Outcome::Failed(e.to_string()),
    }
    let max_gib = var(MAX_GIB_ENV)
        .and_then(|v| crate::env_flag::parse_positive::<u64>(&v))
        .unwrap_or(DEFAULT_MAX_GIB);
    let bytes = crate::fs_util::tree_size_bytes(target);
    let cached = compile_cache_shared(var);
    if !cached && bytes <= max_gib.saturating_mul(1 << 30) {
        return Outcome::Kept { bytes };
    }
    match std::fs::remove_dir_all(target) {
        Ok(()) => Outcome::Removed { bytes, cached },
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

/// [`host_env`] for resolved settings.
#[must_use]
pub fn env_entries(removal: bool, config: &Value) -> Vec<String> {
    let max_gib = crate::config_resolver::get_path(config, MAX_GIB_KEY)
        .and_then(Value::as_u64)
        .filter(|&gib| gib > 0)
        .unwrap_or(DEFAULT_MAX_GIB);
    vec![
        format!("{REMOVAL_ENV}={}", u8::from(removal)),
        format!("{MAX_GIB_ENV}={max_gib}"),
    ]
}

/// The `KEY=value` entries a seat exec needs for the workspace at `root`.
#[must_use]
pub fn host_env(root: &Path) -> Vec<String> {
    env_entries(removal_enabled(root), &crate::config_resolver::resolve_effective_config(root))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn target_with(bytes: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::write(target.join("debug/deps/lib.rlib"), vec![0; bytes]).unwrap();
        (tmp, target)
    }

    fn run(target: &Path, env: &[(&str, &str)]) -> Outcome {
        let env: HashMap<&str, &str> = env.iter().copied().collect();
        bound_at_step_end(target, &|name| env.get(name).map(ToString::to_string))
    }

    const CACHED: [(&str, &str); 2] = [
        ("RUSTC_WRAPPER", "/usr/local/bin/sccache"),
        ("SCCACHE_BUCKET", "loom-sccache"),
    ];

    #[test]
    fn a_shared_compile_cache_lets_the_target_go_at_step_end() {
        let (_tmp, target) = target_with(10);
        assert!(matches!(run(&target, &CACHED), Outcome::Removed { cached: true, .. }));
        assert!(!target.exists());
        assert_eq!(run(&target, &CACHED), Outcome::Absent);
    }

    #[test]
    fn without_a_compile_cache_the_target_is_kept_until_it_passes_the_cap() {
        let (_tmp, target) = target_with(10);
        assert!(matches!(run(&target, &[]), Outcome::Kept { .. }));
        assert!(target.join("debug/deps/lib.rlib").exists());

        // A sparse file is enough: the walk reads apparent sizes.
        let big = std::fs::File::create(target.join("debug/big")).unwrap();
        big.set_len((1 << 30) + 1).unwrap();
        let cap = [(MAX_GIB_ENV, "1")];
        assert!(matches!(run(&target, &cap), Outcome::Removed { cached: false, .. }));
        assert!(!target.exists());
    }

    #[test]
    fn only_a_cache_that_outlives_the_step_counts() {
        let shared = |env: &[(&str, &str)]| {
            compile_cache_shared(&|name| {
                env.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            })
        };
        assert!(shared(&CACHED));
        assert!(shared(&[
            ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
            ("SCCACHE_DIR", "/workspace/cache/sccache"),
        ]));
        assert!(!shared(&[("RUSTC_WRAPPER", "sccache")]), "container-local default");
        assert!(!shared(&[
            ("RUSTC_WRAPPER", "sccache"),
            ("SCCACHE_DIR", "/tmp/sccache")
        ]));
        assert!(!shared(&[("SCCACHE_BUCKET", "b")]), "no wrapper");
        assert!(!shared(&[("RUSTC_WRAPPER", "other"), ("SCCACHE_BUCKET", "b")]));
    }

    #[test]
    fn the_opt_out_keeps_the_target_and_a_symlink_is_never_followed() {
        let (tmp, target) = target_with(10);
        let mut env = CACHED.to_vec();
        env.push((REMOVAL_ENV, "0"));
        assert_eq!(run(&target, &env), Outcome::Disabled);
        assert!(target.exists());

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(run(&link, &CACHED), Outcome::Failed(_)));
        assert!(target.join("debug/deps/lib.rlib").exists());
    }

    #[test]
    fn the_host_sends_the_resolved_settings_into_the_seat() {
        let config = serde_json::json!({ "stepScratch": { "seatTargetMaxGib": 4 } });
        assert_eq!(
            env_entries(false, &config),
            ["LOOM_STEP_END_REMOVAL=0", "LOOM_SEAT_TARGET_MAX_GIB=4"]
        );
        assert_eq!(
            env_entries(true, &Value::Null),
            ["LOOM_STEP_END_REMOVAL=1", "LOOM_SEAT_TARGET_MAX_GIB=16"]
        );
    }
}
