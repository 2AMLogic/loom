//! A walk can miss the account lease while another process owns it. Keep its
//! first missed walk separately from the lease owner's last-turn timestamp.
//! Only the two short record mutations share this lock; no Docker/Git call
//! or wait for the account lease is made while holding it.

use super::{DateTime, Path, Result, Utc};
use crate::fs_util::FileLock;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use uuid::Uuid;

const RECORD: &str = "seat-missed-walks.json";
const LOCK: &str = "seat-missed-walks.lock";
const OVERDUE: chrono::Duration = chrono::Duration::hours(24);

#[derive(Serialize, Deserialize)]
struct Misses {
    first: DateTime<Utc>,
    stage: Stage,
    pass: Uuid,
    /// When this seat last got an overdue turn.
    #[serde(default)]
    attempted: Option<DateTime<Utc>>,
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
        },
    };
    super::super::save(&dir.join(RECORD), &misses)
}

/// Called under the account lease. Once repeated, skip writers leave the
/// record alone. Latch the obligation so a backwards clock during retries
/// cannot admit the job; only the lease owner can clear it.
pub(in super::super) fn overdue(dir: &Path, now: DateTime<Utc>) -> Result<Option<Uuid>> {
    let Some(mut misses) = read(dir)? else {
        return Ok(None);
    };
    match misses.stage {
        Stage::Required => Ok(Some(misses.pass)),
        Stage::Repeated if now - misses.first >= OVERDUE => {
            misses.stage = Stage::Required;
            super::super::save(&dir.join(RECORD), &misses)?;
            Ok(Some(misses.pass))
        }
        _ => Ok(None),
    }
}

/// Without the lease and without latching: whether the seat owes a pass, and
/// when it last got a turn at it. Selection offers the longest-waiting first.
pub(in super::super) fn waiting(dir: &Path, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
    let misses = read(dir).ok()??;
    let owes = misses.stage == Stage::Required
        || (misses.stage == Stage::Repeated && now - misses.first >= OVERDUE);
    owes.then_some(misses.attempted)
}

/// Called under the account lease, after [`overdue`] named the obligation.
pub(in super::super) fn attempted(dir: &Path, now: DateTime<Utc>) -> Result<()> {
    let _lock = FileLock::lock_exclusive(&dir.join(LOCK))?;
    let Some(mut misses) = read(dir)? else {
        return Ok(());
    };
    misses.attempted = Some(now);
    super::super::save(&dir.join(RECORD), &misses)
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
        assert!(overdue(other.path(), threshold).unwrap().is_none());
        completed(dir.path()).unwrap();
        assert!(overdue(dir.path(), threshold).unwrap().is_none());
    }
}
