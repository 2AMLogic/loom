//! Tests for the OpenCode store rotation (#16376). Every store is a real
//! SQLite database in WAL mode with a `session` table, so the snapshot, the
//! integrity check and the reader all meet genuine SQLite behaviour rather
//! than a stand-in. The holder probe is injected as a closure; the production
//! `/proc` probe is exercised against this test process's own descriptors.

use super::*;
use crate::opencode_usage::is_archive_name;
use chrono::TimeZone as _;
use rusqlite::params;
use serial_test::serial;

/// A modern base instant (2023-11-14T22:13:20Z) so archive names and mtimes
/// never touch the epoch, which some filesystems refuse to store.
const T0: i64 = 1_700_000_000;

fn at(offset_secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(T0 + offset_secs, 0)
        .single()
        .unwrap_or_else(|| panic!("offset {offset_secs}"))
}

/// Probe that always reports a quiet host.
fn idle(_: &[PathBuf]) -> Holders {
    Holders::Clear
}

/// Probe that always reports a holder, as `/proc` would for a running
/// `opencode run`.
fn held(_: &[PathBuf]) -> Holders {
    Holders::Held("pid 4242 (opencode) holds opencode.db".to_string())
}

/// A Loom-managed store directory under a fake home, whose WAL-mode
/// `opencode.db` carries one `session` row per id.
fn store(ids: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp
        .path()
        .join(".loom/opt/opencode-1.18.31/xdg/data/opencode");
    std::fs::create_dir_all(&dir).unwrap();
    let live = dir.join(LIVE_DB_FILE);
    write_sessions(&live, ids);
    (tmp, live)
}

/// Insert one `session` row per id through a connection that closes cleanly,
/// the way a finished `opencode run` closes its own (creating the database
/// and its table on first use).
fn write_sessions(live: &Path, ids: &[&str]) {
    let conn = Connection::open(live).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS session (
             id TEXT PRIMARY KEY, directory TEXT, tokens_input INTEGER
         );",
    )
    .unwrap();
    for id in ids {
        conn.execute("INSERT INTO session VALUES (?1, '/repo', 10)", params![id])
            .unwrap();
    }
}

/// Every `session.id` in `db`, read-only, sorted.
fn session_ids(db: &Path) -> Vec<String> {
    let conn = open_read_only(db).unwrap();
    let mut stmt = conn.prepare("SELECT id FROM session ORDER BY id").unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

/// Sorted file names beside `live`.
fn entries(live: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(live.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn inputs(
    interval_secs: u64,
    min_live_bytes: u64,
    dry_run: bool,
    now: DateTime<Utc>,
) -> PassInputs {
    PassInputs {
        enabled: true,
        interval_secs,
        min_live_bytes,
        dry_run,
        now,
    }
}

fn set_mtime(path: &Path, at: DateTime<Utc>) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(at.into()).unwrap();
}

fn archives_in(dir: &Path) -> Vec<PathBuf> {
    crate::opencode_usage::archives_beside(dir)
}

fn real_free(path: &Path) -> Option<u64> {
    crate::host_status::volume_free_bytes(path)
}

fn ok_integrity(path: &Path) -> Result<(), String> {
    integrity_check(path)
}

/// The real seams, with the probe substituted.
fn probed(probe: &dyn Fn(&[PathBuf]) -> Holders) -> Seams<'_> {
    Seams {
        probe,
        integrity: &ok_integrity,
        free_bytes: &real_free,
    }
}

// --- The happy path --------------------------------------------------------

#[test]
fn a_quiet_store_is_snapshotted_into_an_integrity_checked_archive_and_replaced() {
    let (_tmp, live) = store(&["ses_a", "ses_b", "ses_c"]);
    let dir = live.parent().unwrap();
    let before = std::fs::metadata(&live).unwrap().len();
    let report = rotate_store(&live, at(0), false, &idle);

    let RotationOutcome::Rotated {
        archive,
        live_bytes,
        archive_bytes,
        pruned,
    } = &report.outcome
    else {
        panic!("expected Rotated, got {:?}", report.outcome);
    };
    assert_eq!(*archive, archive_path(dir, at(0)));
    assert_eq!(*live_bytes, before);
    assert!(pruned.is_empty(), "nothing to prune on a first rotation");
    assert_eq!(
        entries(&live),
        vec![archive.file_name().unwrap().to_string_lossy().into_owned()],
        "the live trio is gone; only the archive remains"
    );
    assert!(*archive_bytes > 0);
    integrity_check(archive).expect("the archive is a clean, self-contained database");
    assert_eq!(session_ids(archive), ["ses_a", "ses_b", "ses_c"]);
    // The cadence clock: the archive's mtime is the rotation's `now`.
    assert_eq!(std::fs::metadata(archive).unwrap().modified().unwrap(), SystemTime::from(at(0)));
}

#[cfg(unix)]
#[test]
fn the_archive_carries_the_live_files_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_tmp, live) = store(&["ses_a"]);
    std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600)).unwrap();
    let report = rotate_store(&live, at(0), false, &idle);
    let RotationOutcome::Rotated { archive, .. } = report.outcome else {
        panic!("expected Rotated");
    };
    let mode = std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

/// A snapshot taken while the live store still has un-checkpointed WAL frames
/// — a writer that was SIGKILLed leaves exactly this, no clean close — reads
/// through the WAL and loses no committed row.
#[test]
fn a_pending_wal_from_a_crashed_writer_is_captured_whole() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    // Hold the write in the WAL (no checkpoint) by keeping the writer open,
    // and take the db + WAL without the writer's -shm: the crashed-writer shape.
    let writer = Connection::open(&live).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    writer
        .execute("INSERT INTO session VALUES ('ses_in_wal', '/repo', 10)", [])
        .unwrap();
    let crashed = dir.join("crashed.db");
    std::fs::copy(&live, &crashed).unwrap();
    std::fs::copy(sibling(&live, "-wal"), sibling(&crashed, "-wal")).unwrap();
    drop(writer);
    assert!(!sibling(&crashed, "-shm").exists());

    let report = rotate_store(&crashed, at(0), false, &idle);
    let RotationOutcome::Rotated { archive, .. } = report.outcome else {
        panic!("expected Rotated, got {:?}", report.outcome);
    };
    assert_eq!(session_ids(&archive), ["ses_a", "ses_in_wal"]);
}

// --- Deferred: another handle holds the store ------------------------------

/// The production `/proc` probe against this very process: an open descriptor
/// on the live file is a holder (the daemon's own reads count too), and it is
/// clear the moment the descriptor is closed.
#[cfg(target_os = "linux")]
#[test]
fn the_proc_probe_sees_this_process_own_handle_and_clears_once_released() {
    let (_tmp, live) = store(&["ses_a"]);
    let watched = vec![live.canonicalize().unwrap()];
    let handle = std::fs::File::open(&live).unwrap();
    let Holders::Held(who) = probe_holders(&watched) else {
        panic!("an open descriptor must be reported as a holder");
    };
    assert!(
        who.starts_with(&format!("pid {} (", std::process::id())),
        "the holder is this process: {who}"
    );
    assert!(who.ends_with("opencode.db"), "{who}");
    drop(handle);
    assert_eq!(probe_holders(&watched), Holders::Clear);
}

#[cfg(target_os = "linux")]
#[test]
fn the_rotation_is_deferred_while_a_real_handle_holds_the_store_and_proceeds_once_released() {
    let (_tmp, live) = store(&["ses_a", "ses_b"]);
    let dir = live.parent().unwrap();
    let before = std::fs::read(&live).unwrap();
    let handle = std::fs::File::open(&live).unwrap();

    let report = rotate_store(&live, at(0), false, &probe_holders);
    assert!(
        matches!(report.outcome, RotationOutcome::Deferred { .. }),
        "a held store must not be touched: {:?}",
        report.outcome
    );
    assert_deferred_untouched(&report, &live, dir, &before);

    drop(handle);
    let report = rotate_store(&live, at(60), false, &probe_holders);
    assert!(
        matches!(report.outcome, RotationOutcome::Rotated { .. }),
        "{:?}",
        report.outcome
    );
    assert_eq!(session_ids(&archive_path(dir, at(60))), ["ses_a", "ses_b"]);
}

#[test]
fn the_rotation_is_deferred_while_a_handle_holds_the_store_with_one_log_line() {
    let (_tmp, live) = store(&["ses_a", "ses_b"]);
    let dir = live.parent().unwrap();
    let before = std::fs::read(&live).unwrap();

    let report = rotate_store(&live, at(0), false, &held);
    assert_eq!(
        report.outcome,
        RotationOutcome::Deferred {
            holder: "pid 4242 (opencode) holds opencode.db".to_string()
        }
    );
    assert_deferred_untouched(&report, &live, dir, &before);

    let report = rotate_store(&live, at(60), false, &idle);
    assert!(
        matches!(report.outcome, RotationOutcome::Rotated { .. }),
        "{:?}",
        report.outcome
    );
}

fn assert_deferred_untouched(report: &StoreReport, live: &Path, dir: &Path, before: &[u8]) {
    let logs = crate::test_log_capture::capture_logs(|| log_report(report));
    assert_eq!(logs.len(), 1, "exactly one log line for a deferral: {logs:?}");
    assert_eq!(logs[0].0, log::Level::Info);
    assert!(logs[0].1.contains("deferred"), "{:?}", logs[0].1);
    assert_eq!(std::fs::read(live).unwrap(), before, "the live file is untouched");
    assert!(archives_in(dir).is_empty(), "no archive was written");
    assert!(!partial_path(dir).exists(), "no snapshot was started");
}

#[test]
fn a_holder_that_appears_under_the_snapshot_defers_before_the_swap() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let before = std::fs::read(&live).unwrap();
    let calls = std::cell::Cell::new(0);
    let probe = |paths: &[PathBuf]| {
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            Holders::Clear
        } else {
            held(paths)
        }
    };

    let report = rotate_store(&live, at(0), false, &probe);
    assert_eq!(calls.get(), 2, "probed before the snapshot and again before the swap");
    assert!(
        matches!(report.outcome, RotationOutcome::Deferred { .. }),
        "{:?}",
        report.outcome
    );
    assert_eq!(std::fs::read(&live).unwrap(), before);
    assert!(archives_in(dir).is_empty());
    assert!(
        !partial_path(dir).exists(),
        "the finished snapshot is discarded, not left behind"
    );
}

#[test]
fn a_probe_that_cannot_answer_never_swaps() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let unknown =
        |_: &[PathBuf]| Holders::Unknown("cannot read /proc/7/fd: permission denied".into());
    let report = rotate_store(&live, at(0), false, &unknown);
    assert_eq!(
        report.outcome,
        RotationOutcome::Unknown {
            why: "cannot read /proc/7/fd: permission denied".to_string()
        }
    );
    assert!(live.exists());
    assert!(archives_in(dir).is_empty());
    let logs = crate::test_log_capture::capture_logs(|| log_report(&report));
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].0, log::Level::Warn, "an operator must see why nothing rotates");
}

// --- Fail closed: corrupt snapshot, change under the snapshot, no room -----

#[test]
fn a_snapshot_that_fails_integrity_check_leaves_the_live_file_in_place() {
    let (_tmp, live) = store(&["ses_a", "ses_b"]);
    let dir = live.parent().unwrap();
    let before = std::fs::read(&live).unwrap();
    let reject = |_: &Path| Err("Page 2: btreeInitPage() returns error code 11".to_string());

    let report = rotate_seamed(
        &live,
        at(0),
        false,
        &Seams {
            integrity: &reject,
            ..probed(&idle)
        },
    );
    assert_eq!(
        report.outcome,
        RotationOutcome::Corrupt {
            detail: "Page 2: btreeInitPage() returns error code 11".to_string()
        }
    );
    assert_eq!(std::fs::read(&live).unwrap(), before, "the live file is untouched");
    assert!(live.exists());
    assert!(
        archives_in(dir).is_empty(),
        "a failed snapshot is never finalised as the archive"
    );
    assert!(!partial_path(dir).exists(), "and the partial is removed");
    let logs = crate::test_log_capture::capture_logs(|| log_report(&report));
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].0, log::Level::Warn);
}

/// The real check rejects a genuinely damaged database: a zeroed table page
/// is not `ok`.
#[test]
fn integrity_check_rejects_a_damaged_database() {
    let (_tmp, live) = store(&["ses_a"]);
    let bytes = std::fs::read(&live).unwrap();
    assert!(bytes.len() >= 8192, "fixture precondition: at least two pages");
    let mut damaged = bytes.clone();
    damaged[4096..8192].fill(0);
    std::fs::write(&live, &damaged).unwrap();
    assert!(integrity_check(&live).is_err(), "a zeroed page must not pass");
}

#[test]
fn a_write_to_the_live_store_during_the_snapshot_defers_the_rotation() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    // The integrity step runs between the two fingerprints: a launch that
    // writes there is the "opened, wrote, closed under the snapshot" case.
    let verify_and_write = |partial: &Path| {
        let verified = integrity_check(partial);
        write_sessions(&live, &["ses_late"]);
        verified
    };

    let report = rotate_seamed(
        &live,
        at(0),
        false,
        &Seams {
            integrity: &verify_and_write,
            ..probed(&idle)
        },
    );
    assert_eq!(report.outcome, RotationOutcome::Changed);
    assert!(
        live.exists(),
        "the live file must survive: the late session is not in the snapshot"
    );
    assert_eq!(session_ids(&live), ["ses_a", "ses_late"]);
    assert!(archives_in(dir).is_empty());
    assert!(!partial_path(dir).exists());
}

#[test]
fn insufficient_free_space_refuses_to_snapshot() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let need = std::fs::metadata(&live).unwrap().len();
    let report = rotate_seamed(
        &live,
        at(0),
        false,
        &Seams {
            free_bytes: &|_: &Path| Some(0),
            ..probed(&idle)
        },
    );
    assert_eq!(
        report.outcome,
        RotationOutcome::NoRoom {
            free_bytes: Some(0),
            need_bytes: need
        }
    );
    assert!(live.exists());
    assert!(archives_in(dir).is_empty());
    assert!(!partial_path(dir).exists(), "no snapshot was even started");
    let logs = crate::test_log_capture::capture_logs(|| log_report(&report));
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].0, log::Level::Warn, "one WARN, not a failure");
}

#[test]
fn an_unmeasurable_volume_refuses_too() {
    let (_tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let report = rotate_seamed(
        &live,
        at(0),
        false,
        &Seams {
            free_bytes: &|_: &Path| None,
            ..probed(&idle)
        },
    );
    assert!(
        matches!(report.outcome, RotationOutcome::Unknown { .. }),
        "{:?}",
        report.outcome
    );
    assert!(live.exists());
    assert!(archives_in(dir).is_empty());
}

// --- Mutex and debris ------------------------------------------------------

#[test]
fn an_in_progress_snapshot_blocks_the_attempt_and_a_stale_one_is_swept() {
    let (tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let partial = partial_path(dir);
    std::fs::write(&partial, b"half a snapshot").unwrap();
    set_mtime(&partial, at(-60));

    let report = rotate_store(&live, at(0), false, &idle);
    assert_eq!(
        report.outcome,
        RotationOutcome::Busy {
            partial: partial.clone()
        }
    );
    assert!(partial.exists(), "a fresh partial belongs to a rotation in flight");
    assert!(live.exists());

    // The pass leaves it alone while it is young, and sweeps it once stale.
    let reports = run_pass(Some(tmp.path()), &inputs(3600, 0, false, at(0)), &idle);
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].outcome,
        RotationOutcome::Busy {
            partial: partial.clone()
        }
    );
    assert!(partial.exists());

    set_mtime(&partial, at(-7200));
    let logs = crate::test_log_capture::capture_logs(|| {
        let _ = run_pass(Some(tmp.path()), &inputs(3600, 0, false, at(0)), &idle);
    });
    assert!(!partial.exists(), "a stale partial is debris and is swept");
    assert!(
        logs.iter()
            .any(|(_, line)| line.contains("swept stale snapshot")),
        "{logs:?}"
    );
    assert!(archive_path(dir, at(0)).exists(), "and the attempt then proceeds");
}

#[test]
fn orphaned_wal_and_shm_beside_no_live_file_are_removed_once_nothing_holds_them() {
    let (tmp, live) = store(&["ses_a"]);
    let wal = sibling(&live, "-wal");
    let shm = sibling(&live, "-shm");
    std::fs::remove_file(&live).unwrap();
    std::fs::write(&wal, b"stale").unwrap();
    std::fs::write(&shm, b"stale").unwrap();

    let report = rotate_store(&live, at(0), false, &held);
    assert!(
        matches!(report.outcome, RotationOutcome::Deferred { .. }),
        "{:?}",
        report.outcome
    );
    assert!(wal.exists() && shm.exists(), "a held orphan is not touched");

    let report = rotate_store(&live, at(0), false, &idle);
    assert_eq!(
        report.outcome,
        RotationOutcome::Cleaned {
            removed: vec![wal.clone(), shm.clone()]
        }
    );
    assert!(!wal.exists() && !shm.exists());

    let report = rotate_store(&live, at(0), false, &idle);
    assert_eq!(report.outcome, RotationOutcome::Absent);
    drop(tmp);
}

// --- Retention -------------------------------------------------------------

#[test]
fn after_two_rotations_only_the_live_file_and_one_archive_exist() {
    let (_tmp, live) = store(&["ses_a1", "ses_a2"]);

    let first = rotate_store(&live, at(0), false, &idle);
    let RotationOutcome::Rotated {
        archive: archive0, ..
    } = first.outcome
    else {
        panic!("expected Rotated");
    };

    // OpenCode's next launch recreates a fresh store; a day of work lands in it.
    write_sessions(&live, &["ses_b1"]);

    let second = rotate_store(&live, at(86_400), false, &idle);
    let RotationOutcome::Rotated {
        archive: archive1,
        pruned,
        ..
    } = second.outcome
    else {
        panic!("expected Rotated");
    };
    assert_eq!(pruned, vec![archive0.clone()], "the previous archive is pruned");
    assert!(!archive0.exists());
    assert_eq!(session_ids(&archive1), ["ses_b1"]);
    let only = archive1.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(entries(&live), vec![only.clone()]);

    write_sessions(&live, &["ses_c1"]);
    let mut expected = vec![only, LIVE_DB_FILE.to_string()];
    expected.sort();
    assert_eq!(entries(&live), expected, "exactly the live file and one archive");
}

// --- Gates -----------------------------------------------------------------

#[test]
#[serial(opencode_db_env)]
fn a_store_rotates_at_once_then_waits_out_the_interval() {
    let _lock = crate::tokens_pool::opencode_db_env::lock();
    std::env::remove_var(OPENCODE_DB_ENV);
    let (tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();

    let reports = run_pass(Some(tmp.path()), &inputs(3600, 0, false, at(0)), &idle);
    assert_eq!(reports.len(), 1);
    assert!(
        matches!(reports[0].outcome, RotationOutcome::Rotated { .. }),
        "no archive yet: due at once"
    );
    assert!(!live.exists());

    write_sessions(&live, &["ses_b"]);
    let reports = run_pass(Some(tmp.path()), &inputs(3600, 0, false, at(60)), &idle);
    assert_eq!(reports[0].outcome, RotationOutcome::NotDue { since_secs: 60 });
    assert!(live.exists(), "not due: the store is left alone");

    let reports = run_pass(Some(tmp.path()), &inputs(3600, 0, false, at(3600)), &idle);
    assert!(
        matches!(reports[0].outcome, RotationOutcome::Rotated { .. }),
        "{:?}",
        reports[0].outcome
    );
    assert_eq!(session_ids(&archive_path(dir, at(3600))), ["ses_b"]);
}

#[test]
#[serial(opencode_db_env)]
fn a_store_below_the_floor_is_left_alone_by_the_pass() {
    let _lock = crate::tokens_pool::opencode_db_env::lock();
    std::env::remove_var(OPENCODE_DB_ENV);
    let (tmp, live) = store(&["ses_a"]);
    let reports = run_pass(Some(tmp.path()), &inputs(3600, MIN_LIVE_BYTES, false, at(0)), &idle);
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].outcome,
        RotationOutcome::TooSmall {
            live_bytes: std::fs::metadata(&live).unwrap().len()
        }
    );
    assert!(live.exists());
    let logs = crate::test_log_capture::capture_logs(|| log_report(&reports[0]));
    assert_eq!(logs[0].0, log::Level::Debug, "a quiet gate, not an operator signal");
}

#[test]
#[serial(opencode_db_env)]
fn a_dry_run_passes_the_gates_and_writes_nothing() {
    let _lock = crate::tokens_pool::opencode_db_env::lock();
    std::env::remove_var(OPENCODE_DB_ENV);
    let (tmp, live) = store(&["ses_a"]);
    let dir = live.parent().unwrap();
    let reports = run_pass(Some(tmp.path()), &inputs(3600, 0, true, at(0)), &idle);
    assert_eq!(
        reports[0].outcome,
        RotationOutcome::WouldRotate {
            archive: archive_path(dir, at(0)),
            live_bytes: std::fs::metadata(&live).unwrap().len()
        }
    );
    assert_eq!(
        entries(&live),
        vec![LIVE_DB_FILE.to_string()],
        "nothing written, not even a -wal/-shm"
    );
}

#[test]
#[serial(opencode_db_env)]
fn a_disabled_pass_does_nothing() {
    let _lock = crate::tokens_pool::opencode_db_env::lock();
    std::env::remove_var(OPENCODE_DB_ENV);
    let (tmp, live) = store(&["ses_a"]);
    let reports = run_pass(
        Some(tmp.path()),
        &PassInputs {
            enabled: false,
            ..inputs(3600, 0, false, at(0))
        },
        &idle,
    );
    assert!(reports.is_empty());
    assert_eq!(entries(&live), vec![LIVE_DB_FILE.to_string()]);
}

// --- Names: the reader's contract -----------------------------------------

#[test]
fn the_archive_name_is_a_store_to_the_reader_and_the_partial_is_not() {
    let dir = Path::new("/store");
    let archive = archive_path(dir, at(0));
    assert_eq!(
        archive.file_name().unwrap().to_string_lossy(),
        "opencode.db.20231114T221320Z.archive"
    );
    assert!(is_archive_name(archive.file_name().unwrap().to_str().unwrap()));
    let partial = partial_path(dir);
    assert_eq!(partial.file_name().unwrap().to_string_lossy(), "opencode.db.archive.partial");
    assert!(!is_archive_name(partial.file_name().unwrap().to_str().unwrap()));
    assert!(!is_archive_name("opencode.db.archive"));
    assert!(!is_archive_name("opencode.db"));
}

// --- Config: env > config > default ---------------------------------------

#[test]
#[serial]
fn enabled_defaults_off_config_opts_in_and_the_env_wins() {
    let _env = crate::env_test_support::EnvGuard::clear(&[ENABLE_ENV]);
    assert!(!resolve_enabled(&RotationConfig::default()));
    assert!(resolve_enabled(&RotationConfig {
        enabled: Some(true),
        ..RotationConfig::default()
    }));
    assert!(!resolve_enabled(&RotationConfig {
        enabled: Some(false),
        ..RotationConfig::default()
    }));
    for value in ["0", "false", "no", "off"] {
        std::env::set_var(ENABLE_ENV, value);
        assert!(
            !resolve_enabled(&RotationConfig {
                enabled: Some(true),
                ..RotationConfig::default()
            }),
            "{value}"
        );
    }
    std::env::set_var(ENABLE_ENV, "1");
    assert!(resolve_enabled(&RotationConfig {
        enabled: Some(false),
        ..RotationConfig::default()
    }));
}

#[test]
#[serial]
fn the_interval_is_env_over_config_over_a_day_never_below_the_floor() {
    let _env = crate::env_test_support::EnvGuard::clear(&[INTERVAL_ENV]);
    assert_eq!(resolve_interval_secs(&RotationConfig::default()), DEFAULT_INTERVAL_SECS);
    assert_eq!(
        resolve_interval_secs(&RotationConfig {
            interval_secs: Some(2 * DEFAULT_INTERVAL_SECS),
            ..RotationConfig::default()
        }),
        2 * DEFAULT_INTERVAL_SECS
    );
    std::env::set_var(INTERVAL_ENV, "7200");
    assert_eq!(
        resolve_interval_secs(&RotationConfig {
            interval_secs: Some(2 * DEFAULT_INTERVAL_SECS),
            ..RotationConfig::default()
        }),
        7200
    );
    std::env::remove_var(INTERVAL_ENV);
    assert_eq!(
        resolve_interval_secs(&RotationConfig {
            interval_secs: Some(1),
            ..RotationConfig::default()
        }),
        MIN_INTERVAL_SECS
    );
}

#[test]
#[serial]
fn dry_run_defaults_off_and_the_env_wins() {
    let _env = crate::env_test_support::EnvGuard::clear(&[DRY_RUN_ENV]);
    assert!(!resolve_dry_run(&RotationConfig::default()));
    assert!(resolve_dry_run(&RotationConfig {
        dry_run: Some(true),
        ..RotationConfig::default()
    }));
    for value in ["0", "false", "no", "off"] {
        std::env::set_var(DRY_RUN_ENV, value);
        assert!(
            !resolve_dry_run(&RotationConfig {
                dry_run: Some(true),
                ..RotationConfig::default()
            }),
            "{value}"
        );
    }
    std::env::set_var(DRY_RUN_ENV, "1");
    assert!(resolve_dry_run(&RotationConfig::default()));
}
