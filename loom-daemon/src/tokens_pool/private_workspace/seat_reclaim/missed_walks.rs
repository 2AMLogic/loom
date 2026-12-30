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

#[derive(Serialize, Deserialize)]
struct Misses {
    first: DateTime<Utc>,
    stage: Stage,
    pass: Uuid,
    /// When this seat last got an overdue turn.
    #[serde(default)]
    attempted: Option<DateTime<Utc>>,
    /// Container proven unable to acknowledge a full pass. A replacement
    /// container has to prove completion before it takes a job.
    #[serde(default)]
    unsupported_container: Option<String>,
}

/// The pass a seat owes.
#[derive(Debug, PartialEq, Eq)]
pub(in super::super) struct Obligation {
    pub pass: Uuid,
    unsupported_container: Option<String>,
}

impl Obligation {
    pub(in super::super) fn blocks(&self, container: &str) -> bool {
        self.unsupported_container.as_deref() != Some(container)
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

// An admission holds the account lease and shares its window with every seat
// the selector tries. A periodic writer must never make it wait here.
fn try_lock(dir: &Path) -> std::io::Result<FileLock> {
    FileLock::try_lock_exclusive(&dir.join(LOCK))?
        .ok_or_else(|| std::io::Error::new(ErrorKind::WouldBlock, "missed-walk record is locked"))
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
            unsupported_container: None,
        },
    };
    super::super::save(&dir.join(RECORD), &misses)
}

/// Called under the account lease. Once repeated, skip writers leave the
/// record alone. Latch the obligation so a backwards clock during retries
/// cannot admit the job; only the lease owner can clear it.
pub(in super::super) fn overdue(dir: &Path, now: DateTime<Utc>) -> Result<Option<Obligation>> {
    // A walk that lost the account lease may be writing in `note`.
    let _lock = try_lock(dir)?;
    let Some(mut misses) = read(dir)? else {
        return Ok(None);
    };
    match misses.stage {
        Stage::Required => {}
        Stage::Repeated if now - misses.first >= OVERDUE => {
            misses.stage = Stage::Required;
            super::super::save(&dir.join(RECORD), &misses)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(Obligation {
        pass: misses.pass,
        unsupported_container: misses.unsupported_container,
    }))
}

/// Without the lease and without latching: whether the seat owes a pass, and
/// when it last got a turn at it. Selection offers the longest-waiting first.
pub(in super::super) fn waiting(dir: &Path, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
    let misses = read(dir).ok()??;
    let owes = misses.stage == Stage::Required
        || (misses.stage == Stage::Repeated && now - misses.first >= OVERDUE);
    owes.then_some(misses.attempted)
}

/// Account-lease owner records which seat had a chance at the shared window.
pub(in super::super) fn attempted(dir: &Path, now: DateTime<Utc>) -> Result<()> {
    let _lock = try_lock(dir)?;
    if let Some(mut misses) = read(dir)? {
        misses.attempted = Some(now);
        super::super::save(&dir.join(RECORD), &misses)?;
    }
    Ok(())
}

pub(super) fn record_unsupported(dir: &Path, container: Option<&str>) -> Result<()> {
    let _lock = try_lock(dir)?;
    if let Some(mut misses) = read(dir)? {
        misses.unsupported_container = container.map(str::to_owned);
        super::super::save(&dir.join(RECORD), &misses)?;
    }
    Ok(())
}

pub(in super::super) fn completed(dir: &Path) -> Result<()> {
    if !dir.join(RECORD).try_exists()? {
        return Ok(());
    }
    let _lock = try_lock(dir)?;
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
        assert_eq!(overdue(dir.path(), threshold).unwrap().as_ref(), Some(&pass));
        assert_eq!(overdue(dir.path(), start).unwrap().as_ref(), Some(&pass));
        assert_eq!(waiting(dir.path(), threshold), Some(None));
        attempted(dir.path(), threshold).unwrap();
        assert_eq!(waiting(dir.path(), threshold), Some(Some(threshold)));
        assert!(overdue(other.path(), threshold).unwrap().is_none());
        completed(dir.path()).unwrap();
        assert!(overdue(dir.path(), threshold).unwrap().is_none());
    }
}
