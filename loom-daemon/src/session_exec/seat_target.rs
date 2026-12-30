//! Private-seat Cargo target bounding, per-step ephemeral `CARGO_TARGET_DIR`,
//! and step-exit worktree regenerable artifact cleanup (#18035, 2am#10516).
//!
//! At step launch inside a private seat container, [`StepScratch`] creates the
//! step's `/workspace/cache/<role>-<issue>.<id>` scratch directory and — unless
//! step-end removal is disabled (`LOOM_STEP_END_REMOVAL=0` /
//! `stepScratch.removeAtStepEnd=false`) — provisions `<step_scratch>/target`
//! as the step's isolated `CARGO_TARGET_DIR`.
//!
//! At step end, once the step's processes are reaped and while the seat's
//! exclusive lease still excludes any sibling step:
//!
//! 1. `<step_scratch>` (including `<step_scratch>/target`) and any stale
//!    step-scratch siblings left by an earlier cancelled/killed step are
//!    removed whole.
//! 2. Any regenerable Cargo profile folders (`{debug,release}/{.fingerprint,build,deps,incremental}`)
//!    an agent built directly into `<LOOM_PRIVATE_CLONE>/.loom/worktrees/*/target`
//!    are stripped.
//! 3. The shared seat target [`TARGET_DIR`] (`/workspace/cache/target`) is
//!    bounded for legacy/interactive builds: removed when a shared compile
//!    cache ([`compile_cache_shared`], recognizing both `sccache` and
//!    `session-rustc-wrapper`) is active, or when it exceeds [`DEFAULT_MAX_GIB`].
//! 4. Reclaimed bytes are emitted as [`STEP_RECLAIMED_PREFIX`] on stderr so the
//!    host's `loom.sweep` close span records `loom.step.reclaimed.*`.

use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::run_target_dir::sweep_end::Reclaimed;
use crate::step_scratch::worktree_target::{strip_clone_worktrees, StripOutcome, StripProbes};
use crate::step_scratch::{removal_enabled, REMOVAL_ENV};
use crate::tokens_pool::private_workspace::seat_reclaim::{is_step_scratch_dir, STEP_SCRATCH_ENV};
use crate::tokens_pool::private_workspace::CACHE;

/// The seat's shared fallback target (`private_workspace/docker.rs` `session_env`).
pub const TARGET_DIR: &str = "/workspace/cache/target";
/// Where a cache that survives the container lives on a seat.
const CACHE_VOLUME: &str = "/workspace/cache";
/// Default credential path checked by `/usr/local/bin/session-rustc-wrapper`.
pub const DEFAULT_SCCACHE_CREDENTIALS: &str = "/run/loom-sccache/credentials";
/// Env override for `session-rustc-wrapper`'s credential file path.
pub const SCCACHE_CREDENTIALS_ENV: &str = "SESSION_SCCACHE_CREDENTIALS";
/// The cap on a target no compile cache backs.
pub const DEFAULT_MAX_GIB: u64 = 16;
/// Carries the cap into the seat.
pub const MAX_GIB_ENV: &str = "LOOM_SEAT_TARGET_MAX_GIB";
/// Workspace or fleet config key for the cap.
pub const MAX_GIB_KEY: &str = "stepScratch.seatTargetMaxGib";
/// Structured stderr trailer carrying step-end reclaimed bytes back to the host
/// `loom.sweep` close span.
pub(crate) const STEP_RECLAIMED_PREFIX: &str = "# LOOM_SEAT_STEP_RECLAIMED ";
/// Diagnostic stderr prefix emitted by `session-exec` step-end cleanup.
pub(crate) const STEP_CLEANUP_LOG_PREFIX: &str = "session-exec: ";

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

/// Whether `path` is a readable, non-empty regular file (following symlinks, as
/// `session-rustc-wrapper` does, while opening `O_NONBLOCK` so a FIFO never
/// blocks).
#[must_use]
pub fn readable_nonempty_file(path: &Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| file.metadata())
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// Whether step-end removal is explicitly disabled (`LOOM_STEP_END_REMOVAL=0`).
#[must_use]
pub fn step_end_removal_disabled(var: Var<'_>) -> bool {
    var(REMOVAL_ENV).is_some_and(|v| crate::env_flag::parse_falsy(&v))
}

/// Whether builds with this environment read a compile cache that outlives the
/// step:
///
/// * `sccache` directly as `RUSTC_WRAPPER` / `CARGO_BUILD_RUSTC_WRAPPER`, backed
///   by a remote store or by a directory on `/workspace/cache`;
/// * `session-rustc-wrapper` (production 2AM session images), which delegates to
///   `sccache` when its credential file (`SESSION_SCCACHE_CREDENTIALS`, default
///   `/run/loom-sccache/credentials`) is a readable, non-empty regular file
///   with a remote backend configured, OR when `SCCACHE_DIR` sits on
///   `/workspace/cache`.
#[must_use]
fn compile_cache_shared(var: Var<'_>, credential_ok: &dyn Fn(&Path) -> bool) -> bool {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    let wrapper = set("RUSTC_WRAPPER").or_else(|| set("CARGO_BUILD_RUSTC_WRAPPER"));
    let Some(wrapper_name) = wrapper
        .as_deref()
        .and_then(|w| Path::new(w).file_name())
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    let has_remote = REMOTE_BACKENDS.iter().any(|name| set(name).is_some());
    let has_volume_dir =
        set("SCCACHE_DIR").is_some_and(|dir| Path::new(&dir).starts_with(CACHE_VOLUME));
    match wrapper_name {
        "sccache" => has_remote || has_volume_dir,
        "session-rustc-wrapper" => {
            let cred_env = set(SCCACHE_CREDENTIALS_ENV);
            let cred_path = cred_env.as_deref().unwrap_or(DEFAULT_SCCACHE_CREDENTIALS);
            (has_remote && credential_ok(Path::new(cred_path))) || has_volume_dir
        }
        _ => false,
    }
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
fn bound_at_step_end(
    target: &Path,
    var: Var<'_>,
    credential_ok: &dyn Fn(&Path) -> bool,
) -> Outcome {
    if step_end_removal_disabled(var) {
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
    let cached = compile_cache_shared(var, credential_ok);
    if !cached && bytes <= max_gib.saturating_mul(1 << 30) {
        return Outcome::Kept { bytes };
    }
    match std::fs::remove_dir_all(target) {
        Ok(()) => Outcome::Removed { bytes, cached },
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

/// The per-step scratch directory and optional per-step `CARGO_TARGET_DIR`
/// this seat invocation owns (#17174, #18035, 2am#10516).
///
/// Kept in this platform-independent module so both its `TMPDIR` and
/// `CARGO_TARGET_DIR` lifecycles are compiled and unit-tested on every host OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepScratch {
    pub dir: PathBuf,
    pub target_dir: Option<PathBuf>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl StepScratch {
    /// The directory the host named for this invocation, when it sits directly
    /// under `root` and matches [`is_step_scratch_dir`].
    #[must_use]
    pub fn named(root: &str, value: Option<&str>) -> Option<Self> {
        value
            .filter(|value| is_step_scratch_dir(root, value))
            .map(|dir| Self {
                dir: PathBuf::from(dir),
                target_dir: None,
            })
    }

    /// Create the scratch directory. Returns `false` (logging why on stderr)
    /// when `self.dir` is a symlink/file or cannot be created.
    #[must_use]
    pub fn create(&self) -> bool {
        if std::fs::symlink_metadata(&self.dir).is_ok_and(|meta| !meta.is_dir()) {
            eprintln!(
                "session-exec: step scratch {} is not a directory; the step's temp files stay on the container's temp base",
                self.dir.display()
            );
            return false;
        }
        match std::fs::create_dir_all(&self.dir) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "session-exec: step scratch {} not created ({error}); the step's temp files stay on the container's temp base",
                    self.dir.display()
                );
                false
            }
        }
    }

    /// Provision `<step_scratch>/target` as this step's ephemeral
    /// `CARGO_TARGET_DIR`, unless step-end removal is disabled
    /// (`LOOM_STEP_END_REMOVAL=0`). Never adopts a symlink or regular file.
    pub fn prepare_target(&mut self, var: Var<'_>) -> Option<&Path> {
        if step_end_removal_disabled(var) {
            self.target_dir = None;
            return None;
        }
        let target = self.dir.join("target");
        if std::fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_dir()) {
            eprintln!(
                "session-exec: step cargo target {} is not a directory; keeping container CARGO_TARGET_DIR",
                target.display()
            );
            self.target_dir = None;
            return None;
        }
        match std::fs::create_dir_all(&target) {
            Ok(()) => {
                let _ = std::fs::write(
                    self.dir.join(".loom-cargo-target-dir"),
                    format!("{}\n", target.display()),
                );
                self.target_dir = Some(target);
                self.target_dir.as_deref()
            }
            Err(error) => {
                eprintln!(
                    "session-exec: step cargo target {} not created ({error}); keeping container CARGO_TARGET_DIR",
                    target.display()
                );
                self.target_dir = None;
                None
            }
        }
    }

    /// Apply `TMPDIR` and (when provisioned) `CARGO_TARGET_DIR` to the step child.
    pub fn apply_env(&self, command: &mut Command) {
        command.env("TMPDIR", &self.dir);
        if let Some(target) = &self.target_dir {
            command.env("CARGO_TARGET_DIR", target);
        }
    }

    /// Whether `<step_scratch>/target` exists on disk.
    #[must_use]
    pub fn has_target_tree(&self) -> bool {
        std::fs::symlink_metadata(self.dir.join("target")).is_ok_and(|m| m.is_dir())
    }

    /// Measure `(target_bytes, scratch_bytes)` and remove `self.dir` whole.
    /// Never follows a symlink swapped in for `self.dir`.
    #[must_use]
    pub fn remove_measured(&self) -> (Option<u64>, Option<u64>) {
        if !std::fs::symlink_metadata(&self.dir).is_ok_and(|meta| meta.is_dir()) {
            return (None, None);
        }
        let target_path = self.dir.join("target");
        let has_target = self.target_dir.is_some()
            || std::fs::symlink_metadata(&target_path).is_ok_and(|meta| meta.is_dir());
        let target_bytes = has_target.then(|| crate::fs_util::tree_size_bytes(&target_path));
        let total = crate::fs_util::tree_size_bytes(&self.dir);
        let scratch_bytes = total.saturating_sub(target_bytes.unwrap_or(0));
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => (target_bytes, Some(scratch_bytes)),
            Err(error) => {
                log::debug!(
                    "session-exec: step scratch not removed: {}: {error}",
                    self.dir.display()
                );
                (None, None)
            }
        }
    }

    /// Remove the directory with everything the step left in it.
    pub fn remove(&self) {
        let _ = self.remove_measured();
    }
}

/// Format a `# LOOM_SEAT_STEP_RECLAIMED` stderr line when at least one byte
/// counter was measured.
#[must_use]
pub fn format_step_reclaimed_line(reclaimed: Reclaimed) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(bytes) = reclaimed.run_target_bytes {
        parts.push(format!("run_target_bytes={bytes}"));
    }
    if let Some(bytes) = reclaimed.scratch_bytes {
        parts.push(format!("scratch_bytes={bytes}"));
    }
    (!parts.is_empty()).then(|| format!("{STEP_RECLAIMED_PREFIX}{}", parts.join(" ")))
}

/// Parse the last `# LOOM_SEAT_STEP_RECLAIMED` line from a step's captured log
/// region for `loom.sweep` span attribution.
#[must_use]
pub fn parse_step_reclaimed_line(section: &str) -> Option<Reclaimed> {
    let tail = section
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(STEP_RECLAIMED_PREFIX))?;
    let mut out = Reclaimed::default();
    for field in tail.split_whitespace() {
        if let Some(v) = field.strip_prefix("run_target_bytes=") {
            out.run_target_bytes = v.parse::<u64>().ok();
        } else if let Some(v) = field.strip_prefix("scratch_bytes=") {
            out.scratch_bytes = v.parse::<u64>().ok();
        }
    }
    (out.run_target_bytes.is_some() || out.scratch_bytes.is_some()).then_some(out)
}

/// Summary of step-end cleanup inside a private seat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeatStepEndReport {
    pub reclaimed: Reclaimed,
    pub log_lines: Vec<String>,
    pub marker_line: Option<String>,
}

fn add_opt(slot: &mut Option<u64>, add: u64) {
    *slot = Some(slot.unwrap_or(0).saturating_add(add));
}

/// Sweep any leftover `<cache_root>/<role>-<n>.*` step-scratch directories from
/// an earlier cancelled or SIGKILLed invocation on this seat (safe because the
/// caller holds the seat's exclusive account lease and all children are reaped).
fn sweep_stale_cache_step_dirs(cache_root: &Path) -> (Option<u64>, Option<u64>) {
    let Some(root_str) = cache_root.to_str() else {
        return (None, None);
    };
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return (None, None);
    };
    let mut target_total = None;
    let mut scratch_total = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(path_str) = path.to_str() else {
            continue;
        };
        let Some(stale) = StepScratch::named(root_str, Some(path_str)) else {
            continue;
        };
        if !std::fs::symlink_metadata(&stale.dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let (t_bytes, s_bytes) = stale.remove_measured();
        if let Some(b) = t_bytes {
            add_opt(&mut target_total, b);
        }
        if let Some(b) = s_bytes {
            add_opt(&mut scratch_total, b);
        }
    }
    (target_total, scratch_total)
}

/// Execute complete non-cancelled step-end disk cleanup for a private seat:
/// remove `scratch` (including `<scratch>/target`), sweep any leftover stale
/// `cache/<role>-<n>.*` dirs, strip regenerable Cargo folders from
/// `<private_clone>/.loom/worktrees/*/target`, and bound `shared_target`.
#[must_use]
pub fn finish_seat_step(
    scratch: Option<&StepScratch>,
    cache_root: &Path,
    shared_target: Option<&Path>,
    private_clone: Option<&Path>,
    probes: &StripProbes<'_>,
    var: Var<'_>,
    credential_ok: &dyn Fn(&Path) -> bool,
) -> SeatStepEndReport {
    // Unleased session-exec calls share the cache volume. Only a host-named
    // step may reclaim sibling scratch or worktree targets. A named step can
    // still bound the shared target if creating its own scratch failed.
    let step_dir = var(STEP_SCRATCH_ENV);
    let named_step = cache_root
        .to_str()
        .zip(step_dir.as_deref())
        .is_some_and(|(root, dir)| is_step_scratch_dir(root, dir));
    if !named_step || step_end_removal_disabled(var) {
        return SeatStepEndReport::default();
    }
    let mut reclaimed = Reclaimed::default();
    let mut log_lines = Vec::new();

    if let Some(scratch) = scratch {
        let (t_bytes, s_bytes) = scratch.remove_measured();
        if let Some(b) = t_bytes {
            add_opt(&mut reclaimed.run_target_bytes, b);
        }
        if let Some(b) = s_bytes {
            add_opt(&mut reclaimed.scratch_bytes, b);
        }
    }

    let (stale_t, stale_s) = sweep_stale_cache_step_dirs(cache_root);
    if let Some(b) = stale_t {
        add_opt(&mut reclaimed.run_target_bytes, b);
    }
    if let Some(b) = stale_s {
        add_opt(&mut reclaimed.scratch_bytes, b);
    }

    if let Some(clone) = private_clone {
        for (wt, outcome) in strip_clone_worktrees(clone, probes) {
            match outcome {
                StripOutcome::Stripped { bytes, folders } => {
                    add_opt(&mut reclaimed.run_target_bytes, bytes);
                    log_lines.push(format!(
                        "stripped {bytes} bytes ({folders} Cargo profile folder(s)) from {}/target",
                        wt.display()
                    ));
                }
                StripOutcome::Failed { freed_bytes, error } => {
                    if freed_bytes > 0 {
                        add_opt(&mut reclaimed.run_target_bytes, freed_bytes);
                    }
                    log_lines.push(format!(
                        "worktree target {}/target partially stripped ({freed_bytes} bytes): {error}",
                        wt.display()
                    ));
                }
                StripOutcome::Kept(_) | StripOutcome::Absent => {}
            }
        }
    }

    if let Some(target) = shared_target {
        let outcome = bound_at_step_end(target, var, credential_ok);
        if let Outcome::Removed { bytes, .. } = outcome {
            add_opt(&mut reclaimed.run_target_bytes, bytes);
        }
        if let Some(line) = outcome.log_line(target) {
            log_lines.push(line);
        }
    }

    let marker_line = format_step_reclaimed_line(reclaimed);
    SeatStepEndReport {
        reclaimed,
        log_lines,
        marker_line,
    }
}

/// Production entrypoint called by `session_exec::worker` at non-cancelled step exit.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn finish_seat_step_from_env(scratch: Option<&StepScratch>) {
    let var = |name: &str| std::env::var(name).ok();
    let shared_target =
        (var("CARGO_TARGET_DIR").as_deref() == Some(TARGET_DIR)).then(|| Path::new(TARGET_DIR));
    let clone = var("LOOM_PRIVATE_CLONE")
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let probes = StripProbes::seat_production();
    let report = finish_seat_step(
        scratch,
        Path::new(CACHE),
        shared_target,
        clone.as_deref(),
        &probes,
        &var,
        &readable_nonempty_file,
    );
    for line in &report.log_lines {
        eprintln!("{STEP_CLEANUP_LOG_PREFIX}{line}");
    }
    if let Some(marker) = &report.marker_line {
        eprintln!("{marker}");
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
    use std::process::Stdio;

    fn target_with(bytes: usize) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::write(target.join("debug/deps/lib.rlib"), vec![0; bytes]).unwrap();
        (tmp, target)
    }

    fn run(target: &Path, env: &[(&str, &str)]) -> Outcome {
        let env: HashMap<&str, &str> = env.iter().copied().collect();
        bound_at_step_end(
            target,
            &|name| env.get(name).map(ToString::to_string),
            &readable_nonempty_file,
        )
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
            compile_cache_shared(
                &|name| {
                    env.iter()
                        .find(|(k, _)| *k == name)
                        .map(|(_, v)| (*v).to_string())
                },
                &readable_nonempty_file,
            )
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
    fn session_rustc_wrapper_recognizes_mounted_credentials_and_cache_volume_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let cred = tmp.path().join("credentials");
        std::fs::write(&cred, "[sccache]\naws_access_key_id = test\n").unwrap();
        let empty_cred = tmp.path().join("empty");
        std::fs::write(&empty_cred, "").unwrap();
        let missing_cred = tmp.path().join("missing");

        assert!(readable_nonempty_file(&cred));
        assert!(!readable_nonempty_file(&empty_cred));
        assert!(!readable_nonempty_file(&missing_cred));
        assert!(!readable_nonempty_file(tmp.path()));

        let link = tmp.path().join("cred-link");
        std::os::unix::fs::symlink(&cred, &link).unwrap();
        assert!(readable_nonempty_file(&link));

        let check_with = |env: &[(&str, &str)], ok: &dyn Fn(&Path) -> bool| {
            compile_cache_shared(
                &|name| {
                    env.iter()
                        .find(|(k, _)| *k == name)
                        .map(|(_, v)| (*v).to_string())
                },
                ok,
            )
        };

        // Default /run/loom-sccache/credentials checked when SESSION_SCCACHE_CREDENTIALS unset.
        assert!(check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SCCACHE_BUCKET", "2am-sccache"),
            ],
            &|p| p == Path::new(DEFAULT_SCCACHE_CREDENTIALS),
        ));
        // Missing credential without /workspace/cache SCCACHE_DIR => plain rustc, not shared.
        assert!(!check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SCCACHE_BUCKET", "2am-sccache"),
            ],
            &|_| false,
        ));
        // Credential present, but no remote backend and no /workspace/cache SCCACHE_DIR => false.
        assert!(!check_with(
            &[("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper")],
            &|_| true,
        ));
        // Explicit SESSION_SCCACHE_CREDENTIALS against real file on disk.
        let cred_str = cred.to_str().unwrap();
        let empty_str = empty_cred.to_str().unwrap();
        assert!(check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SESSION_SCCACHE_CREDENTIALS", cred_str),
                ("SCCACHE_BUCKET", "2am-sccache"),
            ],
            &readable_nonempty_file,
        ));
        assert!(!check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SESSION_SCCACHE_CREDENTIALS", empty_str),
                ("SCCACHE_BUCKET", "2am-sccache"),
            ],
            &readable_nonempty_file,
        ));
        // Fallback local sccache on /workspace/cache counts even without S3 credentials.
        assert!(check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SCCACHE_DIR", "/workspace/cache/sccache"),
            ],
            &|_| false,
        ));
        assert!(!check_with(
            &[
                ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
                ("SCCACHE_DIR", "/tmp/sccache"),
            ],
            &|_| false,
        ));

        // End-to-end through bound_at_step_end:
        let (_t, target) = target_with(64);
        let env = [
            ("RUSTC_WRAPPER", "/usr/local/bin/session-rustc-wrapper"),
            ("SESSION_SCCACHE_CREDENTIALS", cred_str),
            ("SCCACHE_BUCKET", "2am-sccache"),
        ];
        assert!(matches!(
            bound_at_step_end(
                &target,
                &|k| env
                    .iter()
                    .find(|(ek, _)| *ek == k)
                    .map(|(_, v)| (*v).to_string()),
                &readable_nonempty_file,
            ),
            Outcome::Removed { cached: true, .. }
        ));
        assert!(!target.exists());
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

    #[test]
    fn step_scratch_provisions_ephemeral_cargo_target_and_reclaims_everything_at_step_end() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let cache_str = cache.to_str().unwrap();

        // Active step scratch + a leftover sibling from a cancelled prior step.
        let step_path = format!("{cache_str}/builder-42.1a2b3c4d");
        let stale_path = format!("{cache_str}/doctor-11.deadbeef");
        let mut scratch = StepScratch::named(cache_str, Some(&step_path)).unwrap();
        assert!(scratch.create());
        let provisioned = scratch.prepare_target(&|_| None).unwrap().to_path_buf();
        assert_eq!(provisioned, scratch.dir.join("target"));
        assert!(provisioned.is_dir());

        let mut cmd = Command::new("true");
        scratch.apply_env(&mut cmd);
        let envs: HashMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("TMPDIR"), Some(&Some(step_path.clone())));
        assert_eq!(envs.get("CARGO_TARGET_DIR"), Some(&Some(provisioned.display().to_string())));

        std::fs::create_dir_all(provisioned.join("debug/deps")).unwrap();
        std::fs::write(provisioned.join("debug/deps/crate.rlib"), vec![0u8; 4096]).unwrap();
        std::fs::write(scratch.dir.join("mktemp.abc"), vec![0u8; 128]).unwrap();

        // Leftover sibling scratch dir with target/ from an earlier cancelled run.
        let stale = StepScratch::named(cache_str, Some(&stale_path)).unwrap();
        assert!(stale.create());
        std::fs::create_dir_all(stale.dir.join("target/debug")).unwrap();
        std::fs::write(stale.dir.join("target/debug/old.rlib"), vec![0u8; 2048]).unwrap();
        // Long-lived cache sibling that must NEVER be touched.
        let uv_cache = cache.join("uv");
        std::fs::create_dir_all(&uv_cache).unwrap();

        // Also a private clone with a worktree where an agent built into <wt>/target.
        let clone = tmp.path().join("repo");
        let wt = clone.join(".loom/worktrees/issue-42");
        std::fs::create_dir_all(&wt).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@example.com"][..],
            &["config", "user.name", "T"][..],
        ] {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&wt)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(wt.join(".gitignore"), "/target/\n").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["add", ".gitignore"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["commit", "-q", "-m", "init"])
            .status()
            .unwrap()
            .success());
        std::fs::create_dir_all(wt.join("target/debug/deps")).unwrap();
        std::fs::write(wt.join("target/.rustc_info.json"), "{}").unwrap();
        std::fs::write(wt.join("target/debug/deps/wt.rlib"), vec![0u8; 1024]).unwrap();

        let probes = StripProbes {
            euid: crate::target_orphan_reclaim::current_euid(),
            in_use: &|_| Some(false),
        };
        let report = finish_seat_step(
            Some(&scratch),
            &cache,
            None,
            Some(&clone),
            &probes,
            &|key| (key == STEP_SCRATCH_ENV).then(|| step_path.clone()),
            &|_| false,
        );

        assert!(!scratch.dir.exists(), "active step scratch + target removed");
        assert!(!stale.dir.exists(), "stale cancelled step scratch + target removed");
        assert!(uv_cache.is_dir(), "long-lived uv cache untouched");
        assert!(!wt.join("target/debug/deps").exists(), "worktree generated deps stripped");
        assert!(report.reclaimed.run_target_bytes.unwrap() >= 4096 + 2048 + 1024, "{report:?}");
        assert!(report.reclaimed.scratch_bytes.unwrap() >= 128, "{report:?}");

        let marker = report.marker_line.as_deref().unwrap();
        assert_eq!(parse_step_reclaimed_line(marker), Some(report.reclaimed));
    }

    #[test]
    fn only_a_named_step_can_reclaim_other_builds_when_it_has_no_scratch() {
        let (cache, shared) = target_with(64);
        let sibling = cache.path().join("doctor-11.deadbeef");
        std::fs::create_dir(&sibling).unwrap();
        let valid = cache.path().join("builder-42.1a2b3c4d");
        let probes = StripProbes {
            euid: crate::target_orphan_reclaim::current_euid(),
            in_use: &|_| Some(false),
        };
        let finish = |step_dir: Option<&Path>| {
            let var = |name: &str| match name {
                STEP_SCRATCH_ENV => step_dir.map(|p| p.display().to_string()),
                "RUSTC_WRAPPER" => Some("sccache".into()),
                "SCCACHE_BUCKET" => Some("test".into()),
                _ => None,
            };
            finish_seat_step(None, cache.path(), Some(&shared), None, &probes, &var, &|_| false)
        };
        for unleased in [None, Some(shared.as_path())] {
            assert_eq!(finish(unleased), SeatStepEndReport::default());
            assert!(sibling.exists());
            assert!(shared.exists());
        }
        // A valid host-named step that could not create its own scratch
        // still gets the existing shared-target bound.
        assert_eq!(finish(Some(&valid)).reclaimed.run_target_bytes, Some(64));
        assert!(!shared.exists());
        assert!(!sibling.exists());
    }

    #[test]
    fn step_end_removal_opt_out_skips_ephemeral_target_and_preserves_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let step_path = format!("{}/builder-42.1a2b3c4d", cache.display());
        let mut scratch = StepScratch::named(cache.to_str().unwrap(), Some(&step_path)).unwrap();
        assert!(scratch.create());

        let opt_out = |name: &str| match name {
            STEP_SCRATCH_ENV => Some(step_path.clone()),
            REMOVAL_ENV => Some("0".to_string()),
            _ => None,
        };
        assert!(scratch.prepare_target(&opt_out).is_none());
        let mut cmd = Command::new("true");
        scratch.apply_env(&mut cmd);
        assert!(cmd.get_envs().all(|(k, _)| k != "CARGO_TARGET_DIR"));

        std::fs::write(scratch.dir.join("keep.txt"), "x").unwrap();
        let probes = StripProbes {
            euid: crate::target_orphan_reclaim::current_euid(),
            in_use: &|_| Some(false),
        };
        let report =
            finish_seat_step(Some(&scratch), &cache, None, None, &probes, &opt_out, &|_| false);
        assert_eq!(report, SeatStepEndReport::default());
        assert!(scratch.dir.join("keep.txt").exists());
    }
}
