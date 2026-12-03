//! Rotation of the per-host Loom-managed OpenCode session store (#16376).
//!
//! # Why
//!
//! Every `opencode run` a dispatch host launches writes into one shared
//! SQLite store, `~/.loom/opt/opencode-<ver>/xdg/data/opencode/opencode.db`,
//! and nothing ever shrinks it: OpenCode 1.18.31 keeps every `event` row (88%
//! of the file is full ~80 KB `message.updated` snapshots, 3.9 per message),
//! its `cleanup prune=7.days` log line is a `git gc` on the snapshot
//! repository rather than a database prune, and Loom only reads the file
//! ([`crate::opencode_usage`]). Measured 2026-12-01 on loom-crew-7: 12.8 GiB
//! after three days, +300 MB in 43 minutes with 5–7 steps running; 10–21 GB
//! across loom-crew-1/2/7/8. Memory is not at stake; disk is.
//!
//! # Why rotate, and why this way
//!
//! - **Not a prune.** Deleting rows couples Loom to upstream's schema, and the
//!   file does not shrink without a `VACUUM`, which needs exclusive access to
//!   a file with 5–7 writers.
//! - **Not a plain copy.** A `cp` of the live file plus its WAL is torn — the
//!   WAL resets every few seconds — and `integrity_check` on the result
//!   reports index misses.
//! - **`VACUUM INTO`, not the backup API.** Both read one consistent snapshot;
//!   under 5–7 writers the backup API advanced at 6.5 MB/s while `VACUUM
//!   INTO` ran at 55 MB/s in a single read transaction. In WAL mode a reader
//!   never blocks a writer, so the snapshot itself never stalls a launch.
//! - **Replace, not just snapshot.** A copy is not a rotation: the live file
//!   only shrinks when it is replaced. The archive is the snapshot; the live
//!   file is then removed so OpenCode recreates a fresh one on its next launch
//!   (its natural first-run state). Nothing here writes to OpenCode's schema.
//!   The archive is a plain rollback-journal database, so it is read without
//!   any `-wal`/`-shm` beside it.
//!
//! # The quiet moment, and why the swap waits for one
//!
//! The snapshot can run any time, but the swap cannot: a process holding the
//! old live file open keeps writing to its inode after the path is removed,
//! and a stale `-wal` left beside a fresh database corrupts it. So the swap
//! happens only when **no process on the host holds the live file, its `-wal`
//! or its `-shm` open** — checked twice: once before any I/O (a busy host pays
//! nothing but a `/proc` walk) and again immediately before the swap. Between
//! the two checks the live pair is fingerprinted (mtime and length of
//! `opencode.db` and `opencode.db-wal`) before and after the snapshot: a
//! process that opened, wrote and closed inside that window changes the
//! fingerprint, and the attempt is deferred because its sessions would not be
//! in the archive. A deferred attempt costs one log line and retries on the
//! next tick.
//!
//! This is the issue's option (a) — a quiet window found by probing, not a
//! gate on new launches (option (b)). The probe is host-wide, covers every
//! launcher (several daemons, an operator's shell) and stalls nothing, where a
//! launch gate would couple the reaper to dispatch. On a saturated host no
//! quiet moment may exist for a while; the rotation then waits for the fleet's
//! next gap, and the archive's own timestamp is the cadence clock.
//!
//! # Fail closed, every step
//!
//! 1. The snapshot is written to `opencode.db.archive.partial` — never to the
//!    archive's final name — because `VACUUM INTO` refuses an existing output,
//!    which makes that one fixed name a cross-process mutex: a second rotation
//!    in flight fails cleanly and retries later. A partial at least
//!    [`STALE_PARTIAL_SECS`] old is debris from a rotation that died
//!    mid-snapshot and is swept before the next attempt.
//! 2. The snapshot passes `integrity_check` on a read-only connection before
//!    anything is trusted; any failure removes the partial and leaves the
//!    live file untouched.
//! 3. Free space below the live file's size refuses to snapshot (one WARN).
//! 4. A probe that cannot answer means no swap (which processes an
//!    unprivileged `/proc` walk can and cannot see is documented on
//!    [`probe_holders`]). The live file is removed only after the archive is
//!    final under its own name, and the removal order is live file, then
//!    `-wal`, then `-shm` — never the WAL first, since a fresh database finding
//!    a stale WAL beside it would replay it. A `-wal`/`-shm` left beside no
//!    live file at all (the process died between those steps) is removed by
//!    the next pass once nothing holds it.
//! 5. Should the process die between finalising the archive and removing the
//!    live file, the pair overlaps; [`crate::opencode_usage`] folds every
//!    session id once across stores, so nothing is double-counted, and the
//!    next rotation replaces the pair.
//!
//! The only writes this module ever makes to the live store are the empty
//! `-wal`/`-shm` SQLite itself may create for a read-only open and the final
//! removals. It issues no statement against the store's tables, so it never
//! reads — let alone logs — the `credential`/`account` rows beside `session`.
//!
//! # Retention
//!
//! Exactly one archive is kept beside the live file (N = 1 interval): the
//! store plus its archive is at most two intervals of growth. After a
//! successful swap every older archive is deleted.
//!
//! # Cadence, callers and config
//!
//! A store is due when its newest archive is older than `intervalSecs`
//! (default 24 h; a store with no archive is due at once) and at least
//! [`MIN_LIVE_BYTES`] big. The scheduled `worktreeReaper` tick
//! ([`crate::worktree_reaper::reap_repo`]) calls [`run_for`], gated by one
//! host-wide evaluation cooldown so a multi-repo host evaluates once per
//! tick. Only Loom-managed stores are rotated: [`crate::opencode_usage`]'s
//! `LOOM_OPENCODE_DB` pin when set, else every `~/.loom/opt/opencode-<ver>`
//! store. The operator's own XDG store and the per-launch guarded stores
//! (reclaimed by [`crate::native_state_reclaim`]) are not touched. Precedence
//! is **env > config > default**, like every sibling pass:
//! `LOOM_OPENCODE_DB_ROTATION` / `autonomous.worktreeReaper.opencodeDbRotation.enabled`
//! (default **off**: opt-in until the live verification of #16415), `LOOM_OPENCODE_DB_ROTATION_INTERVAL_SECS` / `…intervalSecs`,
//! `LOOM_OPENCODE_DB_ROTATION_DRY_RUN` / `…dryRun` (default off; a dry run
//! runs the cheap gates only and writes nothing).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};

use crate::fs_util::human_size;
use crate::host_wide_cooldown::HostWideCooldown;
use crate::opencode_usage::{
    archives_beside, loom_managed_store_dirs, ARCHIVE_SUFFIX, LIVE_DB_FILE, OPENCODE_DB_ENV,
};

/// Master on/off env override. Default-off (opt-in, #16415): `1`/`true`/`yes`/`on`
/// enables even when config disables it; `0`/`false`/`no`/`off` disables even
/// when config enables it.
pub const ENABLE_ENV: &str = "LOOM_OPENCODE_DB_ROTATION";

/// Env override for the rotation interval (seconds).
pub const INTERVAL_ENV: &str = "LOOM_OPENCODE_DB_ROTATION_INTERVAL_SECS";

/// Env override selecting preview mode: `0`/`false`/`no`/`off` is a live run,
/// any other value a dry run (the `scratchReclaim` convention).
pub const DRY_RUN_ENV: &str = "LOOM_OPENCODE_DB_ROTATION_DRY_RUN";

/// Default interval between rotations of one store: a day, the issue's "daily
/// at a quiet moment".
pub const DEFAULT_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Floor for the interval, whatever the config says: one evaluation cooldown,
/// so a misconfiguration cannot make the pass re-snapshot a store continuously.
pub const MIN_INTERVAL_SECS: u64 = 900;

/// Smallest live store worth rotating — 256 MiB, about 25 sessions at the
/// issue's ~11 MiB per session. Below it the footprint is irrelevant and a
/// rotation would only churn a small file.
pub const MIN_LIVE_BYTES: u64 = 256 * 1024 * 1024;

/// At most one evaluation per host per this many seconds, whatever the
/// reaper's own interval or the number of registered repos: the gates run once
/// per tick, and a deferred store retries on the next one.
pub const EVALUATION_COOLDOWN_SECS: u64 = 900;

/// A `.archive.partial` at least this old is debris from a rotation that died
/// mid-snapshot (a 21 GB snapshot takes minutes; no live one is this old).
pub const STALE_PARTIAL_SECS: u64 = 3600;

/// Bounded wait for a lock held by a live OpenCode process, the same budget
/// [`crate::opencode_usage`] allows its own read-only open.
const SQLITE_TIMEOUT: Duration = Duration::from_secs(5);

// ============================================================================
// Config (.loom/config.json → autonomous.worktreeReaper.opencodeDbRotation)
// ============================================================================

/// `.loom/config.json → autonomous.worktreeReaper.opencodeDbRotation`. Every
/// field is `Option` so an absent key falls through to env / default
/// resolution — precedence **env > config > default**.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RotationConfig {
    /// `…opencodeDbRotation.enabled` (default **false**, opt-in).
    pub enabled: Option<bool>,
    /// `…opencodeDbRotation.intervalSecs` — rotate a store whose newest
    /// archive is at least this old.
    pub interval_secs: Option<u64>,
    /// `…opencodeDbRotation.dryRun` (default **false**).
    pub dry_run: Option<bool>,
}

/// Read the config block, soft-failing every field to `None`.
#[must_use]
pub fn read_config(repo_root: &Path) -> RotationConfig {
    let effective = crate::config_resolver::resolve_effective_config(repo_root);
    let Some(block) = crate::config_resolver::get_path(
        &effective,
        "autonomous.worktreeReaper.opencodeDbRotation",
    ) else {
        return RotationConfig::default();
    };
    RotationConfig {
        enabled: block.get("enabled").and_then(serde_json::Value::as_bool),
        interval_secs: block
            .get("intervalSecs")
            .and_then(serde_json::Value::as_u64),
        dry_run: block.get("dryRun").and_then(serde_json::Value::as_bool),
    }
}

/// Resolve whether the pass runs — **env > config > default(false)**.
#[must_use]
pub fn resolve_enabled(config: &RotationConfig) -> bool {
    if let Ok(v) = std::env::var(ENABLE_ENV) {
        return crate::env_flag::parse_truthy(&v);
    }
    config.enabled.unwrap_or(false)
}

/// Resolve the interval (seconds) — **env > config > default**, never below
/// [`MIN_INTERVAL_SECS`].
#[must_use]
pub fn resolve_interval_secs(config: &RotationConfig) -> u64 {
    crate::env_flag::env_positive(INTERVAL_ENV)
        .or(config.interval_secs)
        .unwrap_or(DEFAULT_INTERVAL_SECS)
        .max(MIN_INTERVAL_SECS)
}

/// Resolve preview mode — **env > config > default(false)**.
#[must_use]
pub fn resolve_dry_run(config: &RotationConfig) -> bool {
    match std::env::var(DRY_RUN_ENV) {
        Ok(v) => !crate::env_flag::parse_falsy(&v),
        Err(std::env::VarError::NotPresent) => config.dry_run.unwrap_or(false),
        Err(std::env::VarError::NotUnicode(_)) => true,
    }
}

// ============================================================================
// Outcomes
// ============================================================================

/// What one attempt on one store did. Every variant but
/// [`RotationOutcome::Rotated`] and [`RotationOutcome::Cleaned`] leaves the
/// directory exactly as it found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationOutcome {
    /// The newest archive is younger than the interval.
    NotDue {
        /// Age of the newest archive, in seconds.
        since_secs: i64,
    },
    /// Below the pass's minimum live size; not worth a rotation.
    TooSmall {
        /// The live file's size in bytes.
        live_bytes: u64,
    },
    /// No live file to rotate and no orphaned `-wal`/`-shm` beside one.
    Absent,
    /// Another process holds the live file, its `-wal` or its `-shm` open, so
    /// there is no quiet moment. Nothing was written.
    Deferred {
        /// The holder, as `pid <n> (<comm>) holds <path>`.
        holder: String,
    },
    /// A snapshot is already in progress, or a stale partial is not yet old
    /// enough to be swept.
    Busy {
        /// The partial file in the way.
        partial: PathBuf,
    },
    /// The holder probe could not answer (or free space could not be
    /// measured); failing closed.
    Unknown {
        /// Why.
        why: String,
    },
    /// Less free space than the snapshot needs; nothing written.
    NoRoom {
        /// Free bytes measured, when they were.
        free_bytes: Option<u64>,
        /// The live file plus its WAL, in bytes.
        need_bytes: u64,
    },
    /// The snapshot was written but failed `integrity_check`; the partial was
    /// removed and the live file left untouched.
    Corrupt {
        /// The check's verdict.
        detail: String,
    },
    /// The live file changed while its snapshot was taken, so the archive
    /// would have missed sessions; the partial was removed.
    Changed,
    /// The attempt could not complete; `detail` names the step. Before the
    /// archive is final the live file is untouched; after it, the live file
    /// may remain and overlap the archive, which the reader tolerates (each
    /// session id is counted once).
    Failed {
        /// The step and its error.
        detail: String,
    },
    /// Preview mode: the gates passed and a live run would have rotated now.
    WouldRotate {
        /// The archive a live run would have written.
        archive: PathBuf,
        /// The live file's size in bytes.
        live_bytes: u64,
    },
    /// No live file existed; orphaned `-wal`/`-shm` were removed.
    Cleaned {
        /// What was removed.
        removed: Vec<PathBuf>,
    },
    /// Done: the archive is final, the live trio is gone, older archives
    /// pruned.
    Rotated {
        /// The archive written.
        archive: PathBuf,
        /// The live file's size before the swap.
        live_bytes: u64,
        /// The archive's size after the swap.
        archive_bytes: u64,
        /// Older archives deleted by retention.
        pruned: Vec<PathBuf>,
    },
}

impl RotationOutcome {
    /// One `key=value` summary for the log line.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::NotDue { since_secs } => format!("not_due newest_archive_age_secs={since_secs}"),
            Self::TooSmall { live_bytes } => {
                format!("too_small live_bytes={live_bytes} ({})", human_size(*live_bytes))
            }
            Self::Absent => "absent".to_string(),
            Self::Deferred { holder } => format!("deferred holder={holder:?}"),
            Self::Busy { partial } => format!("busy partial={}", partial.display()),
            Self::Unknown { why } => format!("unknown why={why:?}"),
            Self::NoRoom {
                free_bytes,
                need_bytes,
            } => format!(
                "no_room free={} need={need_bytes} ({})",
                free_bytes.map_or("unmeasurable".to_string(), human_size),
                human_size(*need_bytes)
            ),
            Self::Corrupt { detail } => format!("corrupt detail={detail:?}"),
            Self::Changed => "changed_during_snapshot".to_string(),
            Self::Failed { detail } => format!("failed detail={detail:?}"),
            Self::WouldRotate {
                archive,
                live_bytes,
            } => {
                format!(
                    "would_rotate archive={} live_bytes={live_bytes} ({})",
                    archive.display(),
                    human_size(*live_bytes)
                )
            }
            Self::Cleaned { removed } => format!("cleaned_orphans removed={}", removed.len()),
            Self::Rotated {
                archive_bytes,
                pruned,
                ..
            } => format!(
                "rotated archive_bytes={archive_bytes} ({}) pruned={}",
                human_size(*archive_bytes),
                pruned.len()
            ),
        }
    }
}

/// One store's attempt, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreReport {
    /// The live file the attempt was about.
    pub live: PathBuf,
    /// What happened.
    pub outcome: RotationOutcome,
    /// Evaluation time.
    pub at: DateTime<Utc>,
}

impl StoreReport {
    /// The one line this attempt logs.
    #[must_use]
    pub fn log_line(&self) -> String {
        format!(
            "opencode_db_rotation: store={} {} at={}",
            self.live.display(),
            self.outcome.summary(),
            self.at.to_rfc3339()
        )
    }
}

/// Log a report: `warn` when the pass could not answer or the snapshot was
/// bad or the disk is short (an operator should see why a store is not being
/// bounded), `info` when something rotated, was deferred, or changed under
/// the snapshot, `debug` for the quiet gates.
pub fn log_report(report: &StoreReport) {
    match &report.outcome {
        RotationOutcome::Unknown { .. }
        | RotationOutcome::Corrupt { .. }
        | RotationOutcome::NoRoom { .. }
        | RotationOutcome::Failed { .. } => log::warn!("{}", report.log_line()),
        RotationOutcome::Rotated { .. }
        | RotationOutcome::Cleaned { .. }
        | RotationOutcome::Deferred { .. }
        | RotationOutcome::Changed
        | RotationOutcome::WouldRotate { .. } => log::info!("{}", report.log_line()),
        RotationOutcome::NotDue { .. }
        | RotationOutcome::TooSmall { .. }
        | RotationOutcome::Absent
        | RotationOutcome::Busy { .. } => log::debug!("{}", report.log_line()),
    }
}

// ============================================================================
// Holder probe
// ============================================================================

/// Whether any process on the host holds one of the probed files open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holders {
    /// No process has any of them open.
    Clear,
    /// One does; the string names it.
    Held(String),
    /// The probe could not answer. The store is never swapped (fail closed).
    Unknown(String),
}

/// Production probe over the live file and its `-wal`/`-shm`.
///
/// Linux walks `/proc/<pid>/fd/*` for every process and compares each link
/// target against `paths`. Every process of this daemon's own uid is probed —
/// including the daemon itself, since a concurrent `opencode_usage` read in
/// another task holds the store just as much — and a probe that cannot read
/// `/proc` at all answers [`Holders::Unknown`].
///
/// Two classes are invisible to an unprivileged `/proc` walk and are skipped
/// rather than guessed at, because failing closed on them would mean no host
/// ever rotates: a process of **another uid**, whose descriptors are
/// unreadable and which cannot traverse the `0700` `~/.loom` Loom provisions;
/// and a **non-dumpable** process of our own uid (`(sd-pam)`, `gpg-agent`,
/// present on every host with an ssh login), whose `fd` directory the kernel
/// denies even to its owner. Neither is a plausible holder of the store; a
/// write by one during the snapshot is still caught by the baseline check.
/// The residual — a root process, a self-hardened OpenCode, or a
/// world-accessible `LOOM_OPENCODE_DB` pin — is accepted and documented here.
/// Elsewhere there is no `/proc`, so the answer is always
/// [`Holders::Unknown`] and nothing is ever rotated.
#[must_use]
pub fn probe_holders(paths: &[PathBuf]) -> Holders {
    probe_platform(paths)
}

#[cfg(target_os = "linux")]
fn probe_platform(paths: &[PathBuf]) -> Holders {
    use std::os::unix::fs::MetadataExt as _;
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(e) => return Holders::Unknown(format!("cannot read /proc: {e}")),
    };
    let Ok(self_uid) = std::fs::metadata("/proc/self").map(|m| m.uid()) else {
        return Holders::Unknown("cannot read /proc/self".to_string());
    };
    for entry in entries.flatten() {
        // Only `<pid>` directories: `/proc` also lists `net`, `self`, `sys`.
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        let Ok(meta) = std::fs::metadata(&dir) else {
            continue; // exited between read_dir and here
        };
        if meta.uid() != self_uid {
            continue;
        }
        let fds = match std::fs::read_dir(dir.join("fd")) {
            Ok(fds) => fds,
            // Exited, or a non-dumpable process of our own uid: invisible, skipped.
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.kind() == std::io::ErrorKind::NotFound =>
            {
                continue;
            }
            Err(e) => {
                return Holders::Unknown(format!("cannot read /proc/{pid}/fd: {e}"));
            }
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue; // closed since read_dir
            };
            if paths.contains(&target) {
                let comm = std::fs::read_to_string(dir.join("comm"))
                    .map_or_else(|_| "?".to_string(), |c| c.trim().to_string());
                return Holders::Held(format!("pid {pid} ({comm}) holds {}", target.display()));
            }
        }
    }
    Holders::Clear
}

#[cfg(not(target_os = "linux"))]
fn probe_platform(_paths: &[PathBuf]) -> Holders {
    Holders::Unknown("no /proc holder probe on this platform".to_string())
}

// ============================================================================
// Paths
// ============================================================================

/// The archive a rotation at `now` finalises: `opencode.db.<UTC>.archive`
/// beside the live file.
#[must_use]
pub fn archive_path(dir: &Path, now: DateTime<Utc>) -> PathBuf {
    dir.join(format!("{LIVE_DB_FILE}.{}{ARCHIVE_SUFFIX}", now.format("%Y%m%dT%H%M%SZ")))
}

/// The in-progress snapshot's fixed name, the cross-process mutex described in
/// the module doc.
#[must_use]
pub fn partial_path(dir: &Path) -> PathBuf {
    dir.join(format!("{LIVE_DB_FILE}{ARCHIVE_SUFFIX}.partial"))
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Age of the newest archive in `dir`, in seconds; `None` when there is none.
#[must_use]
pub fn since_last_rotation(dir: &Path, now: DateTime<Utc>) -> Option<i64> {
    let newest = archives_beside(dir)
        .into_iter()
        .filter_map(|archive| std::fs::metadata(&archive).ok()?.modified().ok())
        .max()?;
    let now: SystemTime = now.into();
    Some(match now.duration_since(newest) {
        Ok(age) => i64::try_from(age.as_secs()).unwrap_or(i64::MAX),
        // A future mtime (clock step) is due at once rather than never.
        Err(_) => i64::MAX,
    })
}

/// The live stores this pass walks: the `LOOM_OPENCODE_DB` pin when set,
/// else the `opencode.db` of every Loom-managed
/// `~/.loom/opt/opencode-<ver>` store directory — present or not, since one
/// that a rotation just emptied still has its orphans to clean. `home` is
/// injectable for tests; production passes `None`.
#[must_use]
pub fn store_lives(home: Option<&Path>) -> Vec<PathBuf> {
    if let Some(pinned) = std::env::var_os(OPENCODE_DB_ENV).map(PathBuf::from) {
        return vec![pinned];
    }
    let home = home.map(Path::to_path_buf).or_else(dirs::home_dir);
    home.as_deref()
        .map(loom_managed_store_dirs)
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join(LIVE_DB_FILE))
        .collect()
}

// ============================================================================
// One store: the mechanics
// ============================================================================

/// The live file, its `-wal`/`-shm` companions and the canonical paths the
/// holder probe compares `/proc/<pid>/fd` targets against.
struct LiveStore {
    live: PathBuf,
    wal: PathBuf,
    shm: PathBuf,
    watched: Vec<PathBuf>,
    meta: std::fs::Metadata,
}

impl LiveStore {
    /// Resolve the trio around `live`; `Err` when it is not a regular file.
    fn resolve(live: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(live)?;
        if !meta.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let wal = sibling(live, "-wal");
        let shm = sibling(live, "-shm");
        // `/proc/<pid>/fd` reports real paths, so compare canonical ones; a
        // `-wal`/`-shm` that does not exist yet cannot be held.
        let watched = [live, wal.as_path(), shm.as_path()]
            .into_iter()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .collect();
        Ok(Self {
            live: live.to_path_buf(),
            wal,
            shm,
            watched,
            meta,
        })
    }

    fn dir(&self) -> &Path {
        self.live.parent().unwrap_or(Path::new("."))
    }
}

/// Rotate `live` now: the quiet probe, headroom, snapshot, integrity check,
/// change check, second probe and swap, in that order — every failure leaving
/// the live file untouched. `probe` is [`probe_holders`] in production and a
/// closure in tests; `now` names the archive.
pub fn rotate_store(
    live: &Path,
    now: DateTime<Utc>,
    dry_run: bool,
    probe: &dyn Fn(&[PathBuf]) -> Holders,
) -> StoreReport {
    rotate_seamed(
        live,
        now,
        dry_run,
        &Seams {
            probe,
            integrity: &integrity_check,
            free_bytes: &crate::host_status::volume_free_bytes,
        },
    )
}

/// The environment [`rotate`] consults beyond the filesystem itself.
/// Production wires the real `/proc` probe, the real `integrity_check` and
/// the real `statvfs`; tests substitute closures.
struct Seams<'a> {
    probe: &'a dyn Fn(&[PathBuf]) -> Holders,
    integrity: &'a dyn Fn(&Path) -> Result<(), String>,
    free_bytes: &'a dyn Fn(&Path) -> Option<u64>,
}

/// [`rotate_store`] with every seam injectable, so a test can make the
/// snapshot fail verification, write to the live store while it is verified,
/// or starve the disk — without damaging a real database.
fn rotate_seamed(live: &Path, now: DateTime<Utc>, dry_run: bool, seams: &Seams<'_>) -> StoreReport {
    let outcome = rotate(live, now, dry_run, seams);
    StoreReport {
        live: live.to_path_buf(),
        outcome,
        at: now,
    }
}

fn rotate(live: &Path, now: DateTime<Utc>, dry_run: bool, seams: &Seams<'_>) -> RotationOutcome {
    let Seams {
        probe,
        integrity,
        free_bytes,
    } = seams;
    let store = match LiveStore::resolve(live) {
        Ok(store) => store,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let wal = sibling(live, "-wal");
            let shm = sibling(live, "-shm");
            return clean_orphans(&[&wal, &shm], probe);
        }
        Err(_) => return RotationOutcome::Absent,
    };
    match probe(&store.watched) {
        Holders::Clear => {}
        Holders::Held(holder) => return RotationOutcome::Deferred { holder },
        Holders::Unknown(why) => return RotationOutcome::Unknown { why },
    }
    let live_bytes = store.meta.len();
    let wal_bytes = std::fs::metadata(&store.wal).map_or(0, |m| m.len());
    let need_bytes = live_bytes.saturating_add(wal_bytes);
    match free_bytes(store.dir()) {
        Some(free) if free >= need_bytes => {}
        Some(free_bytes) => {
            return RotationOutcome::NoRoom {
                free_bytes: Some(free_bytes),
                need_bytes,
            }
        }
        None => {
            return RotationOutcome::Unknown {
                why: format!("cannot measure free space on {}", store.dir().display()),
            }
        }
    }
    let archive = archive_path(store.dir(), now);
    if dry_run {
        return RotationOutcome::WouldRotate {
            archive,
            live_bytes,
        };
    }
    let partial = partial_path(store.dir());
    if partial.exists() {
        return RotationOutcome::Busy { partial };
    }
    snapshot_and_swap(&store, &partial, &archive, probe, integrity, now)
}

fn snapshot_and_swap(
    store: &LiveStore,
    partial: &Path,
    archive: &Path,
    probe: &dyn Fn(&[PathBuf]) -> Holders,
    integrity: &dyn Fn(&Path) -> Result<(), String>,
    now: DateTime<Utc>,
) -> RotationOutcome {
    let LiveStore { live, wal, .. } = store;
    // Opened read-only: the connection can never write to the store. It stays
    // open across the snapshot on purpose — while it is open, no other
    // process's clean close can checkpoint-and-delete the `-wal`, so the
    // change checks below see every intervening write where it lands.
    let conn = match open_read_only(live) {
        Ok(conn) => conn,
        Err(e) => {
            return RotationOutcome::Failed {
                detail: format!("cannot open the live store read-only: {e}"),
            }
        }
    };
    // A connection's first read takes the shared lock, and for a WAL-mode
    // store that is when SQLite creates an empty `-wal`/`-shm` — our own side
    // effect, not a write. Take it before the baseline so the baseline is
    // stable against it.
    let before = match baseline(&conn, live, wal) {
        Ok(before) => before,
        Err(e) => {
            drop(conn);
            return RotationOutcome::Failed {
                detail: format!("cannot read the live store: {e}"),
            };
        }
    };
    let name = partial.to_string_lossy();
    let name: &str = &name;
    let snapshot = conn.execute("VACUUM INTO ?1", [name]);
    let verified = integrity(partial);
    let after = Baseline {
        data_version: data_version(&conn),
        files: fingerprint(live, wal),
    };
    drop(conn);
    if let Err(e) = snapshot {
        // A concurrent rotation won the fixed-name mutex; its partial stays.
        if e.to_string().contains("already exists") {
            return RotationOutcome::Busy {
                partial: partial.to_path_buf(),
            };
        }
        let _ = remove_if_exists(partial);
        return RotationOutcome::Failed {
            detail: format!("VACUUM INTO failed: {e}"),
        };
    }
    if let Err(detail) = verified {
        let _ = remove_if_exists(partial);
        return RotationOutcome::Corrupt { detail };
    }
    if before != after {
        let _ = remove_if_exists(partial);
        return RotationOutcome::Changed;
    }
    match probe(&store.watched) {
        Holders::Clear => {}
        Holders::Held(holder) => {
            let _ = remove_if_exists(partial);
            return RotationOutcome::Deferred { holder };
        }
        Holders::Unknown(why) => {
            let _ = remove_if_exists(partial);
            return RotationOutcome::Unknown { why };
        }
    }
    swap(store, partial, archive, now)
}

fn swap(store: &LiveStore, partial: &Path, archive: &Path, now: DateTime<Utc>) -> RotationOutcome {
    let LiveStore { live, wal, shm, .. } = store;
    let live_bytes = store.meta.len();
    if let Err(e) = std::fs::rename(partial, archive) {
        let _ = remove_if_exists(partial);
        return RotationOutcome::Failed {
            detail: format!("cannot finalise {}: {e}", archive.display()),
        };
    }
    // The archive carries the live file's own mode, and its mtime is the
    // cadence clock: "the last rotation happened at `now`".
    let _ = std::fs::set_permissions(archive, store.meta.permissions());
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(archive) {
        let at: SystemTime = now.into();
        let _ = file.set_modified(at);
    }
    let archive_bytes = std::fs::metadata(archive).map_or(0, |m| m.len());
    // Live file first: a fresh database must never find a stale WAL beside
    // it. Then the WAL, then the shm.
    let mut failure = None;
    for path in [live.as_path(), wal.as_path(), shm.as_path()] {
        if let Err(e) = remove_if_exists(path) {
            failure = Some(format!("cannot remove {}: {e}", path.display()));
        }
    }
    let pruned = archives_beside(store.dir())
        .into_iter()
        .filter(|other| other != archive)
        .filter_map(|other| remove_if_exists(&other).ok().map(|()| other))
        .collect();
    match failure {
        Some(detail) => RotationOutcome::Failed { detail },
        None => RotationOutcome::Rotated {
            archive: archive.to_path_buf(),
            live_bytes,
            archive_bytes,
            pruned,
        },
    }
}

/// With no live file, a `-wal`/`-shm` beside one belongs to a swap that died
/// between removing the live file and removing them — and a fresh database
/// finding a stale WAL replays it. Removed once nothing holds them.
fn clean_orphans(orphans: &[&Path], probe: &dyn Fn(&[PathBuf]) -> Holders) -> RotationOutcome {
    let present: Vec<PathBuf> = orphans
        .iter()
        .filter(|p| p.exists())
        .map(PathBuf::from)
        .collect();
    if present.is_empty() {
        return RotationOutcome::Absent;
    }
    match probe(&present) {
        Holders::Clear => {}
        Holders::Held(holder) => return RotationOutcome::Deferred { holder },
        Holders::Unknown(why) => return RotationOutcome::Unknown { why },
    }
    RotationOutcome::Cleaned {
        removed: present
            .into_iter()
            .filter_map(|p| remove_if_exists(&p).ok().map(|()| p))
            .collect(),
    }
}

/// Remove a `.archive.partial` at least [`STALE_PARTIAL_SECS`] old: debris
/// from a rotation that died mid-snapshot. Returns what it removed.
fn sweep_stale_partial(dir: &Path, now: DateTime<Utc>) -> Option<PathBuf> {
    let partial = partial_path(dir);
    let modified = std::fs::metadata(&partial).ok()?.modified().ok()?;
    let age = SystemTime::from(now)
        .duration_since(modified)
        .ok()?
        .as_secs();
    if age < STALE_PARTIAL_SECS {
        return None;
    }
    remove_if_exists(&partial).ok().map(|()| partial)
}

/// `remove_file` that treats an already-absent file as success.
fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// ============================================================================
// SQLite: read-only open, snapshot, integrity
// ============================================================================

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let uri = crate::tokens_pool::monitor_db::read_only_uri(path);
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(SQLITE_TIMEOUT)?;
    Ok(conn)
}

/// `PRAGMA integrity_check` on a read-only connection: `Ok` only when the
/// first row is exactly `ok`.
fn integrity_check(path: &Path) -> Result<(), String> {
    let conn =
        open_read_only(path).map_err(|e| format!("cannot open the snapshot read-only: {e}"))?;
    let mut stmt = conn
        .prepare("PRAGMA integrity_check")
        .map_err(|e| format!("cannot prepare integrity_check: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("integrity_check failed: {e}"))?;
    match rows.next() {
        Ok(Some(row)) => {
            let verdict: String = row
                .get(0)
                .map_err(|e| format!("cannot read the verdict: {e}"))?;
            (verdict == "ok").then_some(()).ok_or(verdict)
        }
        Ok(None) => Err("integrity_check returned no rows".to_string()),
        Err(e) => Err(format!("integrity_check failed: {e}")),
    }
}

// ============================================================================
// Baseline: did anyone else write while the snapshot was taken?
// ============================================================================

/// The store's state at one instant, taken before and after the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Baseline {
    /// `PRAGMA data_version` on our own open connection: SQLite bumps it
    /// whenever another connection commits while this one stays open.
    data_version: Option<i64>,
    /// `(mtime, length)` of the live file and its `-wal`: catches a write and
    /// a checkpoint alike, whatever SQLite's counters make of them.
    files: Fingerprint,
}

/// The baseline after the connection's first read (see [`snapshot_and_swap`]).
fn baseline(conn: &Connection, live: &Path, wal: &Path) -> rusqlite::Result<Baseline> {
    conn.query_row("PRAGMA page_count", [], |_| Ok(()))?;
    Ok(Baseline {
        data_version: data_version(conn),
        files: fingerprint(live, wal),
    })
}

fn data_version(conn: &Connection) -> Option<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
        .ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    live: Option<(SystemTime, u64)>,
    wal: Option<(SystemTime, u64)>,
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn fingerprint(live: &Path, wal: &Path) -> Fingerprint {
    Fingerprint {
        live: stamp(live),
        wal: stamp(wal),
    }
}

// ============================================================================
// Pass
// ============================================================================

/// Everything [`run_pass`] needs besides its probe.
#[derive(Debug, Clone, Copy)]
pub struct PassInputs {
    /// Resolved `enabled`.
    pub enabled: bool,
    /// Rotate a store whose newest archive is at least this old.
    pub interval_secs: u64,
    /// Skip a live store smaller than this.
    pub min_live_bytes: u64,
    /// Run the cheap gates only; write nothing.
    pub dry_run: bool,
    /// Evaluation time.
    pub now: DateTime<Utc>,
}

/// One pass over every store with injected seams: sweep a stale partial, then
/// the gates (absent, size, due), then [`rotate_store`]. Each store logs one
/// line. A disabled pass logs nothing and returns empty.
#[must_use]
pub fn run_pass(
    home: Option<&Path>,
    inputs: &PassInputs,
    probe: &dyn Fn(&[PathBuf]) -> Holders,
) -> Vec<StoreReport> {
    if !inputs.enabled {
        return Vec::new();
    }
    let mut reports = Vec::new();
    for live in store_lives(home) {
        let dir = live.parent().unwrap_or(Path::new(".")).to_path_buf();
        if let Some(swept) = sweep_stale_partial(&dir, inputs.now) {
            log::info!(
                "opencode_db_rotation: swept stale snapshot {} at={}",
                swept.display(),
                inputs.now.to_rfc3339()
            );
        }
        let report = pass_store(&live, &dir, inputs, probe);
        log_report(&report);
        reports.push(report);
    }
    reports
}

fn pass_store(
    live: &Path,
    dir: &Path,
    inputs: &PassInputs,
    probe: &dyn Fn(&[PathBuf]) -> Holders,
) -> StoreReport {
    let report = |outcome| StoreReport {
        live: live.to_path_buf(),
        outcome,
        at: inputs.now,
    };
    let Ok(meta) = std::fs::metadata(live) else {
        let wal = sibling(live, "-wal");
        let shm = sibling(live, "-shm");
        return report(clean_orphans(&[&wal, &shm], probe));
    };
    if !meta.is_file() {
        return report(RotationOutcome::Absent);
    }
    let live_bytes = meta.len();
    if live_bytes < inputs.min_live_bytes {
        return report(RotationOutcome::TooSmall { live_bytes });
    }
    if let Some(since_secs) = since_last_rotation(dir, inputs.now) {
        if u64::try_from(since_secs).unwrap_or(0) < inputs.interval_secs {
            return report(RotationOutcome::NotDue { since_secs });
        }
    }
    rotate_store(live, inputs.now, inputs.dry_run, probe)
}

// ============================================================================
// Production entry
// ============================================================================

static COOLDOWN: HostWideCooldown = HostWideCooldown::new();

/// Drop cooldown state. Test-only seam.
#[doc(hidden)]
pub fn reset_state_for_test() {
    COOLDOWN.reset();
}

/// Production pass for the scheduled reaper: honors the host-wide evaluation
/// cooldown, resolves config, probes `/proc`.
pub fn run_for(repo_root: &Path) {
    let config = read_config(repo_root);
    let now = Utc::now();
    if !resolve_enabled(&config) || !COOLDOWN.claim_if_elapsed(now, EVALUATION_COOLDOWN_SECS) {
        return;
    }
    let inputs = PassInputs {
        enabled: true,
        interval_secs: resolve_interval_secs(&config),
        min_live_bytes: MIN_LIVE_BYTES,
        dry_run: resolve_dry_run(&config),
        now,
    };
    let _ = run_pass(None, &inputs, &probe_holders);
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "opencode_db_rotation/tests.rs"]
mod tests;
