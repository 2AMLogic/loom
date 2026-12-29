//! Which seats refused a repository's clone as dirty (#18060).
//!
//! A dirty clone is refused only after its seat has been prepared, which takes
//! seconds, and nothing about it changes by asking again. So the refusal is
//! recorded per seat and repository, and the next walk offers that seat only
//! after every other one. It is a hint about order, never a bar: a walk with
//! no other seat to prepare still tries the recorded ones.
//!
//! The record lives in the seat's state directory, because walks run in more
//! than one process (the daemon and `spawn-worker`) and must survive a daemon
//! roll. Every writer holds the seat's exclusive lease, so writes never race.
//!
//! An entry is dropped when the clone may have changed: the seat prepared the
//! repository, a job that ran there on it ended, a recovery or a maintenance
//! turn changed it, or [`RETRY_AFTER`] passed.

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) const RECORD: &str = "dirty-clones.json";

/// How long a refusal is remembered. A clone cleaned by hand, or by anything
/// that records nothing here, is back in its normal order after this.
pub(super) const RETRY_AFTER: Duration = Duration::from_secs(30 * 60);

/// Seats left untried because of the record, since the last [`take_skips`].
static SKIPPED: AtomicUsize = AtomicUsize::new(0);

/// Repository identity to the Unix second its clone was last refused.
type Refusals = BTreeMap<String, u64>;

/// The identity [`same_repository`] compares by.
fn key(repository: &str) -> String {
    identify(repository).map_or_else(|_| repository.to_owned(), |id| id.key)
}

/// An unreadable record remembers nothing: the seat keeps its normal order.
fn read(dir: &Path) -> Refusals {
    std::fs::read(dir.join(RECORD))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Best effort: a record that cannot be written only costs a later walk the
/// repeated refusal, and must not replace the caller's own result.
fn write(dir: &Path, refusals: &Refusals) {
    let path = dir.join(RECORD);
    let written = if refusals.is_empty() {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    } else {
        save(&path, refusals)
    };
    if let Err(error) = written {
        log::warn!("private_workspace: {} could not be updated: {error:#}", path.display());
    }
}

fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a preparation failed because the clone is dirty, as the in-container
/// worker words it.
pub(super) fn is_dirty_refusal(error: &anyhow::Error) -> bool {
    error
        .to_string()
        .strip_prefix(docker::PREPARE_REFUSED)
        .is_some_and(|refusal| refusal.starts_with(SEAT_DIRTY_REASON))
}

/// The seat at `dir` just refused its clone of `repository` as dirty.
pub(super) fn remember(dir: &Path, repository: &str) {
    remember_at(dir, repository, SystemTime::now());
}

pub(super) fn remember_at(dir: &Path, repository: &str, at: SystemTime) {
    let mut refusals = read(dir);
    refusals.insert(key(repository), unix_secs(at));
    write(dir, &refusals);
}

/// Whether the seat at `dir` refused `repository` as dirty within
/// [`RETRY_AFTER`]. An entry dated after `now` (a clock set back) has expired.
pub(super) fn remembered(dir: &Path, repository: &str) -> bool {
    read(dir).get(&key(repository)).is_some_and(|at| {
        unix_secs(SystemTime::now())
            .checked_sub(*at)
            .is_some_and(|age| age < RETRY_AFTER.as_secs())
    })
}

/// The seat's clone of `repository` may have changed.
pub(super) fn forget(dir: &Path, repository: &str) {
    let mut refusals = read(dir);
    if refusals.remove(&key(repository)).is_some() {
        write(dir, &refusals);
    }
}

/// Any of the seat's clones may have changed.
pub(super) fn forget_all(dir: &Path) {
    write(dir, &Refusals::new());
}

/// The seat's current job is being retired. One that got as far as running (a
/// preparation that failed records no base revision) may have left its clone
/// clean or dirty, so the next walk asks again.
pub(super) fn job_ended(dir: &Path) {
    let Ok(Some(job)) = lease::read(dir) else {
        return;
    };
    if job.base_revision.is_empty() {
        return;
    }
    if !job.repository.is_empty() {
        forget(dir, &job.repository);
    } else if let Ok(config) = load(dir) {
        forget(dir, &config.repository);
    }
}

/// A maintenance turn reported: one that removed anything may have cleaned a
/// clone.
pub(super) fn maintained(dir: &Path, outcome: &seat_reclaim::SeatReclaimOutcome) {
    let removed = outcome.worktrees_removed
        + outcome.scratch_removed
        + outcome.trees_removed
        + outcome.clones_removed;
    if removed > 0 {
        forget_all(dir);
    }
}

/// A walk ended without trying these recorded seats.
pub(super) fn note_skips(repository: &str, seats: &[&str]) {
    if seats.is_empty() {
        return;
    }
    SKIPPED.fetch_add(seats.len(), Ordering::Relaxed);
    log::info!(
        "Codex seat walk for {repository}: skipped {} seat(s) remembered dirty: {} (#18060)",
        seats.len(),
        seats.join(", ")
    );
}

/// The seats this process's walks skipped since the last call, for the tick.
/// A walk that finishes after its tick is counted by a later one.
pub(crate) fn take_skips() -> usize {
    SKIPPED.swap(0, Ordering::Relaxed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const REPO_A: &str = "https://github.com/2AMLogic/loom";
    const REPO_B: &str = "https://github.com/2AMLogic/repo";

    #[test]
    fn an_entry_is_per_repository_identity_and_is_forgotten_alone() {
        let dir = tempfile::tempdir().unwrap();
        remember(dir.path(), &format!("{REPO_A}.git"));
        remember(dir.path(), REPO_B);
        assert!(remembered(dir.path(), REPO_A), ".git suffix is not identity");
        forget(dir.path(), REPO_A);
        assert!(!remembered(dir.path(), REPO_A));
        assert!(remembered(dir.path(), REPO_B));
        forget_all(dir.path());
        assert!(!remembered(dir.path(), REPO_B));
        assert!(!dir.path().join(RECORD).exists());
    }

    #[test]
    fn an_entry_expires_and_an_unreadable_record_remembers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        remember_at(dir.path(), REPO_A, now - RETRY_AFTER + Duration::from_secs(60));
        assert!(remembered(dir.path(), REPO_A));
        remember_at(dir.path(), REPO_A, now - RETRY_AFTER);
        assert!(!remembered(dir.path(), REPO_A));
        remember_at(dir.path(), REPO_A, now + RETRY_AFTER);
        assert!(!remembered(dir.path(), REPO_A), "a future date is not a fresh refusal");
        std::fs::write(dir.path().join(RECORD), "{not json").unwrap();
        assert!(!remembered(dir.path(), REPO_A));
    }

    #[test]
    fn only_the_workers_dirty_refusal_is_recognised() {
        let refused = |text: &str| is_dirty_refusal(&anyhow::anyhow!("{text}"));
        assert!(refused("private workspace preparation refused: seat_dirty: dirty"));
        assert!(!refused("private workspace preparation refused: seat_temp_unwritable"));
        assert!(!refused("seat_dirty: named outside a preparation refusal"));
        assert!(!refused("private account session is busy; workspace was not claimed"));
    }
}
