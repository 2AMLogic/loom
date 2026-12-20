//! Durable, by-reason loss ledger for one exporter's queue (Issue #11527,
//! slice A: "fail loud and never drop silently").
//!
//! [`super::queue::DurableQueue::dropped_total`] used to be an in-memory
//! counter that reset on every restart, and transport-level losses (a 400 the
//! OTLP sink will never accept) never reached it at all. The ledger is the
//! fix: one JSON object per exporter at `<queue path>.loss.json`
//! (`observability-queue.otlp.loss.json` next to
//! `observability-queue.otlp.jsonl`), mapping each loss reason to its
//! cumulative count. It is loaded on [`LossLedger::open`] (soft-fail — a
//! missing file is a fresh start, an unreadable one defers persistence with
//! a WARN) and rewritten atomically (temp + rename, the same pattern
//! [`super::queue::persist_to`] uses) on every [`LossLedger::record_losses`]:
//! a file sync and a directory sync per update for exporter-reported losses.
//!
//! The journal checkpoints [`REASON_QUEUE_OVERFLOW`] and commits
//! [`REASON_CAPACITY_SHRINK`] in the same replacement as a capacity trim.
//! Historical values remain in the ledger for migration. Once the journal
//! owns a reason its absolute count takes precedence, including on restart.
//!
//! `dropped_total` in `host.export` sums both sources and `dropped_by_reason` carries
//! the joined map. See `defaults/docs/telemetry-schema.md` § `host.export`
//! for the reader contract.

use std::collections::BTreeMap;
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

#[derive(Default)]
struct LedgerCounts {
    persisted: BTreeMap<String, u64>,
    pending: BTreeMap<String, u64>,
    /// Durable records of the part of `pending` this process wrote ahead of
    /// waiting for the ledger lock (see [`LossLedger::spill`]).
    spills: Vec<(PathBuf, BTreeMap<String, u64>)>,
}

fn sub_counts(counts: &mut BTreeMap<String, u64>, losses: &BTreeMap<String, u64>) {
    for (reason, count) in losses {
        if let Some(entry) = counts.get_mut(reason) {
            *entry = entry.saturating_sub(*count);
        }
    }
    counts.retain(|_, count| *count > 0);
}

fn add_counts(counts: &mut BTreeMap<String, u64>, losses: &BTreeMap<String, u64>) {
    for (reason, count) in losses {
        let entry = counts.entry(reason.clone()).or_insert(0);
        *entry = entry.saturating_add(*count);
    }
}

pub(super) fn read_counts(path: &Path) -> io::Result<BTreeMap<String, u64>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err),
    }
}

impl LossLedger {
    /// Open a ledger. An unreadable file leaves the in-memory counters
    /// empty until it can be read.
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        let persisted = read_counts(&path).unwrap_or_else(|error| {
            log::warn!("observability: loss ledger {} is unreadable: {error}", path.display());
            BTreeMap::new()
        });
        LossLedger {
            path,
            counts: Mutex::new(LedgerCounts {
                persisted,
                pending: BTreeMap::new(),
                spills: Vec::new(),
            }),
        }
        .fold_spilled_on_open()
    }

    /// Spill files left by a process that exited while waiting for the
    /// ledger lock. Folded when the lock is free; otherwise the next writer
    /// does it.
    fn fold_spilled_on_open(self) -> Self {
        if self.spill_dir().is_dir() {
            self.retry_pending();
            if let Ok(counts) = read_counts(&self.path) {
                self.lock().persisted = counts;
            }
        }
        self
    }

    fn spill_dir(&self) -> PathBuf {
        self.path.with_added_extension("pending")
    }

    /// Write `losses` to a file of their own before waiting for the ledger
    /// lock, so a one-shot exporter that exits first still leaves a durable
    /// record for the next ledger writer to fold exactly once.
    fn spill(&self, losses: &BTreeMap<String, u64>) -> io::Result<PathBuf> {
        let dir = self.spill_dir();
        std::fs::create_dir_all(&dir)?;
        let id = uuid::Uuid::new_v4();
        let temporary = dir.join(format!("{id}.tmp"));
        std::fs::write(&temporary, serde_json::to_vec(losses)?)?;
        let target = dir.join(format!("{id}.json"));
        std::fs::rename(temporary, &target)?;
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
        guard.persisted = read_counts(&self.path)?;
        Ok(guard.persisted.clone())
    }

    /// Add `count` losses under `reason`, persisting atomically.
    pub fn record(&self, reason: &str, count: u64) {
        self.record_losses(&BTreeMap::from([(reason.to_string(), count)]));
    }

    /// Add every entry of `losses`, then persist once. An unreadable ledger
    /// retains its on-disk data and the in-memory increments can be retried.
    pub fn record_losses(&self, losses: &BTreeMap<String, u64>) {
        if let Err(error) = self.try_record_losses(losses) {
            self.warn_write(error);
        }
    }

    fn try_record_losses(&self, losses: &BTreeMap<String, u64>) -> io::Result<()> {
        self.try_record_spilled(losses, None)
    }

    fn try_record_spilled(
        &self,
        losses: &BTreeMap<String, u64>,
        spill: Option<PathBuf>,
    ) -> io::Result<()> {
        {
            let mut guard = self.lock();
            add_counts(&mut guard.pending, losses);
            if let Some(path) = spill {
                guard.spills.push((path, losses.clone()));
            }
            if guard.pending.is_empty() {
                return Ok(());
            }
        }
        let lock = FileLock::lock_exclusive(&self.path.with_added_extension("lock"))?;
        self.persist_pending(lock)
    }

    /// Once a receiver has answered, its count belongs to this process even
    /// if shutdown cancels queue settlement. The blocking task owns the
    /// pending write and never acknowledges any queue entries.
    pub(super) async fn record_for_sender(
        self: &Arc<Self>,
        losses: &BTreeMap<String, u64>,
    ) -> io::Result<()> {
        if losses.is_empty() {
            return Ok(());
        }
        // Durable before the first await: the caller may be cancelled, or the
        // process may exit, while the blocking task waits for a peer's lock.
        let spill = match self.spill(losses) {
            Ok(path) => Some(path),
            Err(error) => {
                self.warn_write(error);
                None
            }
        };
        let ledger = Arc::clone(self);
        let losses = losses.clone();
        tokio::task::spawn_blocking(move || ledger.try_record_spilled(&losses, spill)).await?
    }

    /// An earlier write failure can be retried during a snapshot or migration.
    /// Neither operation needs to wait for a peer updating the ledger.
    pub(super) fn retry_pending(&self) {
        if self.lock().pending.is_empty() && !self.spill_dir().is_dir() {
            return;
        }
        let lock = FileLock::try_lock_exclusive(&self.path.with_added_extension("lock"));
        if let Err(error) = lock.and_then(|lock| match lock {
            Some(lock) => self.persist_pending(lock),
            None => Ok(()),
        }) {
            self.warn_write(error);
        }
    }

    // The stable sibling lock covers the read, addition and atomic replacement.
    fn persist_pending(&self, _file_lock: FileLock) -> io::Result<()> {
        let mut guard = self.lock();
        // A peer that held the lock may already have folded our spill; its
        // count is then in the ledger and must not be added again.
        let mut owed = guard.pending.clone();
        for (path, losses) in &guard.spills {
            if !path.exists() {
                sub_counts(&mut owed, losses);
            }
        }
        let own: std::collections::HashSet<_> =
            guard.spills.iter().map(|(path, _)| path.clone()).collect();
        let mut foreign = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.spill_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "json") || own.contains(&path) {
                    continue;
                }
                match std::fs::read(&path)
                    .map_err(io::Error::from)
                    .and_then(|bytes| Ok(serde_json::from_slice::<BTreeMap<String, u64>>(&bytes)?))
                {
                    Ok(losses) => foreign.push((path, losses)),
                    Err(error) => self.warn_write(error),
                }
            }
        }
        if owed.is_empty() && foreign.is_empty() {
            for (path, _) in guard.spills.drain(..) {
                let _ = std::fs::remove_file(path);
            }
            guard.pending.clear();
            return Ok(());
        }
        let mut counts = read_counts(&self.path)?;
        add_counts(&mut counts, &owed);
        for (_, losses) in &foreign {
            add_counts(&mut counts, losses);
        }
        persist(&self.path, &counts)?;
        guard.persisted = counts;
        guard.pending.clear();
        let spilled: Vec<_> = guard.spills.drain(..).map(|(path, _)| path).collect();
        for path in spilled
            .into_iter()
            .chain(foreign.into_iter().map(|(path, _)| path))
        {
            // A leftover file would be folded again; report rather than hide it.
            if let Err(error) = std::fs::remove_file(&path) {
                if error.kind() != io::ErrorKind::NotFound {
                    self.warn_write(error);
                }
            }
        }
        Ok(())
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

    /// Count each journal-owned reason once, including during migration.
    pub(super) fn total_with_journal_losses(
        &self,
        overflow: u64,
        capacity_shrink: Option<u64>,
    ) -> u64 {
        let counts = self.lock();
        counts
            .persisted
            .iter()
            .chain(&counts.pending)
            .filter(|(key, _)| key.as_str() != REASON_QUEUE_OVERFLOW)
            .filter(|(key, _)| capacity_shrink.is_none() || key.as_str() != REASON_CAPACITY_SHRINK)
            .fold(overflow.saturating_add(capacity_shrink.unwrap_or(0)), |total, (_, n)| {
                total.saturating_add(*n)
            })
    }

    /// A clone of the by-reason counts, for `host.export`'s
    /// `dropped_by_reason`.
    #[must_use]
    pub fn by_reason(&self) -> BTreeMap<String, u64> {
        let guard = self.lock();
        let mut counts = guard.persisted.clone();
        add_counts(&mut counts, &guard.pending);
        counts
    }
}

/// Atomically rewrite `path` to contain exactly `counts` as one JSON object
/// through [`crate::fs_util::write_atomic`]: one file sync and one directory
/// sync per write, which is why a per-record loss must never land here.
fn persist(path: &std::path::Path, counts: &BTreeMap<String, u64>) -> std::io::Result<()> {
    #[cfg(test)]
    tests::PERSISTS.with(|total| total.set(total.get() + 1));
    let body = serde_json::to_string(counts)?;
    crate::fs_util::write_atomic(path, body.as_bytes(), crate::fs_util::AtomicOpts::default())
}

/// Write authoritative journal counts back for a previous daemon. Refuse
/// to replace an unreadable ledger, which might hold other loss reasons.
pub(super) fn restore_journal_losses(
    path: &Path,
    overflow: u64,
    capacity_shrink: Option<u64>,
) -> io::Result<()> {
    let _file_lock = FileLock::lock_exclusive(&path.with_added_extension("lock"))?;
    let mut counts = read_counts(path)?;
    if overflow != 0 {
        counts.insert(REASON_QUEUE_OVERFLOW.to_string(), overflow);
    } else {
        counts.remove(REASON_QUEUE_OVERFLOW);
    }
    if let Some(shrink) = capacity_shrink {
        counts.insert(REASON_CAPACITY_SHRINK.to_string(), shrink);
    }
    persist(path, &counts)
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
    async fn a_count_spilled_before_a_lock_wait_survives_the_process_exit() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let losses = BTreeMap::from([("status_400".to_string(), 1)]);
        // What an exporter leaves when it exits while a peer holds the lock.
        let exited = LossLedger::open(path.clone());
        exited.spill(&losses).unwrap();
        drop(exited);
        let fresh = LossLedger::open(path.clone());
        assert_eq!(fresh.by_reason(), losses);
        assert_eq!(read_counts(&path).unwrap(), losses);
        drop(fresh);
        assert_eq!(LossLedger::open(path).by_reason(), losses, "folded exactly once");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_sender_leaves_its_contended_ledger_write_running() {
        use std::time::Duration;
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.loss.json");
        let ledger = Arc::new(LossLedger::open(path.clone()));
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
