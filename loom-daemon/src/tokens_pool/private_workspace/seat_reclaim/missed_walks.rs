//! A walk can miss the account lease while another process owns it. Keep its
//! first missed walk separately from the lease owner's last-turn timestamp.
//! Only the short record mutations share this lock; no Docker/Git call
//! or wait for the account lease is made while holding it.

use super::{DateTime, Path, Result, Utc};
use crate::fs_util::FileLock;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use uuid::Uuid;

const RECORD: &str = "seat-missed-walks.json";
const LOCK: &str = "seat-missed-walks.lock";
const OVERDUE: chrono::Duration = chrono::Duration::hours(24);
/// Overdue turns that may end without a completed pass while the seat's jobs
/// are deferred. An image that cannot acknowledge completion, or a removal
/// that always fails, would otherwise refuse the seat's jobs for good.
pub(in super::super) const DEFERRAL_LIMIT: u32 = 10;

#[derive(Serialize, Deserialize)]
struct Misses {
    first: DateTime<Utc>,
    stage: Stage,
    pass: Uuid,
    /// When this seat last got an overdue turn.
    #[serde(default)]
    attempted: Option<DateTime<Utc>>,
    /// Overdue turns taken so far; completion removes the record.
    #[serde(default)]
    attempts: u32,
}

/// The pass a seat owes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct Obligation {
    pub pass: Uuid,
    /// Whether the seat's jobs wait for it: `false` once [`DEFERRAL_LIMIT`]
    /// turns have ended without completing it. The pass stays due.
    pub blocking: bool,
}

impl Misses {
    fn obligation(&self) -> Obligation {
        Obligation {
            pass: self.pass,
            blocking: self.attempts < DEFERRAL_LIMIT,
        }
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
enum Stage {
    First,
    Repeated,
    Required,
}

fn read(dir: &Path) -> Result<Option<Misses>> {
    match std::fs::read(dir.join(RECORD)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(in super::super) fn note(dir: &Path, now: DateTime<Utc>) -> Result<()> {
    let _lock = FileLock::lock_exclusive(&dir.join(LOCK))?;
    let misses = match read(dir)? {
        Some(old) if old.stage != Stage::First => return Ok(()),
        Some(old) => Misses {
            stage: Stage::Repeated,
            ..old
        },
        None => Misses {
            first: now,
            stage: Stage::First,
            pass: Uuid::new_v4(),
            attempted: None,
            attempts: 0,
        },
    };
    super::super::save(&dir.join(RECORD), &misses)
}

/// Called under the account lease. Once repeated, skip writers leave the
/// record alone. Latch the obligation so a backwards clock during retries
/// cannot admit the job; only the lease owner can clear it.
pub(in super::super) fn overdue(dir: &Path, now: DateTime<Utc>) -> Result<Option<Obligation>> {
    // A walk that lost the account lease may be writing in `note`.
    let _lock = FileLock::lock_exclusive(&dir.join(LOCK))?;
    let Some(mut misses) = read(dir)? else {
        return Ok(None);
    };
    match misses.stage {
        Stage::Required => Ok(Some(misses.obligation())),
        Stage::Repeated if now - misses.first >= OVERDUE => {
            misses.stage = Stage::Required;
            super::super::save(&dir.join(RECORD), &misses)?;
            Ok(Some(misses.obligation()))
        }
        _ => Ok(None),
    }
}

/// Without the lease and without latching: whether the seat owes a pass, and
/// when it last got a turn at it. Selection offers the longest-waiting first.
/// A seat past [`DEFERRAL_LIMIT`] no longer competes: it takes ordinary turns.
pub(in super::super) fn waiting(dir: &Path, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
    let misses = read(dir).ok()??;
    let owes = misses.stage == Stage::Required
        || (misses.stage == Stage::Repeated && now - misses.first >= OVERDUE);
    (owes && misses.obligation().blocking).then_some(misses.attempted)
}

/// Called under the account lease, after [`overdue`] named the obligation.
/// Returns how many overdue turns the seat has now taken.
pub(in super::super) fn attempted(dir: &Path, now: DateTime<Utc>) -> Result<u32> {
    let _lock = FileLock::lock_exclusive(&dir.join(LOCK))?;
    let Some(mut misses) = read(dir)? else {
        return Ok(0);
    };
    misses.attempted = Some(now);
    misses.attempts = misses.attempts.saturating_add(1);
    super::super::save(&dir.join(RECORD), &misses)?;
    Ok(misses.attempts)
}

pub(in super::super) fn completed(dir: &Path) -> Result<()> {
    if !dir.join(RECORD).try_exists()? {
        return Ok(());
    }
    let _lock = FileLock::lock_exclusive(&dir.join(LOCK))?;
    match std::fs::remove_file(dir.join(RECORD)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_skips_age_from_the_first_skip_until_a_pass_completes() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let start = Utc::now();
        let threshold = start + OVERDUE;
        note(dir.path(), start).unwrap();
        assert!(overdue(dir.path(), threshold).unwrap().is_none());
        note(dir.path(), start + chrono::Duration::hours(6)).unwrap();
        assert!(overdue(dir.path(), threshold - chrono::Duration::milliseconds(1))
            .unwrap()
            .is_none());
        let pass = overdue(dir.path(), threshold).unwrap().unwrap();
        note(dir.path(), threshold).unwrap();
        assert_eq!(overdue(dir.path(), threshold).unwrap(), Some(pass));
        assert_eq!(overdue(dir.path(), start).unwrap(), Some(pass));
        for turn in 1..=DEFERRAL_LIMIT {
            assert!(overdue(dir.path(), threshold).unwrap().unwrap().blocking);
            assert!(waiting(dir.path(), threshold).is_some());
            assert_eq!(attempted(dir.path(), threshold).unwrap(), turn);
        }
        let stalled = overdue(dir.path(), threshold).unwrap().unwrap();
        assert_eq!((stalled.pass, stalled.blocking), (pass.pass, false));
        assert!(waiting(dir.path(), threshold).is_none());
        assert!(overdue(other.path(), threshold).unwrap().is_none());
        completed(dir.path()).unwrap();
        assert!(overdue(dir.path(), threshold).unwrap().is_none());
    }
}
