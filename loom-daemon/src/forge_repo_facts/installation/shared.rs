//! The snapshot as the processes of this user on this host share it: the
//! files, the lock that lets one caller read the forge at a time, and the
//! separate lock for publishing or invalidating a snapshot (#18042).
//!
//! `instsnap-<sha>.json` holds only what may be served as fresh, because a
//! binary from before #18042 (still running, or rolled back to) judges it by
//! `verified_at` alone. A refused or forgotten listing moves to
//! `instsnap-<sha>.held.json`, which such a binary never reads.

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::forge_etag_store as store;
use crate::gh_invocation::read_deadline;

use super::{state, Snapshot};

/// The longest a caller with no tick deadline waits for another's read.
const LOCK_WAIT_MAX: Duration = Duration::from_secs(120);
const LOCK_POLL: Duration = Duration::from_millis(20);

pub(super) fn snapshot_path(key: &str) -> Option<PathBuf> {
    let dir = store::daemon_store_dir()?;
    Some(dir.join(format!("instsnap-{}.json", crate::short_hash::short_sha16(key))))
}

fn held_path(key: &str) -> Option<PathBuf> {
    Some(snapshot_path(key)?.with_extension("held.json"))
}

/// Whether the shared listing is refused or forgotten: one `stat`, so a
/// process still holding it in memory can tell.
pub(super) fn invalidated(key: &str) -> bool {
    held_path(key).is_some_and(|p| p.exists())
}

fn open_lock(key: &str, extension: &str) -> Option<File> {
    let path = snapshot_path(key)?.with_extension(extension);
    if !path.parent().is_some_and(|d| store::private_dir(d, true)) {
        return None;
    }
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()
}

/// Reserve the forge read for one caller across processes. A caller that
/// cannot wait for the current read returns without starting a second one.
pub(super) fn lock(key: &str) -> Result<Option<File>, ()> {
    let Some(file) = open_lock(key, "lock") else {
        return Ok(None);
    };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::Error(_)) => return Ok(None),
            Err(TryLockError::WouldBlock) => {
                if read_deadline::passed() || started.elapsed() >= LOCK_WAIT_MAX {
                    return Err(());
                }
                std::thread::sleep(LOCK_POLL);
            }
        }
    }
}

/// Owns the snapshot-store lock for the duration of a local transaction.
pub(super) struct PublicationLock {
    _file: Option<File>,
    _local: Option<MutexGuard<'static, ()>>,
}

/// Serialize snapshot changes independently of the forge read so a re-mint
/// can finish while another process is waiting on HTTP.
pub(super) fn publication_lock(key: &str) -> PublicationLock {
    if let Some(file) = open_lock(key, "publish.lock").filter(|file| file.lock().is_ok()) {
        return PublicationLock {
            _file: Some(file),
            _local: None,
        };
    }
    // With no shared lock, still order the in-process check and update.
    static LOCAL: Mutex<()> = Mutex::new(());
    PublicationLock {
        _file: None,
        _local: Some(
            LOCAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
    }
}

/// What a later record of the same listing adds: a refusal, a `forget`, or a
/// later backoff.
fn mark(s: &Snapshot) -> (bool, bool, Option<i64>) {
    (s.refused, s.superseded, s.failed_until)
}

/// `b` when it was verified later than `a`, or is the same listing with more
/// recorded against it.
fn newer(a: Option<Snapshot>, b: Option<Snapshot>) -> Option<Snapshot> {
    match (a, b) {
        (Some(a), Some(b))
            if (b.generation, b.verified_at, mark(&b))
                >= (a.generation, a.verified_at, mark(&a)) =>
        {
            Some(b)
        }
        (a, b) => a.or(b),
    }
}

/// The newest snapshot for `key`, from memory and both files. A future
/// timestamp invalidates the listing and validators but leaves the generation
/// intact to fence an in-flight read. Call with the publication lock held.
pub(super) fn load(key: &str, now: i64) -> Option<Snapshot> {
    let sane = |snap: Snapshot| {
        if snap.stamped_ahead_of(now) {
            Snapshot {
                generation: snap.generation,
                ..Snapshot::unverified()
            }
        } else {
            snap
        }
    };
    let mem = state::with(|s| s.snapshots.get(key).cloned()).map(sane);
    let read = |path: Option<PathBuf>| -> Option<Snapshot> {
        path.and_then(|p| store::read_private_json(&p)).map(sane)
    };
    let disk = newer(read(snapshot_path(key)), read(held_path(key)));
    let newest = newer(mem, disk);
    if let Some(s) = &newest {
        state::with(|st| st.snapshots.insert(key.to_string(), s.clone()));
    }
    newest
}

/// Publish the outcome with the publication lock held.
pub(super) fn save(key: &str, snap: &Snapshot) {
    state::with(|s| s.snapshots.insert(key.to_string(), snap.clone()));
    let (Some(main), Some(held)) = (snapshot_path(key), held_path(key)) else {
        return;
    };
    let (keep, drop) = if snap.refused || snap.superseded {
        (held, main)
    } else {
        (main, held)
    };
    store::write_private_json(&keep, snap);
    let _ = std::fs::remove_file(drop);
}
