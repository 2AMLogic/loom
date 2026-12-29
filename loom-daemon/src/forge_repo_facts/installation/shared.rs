//! The snapshot as the processes of this user on this host share it: the
//! files, and the lock that lets one caller read the forge at a time (#18042).
//!
//! `instsnap-<sha>.json` holds only what may be served as fresh, because a
//! binary from before #18042 (still running, or rolled back to) judges it by
//! `verified_at` alone. A refused or forgotten listing moves to
//! `instsnap-<sha>.held.json`, which such a binary never reads.

use std::fs::{File, TryLockError};
use std::path::PathBuf;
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

/// The exclusive right to read and publish `key`'s listing, until dropped.
/// `Ok(None)`: there is no store to share (or no lock to be had), so go
/// ahead. `Err`: another caller still held it at the tick deadline.
pub(super) fn lock(key: &str) -> Result<Option<File>, ()> {
    let Some(path) = snapshot_path(key).map(|p| p.with_extension("lock")) else {
        return Ok(None);
    };
    if !path.parent().is_some_and(|d| store::private_dir(d, true)) {
        return Ok(None);
    }
    let Ok(file) = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
    else {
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

/// What a later record of the same listing adds: a refusal, a `forget`, or a
/// later backoff.
fn mark(s: &Snapshot) -> (bool, bool, Option<i64>) {
    (s.refused, s.superseded, s.failed_until)
}

/// `b` when it was verified later than `a`, or is the same listing with more
/// recorded against it.
fn newer(a: Option<Snapshot>, b: Option<Snapshot>) -> Option<Snapshot> {
    match (a, b) {
        (Some(a), Some(b)) if (b.verified_at, mark(&b)) > (a.verified_at, mark(&a)) => Some(b),
        (a, b) => a.or(b),
    }
}

/// The newest snapshot for `key`, from memory and both files. One stamped
/// later than `now` is dropped — it reads as no snapshot, so the caller
/// refetches unconditionally rather than trusting it or its validators.
pub(super) fn load(key: &str, now: i64) -> Option<Snapshot> {
    let sane = |s: &Snapshot| !s.stamped_ahead_of(now);
    let mem = state::with(|s| {
        if s.snapshots.get(key).is_some_and(|m| !sane(m)) {
            s.snapshots.remove(key);
        }
        s.snapshots.get(key).cloned()
    });
    let read = |path: Option<PathBuf>| -> Option<Snapshot> {
        path.and_then(|p| store::read_private_json(&p)).filter(sane)
    };
    let disk = newer(read(snapshot_path(key)), read(held_path(key)));
    let newest = newer(mem, disk);
    if let Some(s) = &newest {
        state::with(|st| st.snapshots.insert(key.to_string(), s.clone()));
    }
    newest
}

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

/// Drop `key`'s snapshot from memory and both files.
pub(super) fn remove(key: &str) {
    state::with(|s| s.snapshots.remove(key));
    for path in [snapshot_path(key), held_path(key)].into_iter().flatten() {
        let _ = std::fs::remove_file(path);
    }
}
