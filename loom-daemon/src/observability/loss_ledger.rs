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
//! a file sync and a directory sync per write. Every reason here is rare — a
//! refused batch, a trimmed reopen — so a full-file write per event is fine.
//!
//! [`REASON_QUEUE_OVERFLOW`] is the exception and is no longer written here
//! (#16738): a queue that sits at capacity evicts once per record, and a
//! ledger write per eviction was two syncs per record on fleet hosts. The
//! queue journal carries that count in its header and each checkpoint, and
//! [`super::queue::DurableQueue::dropped_by_reason`] joins the two. The key
//! may still sit in a ledger file written before that; a daemon reading a
//! journal of the current format ignores it.
//!
//! `dropped_total` in `host.export` sums the other ledger reasons with that count, so
//! the counter is durable across restarts, and `dropped_by_reason` carries
//! the joined map. See `defaults/docs/telemetry-schema.md` § `host.export`
//! for the reader contract.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
}

fn add_counts(counts: &mut BTreeMap<String, u64>, losses: &BTreeMap<String, u64>) {
    for (reason, count) in losses {
        let entry = counts.entry(reason.clone()).or_insert(0);
        *entry = entry.saturating_add(*count);
    }
}

fn read_counts(path: &Path) -> io::Result<BTreeMap<String, u64>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err),
    }
}

pub(super) fn read_legacy_overflow(path: &Path) -> io::Result<u64> {
    Ok(read_counts(path)?
        .get(REASON_QUEUE_OVERFLOW)
        .copied()
        .unwrap_or(0))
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
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerCounts> {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refresh the legacy baseline before the journal takes ownership.
    /// A failed read leaves the migration pending.
    pub(super) fn legacy_overflow(&self) -> io::Result<u64> {
        let mut guard = self.lock();
        guard.persisted = read_counts(&self.path)?;
        let overflow = guard
            .persisted
            .get(REASON_QUEUE_OVERFLOW)
            .copied()
            .unwrap_or(0);
        if let Err(error) = self.persist_pending(&mut guard) {
            self.warn_write(error);
        }
        Ok(overflow)
    }

    /// Add `count` losses under `reason`, persisting atomically.
    pub fn record(&self, reason: &str, count: u64) {
        self.record_losses(&BTreeMap::from([(reason.to_string(), count)]));
    }

    /// Add every entry of `losses`, then persist once. An unreadable ledger
    /// retains its on-disk data and the in-memory increments can be retried.
    /// The queue holds its journal lock here to serialize independent writers.
    pub fn record_losses(&self, losses: &BTreeMap<String, u64>) {
        if losses.is_empty() {
            return;
        }
        let mut guard = self.lock();
        add_counts(&mut guard.pending, losses);
        let result = read_counts(&self.path).and_then(|persisted| {
            guard.persisted = persisted;
            self.persist_pending(&mut guard)
        });
        if let Err(error) = result {
            self.warn_write(error);
        }
    }

    pub(super) fn defer_losses(&self, losses: &BTreeMap<String, u64>) {
        add_counts(&mut self.lock().pending, losses);
    }

    fn persist_pending(&self, guard: &mut LedgerCounts) -> io::Result<()> {
        if !guard.pending.is_empty() {
            let mut counts = guard.persisted.clone();
            add_counts(&mut counts, &guard.pending);
            persist(&self.path, &counts)?;
            guard.persisted = counts;
            guard.pending.clear();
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

    /// Include the journal's overflow exactly once. The legacy key must
    /// remain available if the journal migration needs to be retried.
    pub(super) fn total_with_overflow(&self, overflow: u64) -> u64 {
        let counts = self.lock();
        counts
            .persisted
            .iter()
            .chain(&counts.pending)
            .filter(|(key, _)| key.as_str() != REASON_QUEUE_OVERFLOW)
            .fold(overflow, |total, (_, n)| total.saturating_add(*n))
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

/// Write the authoritative journal count back for a previous daemon. Refuse
/// to replace an unreadable ledger, which might hold other loss reasons.
pub(super) fn restore_overflow(path: &std::path::Path, overflow: u64) -> std::io::Result<()> {
    let mut counts = read_counts(path)?;
    if overflow != 0 {
        counts.insert(REASON_QUEUE_OVERFLOW.to_string(), overflow);
    } else {
        counts.remove(REASON_QUEUE_OVERFLOW);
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
