//! Durable, by-reason loss ledger for one exporter's queue (Issue #11527,
//! slice A: "fail loud and never drop silently").
//!
//! The ledger stores cumulative counts by reason at `<queue stem>.loss.json`.
//! Receiver responses can arrive while another process holds the ledger
//! lock. Each response gets its own durable receipt under `.loss.json.pending/`.
//! Folding records the receipt names and updated counts in one atomic rename.
//!
//! The queue journal checkpoints capacity losses and acknowledges permanent
//! envelope losses. Its cumulative envelope counts can be mirrored in the
//! ledger after the ack commits. The optional `_loom` object tracks which
//! counts have crossed that boundary. Rollback removes it after restoring
//! the legacy reason-to-count map.
//!
//! `dropped_total` in `host.export` sums both sources and `dropped_by_reason` carries
//! the joined map. See `defaults/docs/telemetry-schema.md` § `host.export`
//! for the reader contract.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::fs_util::FileLock;

/// Loss reason: the queue was at capacity and evicted the oldest envelope
/// ([`super::queue::DurableQueue::push`]'s drop-oldest path). Envelope units.
/// Reported by [`super::queue::DurableQueue::dropped_by_reason`] from the
/// queue journal's header and replayed lines, not ledgered per event
/// (#16738).
pub const REASON_QUEUE_OVERFLOW: &str = "queue_overflow";

/// Loss reason: a reopen found more queued envelopes than the (shrunk)
/// capacity allows, so the front was trimmed. Envelope units.
pub const REASON_CAPACITY_SHRINK: &str = "capacity_shrink";

/// Loss reason: an OTLP receiver answered 200 with `partialSuccess` and
/// rejected items. **Signal units** (log records / data points / spans), not
/// envelopes — the receiver counts items, and does not identify which
/// envelopes carried them.
pub const REASON_RECEIVER_REJECTED: &str = "receiver_rejected";

/// Loss reason: trace envelopes that could not be mapped to spans (the
/// `count - items` path in `OtlpExporter::emit_batch_outcome`'s traces arm).
/// Envelope units.
pub const REASON_TRACE_UNMAPPABLE: &str = "trace_unmappable";

/// Loss reason: an OTLP HTTP 200 whose content type was not
/// `application/json`, so acceptance is unknown and the request is dropped
/// rather than retried forever. Envelope units.
pub const REASON_NON_JSON_RESPONSE: &str = "non_json_response";

/// Loss reason: one envelope exceeds the OTLP request byte limit, or the
/// receiver refused a single-envelope request as too large. Envelope units.
pub const REASON_REQUEST_TOO_LARGE: &str = "request_too_large";

/// Loss reason: an OTLP response exceeded the bounded read of 4096 bytes.
/// Envelope units.
pub const REASON_RESPONSE_TOO_LARGE: &str = "response_too_large";

/// Loss reason: an OTLP HTTP 200 body that could not be parsed as a valid
/// Export response. Envelope units.
pub const REASON_INVALID_RESPONSE: &str = "invalid_response";

/// Loss reason for any non-200 OTLP status that is neither retriable
/// (429/502/503/504) nor a credential refusal held for retry (401/403):
/// `status_400`, `status_404`, … Envelope units.
#[must_use]
pub fn reason_for_status(status: u16) -> String {
    format!("status_{status}")
}

/// The by-reason loss counts for one queue, durable across restarts.
pub struct LossLedger {
    path: PathBuf,
    counts: Mutex<LedgerCounts>,
}

pub(super) type Counts = BTreeMap<String, u64>;

/// Cumulative envelope losses committed by one generation of the queue journal.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct JournalLosses {
    id: uuid::Uuid,
    counts: Counts,
}

impl JournalLosses {
    pub(super) fn advanced(previous: Option<&Self>, delta: &Counts) -> Self {
        let mut next = previous.cloned().unwrap_or_else(|| Self {
            id: uuid::Uuid::new_v4(),
            counts: Counts::new(),
        });
        add_counts(&mut next.counts, delta);
        next
    }

    fn outstanding<'a>(
        &'a self,
        cursor: Option<&'a Self>,
    ) -> impl Iterator<Item = (&'a String, u64)> {
        let prior = cursor.filter(|c| c.id == self.id);
        self.counts.iter().filter_map(move |(reason, &count)| {
            let before = prior
                .and_then(|c| c.counts.get(reason))
                .copied()
                .unwrap_or(0);
            let delta = count.saturating_sub(before);
            (delta > 0).then_some((reason, delta))
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
struct DiskLedger {
    #[serde(flatten)]
    counts: Counts,
    #[serde(default, rename = "_loom", skip_serializing_if = "Recovery::is_empty")]
    recovery: Recovery,
}

#[derive(Default, Deserialize, Serialize)]
struct Recovery {
    // Receipts included by the last fold. Drop an ID only after the pending
    // directory has been synced and the receipt is known to be absent.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    applied: BTreeSet<String>,
    // This portion of counts[queue_overflow] was never in a journal checkpoint.
    #[serde(default, skip_serializing_if = "is_zero")]
    buffered_overflow: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    journal_cursor: Option<JournalLosses>,
}

impl Recovery {
    fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.buffered_overflow == 0 && self.journal_cursor.is_none()
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl DiskLedger {
    fn read(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    fn legacy_counts(&self) -> Counts {
        let mut counts = self.counts.clone();
        if let Some(overflow) = counts.get_mut(REASON_QUEUE_OVERFLOW) {
            *overflow = overflow.saturating_sub(self.recovery.buffered_overflow);
        }
        counts
    }

    fn apply_journal(&mut self, journal: &JournalLosses) {
        for (reason, delta) in journal.outstanding(self.recovery.journal_cursor.as_ref()) {
            let value = self.counts.entry(reason.clone()).or_default();
            *value = value.saturating_add(delta);
        }
        match &mut self.recovery.journal_cursor {
            Some(cursor) if cursor.id == journal.id => {
                // A damaged tail may replay an older checkpoint.
                for (reason, &n) in &journal.counts {
                    let high = cursor.counts.entry(reason.clone()).or_default();
                    *high = (*high).max(n);
                }
            }
            cursor => *cursor = Some(journal.clone()),
        }
    }
}

#[derive(Default)]
struct LedgerCounts {
    persisted: DiskLedger,
    // Only increments which have no receipt on disk.
    pending: Counts,
}

fn add_counts(counts: &mut Counts, losses: &Counts) {
    for (reason, count) in losses {
        let entry = counts.entry(reason.clone()).or_default();
        *entry = entry.saturating_add(*count);
    }
}

#[cfg(test)]
fn read_counts(path: &Path) -> io::Result<Counts> {
    Ok(DiskLedger::read(path)?.counts)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

fn sync_parent(path: &Path) -> io::Result<()> {
    sync_dir(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
}

impl LossLedger {
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        let persisted = DiskLedger::read(&path).unwrap_or_else(|error| {
            log::warn!("observability: loss ledger {} is unreadable: {error}", path.display());
            DiskLedger::default()
        });
        let ledger = Self {
            path,
            counts: Mutex::new(LedgerCounts {
                persisted,
                pending: Counts::new(),
            }),
        };
        ledger.retry_pending();
        ledger
    }

    fn spill_dir(&self) -> PathBuf {
        self.path.with_added_extension("pending")
    }

    fn spill(&self, losses: &Counts) -> io::Result<PathBuf> {
        let dir = self.spill_dir();
        std::fs::create_dir_all(&dir)?;
        sync_parent(&dir)?;
        let target = dir.join(format!("{}.json", uuid::Uuid::new_v4()));
        crate::fs_util::write_atomic(&target, &serde_json::to_vec(losses)?, Default::default())?;
        Ok(target)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerCounts> {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refresh the legacy baseline before the journal takes ownership.
    /// A failed read leaves the migration pending.
    pub(super) fn legacy_counts(&self) -> io::Result<BTreeMap<String, u64>> {
        self.retry_pending();
        let mut guard = self.lock();
        guard.persisted = DiskLedger::read(&self.path)?;
        Ok(guard.persisted.legacy_counts())
    }

    pub fn record(&self, reason: &str, count: u64) {
        self.record_losses(&Counts::from([(reason.to_string(), count)]));
    }

    pub fn record_losses(&self, losses: &Counts) {
        if !losses.is_empty() {
            add_counts(&mut self.lock().pending, losses);
            if let Err(error) = self.fold_blocking() {
                self.warn_write(error);
            }
        }
    }

    fn fold_blocking(&self) -> io::Result<()> {
        let _lock = FileLock::lock_exclusive(&self.path.with_added_extension("lock"))?;
        self.fold_receipts()
    }

    /// The receiver counts responses, even if cancellation leaves every
    /// envelope queued. Publish the receipt before yielding on the file lock.
    pub(super) async fn record_for_sender(self: &Arc<Self>, losses: &Counts) -> io::Result<()> {
        if losses.is_empty() {
            return Ok(());
        }
        match self.spill(losses) {
            Ok(receipt) => return sync_parent(&receipt),
            Err(error) => {
                self.warn_write(error);
                add_counts(&mut self.lock().pending, losses);
            }
        }
        let ledger = Arc::clone(self);
        tokio::task::spawn_blocking(move || ledger.fold_blocking()).await?
    }

    pub(super) fn retry_pending(&self) {
        if self.lock().pending.is_empty() && !self.spill_dir().is_dir() {
            return;
        }
        let lock = FileLock::try_lock_exclusive(&self.path.with_added_extension("lock"));
        if let Err(error) = lock.and_then(|lock| match lock {
            Some(_lock) => self.fold_receipts(),
            None => Ok(()),
        }) {
            self.warn_write(error);
        }
    }

    // Caller owns the ledger file lock. Commit receipt names and counts in
    // one rename, then unlink. Replaying either side of the unlink is safe.
    fn fold_receipts(&self) -> io::Result<()> {
        let mut guard = self.lock();
        let mut disk = DiskLedger::read(&self.path)?;
        let dir = self.spill_dir();
        let mut present = BTreeSet::new();
        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if path.extension().is_none_or(|ext| ext != "json") {
                        continue;
                    }
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| io::Error::other("invalid pending receipt name"))?;
                    if !disk.recovery.applied.contains(name) {
                        add_counts(
                            &mut disk.counts,
                            &serde_json::from_slice(&std::fs::read(&path)?)?,
                        );
                    }
                    present.insert(name.to_string());
                }
                // Prior unlinks must survive before forgetting their IDs.
                if !disk.recovery.applied.is_subset(&present) && !present.is_empty() {
                    sync_dir(&dir)?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if !guard.pending.is_empty() || (!present.is_empty() && disk.recovery.applied != present) {
            add_counts(&mut disk.counts, &guard.pending);
            if !present.is_empty() {
                disk.recovery.applied.clone_from(&present);
            }
            persist(&self.path, &disk)?;
            guard.pending.clear();
        }
        guard.persisted = disk;
        if !present.is_empty() {
            // Includes a retry of a previous post-rename sync failure.
            self.sync_parent()?;
            for name in present {
                std::fs::remove_file(dir.join(name))?;
            }
            sync_dir(&dir)?;
        }
        Ok(())
    }

    /// Commit irreversible losses of entries which never reached the journal.
    pub(super) fn record_private(&self, overflow: u64, losses: &Counts) -> io::Result<()> {
        let _lock = self.try_write_lock()?;
        let mut disk = DiskLedger::read(&self.path)?;
        disk.recovery.buffered_overflow = disk.recovery.buffered_overflow.saturating_add(overflow);
        if overflow != 0 {
            let total = disk.counts.entry(REASON_QUEUE_OVERFLOW.into()).or_default();
            *total = total.saturating_add(overflow);
        }
        add_counts(&mut disk.counts, losses);
        persist(&self.path, &disk)?;
        self.lock().persisted = disk;
        Ok(())
    }

    pub(super) fn sync_parent(&self) -> io::Result<()> {
        sync_parent(&self.path)
    }

    fn try_write_lock(&self) -> io::Result<FileLock> {
        FileLock::try_lock_exclusive(&self.path.with_added_extension("lock"))?
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "loss ledger is busy"))
    }

    /// The journal already committed the acknowledgement and its losses.
    /// A busy ledger can catch up from that same checkpoint on a later open.
    pub(super) fn mirror_journal(
        &self,
        journal: &JournalLosses,
        sync_journal: impl FnOnce() -> io::Result<()>,
    ) {
        if journal
            .outstanding(self.lock().persisted.recovery.journal_cursor.as_ref())
            .next()
            .is_none()
        {
            return;
        }
        let update = || -> io::Result<()> {
            let _lock = self.try_write_lock()?;
            let mut disk = DiskLedger::read(&self.path)?;
            if journal
                .outstanding(disk.recovery.journal_cursor.as_ref())
                .next()
                .is_some()
            {
                sync_journal()?;
                disk.apply_journal(journal);
                persist(&self.path, &disk)?;
            }
            self.lock().persisted = disk;
            Ok(())
        };
        if let Err(error) = update() {
            self.warn_write(error);
        }
    }

    fn warn_write(&self, error: io::Error) {
        log::warn!(
            "observability: failed to persist loss ledger to {}: {error}",
            self.path.display()
        );
    }

    /// The durable total over every reason.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.by_reason()
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
    }

    /// Visit contributions in their public units. The pressure path can sum
    /// them without allocating a map or cloning reason names.
    fn visit_queue_losses(
        &self,
        overflow: u64,
        shrink: Option<u64>,
        journal: Option<&JournalLosses>,
        mut add: impl FnMut(&str, u64),
    ) {
        let guard = self.lock();
        let disk = &guard.persisted;
        for (reason, &count) in disk.counts.iter().chain(&guard.pending) {
            if reason != REASON_QUEUE_OVERFLOW
                && !(shrink.is_some() && reason == REASON_CAPACITY_SHRINK)
            {
                add(reason, count);
            }
        }
        let overflow = overflow.saturating_add(disk.recovery.buffered_overflow);
        if overflow != 0 {
            add(REASON_QUEUE_OVERFLOW, overflow);
        }
        if let Some(n) = shrink {
            add(REASON_CAPACITY_SHRINK, n);
        }
        if let Some(journal) = journal {
            for (reason, delta) in journal.outstanding(disk.recovery.journal_cursor.as_ref()) {
                add(reason, delta);
            }
        }
    }

    pub(super) fn total_with_journal_losses(
        &self,
        overflow: u64,
        shrink: Option<u64>,
        journal: Option<&JournalLosses>,
    ) -> u64 {
        let mut total = 0u64;
        self.visit_queue_losses(overflow, shrink, journal, |_, n| total = total.saturating_add(n));
        total
    }

    #[must_use]
    pub fn by_reason(&self) -> Counts {
        let guard = self.lock();
        let mut counts = guard.persisted.counts.clone();
        add_counts(&mut counts, &guard.pending);
        counts
    }

    pub(super) fn with_journal_losses(
        &self,
        overflow: u64,
        shrink: Option<u64>,
        journal: Option<&JournalLosses>,
    ) -> Counts {
        let mut counts = Counts::new();
        self.visit_queue_losses(overflow, shrink, journal, |reason, n| {
            let entry = counts.entry(reason.to_owned()).or_default();
            *entry = entry.saturating_add(n);
        });
        counts
    }

    /// Rollback has stopped writers and holds the journal lock. Finish or
    /// reject every outstanding receipt before exposing a legacy journal.
    pub(super) fn fold_for_rollback(&self) -> io::Result<()> {
        let _lock = self.try_write_lock()?;
        self.fold_receipts()
    }

    pub(super) fn restore_journal_losses(
        &self,
        overflow: u64,
        shrink: Option<u64>,
        losses: Option<&JournalLosses>,
    ) -> io::Result<()> {
        let _lock = self.try_write_lock()?;
        let mut disk = DiskLedger::read(&self.path)?;
        let overflow = overflow.saturating_add(disk.recovery.buffered_overflow);
        if overflow != 0 {
            disk.counts
                .insert(REASON_QUEUE_OVERFLOW.to_string(), overflow);
        } else {
            disk.counts.remove(REASON_QUEUE_OVERFLOW);
        }
        if let Some(n) = shrink {
            disk.counts.insert(REASON_CAPACITY_SHRINK.to_string(), n);
        }
        if let Some(j) = losses {
            disk.apply_journal(j);
        }
        persist(&self.path, &disk)
    }

    /// Only after the legacy journal is durable can its old reader take the
    /// entire ledger as the migration baseline again.
    pub(super) fn finish_rollback(&self) -> io::Result<()> {
        let _lock = self.try_write_lock()?;
        if self.spill_dir().try_exists()? {
            sync_dir(&self.spill_dir())?;
        }
        let disk = DiskLedger::read(&self.path)?;
        if !disk.recovery.is_empty() {
            persist(
                &self.path,
                &DiskLedger {
                    counts: disk.counts,
                    ..Default::default()
                },
            )?;
        }
        sync_parent(&self.path)
    }
}

fn persist(path: &Path, disk: &DiskLedger) -> io::Result<()> {
    #[cfg(test)]
    tests::PERSISTS.with(|total| total.set(total.get() + 1));
    let body = serde_json::to_vec(disk)?;
    crate::fs_util::write_atomic(path, &body, Default::default())
}

/// Test seams for the ledger's write cost (#16738): a burst that overflows
/// the queue must not write the ledger per record.
#[cfg(test)]
pub(super) fn ledger_persists() -> u64 {
    tests::PERSISTS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(super) fn reset_ledger_persists() {
    tests::PERSISTS.with(|total| total.set(0));
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    thread_local! {
        /// Ledger writes by this thread (#16738 regression seam): each is a
        /// file sync and a directory sync.
        pub(super) static PERSISTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn record_then_reopen_preserves_totals_by_reason() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        {
            let ledger = LossLedger::open(path.clone());
            ledger.record(REASON_QUEUE_OVERFLOW, 2);
            ledger.record_losses(&BTreeMap::from([
                (reason_for_status(400), 3),
                (REASON_QUEUE_OVERFLOW.to_string(), 1),
            ]));
            assert_eq!(ledger.total(), 6);
        }
        // A fresh instance over the same path — simulates a daemon restart.
        let reopened = LossLedger::open(path);
        assert_eq!(
            reopened.by_reason(),
            BTreeMap::from([
                (REASON_QUEUE_OVERFLOW.to_string(), 3),
                (reason_for_status(400), 3),
            ])
        );
        assert_eq!(reopened.total(), 6, "total = the sum over reasons");
    }

    #[test]
    fn missing_file_opens_empty_and_records_nothing_until_a_loss() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("absent.loss.json");
        let ledger = LossLedger::open(path.clone());
        assert_eq!(ledger.total(), 0);
        assert!(ledger.by_reason().is_empty());
        assert!(!path.exists(), "opening a ledger never creates the file");
    }

    #[test]
    fn empty_losses_are_a_noop() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let ledger = LossLedger::open(path.clone());
        ledger.record_losses(&BTreeMap::new());
        assert!(!path.exists());
    }

    /// A one-shot exporter can exit while a peer holds the ledger lock. The
    /// receiver's count was spilled first, so the next ledger folds it once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sender_can_exit_after_publishing_its_receipt_while_the_ledger_is_busy() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let losses = BTreeMap::from([(REASON_RECEIVER_REJECTED.to_string(), 1)]);
        let held = FileLock::lock_exclusive(&path.with_added_extension("lock")).unwrap();
        let sender = Arc::new(LossLedger::open(path.clone()));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            sender.record_for_sender(&losses),
        )
        .await;
        // Release even on failure so a blocked fallback task can finish.
        drop(held);
        result
            .expect("a durable receipt releases the sender")
            .unwrap();
        drop(sender);
        let fresh = LossLedger::open(path.clone());
        assert_eq!(fresh.by_reason(), losses);
        assert_eq!(read_counts(&path).unwrap(), losses);
        drop(fresh);
        assert_eq!(LossLedger::open(path).by_reason(), losses, "folded exactly once");
    }

    #[test]
    fn recovery_after_aggregate_commit_cannot_fold_the_same_receipt_twice() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let losses = BTreeMap::from([(REASON_RECEIVER_REJECTED.to_string(), 1)]);
        let receipt = LossLedger::open(path.clone()).spill(&losses).unwrap();
        let bytes = std::fs::read(&receipt).unwrap();
        // Reproduce the crash image between the aggregate commit and unlink.
        let recovered = LossLedger::open(path.clone());
        assert_eq!(recovered.by_reason(), losses);
        for _ in 0..3 {
            std::fs::write(&receipt, &bytes).unwrap();
            assert_eq!(LossLedger::open(path.clone()).by_reason(), losses);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_sender_without_a_receipt_keeps_its_ledger_write_running() {
        use std::time::Duration;
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let ledger = Arc::new(LossLedger::open(path.clone()));
        let receipts = ledger.spill_dir();
        std::fs::write(&receipts, b"blocked").unwrap();
        let lock = FileLock::lock_exclusive(&path.with_added_extension("lock")).unwrap();
        let (release, held) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let _lock = lock;
            let _ = held.recv_timeout(Duration::from_secs(2));
        });
        let losses = BTreeMap::from([(REASON_RECEIVER_REJECTED.to_string(), 1)]);
        let result =
            tokio::time::timeout(Duration::from_millis(40), ledger.record_for_sender(&losses))
                .await;
        assert!(result.is_err(), "the sender must yield while the ledger is locked");
        drop(ledger);
        std::fs::remove_file(receipts).unwrap();
        release.send(()).unwrap();
        peer.join().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while read_counts(&path).unwrap() != losses {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the write survives the sender and its handle");
    }

    #[test]
    fn unreadable_file_keeps_bytes_and_retries_in_memory_losses() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        std::fs::write(&path, "not json at all").unwrap();
        let ledger = LossLedger::open(path.clone());
        assert_eq!(ledger.total(), 0);
        ledger.record(REASON_CAPACITY_SHRINK, 1);
        assert_eq!(ledger.total(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json at all");

        std::fs::write(&path, r#"{"status_400":2}"#).unwrap();
        ledger.record(REASON_CAPACITY_SHRINK, 1);
        assert_eq!(LossLedger::open(path).total(), 4);
    }
}
