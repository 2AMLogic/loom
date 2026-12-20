//! Durable, bounded, disk-backed offline queue for [`TelemetryEnvelope`]
//! records (Epic #4702, Phase 1 — issue #4705).
//!
//! Fleet hosts sleep and idle-shutdown (#4467/#4697), so an in-memory-only
//! queue would silently lose every unsent record across a host's downtime
//! window. This queue instead mirrors its in-memory state to a single JSONL
//! journal (`<workspace>/.loom/logs/observability-queue.jsonl`, override via
//! [`QUEUE_PATH_ENV`]) — by append, and by the temp + atomic-rename rewrite
//! [`crate::idle_exit::write_marker`] and [`crate::sweep_outcomes::append_outcome`]
//! use elsewhere in this crate when it compacts. [`DurableQueue::open`]
//! replays that journal at startup, so a record enqueued just before a clean
//! daemon exit (the idle-exit path never kills `-9`) is still there to drain
//! on the next boot.
//!
//! **Bounded, priority-aware drop-oldest.** [`DurableQueue::push`] never
//! grows the queue past `capacity`: once full, one queued envelope is
//! discarded and [`DurableQueue::dropped_total`] increments — logged once
//! per burst, never a silent loss and never unbounded growth (per the issue's
//! AC). The victim is the oldest envelope that is not a role outcome/usage
//! span ([`evicted_last`]): bulk per-tick kinds must not push the facts a
//! dispatch decision is made from out of the queue (Issue #13538). Every
//! loss — capacity eviction, a reopen front-trim, an exporter-reported
//! rejection — is counted by reason (Issue #11527), so `dropped_total`
//! survives a restart. Capacity losses are committed in the journal with
//! the surviving records. Permanent envelope losses commit with their ack.
//! Receiver-reported signal losses use [`super::loss_ledger`].
//!
//! **Peek-then-ack, not pop.** The sender ([`super::sender`]) reads a batch
//! without removing it and acknowledges the resolved prefix by occurrence ID.
//! Retriable failures leave the unresolved envelopes queued.
//!
//! **Append + compact journal (#11137, #16738).** The journal is a log of
//! operations since its last rewrite, and every operation appends one line:
//! an enqueue its envelope and an ack a small control record. Both carry
//! the number of live bulk and protected records and the cumulative overflow
//! count after the operation. Compaction replaces the journal with a header
//! and the live envelopes in FIFO order. It also runs when the live queue is
//! small compared to its acknowledged history, bounding cold replay cost.
//!
//! A prefix ack removes the oldest records of each priority it touches.
//! A capacity eviction also removes the oldest record of its priority. The
//! live records of each priority are therefore its newest N envelope lines.
//! On reopen the last intact checkpoint selects those two suffixes, preserving
//! their interleaved FIFO order. Each offer repeats this information so a lost
//! ack cannot make replay evict an unsent bulk record behind an acked span.
//! Legacy offers following that checkpoint replay against its surviving FIFO.
//!
//! A sibling lock file serializes journal updates across processes. A handle
//! replays foreign updates before computing its next checkpoint, using file
//! metadata to avoid reading the journal on the single-writer path.

use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::loss_ledger::{
    Counts, JournalLosses, LossLedger, REASON_CAPACITY_SHRINK, REASON_QUEUE_OVERFLOW,
};
use crate::fs_util::FileLock;
use crate::telemetry::trace::SpanName;
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};

/// Env var overriding the queue file path (test seam), mirroring
/// [`crate::sweep_outcomes::OUTCOMES_JOURNAL_PATH_ENV`].
pub const QUEUE_PATH_ENV: &str = "LOOM_OBSERVABILITY_QUEUE_PATH";

/// Default filename under `<workspace_root>/.loom/logs/`.
pub const QUEUE_FILENAME: &str = "observability-queue.jsonl";

/// Resolve the default queue path: [`QUEUE_PATH_ENV`] override (non-empty),
/// else `<workspace_root>/.loom/logs/observability-queue.jsonl`.
#[must_use]
pub fn default_queue_path(workspace_root: &Path) -> PathBuf {
    if let Ok(path) = std::env::var(QUEUE_PATH_ENV) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    workspace_root
        .join(".loom")
        .join("logs")
        .join(QUEUE_FILENAME)
}

/// Key of the first-line header recording the capacity a queue file was
/// written under (#11137) and the eviction count folded into it by its last
/// rewrite (#16738). A line carrying it never parses as an envelope, so
/// older readers skip it as a corrupt line.
const HEADER_KEY: &str = "loom_queue_header";

/// Older daemons ignore ack records. Prepare each stopped queue with
/// `telemetry-queue-rollback` before running an older daemon.
const ACK_KEY: &str = "loom_queue_ack";
/// Bound all records after the header, including a final ack per live offer.
const HARD_JOURNAL_LINES_FACTOR: usize = 4;
/// Amortize sparse compaction across at least this many dead envelope lines.
const MIN_DEAD_LINES: usize = 32;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
struct Checkpoint {
    bulk: usize,
    protected: usize,
    overflow: u64,
}

#[derive(Deserialize, Serialize)]
struct AckRecord {
    #[serde(flatten)]
    live: Checkpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    envelope_losses: Option<JournalLosses>,
}

#[derive(Deserialize, Serialize)]
struct JournalHeader {
    capacity: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    envelope_losses: Option<JournalLosses>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overflow: Option<u64>,
    /// Committed shrink losses. Includes the old ledger unless its baseline
    /// was unreadable when the trim was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capacity_shrink: Option<u64>,
    /// The shrink count is a delta until the legacy ledger can be read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    legacy_shrink_pending: bool,
    /// While this is set, checkpoints count only evictions since migration
    /// started. Keep the legacy ledger as the source for historical evictions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    legacy_overflow_pending: bool,
}

#[derive(Serialize)]
struct JournalOffer<'a> {
    #[serde(flatten)]
    envelope: &'a TelemetryEnvelope,
    loom_queue_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    loom_queue_live: Option<Checkpoint>,
}

/// A queue occurrence has its own identity, even if another producer offers
/// the very same envelope. The ID survives compaction but never leaves the spool.
struct QueueEntry {
    envelope: TelemetryEnvelope,
    id: Uuid,
    /// This handle has accepted the offer but has not written it yet.
    buffered: bool,
}

impl QueueEntry {
    fn new(envelope: TelemetryEnvelope) -> Self {
        Self {
            envelope,
            id: Uuid::new_v4(),
            buffered: true,
        }
    }

    fn journal_offer(&self, checkpoint: Option<Checkpoint>) -> JournalOffer<'_> {
        JournalOffer {
            envelope: &self.envelope,
            loom_queue_id: self.id,
            loom_queue_live: checkpoint,
        }
    }
}

/// Minimum gap between overflow log lines.
const OVERFLOW_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The `kind` a record is named by in the overflow line: a span by its name,
/// any other record by its wire `kind` tag.
fn kind_of(record: &TelemetryRecord) -> String {
    match record {
        TelemetryRecord::Span(span) => format!("trace.span:{}", span.name.as_str()),
        other => other.kind().to_string(),
    }
}

/// `kind=count` pairs for `items`, most frequent first (spans by name), capped
/// at the top eight.
fn kind_histogram(items: &VecDeque<QueueEntry>) -> String {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for item in items {
        *counts.entry(kind_of(&item.envelope.record)).or_default() += 1;
    }
    let mut pairs: Vec<_> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs
        .iter()
        .take(8)
        .map(|(k, n)| format!("{k}={n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a queued envelope is a role outcome or usage span — the facts a
/// dispatch decision is made from, which a full queue gives up last
/// (#13538): `loom.role_attempt`, `loom.runtime.run`,
/// `loom.runtime.usage` and `loom.dispatch.step`.
fn evicted_last(envelope: &TelemetryEnvelope) -> bool {
    match &envelope.record {
        TelemetryRecord::Span(span) => matches!(
            span.name,
            SpanName::RoleAttempt
                | SpanName::RuntimeRun
                | SpanName::RuntimeUsage
                | SpanName::DispatchStep
        ),
        _ => false,
    }
}

/// Make room for one more envelope in a queue bounded by `capacity`: the
/// victim is the oldest envelope that is not a role outcome/usage span
/// ([`evicted_last`]), wherever it sits; a queue holding nothing else gives
/// up its oldest span, since a full queue must always make room (#13538).
/// `None` when the queue is not full. The one eviction rule for both the
/// live queue ([`DurableQueue::evict_if_full`]) and reopen recovery
/// ([`replay`]), so the two cannot drift apart.
fn evict_oldest_bulk(items: &mut VecDeque<QueueEntry>, capacity: usize) -> Option<QueueEntry> {
    if items.len() < capacity {
        return None;
    }
    let victim = items
        .iter()
        .position(|item| !evicted_last(&item.envelope))
        .unwrap_or(0);
    items.remove(victim)
}

#[derive(Default)]
struct QueueState {
    envelope_losses: Option<JournalLosses>,
    items: VecDeque<QueueEntry>,
    /// Envelope lines currently in the file, dead (evicted or acked) ones
    /// included.
    offer_lines: usize,
    ack_lines: usize,
    /// Live offers at the last disk checkpoint, before any local, buffered changes.
    disk_live: usize,
    /// Limit used by legacy replay. Grow the header before the FIFO outgrows it.
    header_capacity: usize,
    /// The journal can accept a checkpoint. Buffered offers form a private suffix.
    file_ready: bool,
    /// The version we last read or wrote under the sibling lock.
    observed: Option<ObservedJournal>,
    /// A file sync alone cannot make a replacement name durable.
    directory_sync_pending: bool,
    /// Buffered offers evicted before they could reach any journal.
    buffered_evictions: u64,
    /// Some legacy envelopes still need their occurrence IDs persisted.
    needs_ids: bool,
    /// A smaller handle may see a trimmed view before a rewrite commits it.
    pending_trim: usize,
    capacity_shrink: Option<u64>,
    legacy_shrink_pending: bool,
    /// Bulk-backfill offers refused at the backfill limit (#11115).
    deferred_total: u64,
    /// When the last overflow line (with its per-kind histogram) was logged
    /// (#13538), so a burst logs once rather than once per dropped record.
    last_overflow_log: Option<std::time::Instant>,
    /// Number of protected envelopes in `items`.
    protected: usize,
    /// Cumulative capacity evictions, including those carried across migration.
    overflow: u64,
    legacy_overflow_pending: bool,
    /// Journal rewrites since this queue was opened, and the bytes they wrote
    /// (#16738): every temp + rename replacement of the file, a compaction
    /// or a fallback rewrite alike.
    rewrites: u64,
    rewrite_bytes: u64,
}

impl QueueState {
    fn push_back(&mut self, entry: QueueEntry) {
        self.protected += usize::from(evicted_last(&entry.envelope));
        self.items.push_back(entry);
    }

    fn memory_only(&self) -> bool {
        self.observed.is_none() && self.items.iter().all(|entry| entry.buffered)
    }

    fn has_buffered_offers(&self) -> bool {
        self.items.back().is_some_and(|entry| entry.buffered)
    }

    fn snapshot(&self, n: usize) -> QueueSnapshot {
        let (ids, envelopes) = self
            .items
            .iter()
            .take(n)
            .map(|entry| (entry.id, entry.envelope.clone()))
            .unzip();
        QueueSnapshot {
            ids,
            envelopes,
            memory_only: self.memory_only(),
        }
    }

    /// Replay ordinary peer operations against a known committed FIFO. A
    /// false result asks the caller to rebuild it from the complete journal.
    fn apply_tail(&mut self, bytes: &[u8], capacity: usize) -> bool {
        if !bytes.ends_with(b"\n") {
            return false;
        }
        for line in bytes.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
            let checkpoint = if let Ok(envelope) = serde_json::from_slice::<TelemetryEnvelope>(line)
            {
                let Ok(OfferMetadata {
                    loom_queue_id,
                    loom_queue_live: Some(checkpoint),
                }) = serde_json::from_slice(line)
                else {
                    return false;
                };
                if loom_queue_id.is_nil() {
                    return false;
                }
                // The peer's checkpoint tells us whether it evicted a record.
                // Its configured capacity can differ from ours.
                let live = checkpoint.bulk.saturating_add(checkpoint.protected);
                if live > capacity {
                    return false; // full replay stages the local capacity trim
                }
                if let Some(victim) = evict_oldest_bulk(&mut self.items, live) {
                    self.protected -= usize::from(evicted_last(&victim.envelope));
                    self.overflow = self.overflow.saturating_add(1);
                }
                self.push_back(QueueEntry {
                    envelope,
                    id: loom_queue_id,
                    buffered: false,
                });
                self.offer_lines += 1;
                checkpoint
            } else if let Ok(Control::Ack(ack)) = serde_json::from_slice(line) {
                let checkpoint = ack.live;
                if let Some(losses) = ack.envelope_losses {
                    self.envelope_losses = Some(losses);
                }
                let Some(remove) = self
                    .items
                    .len()
                    .checked_sub(checkpoint.bulk.saturating_add(checkpoint.protected))
                else {
                    return false;
                };
                self.protected -= self
                    .items
                    .drain(..remove)
                    .filter(|e| evicted_last(&e.envelope))
                    .count();
                self.ack_lines += 1;
                checkpoint
            } else {
                return false;
            };
            if checkpoint != self.checkpoint() {
                return false;
            }
        }
        self.disk_live = self.items.len();
        true
    }

    fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            bulk: self.items.len() - self.protected,
            protected: self.protected,
            overflow: self.overflow,
        }
    }

    fn journal_lines(&self) -> usize {
        self.offer_lines.saturating_add(self.ack_lines)
    }

    /// Space used, including the acknowledgement reserved for each survivor.
    fn reserved_lines(&self) -> usize {
        self.journal_lines().saturating_add(self.items.len())
    }

    fn has_sparse_history(&self) -> bool {
        let live = self.items.len();
        // Pay for copying each survivor with at least three dead lines.
        self.journal_lines().saturating_sub(live) >= MIN_DEAD_LINES.max(live.saturating_mul(3))
    }

    fn retain(&mut self, mut keep: impl FnMut(&TelemetryEnvelope) -> bool) -> usize {
        let before = self.items.len();
        self.items.retain(|entry| keep(&entry.envelope));
        let removed = before - self.items.len();
        if removed > 0 {
            self.protected = self
                .items
                .iter()
                .filter(|item| evicted_last(&item.envelope))
                .count();
            self.file_ready = false;
        }
        removed
    }
}

/// Cumulative journal rewrites of a [`DurableQueue`] since it was opened, for
/// `host.export` (#16738): rates are computed by a reader between two samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JournalRewriteStats {
    /// Temp + rename replacements of the journal file.
    pub rewrites: u64,
    /// Bytes those replacements wrote.
    pub bytes: u64,
}

/// Outcome of a bounded bulk-backfill offer (#11115).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Every sink took the record.
    Admitted,
    /// At least one sink was at its backfill limit; the caller must keep the
    /// record behind its cursor and retry on a later pass.
    Deferred,
}

/// Occupancy ceiling for bulk backfill: 75% of `capacity` (never above it).
/// The remaining quarter is headroom that ordinary lifecycle/CI producers
/// can use without evicting anything while a replay is in progress.
#[must_use]
pub fn backfill_limit(capacity: usize) -> usize {
    capacity - capacity / 4
}

/// The exported FIFO prefix and its journal occurrence IDs.
pub struct QueueSnapshot {
    // A peer can create the journal before this private prefix is acknowledged.
    memory_only: bool,
    ids: Vec<Uuid>,
    pub envelopes: Vec<TelemetryEnvelope>,
}

/// A bounded, disk-backed FIFO queue of [`TelemetryEnvelope`]s.
pub struct DurableQueue {
    path: PathBuf,
    lock_path: PathBuf,
    capacity: usize,
    /// Exporter-reported losses and historical counts from earlier formats.
    ledger: Arc<LossLedger>,
    state: Mutex<QueueState>,
}

impl std::fmt::Debug for DurableQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableQueue")
            .field("path", &self.path)
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

/// The loss-ledger path for a queue at `queue_path`: the queue filename with
/// its extension replaced by `loss.json` — `observability-queue.jsonl` keeps
/// a ledger at `observability-queue.loss.json`, `observability-queue.otlp
/// .jsonl` at `observability-queue.otlp.loss.json`. One ledger per queue
/// file, derived (never configured), so every [`DurableQueue`] — including
/// the sole-exporter legacy name and the overhead journal — gets exactly one.
fn loss_ledger_path(queue_path: &Path) -> PathBuf {
    queue_path.with_extension("loss.json")
}

/// Both append and rename use this stable sibling, never the journal inode.
fn journal_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

fn journal_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Resolve aliases before selecting the sibling lock or ordering fanout locks.
fn resolve_journal_path(path: PathBuf) -> PathBuf {
    let parent = journal_parent(&path);
    let _ = std::fs::create_dir_all(parent);
    std::fs::canonicalize(&path)
        .ok()
        .or_else(|| Some(std::fs::canonicalize(parent).ok()?.join(path.file_name()?)))
        .unwrap_or(path)
}

struct ObservedJournal {
    // Pin the old inode, so a replacement cannot reuse its identity while
    // a handle still has cached state for it.
    file: std::fs::File,
    stamp: JournalStamp,
}

impl ObservedJournal {
    fn new(file: std::fs::File) -> io::Result<Self> {
        let stamp = JournalStamp::from(&file.metadata()?);
        Ok(Self { file, stamp })
    }
}

#[derive(PartialEq, Eq)]
struct JournalStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl JournalStamp {
    /// Reuse a cached prefix only if the pinned file grew in place.
    fn extends(&self, previous: &Self) -> bool {
        #[cfg(unix)]
        {
            self.identity == previous.identity && self.len > previous.len
        }
        #[cfg(not(unix))]
        {
            let _ = previous;
            false
        }
    }
}

impl From<&std::fs::Metadata> for JournalStamp {
    fn from(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
        }
    }
}

fn journal_stamp(path: &Path) -> io::Result<Option<JournalStamp>> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(JournalStamp::from(&metadata))),
        Ok(_) => Err(io::Error::other("queue journal path must refer to a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Prepare a stopped exporter's queue for a daemon predating ack records.
/// Save journal-owned counts in the configured path's legacy ledger first.
/// The journal remains authoritative until its replacement, so conversion
/// can be retried after an interruption.
pub fn prepare_rollback(path: &Path) -> io::Result<()> {
    let ledger_path = loss_ledger_path(path);
    let path = resolve_journal_path(path.to_path_buf());
    let _lock = FileLock::lock_exclusive(&journal_lock_path(&path))?;
    let ledger = LossLedger::open(ledger_path.clone());
    ledger.fold_for_rollback()?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        // A blocked first journal write can still leave a durable loss ledger.
        Err(error) if error.kind() == io::ErrorKind::NotFound && ledger_path.try_exists()? => {
            return ledger.finish_rollback();
        }
        Err(error) => return Err(error),
    };
    let loaded = replay(&bytes);
    if loaded.corrupt {
        return Err(io::Error::other(
            "damaged queue journal; recover with the current daemon before rollback",
        ));
    }
    if let Some(mut overflow) = loaded.overflow {
        let capacity = loaded
            .header_capacity
            .ok_or_else(|| io::Error::other("missing queue header"))?;
        let mut capacity_shrink = loaded.capacity_shrink;
        if loaded.legacy_overflow_pending || loaded.legacy_shrink_pending {
            let counts = ledger.legacy_counts()?;
            if loaded.legacy_overflow_pending {
                overflow =
                    overflow.saturating_add(*counts.get(REASON_QUEUE_OVERFLOW).unwrap_or(&0));
            }
            if loaded.legacy_shrink_pending {
                capacity_shrink = Some(
                    capacity_shrink
                        .unwrap_or(0)
                        .saturating_add(*counts.get(REASON_CAPACITY_SHRINK).unwrap_or(&0)),
                );
            }
            // Make the journal authoritative before replacing the legacy
            // ledger. A retry must never add the historical count twice.
            let header = JournalHeader {
                capacity,
                envelope_losses: loaded.envelope_losses.clone(),
                overflow: Some(overflow),
                capacity_shrink,
                legacy_shrink_pending: false,
                legacy_overflow_pending: false,
            };
            persist_to(&path, &loaded.items, header, true)?;
        }
        // Finish any pending finalization from this attempt or an earlier
        // attempt before updating the legacy ledger.
        sync_parent(&path)?;
        ledger.restore_journal_losses(
            overflow,
            capacity_shrink,
            loaded.envelope_losses.as_ref(),
        )?;
        // The configured ledger may be in a different directory from the journal target.
        sync_parent(&ledger_path)?;
        let header = JournalHeader {
            capacity,
            envelope_losses: None,
            overflow: None,
            capacity_shrink: None,
            legacy_shrink_pending: false,
            legacy_overflow_pending: false,
        };
        persist_to(&path, &loaded.items, header, true)?;
    }
    // Also finish the directory sync when retrying after the final rename.
    sync_parent(&path)?;
    ledger.finish_rollback()
}

impl DurableQueue {
    /// Open (or create) the queue at `path`, replaying the journal a prior
    /// process left behind (best-effort — a missing, unreadable, or
    /// partially-corrupt journal degrades to the live set its sound lines
    /// rebuild rather than erroring; a corrupt individual line is skipped,
    /// matching [`crate::sweep_outcomes::read_all`]'s soft-fail contract).
    /// `capacity` is clamped to at least 1. Envelopes trimmed off the front
    /// by a capacity that shrank since the file was last written are recorded
    /// as [`REASON_CAPACITY_SHRINK`] in the replacement journal's header.
    ///
    /// Dead lines (evicted or acked since the last rewrite) are the journal's
    /// normal state. Recover old or damaged journals before appending, and
    /// compact an older journal whose acknowledged history dominates replay.
    #[must_use]
    pub fn open(path: PathBuf, capacity: usize) -> Self {
        let queue = Self::unloaded(path, capacity);
        {
            let (mut state, journal) = queue.lock_for_update();
            if let Ok(_journal) = journal {
                queue.mirror_committed_losses(&state);
                queue.resolve_legacy_losses(&mut state);
                if state.observed.is_some() && (!state.file_ready || state.has_sparse_history()) {
                    if let Err(error) = queue.rewrite(&mut state, true) {
                        queue.warn_io("rewrite", &error);
                    }
                }
            }
        }
        queue
    }

    fn unloaded(path: PathBuf, capacity: usize) -> Self {
        // Legacy ledgers are siblings of the configured name, including a
        // file symlink. Only writers' locks follow the journal to its target.
        let path = std::path::absolute(&path).unwrap_or(path);
        let ledger = LossLedger::open(loss_ledger_path(&path));
        let path = resolve_journal_path(path);
        DurableQueue {
            lock_path: journal_lock_path(&path),
            ledger: Arc::new(ledger),
            path,
            capacity: capacity.max(1),
            state: Mutex::new(QueueState {
                legacy_overflow_pending: true,
                ..QueueState::default()
            }),
        }
    }

    /// Standalone delivery uses one lock for replay, pruning, and the durable
    /// offer. If the lock is still held at the deadline, the caller can retry.
    pub(super) fn prune_and_offer(
        path: &Path,
        capacity: usize,
        deadline: Instant,
        keep: impl FnMut(&TelemetryEnvelope) -> bool,
        offer: Option<TelemetryEnvelope>,
    ) -> io::Result<()> {
        let queue = Self::unloaded(path.to_path_buf(), capacity);
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "queue delivery deadline expired")
                })
        };
        let _journal = loop {
            remaining()?;
            if let Some(lock) = FileLock::try_lock_exclusive(&queue.lock_path)? {
                break lock;
            }
            std::thread::sleep(remaining()?.min(LOCK_RETRY_DELAY));
        };
        let mut state = queue.lock();
        queue.refresh(&mut state)?;
        remaining()?;
        let removed = state.retain(keep);
        if let Some(envelope) = offer {
            queue.evict_if_full(&mut state);
            state.push_back(QueueEntry::new(envelope));
            queue.persist_offer(&mut state, true)?;
        } else if removed > 0 || state.pending_trim > 0 {
            queue.resolve_legacy_losses(&mut state);
            queue.rewrite(&mut state, true)?;
        } else {
            // A previous prune may have renamed the journal and failed its directory sync.
            queue.sync_directory(&mut state)?;
        }
        Ok(())
    }

    /// Cumulative journal rewrites since this queue was opened, and the bytes
    /// they wrote (#16738). Session-scoped, like [`Self::deferred_total`]: a
    /// reopen starts both at zero, so a reader treats a decrease as a reset.
    #[must_use]
    pub fn journal_rewrite_stats(&self) -> JournalRewriteStats {
        let state = self.lock();
        JournalRewriteStats {
            rewrites: state.rewrites,
            bytes: state.rewrite_bytes,
        }
    }

    /// Enqueue `envelope`, dropping the oldest queued envelope first if the
    /// queue is already at `capacity`. Persists the new state to disk
    /// best-effort — a write failure is logged and swallowed (matches
    /// [`crate::sweep_outcomes::append_outcome`]'s "never block the caller on
    /// a journal-write failure" contract) so a full/unwritable disk degrades
    /// this queue to in-memory-only rather than crashing the collector.
    pub fn push(&self, envelope: TelemetryEnvelope) {
        if let Err(error) = self.push_inner(envelope, false) {
            log::warn!("observability: failed to persist queue: {error}");
        }
    }

    /// Offer a terminal span and confirm its queue file and directory reached
    /// stable storage before the caller removes active execution context.
    /// On failure the in-memory offer remains; retain context for recovery.
    pub fn push_durable(&self, envelope: TelemetryEnvelope) -> io::Result<()> {
        self.push_inner(envelope, true)
    }

    /// Hand off this writer's offers to an exporter that opens the journal
    /// separately. Replay peer updates before committing any buffered suffix.
    pub(super) fn sync_for_reopen(&self) -> io::Result<()> {
        let (mut state, journal) = self.lock_for_update();
        let _journal = journal?;
        if state.has_buffered_offers() {
            self.resolve_legacy_losses(&mut state);
            return self.rewrite(&mut state, true);
        }
        // A durable append can fail its sync after the record reached the
        // file. Complete that barrier too before acknowledging the handoff.
        if let Some(observed) = &state.observed {
            sync_counted(&observed.file)?;
            self.sync_directory(&mut state)?;
        }
        Ok(())
    }

    fn push_inner(&self, envelope: TelemetryEnvelope, durable: bool) -> std::io::Result<()> {
        let (mut state, journal) = self.lock_for_update();
        self.evict_if_full(&mut state);
        state.push_back(QueueEntry::new(envelope));
        let result = journal.and_then(|_lock| self.persist_offer(&mut state, durable));
        if result.is_err() && state.buffered_evictions > 0 {
            // Victims which never reached the journal are already lost, even
            // if this exporter exits before it can acknowledge a single record.
            let saved = self
                .commit_private_losses(&mut state, &Counts::new())
                .and_then(|_| self.ledger.sync_parent());
            if let Err(error) = saved {
                self.warn_io("save buffered evictions", &error);
            }
        }
        result
    }

    /// Priority-aware drop-oldest for ordinary producers. Never reached by
    /// the bounded backfill path ([`Self::push_bounded`] / [`FanoutQueue`]).
    ///
    /// The victim is chosen by [`evict_oldest_bulk`]: the oldest envelope
    /// that is not a role outcome/usage span ([`evicted_last`]), wherever it
    /// sits; a queue holding nothing else gives up its oldest span, since a
    /// full queue must always make room (#13538). An acknowledgement can
    /// still identify each surviving occurrence even after a middle eviction.
    ///
    /// The next journal write carries the updated overflow count, avoiding
    /// a separate loss-ledger write and sync for every eviction.
    fn evict_if_full(&self, state: &mut QueueState) {
        let Some(evicted) = evict_oldest_bulk(&mut state.items, self.capacity) else {
            return;
        };
        if evicted.buffered {
            state.buffered_evictions = state.buffered_evictions.saturating_add(1);
        }
        state.protected -= usize::from(evicted_last(&evicted.envelope));
        state.overflow = state.overflow.saturating_add(1);
        // One line per burst, naming what fills the queue (#13538): the
        // count is kept for every drop, so per-record lines add only noise.
        let quiet = state
            .last_overflow_log
            .is_some_and(|at| at.elapsed() < OVERFLOW_LOG_INTERVAL);
        if !quiet {
            state.last_overflow_log = Some(std::time::Instant::now());
            log::warn!(
                "observability: queue at capacity ({}); dropped one record, oldest \
                 non-role first (queue_overflow, dropped_total={}); queued by kind: {}; \
                 evicted: {}",
                self.capacity,
                self.ledger.total_with_journal_losses(
                    state.overflow,
                    state.capacity_shrink,
                    state.envelope_losses.as_ref()
                ),
                kind_histogram(&state.items),
                kind_of(&evicted.envelope.record)
            );
        }
    }

    /// Persist the most recent offer. A replacement includes any older
    /// buffered offers too, before a durable writer can report success.
    fn persist_offer(&self, state: &mut QueueState, durable: bool) -> io::Result<()> {
        self.resolve_legacy_losses(state);
        // An append can commit only its own offer. Earlier buffered entries
        // must reach disk in the same replacement before reporting success.
        if !state.file_ready
            || state.items.len() > state.header_capacity
            || state
                .items
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|entry| entry.buffered)
        {
            return self.rewrite(state, durable);
        }
        // Reserve one ack per survivor so the committed backlog can drain
        // one record at a time even if every subsequent compaction fails.
        let room_to_append = state.reserved_lines() < self.journal_line_limit();
        if state.offer_lines >= self.capacity.saturating_mul(2) || !room_to_append {
            match self.rewrite(state, durable) {
                Err(error) if room_to_append && state.has_buffered_offers() => {
                    // The old journal is still appendable. A failed optional
                    // compaction must not strand this offer in memory, but
                    // only up to a hard line bound: past it the error is
                    // returned (retryable) so a persistent failure cannot
                    // grow the journal without limit.
                    self.warn_io("compact", &error);
                }
                result => return result,
            }
        }
        let offer = state
            .items
            .back()
            .expect("just pushed")
            .journal_offer(Some(state.checkpoint()));
        let mut line = serde_json::to_vec(&offer).inspect_err(|_| {
            state.file_ready = false;
        })?;
        line.push(b'\n');
        let file = self.append(state, &line)?;
        state.items.back_mut().expect("just appended").buffered = false;
        state.offer_lines += 1;
        state.disk_live = state.items.len();
        state.buffered_evictions = 0;
        if durable {
            sync_counted(&file)?;
            self.sync_directory(state)?;
        }
        Ok(())
    }

    /// Current queue length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// True when the queue holds no envelopes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total envelopes (and, for `receiver_rejected`, signal items — see the
    /// reason vocabulary in [`super::loss_ledger`]) lost over this queue's
    /// lifetime, by every reason. The journal supplies committed capacity
    /// losses and the ledger supplies the remaining reasons (Issue #11527).
    #[must_use]
    pub fn dropped_total(&self) -> u64 {
        let state = self.lock();
        self.ledger.total_with_journal_losses(
            state.overflow,
            state.capacity_shrink,
            state.envelope_losses.as_ref(),
        )
    }

    /// The durable by-reason breakdown behind [`Self::dropped_total`], for
    /// `host.export`'s `dropped_by_reason` (Issue #11527).
    #[must_use]
    pub fn dropped_by_reason(&self) -> std::collections::BTreeMap<String, u64> {
        let state = self.lock();
        self.ledger.with_journal_losses(
            state.overflow,
            state.capacity_shrink,
            state.envelope_losses.as_ref(),
        )
    }

    /// Record losses by reason in the same ledger used by the sender.
    pub fn record_losses(&self, losses: &std::collections::BTreeMap<String, u64>) {
        self.ledger.record_losses(losses);
    }

    /// Total bulk-backfill offers refused at the backfill limit over this
    /// queue's lifetime (session-scoped). Deferral is not loss.
    #[must_use]
    pub fn deferred_total(&self) -> u64 {
        self.lock().deferred_total
    }

    /// Live pressure snapshot for the status path (#11115).
    #[must_use]
    pub fn pressure(&self) -> crate::types::ObservabilityQueuePressure {
        let state = self.lock();
        crate::types::ObservabilityQueuePressure {
            depth: state.items.len() as u64,
            capacity: self.capacity as u64,
            backfill_limit: backfill_limit(self.capacity) as u64,
            dropped_total: self.ledger.total_with_journal_losses(
                state.overflow,
                state.capacity_shrink,
                state.envelope_losses.as_ref(),
            ),
            backfill_deferred_total: state.deferred_total,
        }
    }

    /// True when a bulk-backfill offer fits below [`backfill_limit`]; counts a
    /// deferral when it does not. Takes the caller's lock guard so the answer
    /// stays true until the caller's enqueue under that same hold.
    fn backfill_room_locked(&self, state: &mut QueueState) -> bool {
        if state.items.len() < backfill_limit(self.capacity) {
            true
        } else {
            state.deferred_total += 1;
            false
        }
    }

    /// Bounded, non-evicting durable enqueue for bulk backfill (#11115):
    /// admits only while occupancy is below [`backfill_limit`]; otherwise
    /// counts a deferral and returns [`Admission::Deferred`] without touching
    /// the queue. Ordinary [`Self::push`] keeps its drop-oldest behavior.
    ///
    /// The limit check, the enqueue and the durable write all happen under a
    /// single hold of the queue lock, and this path never calls
    /// [`Self::evict_if_full`]: no concurrent producer can fill the queue
    /// between the check and the push, so an [`Admission::Admitted`] answer
    /// never coincides with an eviction.
    pub fn push_bounded(&self, envelope: TelemetryEnvelope) -> std::io::Result<Admission> {
        let (mut state, journal) = self.lock_for_update();
        if !self.backfill_room_locked(&mut state) {
            return Ok(Admission::Deferred);
        }
        let _journal = journal?;
        self.enqueue_bounded_locked(&mut state, envelope)?;
        Ok(Admission::Admitted)
    }

    /// The backfill cursor owns a refused offer. Do not later replay an
    /// unwritten offer against a full journal and evict another producer.
    fn enqueue_bounded_locked(
        &self,
        state: &mut QueueState,
        envelope: TelemetryEnvelope,
    ) -> io::Result<()> {
        #[cfg(test)]
        tests::run_bounded_admit_probe(self);
        state.push_back(QueueEntry::new(envelope));
        self.persist_offer(state, true).inspect_err(|_| {
            if let Some(entry) = state.items.pop_back_if(|entry| entry.buffered) {
                state.protected -= usize::from(evicted_last(&entry.envelope));
            }
        })
    }

    /// Clone up to `n` envelopes from the front of the queue **without**
    /// removing them — the sender only removes a batch after a confirmed
    /// successful export, via [`Self::ack`].
    #[must_use]
    pub fn peek_batch(&self, n: usize) -> Vec<TelemetryEnvelope> {
        self.peek_snapshot(n).envelopes
    }

    /// Best-effort inspection includes offers buffered by this handle.
    #[must_use]
    pub fn peek_snapshot(&self, n: usize) -> QueueSnapshot {
        self.try_peek_snapshot(n)
            .unwrap_or_else(|_| self.lock().snapshot(n))
    }

    /// A sender needs an authoritative prefix. An unreadable backlog must
    /// stay pending, and a peer must be able to identify every exported offer.
    pub(super) fn try_peek_snapshot(&self, n: usize) -> io::Result<QueueSnapshot> {
        self.snapshot_with_lock(n, FileLock::lock_exclusive(&self.lock_path), false)
    }

    /// A sender waiting for a peer yields to the runtime, so cancellation at
    /// shutdown drops the pending operation before it can change the journal.
    async fn sender_lock(&self) -> io::Result<FileLock> {
        loop {
            if let Some(lock) = FileLock::try_lock_exclusive(&self.lock_path)? {
                return Ok(lock);
            }
            tokio::time::sleep(LOCK_RETRY_DELAY).await;
        }
    }

    pub(super) async fn sender_snapshot(&self, n: usize) -> io::Result<QueueSnapshot> {
        self.ledger.retry_pending();
        self.snapshot_with_lock(n, self.sender_lock().await, true)
    }

    /// Without the journal lock only this handle's never-persisted offers
    /// are ours to send. A missing or inaccessible lock says nothing about
    /// an existing disk backlog.
    fn sender_state(
        &self,
        journal: io::Result<FileLock>,
    ) -> io::Result<(MutexGuard<'_, QueueState>, Option<FileLock>)> {
        let mut state = self.lock();
        match journal {
            Ok(lock) => {
                self.refresh(&mut state)?;
                Ok((state, Some(lock)))
            }
            Err(_) if state.memory_only() && journal_stamp(&self.path)?.is_none() => {
                Ok((state, None))
            }
            Err(error) => Err(error),
        }
    }

    fn snapshot_with_lock(
        &self,
        n: usize,
        journal: io::Result<FileLock>,
        for_export: bool,
    ) -> io::Result<QueueSnapshot> {
        let (mut state, journal) = self.sender_state(journal)?;
        if for_export && journal.is_some() {
            self.mirror_committed_losses(&state);
        }
        let needs_commit = state.needs_ids
            || (for_export && state.pending_trim > 0)
            || state.has_buffered_offers();
        if journal.is_some() && needs_commit {
            self.resolve_legacy_losses(&mut state);
            if let Err(error) = self.rewrite(&mut state, true) {
                // An intact journal can still acknowledge its committed
                // prefix while this handle drains the private buffered suffix.
                if !state.memory_only() && !(state.file_ready && state.has_buffered_offers()) {
                    return Err(error);
                }
                self.warn_io("persist buffered offers", &error);
            }
        }
        Ok(state.snapshot(n))
    }

    /// A previous process may have exited between writing and syncing an
    /// ack. Make its journal durable before the ledger advances its cursor.
    fn mirror_committed_losses(&self, state: &QueueState) {
        if let (Some(losses), Some(observed)) = (&state.envelope_losses, &state.observed) {
            self.ledger.mirror_journal(losses, || {
                sync_counted(&observed.file)?;
                sync_parent(&self.path)
            });
        }
    }

    /// Remove the exported occurrences still at the front. Capacity evictions,
    /// another ack and a compaction can all happen while the export is in flight.
    pub fn ack_snapshot(&self, snapshot: &QueueSnapshot, acknowledged: usize) {
        if let Err(error) = self.try_ack_snapshot(snapshot, acknowledged) {
            self.warn_io("acknowledge", &error);
        }
    }

    pub(super) fn try_ack_snapshot(
        &self,
        snapshot: &QueueSnapshot,
        acknowledged: usize,
    ) -> io::Result<usize> {
        if acknowledged == 0 {
            return Ok(0);
        }
        let (mut state, _journal) = self.sender_state(FileLock::lock_exclusive(&self.lock_path))?;
        let (start, removed) = Self::snapshot_offsets(&state, snapshot, acknowledged);
        self.ack_range(&mut state, start..start + removed.len(), &Counts::new())?;
        Ok(removed.len())
    }

    /// Locate the surviving range and its offsets in the exported batch.
    /// A peer can have removed occurrences while the export ran.
    fn snapshot_offsets(
        state: &QueueState,
        snapshot: &QueueSnapshot,
        acknowledged: usize,
    ) -> (usize, Vec<usize>) {
        let count = acknowledged
            .min(snapshot.envelopes.len())
            .min(snapshot.ids.len());
        let ids = &snapshot.ids[..count];
        let start = if snapshot.memory_only && state.observed.is_some() {
            // A peer's committed records were adopted ahead of our buffered
            // FIFO. Its surviving occurrences are still contiguous.
            let wanted: HashSet<_> = ids.iter().collect();
            state
                .items
                .iter()
                .position(|entry| wanted.contains(&entry.id))
                .unwrap_or(0)
        } else {
            0
        };
        let mut ids = ids.iter().enumerate();
        let removed: Vec<_> = state
            .items
            .range(start..)
            .map_while(|entry| ids.find(|(_, id)| **id == entry.id).map(|(i, _)| i))
            .collect();
        (start, removed)
    }

    pub(super) async fn finish_export(
        &self,
        snapshot: &QueueSnapshot,
        outcome: &super::outcome::BatchOutcome,
    ) -> io::Result<std::collections::BTreeMap<String, u64>> {
        // Receiver counts belong to the response, independent of which
        // occurrences we can subsequently remove from the queue.
        let receiver_losses = outcome.receiver_losses();
        self.ledger.record_for_sender(&receiver_losses).await?;
        let mut losses = Counts::new();
        if outcome.acknowledged > 0 {
            let (mut state, _journal) = self.sender_state(self.sender_lock().await)?;
            let (start, removed) = Self::snapshot_offsets(&state, snapshot, outcome.acknowledged);
            losses = outcome.envelope_loss_counts(|index| removed.binary_search(&index).is_ok());
            self.ack_range(&mut state, start..start + removed.len(), &losses)?;
        }
        if !receiver_losses.is_empty() {
            // Settlement is complete. A busy or unreadable ledger can fold the
            // durable receipt on a later flush or open.
            self.ledger.retry_pending();
            losses.extend(receiver_losses);
        }
        Ok(losses)
    }

    /// Drop every queued envelope `keep` rejects, wherever it sits, and
    /// persist. Returns how many were removed. Arbitrary removals require a
    /// rewrite, which preserves occurrence IDs for any in-flight export.
    pub fn retain(&self, keep: impl FnMut(&TelemetryEnvelope) -> bool) -> usize {
        let (mut state, journal) = self.lock_for_update();
        let removed = state.retain(keep);
        if removed > 0 && journal.is_ok() {
            self.persist(&mut state);
        }
        removed
    }

    /// Remove the front `n` envelopes (clamped to the current length) after a
    /// successful export, recording the removal in the journal.
    pub fn ack(&self, n: usize) {
        if n == 0 {
            return;
        }
        let (mut state, journal) = self.lock_for_update();
        let n = n.min(state.items.len());
        if let Ok(_journal) = journal {
            if let Err(error) = self.ack_range(&mut state, 0..n, &Counts::new()) {
                self.warn_io("acknowledge", &error);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The journal lock comes first, so every read-modify-write, including
    /// open-time repair, sees the checkpoint left by the last writer.
    fn lock_for_update(&self) -> (MutexGuard<'_, QueueState>, io::Result<FileLock>) {
        let journal = FileLock::lock_exclusive(&self.lock_path);
        let mut state = self.lock();
        let journal = journal.and_then(|journal| {
            self.refresh(&mut state)?;
            Ok(journal)
        });
        if let Err(error) = &journal {
            state.file_ready = false;
            self.warn_io("open for update", error);
        }
        (state, journal)
    }

    fn journal_line_limit(&self) -> usize {
        self.capacity.saturating_mul(HARD_JOURNAL_LINES_FACTOR)
    }

    fn refresh(&self, state: &mut QueueState) -> io::Result<()> {
        let stamp = journal_stamp(&self.path)?;
        if stamp.as_ref() == state.observed.as_ref().map(|journal| &journal.stamp) {
            return Ok(());
        }

        if let Some(stamp) = stamp {
            let mut file = std::fs::File::open(&self.path)?;
            if let Some(previous) = state.observed.as_ref().filter(|old| {
                state.file_ready && !state.has_buffered_offers() && stamp.extends(&old.stamp)
            }) {
                file.seek(io::SeekFrom::Start(previous.stamp.len))?;
                let tail = read_journal(&mut file)?;
                if state.apply_tail(&tail, self.capacity) {
                    state.file_ready = state.reserved_lines() <= self.journal_line_limit();
                    state.observed = Some(ObservedJournal { file, stamp });
                    return Ok(());
                }
                // A torn line, a legacy append or an inconsistent checkpoint
                // requires the same recovery as a cold open.
                state.file_ready = false;
                file.rewind()?;
            }
            let bytes = read_journal(&mut file)?;
            let mut loaded = replay(&bytes);
            let observed = ObservedJournal::new(file)?;
            state.disk_live = loaded.items.len();
            state.pending_trim = loaded.items.len().saturating_sub(self.capacity);
            loaded.items.drain(..state.pending_trim);
            state.envelope_losses = loaded.envelope_losses;
            state.capacity_shrink = loaded.capacity_shrink;
            state.legacy_shrink_pending = loaded.legacy_shrink_pending;
            state.needs_ids = loaded.needs_ids;
            state.protected = loaded
                .items
                .iter()
                .filter(|e| evicted_last(&e.envelope))
                .count();
            let previous = std::mem::replace(&mut state.items, loaded.items);
            state.offer_lines = loaded.offer_lines;
            state.ack_lines = loaded.ack_lines;
            state.header_capacity = loaded.header_capacity.unwrap_or(0);
            state.file_ready = !loaded.corrupt
                && state.pending_trim == 0
                && !state.needs_ids
                && state.header_capacity >= state.disk_live.max(1)
                && state.reserved_lines() <= self.journal_line_limit()
                && loaded.overflow.is_some();
            state.overflow = loaded
                .overflow
                .unwrap_or(0)
                .saturating_add(state.buffered_evictions);
            state.legacy_overflow_pending =
                loaded.overflow.is_none() || loaded.legacy_overflow_pending;

            // The disk owns the committed prefix. Reapply only offers whose
            // writes failed, in local order, against that authoritative queue.
            let mut buffered = previous
                .into_iter()
                .filter(|entry| entry.buffered)
                .peekable();
            if buffered.peek().is_some() {
                let on_disk: HashSet<_> = state.items.iter().map(|entry| entry.id).collect();
                for entry in buffered.filter(|entry| !on_disk.contains(&entry.id)) {
                    self.evict_if_full(state);
                    state.push_back(entry);
                }
            }
            state.observed = Some(observed);
        } else {
            // Preserve buffered records when the path is temporarily absent.
            state.file_ready = false;
            state.observed = None;
        }
        // A previous handle may have used an ordinary rename, including
        // when it has already exited. Conservatively sync after adoption.
        state.directory_sync_pending = true;
        Ok(())
    }

    fn resolve_legacy_losses(&self, state: &mut QueueState) {
        if !state.legacy_shrink_pending && !state.legacy_overflow_pending {
            return;
        }
        let Ok(counts) = self.ledger.legacy_counts() else {
            return;
        };
        if state.legacy_shrink_pending {
            let baseline = counts.get(REASON_CAPACITY_SHRINK).copied().unwrap_or(0);
            state.capacity_shrink =
                Some(state.capacity_shrink.unwrap_or(0).saturating_add(baseline));
            state.legacy_shrink_pending = false;
        }
        if state.legacy_overflow_pending {
            let baseline = counts.get(REASON_QUEUE_OVERFLOW).copied().unwrap_or(0);
            state.overflow = state.overflow.saturating_add(baseline);
            state.legacy_overflow_pending = false;
        }
        // The new absolute counts and their ownership flags must replace
        // the old deltas in the same journal header.
        state.file_ready = false;
    }

    /// A prefix acknowledgement fits in one append. A private batch adopted
    /// behind a peer prefix needs a rewrite to preserve that prefix on replay.
    fn ack_range(
        &self,
        state: &mut QueueState,
        range: std::ops::Range<usize>,
        losses: &Counts,
    ) -> io::Result<()> {
        let count = range.len();
        if count == 0 {
            return Ok(());
        }
        let protected = state
            .items
            .range(range.clone())
            .filter(|e| evicted_last(&e.envelope))
            .count();
        if state.memory_only() {
            return self.ack_private(state, range, protected, losses);
        }
        self.resolve_legacy_losses(state);
        if range.start == 0 && state.file_ready {
            let mut checkpoint = state.checkpoint();
            checkpoint.protected -= protected;
            checkpoint.bulk -= count - protected;
            // A refused offer lives only in this handle's suffix. Counting it
            // in an ack would make replay resurrect an older on-disk offer.
            for entry in state
                .items
                .range(count..)
                .rev()
                .take_while(|entry| entry.buffered)
            {
                if evicted_last(&entry.envelope) {
                    checkpoint.protected -= 1;
                } else {
                    checkpoint.bulk -= 1;
                }
            }
            let disk_live = checkpoint.bulk + checkpoint.protected;
            if disk_live == state.disk_live {
                return self.ack_private(state, range, protected, losses);
            }
            // Every append spends one of the slots reserved by an on-disk
            // occurrence. The same record commits permanent losses.
            let ack = AckRecord {
                live: checkpoint,
                envelope_losses: (!losses.is_empty())
                    .then(|| JournalLosses::advanced(state.envelope_losses.as_ref(), losses)),
            };
            let record = format!("{}\n", serde_json::json!({ ACK_KEY: ack }));
            let file = self.append(state, record.as_bytes())?;
            state.ack_lines += 1;
            state.disk_live = disk_live;
            state.buffered_evictions = 0;
            state.items.drain(..count);
            state.protected -= protected;
            if let Some(committed) = ack.envelope_losses {
                state.envelope_losses = Some(committed);
                sync_counted(&file)?;
                self.sync_directory(state)?;
            }
            if state.has_sparse_history() {
                if let Err(error) = self.rewrite(state, true) {
                    self.warn_io("compact", &error);
                }
            }
        } else {
            let start = range.start;
            let removed: Vec<_> = state.items.drain(range).collect();
            state.protected -= protected;
            let previous = state.envelope_losses.clone();
            if !losses.is_empty() {
                state.envelope_losses = Some(JournalLosses::advanced(previous.as_ref(), losses));
            }
            // Record the rename in memory before syncing its directory. Only
            // a pre-rename failure can put the removed occurrences back.
            if let Err(error) = self.replace_journal(state, !losses.is_empty()) {
                state.envelope_losses = previous;
                let suffix = state.items.split_off(start);
                state.items.extend(removed);
                state.items.extend(suffix);
                state.protected += protected;
                return Err(error);
            }
            if !losses.is_empty() {
                self.sync_directory(state)?;
            }
        }
        if !losses.is_empty() {
            if let Some(committed) = &state.envelope_losses {
                self.ledger.mirror_journal(committed, || Ok(()));
            }
        }
        Ok(())
    }

    // No on-disk occurrence changes. A writable ledger suffices even when
    // the journal has no room or its first write failed. Once the ledger is
    // replaced, update memory before any fallible directory sync.
    fn ack_private(
        &self,
        state: &mut QueueState,
        range: std::ops::Range<usize>,
        protected: usize,
        losses: &Counts,
    ) -> io::Result<()> {
        let committed = self.commit_private_losses(state, losses)?;
        state.items.drain(range);
        state.protected -= protected;
        if committed {
            self.ledger.sync_parent()?;
        }
        Ok(())
    }

    /// Transfer losses to the ledger only after its rename succeeds. A later
    /// journal checkpoint then excludes the delta the ledger already owns.
    fn commit_private_losses(&self, state: &mut QueueState, losses: &Counts) -> io::Result<bool> {
        let evictions = state.buffered_evictions;
        if evictions == 0 && losses.is_empty() {
            return Ok(false);
        }
        self.ledger.record_private(evictions, losses)?;
        state.overflow = state.overflow.saturating_sub(evictions);
        state.buffered_evictions = 0;
        Ok(true)
    }

    fn append(&self, state: &mut QueueState, line: &[u8]) -> io::Result<std::fs::File> {
        let appended = (|| {
            let mut file = std::fs::OpenOptions::new().append(true).open(&self.path)?;
            let written = write_counted(&mut file, line);
            // Recognize a partial local write so a retry still uses our
            // in-memory records instead of treating it as a foreign write.
            if let (Some(observed), Ok(metadata)) = (&mut state.observed, file.metadata()) {
                observed.stamp = JournalStamp::from(&metadata);
            }
            written?;
            Ok(file)
        })();
        if appended.is_err() {
            state.file_ready = false;
        }
        appended
    }

    /// Compact the file to exactly the in-memory queue: the fallback of a
    /// distrusted journal on an ack, and [`Self::retain`].
    fn persist(&self, state: &mut QueueState) {
        self.resolve_legacy_losses(state);
        if let Err(error) = self.rewrite(state, false) {
            self.warn_io("rewrite", &error);
        }
    }

    /// Record a replacement immediately after rename, so a directory-sync
    /// failure keeps that sync pending even when the file itself is ready.
    fn rewrite(&self, state: &mut QueueState, durable: bool) -> io::Result<()> {
        self.replace_journal(state, durable)?;
        if durable {
            self.sync_directory(state)?;
        }
        Ok(())
    }

    fn replace_journal(&self, state: &mut QueueState, durable: bool) -> io::Result<()> {
        let mut legacy_shrink_pending = state.legacy_shrink_pending;
        let capacity_shrink = if state.pending_trim == 0 {
            state.capacity_shrink
        } else {
            let baseline = match state.capacity_shrink {
                Some(count) => count,
                None => self
                    .ledger
                    .legacy_counts()
                    .map(|counts| counts.get(REASON_CAPACITY_SHRINK).copied().unwrap_or(0))
                    .unwrap_or_else(|_| {
                        legacy_shrink_pending = true;
                        0
                    }),
            };
            Some(baseline.saturating_add(state.pending_trim as u64))
        };
        let header = JournalHeader {
            capacity: self.capacity,
            envelope_losses: state.envelope_losses.clone(),
            overflow: Some(state.overflow),
            capacity_shrink,
            legacy_shrink_pending,
            legacy_overflow_pending: state.legacy_overflow_pending,
        };
        let (bytes, observed) = persist_to(&self.path, &state.items, header, durable)?;
        state.capacity_shrink = capacity_shrink;
        state.legacy_shrink_pending = legacy_shrink_pending;
        state.pending_trim = 0;
        state.buffered_evictions = 0;
        state.needs_ids = false;
        for entry in &mut state.items {
            entry.buffered = false;
        }
        state.offer_lines = state.items.len();
        state.header_capacity = self.capacity;
        state.ack_lines = 0;
        state.disk_live = state.items.len();
        state.file_ready = true;
        state.directory_sync_pending = true;
        state.rewrites += 1;
        state.rewrite_bytes += u64::try_from(bytes).unwrap_or(u64::MAX);
        state.observed = Some(observed);
        Ok(())
    }

    fn sync_directory(&self, state: &mut QueueState) -> io::Result<()> {
        if state.directory_sync_pending {
            sync_parent(&self.path)?;
            state.directory_sync_pending = false;
        }
        Ok(())
    }

    fn warn_io(&self, operation: &str, error: &io::Error) {
        log::warn!("observability: failed to {operation} queue {}: {error}", self.path.display());
    }
}

/// The collector/backfill/tracing push surface every envelope producer writes
/// through (Issue #8756). Before the multi-exporter fan-out each producer held
/// a `&DurableQueue`; now the same call sites write through this trait so the
/// single-sink and N-sink topologies share one producer path — `DurableQueue`
/// implements it directly (one sink) and [`FanoutQueue`] fans each offer out
/// to N per-exporter queues.
pub trait QueueSink: Send + Sync {
    /// Best-effort enqueue: a persistence failure is logged and swallowed by
    /// the implementation, never blocking the caller.
    fn offer(&self, envelope: TelemetryEnvelope);

    /// Durable enqueue for terminal records the caller may destroy its
    /// context for immediately after (trace spans): the queue file and its
    /// directory must reach stable storage before returning `Ok(())`.
    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()>;

    /// Bounded admission for bulk journal replay (#11115). Unlike
    /// [`Self::offer_durable`] this must never evict already-queued records:
    /// a sink at its backfill limit answers [`Admission::Deferred`] and the
    /// caller leaves the record behind its persisted cursor. The default
    /// (for sinks with no capacity notion) is an unconditional durable offer.
    fn offer_backfill(&self, envelope: TelemetryEnvelope) -> std::io::Result<Admission> {
        self.offer_durable(envelope).map(|()| Admission::Admitted)
    }

    /// How many more backfill offers the sink would admit right now (#13688),
    /// or `None` for a sink with no capacity notion. The export pass uses it
    /// to split one pass's admission between its fast and bulk lanes.
    fn backfill_headroom(&self) -> Option<usize> {
        None
    }
}

impl QueueSink for DurableQueue {
    fn offer(&self, envelope: TelemetryEnvelope) {
        self.push(envelope);
    }

    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        self.push_durable(envelope)
    }

    fn offer_backfill(&self, envelope: TelemetryEnvelope) -> std::io::Result<Admission> {
        self.push_bounded(envelope)
    }

    fn backfill_headroom(&self) -> Option<usize> {
        Some(backfill_limit(self.capacity).saturating_sub(self.lock().items.len()))
    }
}

/// The multi-exporter fan point (Issue #8756): every offered envelope is
/// cloned into **each** per-exporter [`DurableQueue`], and each queue keeps a
/// fully independent drain/retry state — a stopped sink's backlog never holds
/// or re-sends a healthy sink's records, and vice versa.
pub struct FanoutQueue {
    queues: Vec<Arc<DurableQueue>>,
}

impl FanoutQueue {
    /// Fan offers out to `queues` in the given (config) order.
    #[must_use]
    pub fn new(queues: Vec<Arc<DurableQueue>>) -> Self {
        FanoutQueue { queues }
    }

    /// The per-exporter queues being fanned out to, in config order.
    #[must_use]
    pub fn queues(&self) -> &[Arc<DurableQueue>] {
        &self.queues
    }
}

impl QueueSink for FanoutQueue {
    fn offer(&self, envelope: TelemetryEnvelope) {
        for queue in &self.queues {
            queue.push(envelope.clone());
        }
    }

    /// Offers to every queue; the first persistence failure aborts the
    /// remaining fan-out and surfaces (`Err`) so the caller retains its
    /// recovery context — queues already offered keep their records, which is
    /// the same partial-write shape a single failing [`DurableQueue`] leaves.
    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        for queue in &self.queues {
            queue.push_durable(envelope.clone())?;
        }
        Ok(())
    }

    /// The tightest member queue's headroom (an offer needs room in all).
    fn backfill_headroom(&self) -> Option<usize> {
        self.queues
            .iter()
            .filter_map(|queue| queue.backfill_headroom())
            .min()
    }

    /// All-or-defer across unequal queues (#11115). Every queue's lock is
    /// taken first, in config order, and held through the checks and the
    /// pushes, so no producer can fill a queue between its check and its push
    /// and the push never evicts. Every queue is checked (no short-circuit:
    /// each saturated exporter counts its own deferral, so pressure is
    /// attributed per exporter), and the record is pushed only when **all**
    /// have room.
    ///
    /// Lock order is safe: `FanoutQueue` is the only holder of more than one
    /// queue lock, it always locks in config order, and a queue listed twice
    /// is locked (and offered) once.
    ///
    /// A persistence failure on a later queue still leaves earlier queues
    /// holding the record while the caller's cursor does not advance; the
    /// retry re-offers it, so delivery is at-least-once (a duplicate, never
    /// an omission).
    fn offer_backfill(&self, envelope: TelemetryEnvelope) -> std::io::Result<Admission> {
        // Acquire distinct journals in path order across every fanout.
        // Persist in exporter order, preserving partial-failure semantics.
        let mut queues: Vec<_> = self.queues.iter().enumerate().collect();
        queues.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path));
        queues.dedup_by(|(_, a), (_, b)| a.path == b.path);
        let mut locked: Vec<_> = queues
            .into_iter()
            .map(|(index, queue)| (index, queue, queue.lock_for_update()))
            .collect();
        let mut all_have_room = true;
        for (_, queue, (state, _journal)) in &mut locked {
            all_have_room &= queue.backfill_room_locked(state);
        }
        if !all_have_room {
            return Ok(Admission::Deferred);
        }
        locked.sort_by_key(|(index, _, _)| *index);
        for (_, queue, (state, journal)) in &mut locked {
            journal
                .as_ref()
                .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
            queue.enqueue_bounded_locked(state, envelope.clone())?;
        }
        Ok(Admission::Admitted)
    }
}

/// What replay found in a journal.
#[derive(Default)]
struct Loaded {
    envelope_losses: Option<JournalLosses>,
    needs_ids: bool,
    capacity_shrink: Option<u64>,
    legacy_shrink_pending: bool,
    items: VecDeque<QueueEntry>,
    offer_lines: usize,
    ack_lines: usize,
    header_capacity: Option<usize>,
    overflow: Option<u64>,
    legacy_overflow_pending: bool,
    corrupt: bool,
}

#[derive(Default, Deserialize)]
struct OfferMetadata {
    #[serde(default)]
    loom_queue_id: Uuid,
    loom_queue_live: Option<Checkpoint>,
}

#[derive(Deserialize)]
enum Control {
    #[serde(rename = "loom_queue_header")]
    Header(JournalHeader),
    #[serde(rename = "loom_queue_ack")]
    Ack(AckRecord),
}

/// Decode each line independently. Even a complete JSON value needs a
/// terminating newline before either append path can safely reuse the file.
fn replay(bytes: &[u8]) -> Loaded {
    let mut loaded = Loaded {
        corrupt: !bytes.is_empty() && !bytes.ends_with(b"\n"),
        ..Loaded::default()
    };
    let mut remaining: Option<Checkpoint> = None;
    let mut legacy_suffix = VecDeque::new();
    // From the end, take the newest N of each priority directly, even if
    // an earlier ack was damaged. push_front restores their FIFO order.
    for line in bytes
        .rsplit(|&b| b == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
    {
        if let Ok(envelope) = serde_json::from_slice::<TelemetryEnvelope>(line) {
            let metadata: OfferMetadata = serde_json::from_slice(line).unwrap_or_else(|_| {
                loaded.corrupt = true;
                OfferMetadata::default()
            });
            remaining = remaining.or(metadata.loom_queue_live);
            let item = QueueEntry {
                envelope,
                id: metadata.loom_queue_id,
                buffered: false,
            };
            loaded.offer_lines += 1;
            if let Some(counts) = &mut remaining {
                let left = if evicted_last(&item.envelope) {
                    &mut counts.protected
                } else {
                    &mut counts.bulk
                };
                if *left == 0 {
                    continue;
                }
                *left -= 1;
                loaded.items.push_front(item);
            } else {
                legacy_suffix.push_front(item);
            }
        } else {
            match serde_json::from_slice(line) {
                Ok(Control::Header(header)) => {
                    loaded.envelope_losses = loaded.envelope_losses.or(header.envelope_losses);
                    loaded.header_capacity = Some(header.capacity);
                    loaded.overflow = header.overflow;
                    loaded.capacity_shrink = header.capacity_shrink;
                    loaded.legacy_shrink_pending = header.legacy_shrink_pending;
                    loaded.legacy_overflow_pending = header.legacy_overflow_pending;
                }
                Ok(Control::Ack(ack)) => {
                    loaded.envelope_losses = loaded.envelope_losses.or(ack.envelope_losses);
                    loaded.ack_lines += 1;
                    remaining = remaining.or(Some(ack.live));
                }
                Err(_) => loaded.corrupt = true,
            }
        }
    }
    if let Some(counts) = remaining {
        loaded.overflow = Some(counts.overflow);
    }
    // A bare offer after the newest checkpoint is an operation on its live
    // queue. With no checkpoint this also replays legacy journals and compact
    // snapshots. Only migrated journals own the resulting overflow count.
    let capacity = loaded.header_capacity.unwrap_or(usize::MAX).max(1);
    for entry in legacy_suffix {
        if evict_oldest_bulk(&mut loaded.items, capacity).is_some() {
            loaded.overflow = loaded.overflow.map(|count| count.saturating_add(1));
        }
        loaded.items.push_back(entry);
    }
    for entry in &mut loaded.items {
        if entry.id.is_nil() {
            entry.id = Uuid::new_v4();
            loaded.needs_ids = true;
        }
    }
    loaded
}

fn read_journal(file: &mut std::fs::File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    #[cfg(test)]
    tests::BYTES_READ.with(|total| total.set(total.get() + bytes.len()));
    Ok(bytes)
}

/// Write `bytes`, counting them under test so the regression test can assert
/// the per-enqueue write cost without relying on wall time.
fn write_counted(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    tests::BYTES_WRITTEN.with(|total| total.set(total.get() + bytes.len()));
    file.write_all(bytes)
}

/// `file.sync_all()`, counted under test so the regression test can state the
/// sync cost of a path (file and directory syncs alike) without strace.
fn sync_counted(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(test)]
    tests::SYNCS.with(|total| total.set(total.get() + 1));
    file.sync_all()
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_PARENT_SYNC.with(|fail| fail.replace(false)) {
        return Err(io::Error::other("injected queue directory sync failure"));
    }
    sync_counted(&std::fs::File::open(journal_parent(path))?)
}

/// Atomically replace the journal with its header and live items. Sync the
/// new file before rename for a durable write. The caller syncs the directory
/// after recording that the rename succeeded.
fn persist_to(
    path: &Path,
    items: &VecDeque<QueueEntry>,
    header: JournalHeader,
    sync_file: bool,
) -> io::Result<(usize, ObservedJournal)> {
    std::fs::create_dir_all(journal_parent(path))?;
    let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    let mut buffer = serde_json::to_vec(&serde_json::json!({ HEADER_KEY: header }))?;
    buffer.push(b'\n');
    for item in items {
        if header.overflow.is_some() {
            serde_json::to_writer(&mut buffer, &item.journal_offer(None))?;
        } else {
            serde_json::to_writer(&mut buffer, &item.envelope)?;
        }
        buffer.push(b'\n');
    }
    let mut file = std::fs::File::create(&temporary)?;
    write_counted(&mut file, &buffer)?;
    if sync_file {
        sync_counted(&file)?;
    }
    let observed = ObservedJournal::new(file)?;
    std::fs::rename(temporary, path)?;
    Ok((buffer.len(), observed))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::observability::loss_ledger::{ledger_persists, reset_ledger_persists};
    use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceContext};
    use crate::telemetry::{RepoVisibility, SweepStartedRecord, TelemetryRecord};
    use serial_test::serial;
    use std::cell::Cell;
    use std::sync::TryLockError;
    use tempfile::tempdir;

    thread_local! {
        /// Test hook fired on the bounded path after the limit check and
        /// before the enqueue (#11115) — i.e. exactly where a racing producer
        /// used to slip in. Thread-local so parallel tests never see it.
        static BOUNDED_ADMIT_PROBE: Cell<Option<fn(&DurableQueue)>> = const { Cell::new(None) };
        static BOUNDED_ADMIT_PROBE_CALLS: Cell<usize> = const { Cell::new(0) };
        pub(super) static BYTES_READ: Cell<usize> = const { Cell::new(0) };
        /// Bytes written to queue files by this thread (#11137 regression seam).
        pub(super) static BYTES_WRITTEN: Cell<usize> = const { Cell::new(0) };
        /// Journal file and directory syncs by this thread (#16738 seam).
        pub(super) static SYNCS: Cell<usize> = const { Cell::new(0) };
        pub(super) static FAIL_PARENT_SYNC: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn run_bounded_admit_probe(queue: &DurableQueue) {
        if let Some(probe) = BOUNDED_ADMIT_PROBE.with(Cell::get) {
            BOUNDED_ADMIT_PROBE_CALLS.with(|calls| calls.set(calls.get() + 1));
            probe(queue);
        }
    }

    /// Arms a probe asserting that, between the limit check and the enqueue,
    /// the queue lock is still held: any other producer's `push` would block
    /// rather than fill the queue in the gap.
    fn arm_lock_held_probe() {
        fn assert_lock_held(queue: &DurableQueue) {
            assert!(
                matches!(queue.state.try_lock(), Err(TryLockError::WouldBlock)),
                "bounded admission released the queue lock between check and enqueue"
            );
        }
        BOUNDED_ADMIT_PROBE.with(|probe| probe.set(Some(assert_lock_held)));
        BOUNDED_ADMIT_PROBE_CALLS.with(|calls| calls.set(0));
    }

    fn disarm_probe() -> usize {
        BOUNDED_ADMIT_PROBE.with(|probe| probe.set(None));
        BOUNDED_ADMIT_PROBE_CALLS.with(Cell::get)
    }

    fn issues(queue: &DurableQueue) -> Vec<u32> {
        queue
            .peek_batch(usize::MAX)
            .iter()
            .map(|e| match &e.record {
                TelemetryRecord::SweepStarted(r) => r.issue,
                other => panic!("unexpected record {other:?}"),
            })
            .collect()
    }

    /// #12094: `fleet.state`, `pr.resolved`, `eta.stage_outcome` and
    /// `pass.summary` left the registry. An older daemon's spool can still hold
    /// them; they are skipped on load (never a decode error that loses the
    /// neighbouring records) and rewritten away on the next open.
    #[test]
    fn a_retired_kind_in_an_old_spool_is_skipped_not_fatal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let valid = |n| serde_json::to_string(&envelope(n)).unwrap();
        let mut retired = serde_json::to_value(envelope(2)).unwrap();
        for kind in [
            "fleet.state",
            "pr.resolved",
            "eta.stage_outcome",
            "pass.summary",
        ] {
            retired["record"] = serde_json::json!({ "kind": kind, "repo": "o/r" });
            assert!(
                serde_json::from_value::<TelemetryEnvelope>(retired.clone()).is_err(),
                "{kind} must no longer decode as a registered kind"
            );
        }
        let retired_line = serde_json::to_string(&retired).unwrap();
        std::fs::write(&path, format!("{}\n{retired_line}\n{}\n", valid(1), valid(3))).unwrap();

        let queue = DurableQueue::open(path.clone(), 8);
        assert_eq!(issues(&queue), vec![1, 3]);
        queue.push(envelope(4));
        assert_eq!(issues(&queue), vec![1, 3, 4]);
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert!(!rewritten.contains("eta.stage_outcome"), "{rewritten}");
    }

    #[test]
    fn bounded_check_and_enqueue_share_one_lock_hold() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 8);
        for i in 1..=5 {
            queue.push(envelope(i));
        }
        arm_lock_held_probe();
        let admission = queue.push_bounded(envelope(100)).unwrap();
        assert_eq!(disarm_probe(), 1, "probe must fire between check and enqueue");
        assert_eq!(admission, Admission::Admitted);
        assert_eq!(queue.dropped_total(), 0);
    }

    #[test]
    fn reviewer_interleaving_never_evicts_on_backfill() {
        // Capacity 8, limit 6, depth 5: the judge's #11115 interleaving.
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 8);
        for i in 1..=5 {
            queue.push(envelope(i));
        }
        assert_eq!(queue.push_bounded(envelope(100)).unwrap(), Admission::Admitted);
        // Ordinary producers fill the headroom to capacity without evicting.
        queue.push(envelope(6));
        queue.push(envelope(7));
        assert_eq!(queue.len(), 8);
        assert_eq!(queue.dropped_total(), 0);
        // Backfill at hard capacity defers; it must not take the eviction branch.
        assert_eq!(queue.push_bounded(envelope(101)).unwrap(), Admission::Deferred);
        assert_eq!(queue.dropped_total(), 0, "bounded push evicted at capacity");
        assert_eq!(issues(&queue), vec![1, 2, 3, 4, 5, 100, 6, 7]);
        // Ordinary push still drops oldest.
        queue.push(envelope(8));
        assert_eq!(queue.dropped_total(), 1);
        assert_eq!(issues(&queue)[0], 2);
    }

    #[test]
    fn bounded_push_never_evicts_at_any_depth() {
        let dir = tempdir().unwrap();
        for depth in 0..=8u32 {
            let queue = DurableQueue::open(dir.path().join(format!("q{depth}.jsonl")), 8);
            for i in 0..depth {
                queue.push(envelope(i));
            }
            let before = issues(&queue);
            let admission = queue.push_bounded(envelope(999)).unwrap();
            assert_eq!(queue.dropped_total(), 0, "depth {depth}");
            assert_eq!(&issues(&queue)[..before.len()], &before[..], "depth {depth}");
            let expect = if depth < 6 {
                Admission::Admitted
            } else {
                Admission::Deferred
            };
            assert_eq!(admission, expect, "depth {depth}");
        }
    }

    #[test]
    fn concurrent_bounded_callers_cannot_overshoot_the_limit() {
        let dir = tempdir().unwrap();
        let queue = Arc::new(DurableQueue::open(dir.path().join("q.jsonl"), 8));
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16u32)
            .map(|i| {
                let queue = Arc::clone(&queue);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    queue.push_bounded(envelope(i)).unwrap()
                })
            })
            .collect();
        let admitted = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|a| *a == Admission::Admitted)
            .count();
        assert_eq!(admitted, 6, "exactly backfill_limit(8) offers admitted");
        assert_eq!(queue.len(), 6);
        assert_eq!(queue.dropped_total(), 0);
        assert_eq!(queue.deferred_total(), 10);
    }

    #[test]
    fn fanout_backfill_holds_every_queue_lock_through_enqueue() {
        let dir = tempdir().unwrap();
        let a = Arc::new(DurableQueue::open(dir.path().join("q.a.jsonl"), 8));
        let b = Arc::new(DurableQueue::open(dir.path().join("q.b.jsonl"), 4));
        let fanout = FanoutQueue::new(vec![a.clone(), b.clone()]);
        arm_lock_held_probe();
        assert_eq!(fanout.offer_backfill(envelope(1)).unwrap(), Admission::Admitted);
        assert_eq!(disarm_probe(), 2, "probe fires once per queue");
        // Smaller queue reaches its limit (3) first: all-or-defer, no eviction.
        fanout.offer_backfill(envelope(2)).unwrap();
        fanout.offer_backfill(envelope(3)).unwrap();
        assert_eq!(fanout.offer_backfill(envelope(4)).unwrap(), Admission::Deferred);
        assert_eq!((a.len(), b.len()), (3, 3));
        assert_eq!((a.dropped_total(), b.dropped_total()), (0, 0));
        assert_eq!((a.deferred_total(), b.deferred_total()), (0, 1));
    }

    #[test]
    fn fanout_backfill_with_a_repeated_queue_does_not_deadlock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.a.jsonl");
        let a = Arc::new(DurableQueue::open(path.clone(), 8));
        let other_handle = Arc::new(DurableQueue::open(path.clone(), 8));
        let fanout = FanoutQueue::new(vec![a.clone(), a.clone(), other_handle]);
        assert_eq!(fanout.offer_backfill(envelope(1)).unwrap(), Admission::Admitted);
        assert_eq!(issues(&DurableQueue::open(path, 8)), [1]);
    }

    #[test]
    fn fanout_backfill_persist_failure_is_at_least_once() {
        let dir = tempdir().unwrap();
        let ok = Arc::new(DurableQueue::open(dir.path().join("q.https.jsonl"), 8));
        let bad_path = dir.path().join("not-a-file");
        std::fs::create_dir_all(&bad_path).unwrap();
        let bad = Arc::new(DurableQueue::open(bad_path, 8));
        let fanout = FanoutQueue::new(vec![ok.clone(), bad]);
        // Err: the caller keeps its cursor and retries; the earlier queue
        // already holds the record, so the retry yields a duplicate there,
        // never an omission.
        assert!(fanout.offer_backfill(envelope(1)).is_err());
        assert_eq!(ok.len(), 1);
        assert_eq!(ok.dropped_total(), 0);
    }

    fn envelope(issue: u32) -> TelemetryEnvelope {
        TelemetryEnvelope::new(
            "host-test",
            TelemetryRecord::SweepStarted(SweepStartedRecord {
                story_points: None,
                repo: "rjwalters/loom".to_string(),
                visibility: RepoVisibility::Public,
                issue,
                sweep_id: format!("sweep-issue-{issue}-0"),
                started_at: chrono::Utc::now(),
                facts: Default::default(),
            }),
        )
    }

    #[test]
    fn snapshot_ack_survives_capacity_eviction_and_identical_new_payloads() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 2);
        let first = envelope(1);
        let second = envelope(2);
        queue.push(first.clone());
        queue.push(second.clone());
        let snapshot = queue.peek_snapshot(2);
        queue.push(second.clone()); // evicts first; identical to an in-flight record
        queue.ack_snapshot(&snapshot, 2);
        assert_eq!(queue.peek_batch(2), vec![second.clone()]);
        queue.ack_snapshot(&snapshot, 2); // replayed acknowledgment is idempotent
        assert_eq!(queue.peek_batch(2), vec![second.clone()]);
        let snapshot = queue.peek_snapshot(1);
        queue.push(first.clone());
        queue.push(second.clone()); // evicts every record in snapshot
        queue.ack_snapshot(&snapshot, 1);
        assert_eq!(queue.peek_batch(2), vec![first, second]);
    }

    #[test]
    fn push_and_peek_round_trips_in_order() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 10);
        queue.push(envelope(1));
        queue.push(envelope(2));
        queue.push(envelope(3));
        assert_eq!(queue.len(), 3);
        let batch = queue.peek_batch(2);
        assert_eq!(batch.len(), 2);
        match &batch[0].record {
            TelemetryRecord::SweepStarted(r) => assert_eq!(r.issue, 1),
            other => panic!("unexpected record {other:?}"),
        }
        // peek does not remove.
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn ack_removes_only_the_front_n() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 10);
        for i in 1..=3 {
            queue.push(envelope(i));
        }
        queue.ack(2);
        assert_eq!(queue.len(), 1);
        let remaining = queue.peek_batch(10);
        match &remaining[0].record {
            TelemetryRecord::SweepStarted(r) => assert_eq!(r.issue, 3),
            other => panic!("unexpected record {other:?}"),
        }
    }

    #[test]
    fn ack_clamps_to_queue_length() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 10);
        queue.push(envelope(1));
        queue.ack(100); // must not panic
        assert!(queue.is_empty());
    }

    #[test]
    fn kind_histogram_names_what_fills_the_queue() {
        let items = (1..=3).map(envelope).map(QueueEntry::new).collect();
        assert_eq!(kind_histogram(&items), "sweep.started=3");
        assert_eq!(kind_histogram(&VecDeque::new()), "");
    }

    #[test]
    fn bounded_capacity_drops_oldest_and_counts_it() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 2);
        queue.push(envelope(1));
        queue.push(envelope(2));
        queue.push(envelope(3)); // over capacity: drops issue 1
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped_total(), 1);
        assert_eq!(
            queue.dropped_by_reason(),
            std::collections::BTreeMap::from([("queue_overflow".to_string(), 1)])
        );
        let batch = queue.peek_batch(10);
        match &batch[0].record {
            TelemetryRecord::SweepStarted(r) => assert_eq!(r.issue, 2),
            other => panic!("unexpected record {other:?}"),
        }
        queue.push(envelope(4));
        queue.push(envelope(5));
        assert_eq!(queue.dropped_total(), 3, "never grows unbounded — every overflow is counted");
        assert_eq!(queue.len(), 2);
        // The count is durable (Issue #11527): a reopen over the same files
        // sees the same ledger, it does not restart at 0.
        let reopened = DurableQueue::open(dir.path().join("q.jsonl"), 2);
        assert_eq!(reopened.dropped_total(), 3);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&3));
    }

    fn span_envelope(name: SpanName) -> TelemetryEnvelope {
        let now = chrono::Utc::now();
        TelemetryEnvelope::new(
            "host-test",
            TelemetryRecord::Span(SpanRecord {
                context: TraceContext::root(true),
                parent_span_id: None,
                name,
                started_at: now,
                ended_at: now,
                status: SpanStatus::Ok,
                attributes: Default::default(),
                events: Vec::new(),
                links: Vec::new(),
            }),
        )
    }

    /// The names of the queued spans, front to back.
    fn span_names(queue: &DurableQueue) -> Vec<SpanName> {
        queue
            .peek_batch(usize::MAX)
            .iter()
            .filter_map(|e| match &e.record {
                TelemetryRecord::Span(span) => Some(span.name),
                _ => None,
            })
            .collect()
    }

    /// The issue numbers of the queued `sweep.started` records, front to
    /// back; other kinds are skipped.
    fn queued_issues(queue: &DurableQueue) -> Vec<u32> {
        queue
            .peek_batch(usize::MAX)
            .iter()
            .filter_map(|e| match &e.record {
                TelemetryRecord::SweepStarted(r) => Some(r.issue),
                _ => None,
            })
            .collect()
    }

    /// #13538: bulk per-tick kinds fill the queue, and plain drop-oldest took
    /// the role outcome/usage spans queued ahead of them. The oldest bulk
    /// record goes instead, wherever the role spans sit.
    #[test]
    fn overflow_evicts_the_oldest_bulk_record_and_every_role_span_survives() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 8);
        let roles = [
            SpanName::RoleAttempt,
            SpanName::RuntimeRun,
            SpanName::RuntimeUsage,
            SpanName::DispatchStep,
        ];
        queue.push(span_envelope(roles[0]));
        queue.push(envelope(1));
        queue.push(envelope(2));
        queue.push(span_envelope(roles[1]));
        queue.push(envelope(3));
        queue.push(span_envelope(roles[2]));
        queue.push(envelope(4));
        queue.push(envelope(5));
        assert_eq!(queue.len(), 8, "full");
        // A role span arriving through the journal backfill (the durable
        // path) makes room by evicting the oldest bulk record, not the
        // role span at the front.
        queue.push_durable(span_envelope(roles[3])).unwrap();
        assert_eq!(queue.dropped_total(), 1);
        assert_eq!(queued_issues(&queue), vec![2, 3, 4, 5]);
        assert_eq!(span_names(&queue), roles);
        // Bulk keeps coming: the next-oldest bulk record goes each time.
        for n in 6..=9 {
            queue.push(envelope(n));
        }
        assert_eq!(queue.dropped_total(), 5);
        assert_eq!(queued_issues(&queue), vec![6, 7, 8, 9]);
        assert_eq!(span_names(&queue), roles);
    }

    #[test]
    fn only_role_outcome_and_usage_spans_are_evicted_last() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 3);
        queue.push(span_envelope(SpanName::RoleAttempt));
        queue.push(span_envelope(SpanName::GithubInvoke));
        queue.push(span_envelope(SpanName::Tool));
        queue.push(span_envelope(SpanName::DispatchStep));
        assert_eq!(
            span_names(&queue),
            vec![
                SpanName::RoleAttempt,
                SpanName::Tool,
                SpanName::DispatchStep
            ]
        );
        assert_eq!(queue.dropped_total(), 1);
    }

    /// A queue holding only role spans must still make room: its oldest span
    /// goes, and the loss is counted like any other.
    #[test]
    fn a_queue_of_only_role_spans_still_evicts_the_oldest() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 3);
        queue.push(span_envelope(SpanName::RoleAttempt));
        queue.push(span_envelope(SpanName::RuntimeRun));
        queue.push(span_envelope(SpanName::RuntimeUsage));
        queue.push(span_envelope(SpanName::DispatchStep));
        assert_eq!(queue.len(), 3, "eviction must never block the push");
        assert_eq!(queue.dropped_total(), 1);
        assert_eq!(queue.dropped_by_reason().get("queue_overflow"), Some(&1));
        assert_eq!(
            span_names(&queue),
            vec![
                SpanName::RuntimeRun,
                SpanName::RuntimeUsage,
                SpanName::DispatchStep
            ]
        );
    }

    /// The exporter's in-flight batch is still acked exactly after a victim
    /// is taken from behind it: what was sent leaves, what was not stays.
    #[test]
    fn snapshot_ack_is_exact_after_a_middle_eviction() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 4);
        queue.push(span_envelope(SpanName::RoleAttempt));
        for n in 1..=3 {
            queue.push(envelope(n));
        }
        let snapshot = queue.peek_snapshot(4);
        queue.push(envelope(4)); // evicts issue 1, behind the protected span
        queue.ack_snapshot(&snapshot, 4);
        assert_eq!(span_names(&queue), Vec::new());
        assert_eq!(queued_issues(&queue), vec![4]);
    }

    #[test]
    fn exporter_reported_losses_land_in_the_ledger_by_reason() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 10);
        queue.record_losses(&std::collections::BTreeMap::from([
            ("status_400".to_string(), 2),
            ("receiver_rejected".to_string(), 5),
        ]));
        assert_eq!(queue.dropped_total(), 7, "total = the sum over reasons");
        assert_eq!(queue.dropped_by_reason().get("status_400"), Some(&2));
        let reopened = DurableQueue::open(path, 10);
        assert_eq!(reopened.dropped_by_reason().get("status_400"), Some(&2));
        assert_eq!(reopened.dropped_by_reason().get("receiver_rejected"), Some(&5));
        assert_eq!(reopened.dropped_total(), 7);
    }

    fn rejected_log_record() -> crate::observability::exporter::BatchOutcome {
        use crate::observability::exporter::{BatchOutcome, SignalCounts};
        BatchOutcome {
            acknowledged: 1,
            signals: [(
                "log_records".into(),
                SignalCounts {
                    rejected: 1,
                    ..Default::default()
                },
            )]
            .into(),
            ..BatchOutcome::default()
        }
    }

    #[tokio::test]
    async fn an_unrecorded_receiver_loss_leaves_the_prefix_retryable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        queue.push_durable(envelope(1)).unwrap();
        let batch = queue.sender_snapshot(1).await.unwrap();
        let ledger = loss_ledger_path(&path);
        let receipts = ledger.with_added_extension("pending");
        std::fs::write(&receipts, b"blocked").unwrap();
        std::fs::create_dir(&ledger).unwrap();
        assert!(queue
            .finish_export(&batch, &rejected_log_record())
            .await
            .is_err());
        assert_eq!(issues(&DurableQueue::open(path.clone(), 8)), [1]);
        std::fs::remove_dir(&ledger).unwrap();
        std::fs::remove_file(receipts).unwrap();
        assert_eq!(queue.sender_snapshot(1).await.unwrap().ids, batch.ids);
        assert_eq!(DurableQueue::open(path, 8).dropped_by_reason()["receiver_rejected"], 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_receiver_rejections_survive_failed_journal_settlement() {
        const SENDERS: usize = 12;
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        DurableQueue::open(path.clone(), 8)
            .push_durable(envelope(1))
            .unwrap();
        let mut handles = Vec::new();
        for _ in 0..SENDERS {
            let queue = DurableQueue::open(path.clone(), 8);
            let snapshot = queue.try_peek_snapshot(1).unwrap();
            handles.push((queue, snapshot));
        }
        let lock = journal_lock_path(&path);
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        let start = Arc::new(tokio::sync::Barrier::new(SENDERS));
        let mut senders = tokio::task::JoinSet::new();
        for (queue, snapshot) in handles {
            let start = start.clone();
            senders.spawn(async move {
                start.wait().await;
                assert!(queue
                    .finish_export(&snapshot, &rejected_log_record())
                    .await
                    .is_err());
            });
        }
        while let Some(result) = senders.join_next().await {
            result.unwrap();
        }
        std::fs::remove_dir(lock).unwrap();
        let reopened = DurableQueue::open(path, 8);
        assert_eq!(issues(&reopened), [1]);
        assert_eq!(reopened.dropped_by_reason()["receiver_rejected"], u64_of(SENDERS));
    }

    #[test]
    fn survives_reopen_across_a_simulated_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 10);
            queue.push(envelope(1));
            queue.push(envelope(2));
        }
        // Fresh queue instance over the same path — simulates a daemon
        // restart across host sleep/idle-shutdown (#4467/#4697).
        let reopened = DurableQueue::open(path, 10);
        assert_eq!(reopened.len(), 2);
        let batch = reopened.peek_batch(10);
        match &batch[0].record {
            TelemetryRecord::SweepStarted(r) => assert_eq!(r.issue, 1),
            other => panic!("unexpected record {other:?}"),
        }
    }

    #[test]
    fn missing_file_opens_as_an_empty_queue() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("does-not-exist.jsonl"), 10);
        assert!(queue.is_empty());
        assert_eq!(queue.dropped_total(), 0);
    }

    #[test]
    fn shrunk_capacity_on_reopen_drops_from_the_front() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 10);
            for i in 1..=5 {
                queue.push(envelope(i));
            }
        }
        let reopened = DurableQueue::open(path, 2);
        assert_eq!(reopened.len(), 2);
        let batch = reopened.peek_batch(10);
        match &batch[0].record {
            TelemetryRecord::SweepStarted(r) => assert_eq!(r.issue, 4),
            other => panic!("unexpected record {other:?}"),
        }
        // The front-trim is a counted, durable loss (Issue #11527).
        assert_eq!(reopened.dropped_total(), 3);
        assert_eq!(reopened.dropped_by_reason().get("capacity_shrink"), Some(&3));
        let reopened_again = DurableQueue::open(dir.path().join("q.jsonl"), 2);
        assert_eq!(
            reopened_again.dropped_by_reason().get("capacity_shrink"),
            Some(&3),
            "no double count on a second reopen at the same capacity"
        );
    }

    #[test]
    fn durable_enqueue_write_cost_is_o_of_k_not_k_times_capacity() {
        let dir = tempdir().unwrap();
        let capacity = 200;
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        let line_len = serde_json::to_string(&envelope(1)).unwrap().len() + 1;
        let records = 2_000; // K >> C
        BYTES_WRITTEN.with(|total| total.set(0));
        for i in 0..records {
            queue.push_durable(envelope(i as u32)).unwrap();
        }
        let written = BYTES_WRITTEN.with(Cell::get);
        assert!(
            written < 3 * records * line_len,
            "wrote {written} bytes for {records} offers of {line_len}-byte lines \
             (capacity {capacity}); expected O(K), not O(K x C)"
        );
        assert_eq!(queue.len(), capacity);
    }

    // ------------------------------------------------------------------
    // #16738: an ack is an appended record, never a rewrite of every
    // survivor; an eviction is replayed from the journal, never ledgered per
    // record; and both show up in the rewrite counters.
    // ------------------------------------------------------------------

    /// What the journal on disk holds: envelope lines, ack records, and
    /// anything else (the header included).
    #[derive(Debug)]
    struct JournalShape {
        envelope_lines: usize,
        ack_records: usize,
        other: Vec<String>,
    }

    fn journal_shape(path: &Path) -> JournalShape {
        let mut shape = JournalShape {
            envelope_lines: 0,
            ack_records: 0,
            other: Vec::new(),
        };
        let journal = std::fs::read_to_string(path).unwrap();
        for line in journal.lines().filter(|line| !line.trim().is_empty()) {
            if serde_json::from_str::<TelemetryEnvelope>(line).is_ok() {
                shape.envelope_lines += 1;
            } else if serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|value| value.get(ACK_KEY).is_some())
            {
                shape.ack_records += 1;
            } else {
                shape.other.push(line.to_string());
            }
        }
        shape
    }

    fn header(capacity: usize, overflow: u64) -> String {
        format!("{{\"{HEADER_KEY}\":{{\"capacity\":{capacity},\"overflow\":{overflow}}}}}")
    }

    fn line_of(issue: u32) -> String {
        serde_json::to_string(&envelope(issue)).unwrap()
    }

    fn u32_of(n: usize) -> u32 {
        u32::try_from(n).unwrap()
    }

    fn u64_of(n: usize) -> u64 {
        u64::try_from(n).unwrap()
    }

    /// At capacity, an ack used to rewrite every survivor. It appends one
    /// record instead, so K cycles of "acknowledge one, refill" write O(K)
    /// lines rather than K x capacity, and the journal stays bounded across
    /// compactions.
    #[test]
    fn acking_one_record_at_a_time_writes_o_of_k_not_k_times_capacity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let capacity = 200;
        let cycles = 1_000;
        let queue = DurableQueue::open(path.clone(), capacity);
        for i in 0..capacity {
            queue.push(envelope(u32_of(i)));
        }
        let line_len = line_of(1).len() + 1;
        BYTES_WRITTEN.with(|total| total.set(0));
        for i in 0..cycles {
            queue.ack(1);
            queue.push(envelope(u32_of(capacity + i)));
            assert_eq!(queue.len(), capacity, "cycle {i}");
        }
        let written = BYTES_WRITTEN.with(Cell::get);
        assert!(
            written < 4 * cycles * line_len,
            "wrote {written} bytes for {cycles} ack + refill cycles of {line_len}-byte lines \
             (capacity {capacity}); expected O(K), not O(K x C)"
        );
        let shape = journal_shape(&path);
        assert!(shape.envelope_lines <= 2 * capacity, "{shape:?}");
        assert!(shape.ack_records <= 2 * capacity, "{shape:?}");
        assert_eq!(shape.other.len(), 1, "the header, nothing else: {shape:?}");
        assert_eq!(issues(&queue).len(), capacity);
        let reopened = DurableQueue::open(path, capacity);
        assert_eq!(issues(&reopened), issues(&queue));
    }

    /// A zero-record ack changes nothing and writes nothing: the sender acks
    /// after every nonempty attempt, a retry that landed nothing included.
    #[test]
    fn a_zero_record_ack_writes_nothing() {
        let dir = tempdir().unwrap();
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), 8);
        for i in 1..=3 {
            queue.push(envelope(i));
        }
        let snapshot = queue.peek_snapshot(3);
        let before = queue.journal_rewrite_stats();
        BYTES_WRITTEN.with(|total| total.set(0));
        queue.ack(0);
        queue.ack_snapshot(&snapshot, 0);
        assert_eq!(BYTES_WRITTEN.with(Cell::get), 0);
        assert_eq!(queue.journal_rewrite_stats(), before);
        assert_eq!(issues(&queue), vec![1, 2, 3]);
    }

    #[test]
    fn failed_compaction_bounds_ack_refill_cycles_and_drains_committed_offers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let capacity = 8;
        let queue = DurableQueue::open(path.clone(), capacity);
        for i in 0..16 {
            queue.push_durable(envelope(i)).unwrap();
        }
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        let peer = DurableQueue::open(path.clone(), capacity);
        let mut committed: VecDeque<_> = (8..16).collect();
        for i in 16..1016 {
            let batch = queue.peek_snapshot(1);
            assert_eq!(queue.try_ack_snapshot(&batch, 1).unwrap(), 1);
            if committed.front() == Some(&(i - 8)) {
                committed.pop_front();
            }
            let before_offer = path.metadata().unwrap().len();
            queue.push(envelope(i));
            if path.metadata().unwrap().len() > before_offer {
                committed.push_back(i);
            }
            assert_eq!(committed, issues(&peer), "peer's committed FIFO at offer {i}");
        }
        let contents = std::fs::read(&path).unwrap();
        let lines = contents.iter().filter(|&&byte| byte == b'\n').count();
        assert!(lines <= 1 + capacity * HARD_JOURNAL_LINES_FACTOR, "{lines} journal lines");
        assert!(
            DurableQueue::open(path.clone(), capacity).is_empty(),
            "committed backlog drained"
        );
        assert_eq!(issues(&queue), (1008..1016).collect::<Vec<_>>());

        std::fs::remove_dir(temporary).unwrap();
        queue.ack(2);
        queue.push_durable(envelope(1016)).unwrap();
        assert_eq!(issues(&DurableQueue::open(path, capacity)), (1010..=1016).collect::<Vec<_>>());
    }

    /// Evictions made while the journal cannot be written must reach disk
    /// even when the acknowledgement that follows empties the backlog.
    #[test]
    fn an_ack_that_drains_the_backlog_still_records_buffered_overflow() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 2);
        for i in 1..=4 {
            queue.push_durable(envelope(i)).unwrap();
        }
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        for i in 5..=8 {
            queue.push(envelope(i));
        }
        let live = queue.len();
        queue.ack(live);
        queue.push(envelope(9));
        queue.push(envelope(10));
        let live = queue.len();
        queue.ack(live);
        assert!(queue.is_empty());
        let before = queue.dropped_by_reason().get("queue_overflow").copied();
        assert_eq!(before, Some(6));
        std::fs::remove_dir(temporary).unwrap();
        let reopened = DurableQueue::open(path, 2);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow").copied(), before);
    }

    #[test]
    fn full_buffered_refills_preserve_overflow_within_the_ack_budget() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 2);
        for i in 0..4 {
            queue.push_durable(envelope(i)).unwrap();
        }
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        for i in 0..1000 {
            for j in 0..4 {
                queue.push(envelope(4 + i * 4 + j));
            }
            let snapshot = queue.peek_snapshot(2);
            assert_eq!(queue.try_ack_snapshot(&snapshot, 2).unwrap(), 2);
        }
        assert!(std::fs::read_to_string(&path).unwrap().lines().count() <= 9);
        assert_eq!(queue.dropped_total(), 2004);
        drop(queue);
        std::fs::remove_dir(temporary).unwrap();
        let reopened = DurableQueue::open(path.clone(), 2);
        assert!(reopened.is_empty());
        assert_eq!(reopened.dropped_total(), 2004);
        prepare_rollback(&path).unwrap();
        assert_eq!(LossLedger::open(loss_ledger_path(&path)).total(), 2004);
    }

    #[test]
    fn buffered_evictions_survive_restart_before_any_acknowledgement() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        std::fs::write(&ledger, r#"{"queue_overflow":7}"#).unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        for i in 0..6 {
            queue.push(envelope(i));
        }
        assert_eq!(queue.dropped_total(), 11);
        drop(queue);
        std::fs::remove_dir(temporary).unwrap();

        let reopened = DurableQueue::open(path.clone(), 2);
        assert!(reopened.is_empty());
        assert_eq!(reopened.dropped_by_reason()[REASON_QUEUE_OVERFLOW], 11);
        for i in 0..3 {
            reopened.push_durable(envelope(i)).unwrap();
        }
        prepare_rollback(&path).unwrap();
        assert_eq!(LossLedger::open(ledger).total(), 12);
        assert_eq!(DurableQueue::open(path, 2).dropped_total(), 12);
    }

    #[test]
    fn memory_only_ack_recovers_overflow_after_first_write_fails() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        let ledger = loss_ledger_path(&path);
        std::fs::create_dir(&ledger).unwrap();
        for i in 0..6 {
            queue.push(envelope(i));
        }
        let snapshot = queue.peek_snapshot(2);
        assert!(queue.try_ack_snapshot(&snapshot, 2).is_err());
        assert_eq!(issues(&queue), [4, 5]);
        std::fs::remove_dir(&ledger).unwrap();
        assert_eq!(queue.try_ack_snapshot(&snapshot, 2).unwrap(), 2);
        drop(queue);
        std::fs::remove_dir(temporary).unwrap();
        assert!(!path.exists());
        assert_eq!(DurableQueue::open(path.clone(), 2).dropped_total(), 4);
        prepare_rollback(&path).unwrap();
        let legacy: Counts = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
        assert_eq!(legacy[REASON_QUEUE_OVERFLOW], 4);
        let reopened = DurableQueue::open(path, 2);
        assert!(reopened.is_empty());
        assert_eq!(reopened.dropped_total(), 4);
        for i in 0..3 {
            reopened.push_durable(envelope(i)).unwrap();
        }
        assert_eq!(reopened.dropped_total(), 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permanent_rejection_is_recoverable_in_the_same_commit_as_its_ack() {
        use crate::observability::exporter::BatchOutcome;
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        let queue = DurableQueue::open(path.clone(), 3);
        queue.push_durable(envelope(1)).unwrap();
        queue.push_durable(envelope(2)).unwrap();
        let snapshot = queue.sender_snapshot(2).await.unwrap();
        let outcome = BatchOutcome {
            acknowledged: 1,
            envelope_losses: [(0, "status_400".into())].into(),
            ..Default::default()
        };
        // Prevent writing a separate ledger or spill for the response.
        std::fs::create_dir(&ledger).unwrap();
        std::fs::write(ledger.with_added_extension("pending"), b"unavailable").unwrap();
        queue.finish_export(&snapshot, &outcome).await.unwrap();
        drop(queue);
        let reopened = DurableQueue::open(path.clone(), 3);
        assert_eq!(issues(&reopened), [2]);
        assert_eq!(reopened.dropped_by_reason()["status_400"], 1);
        assert!(reopened
            .finish_export(&snapshot, &outcome)
            .await
            .unwrap()
            .is_empty());
        std::fs::remove_dir(&ledger).unwrap();
        std::fs::remove_file(ledger.with_added_extension("pending")).unwrap();
        // Add historical losses before catching up. Force a journal rewrite
        // with the ledger lock held, then retry an interrupted conversion.
        std::fs::write(&ledger, br#"{"status_400":7}"#).unwrap();
        let lock = FileLock::lock_exclusive(&ledger.with_added_extension("lock")).unwrap();
        for i in 3..=9 {
            reopened.push_durable(envelope(i)).unwrap();
        }
        assert!(reopened.journal_rewrite_stats().rewrites > 0);
        let batch = reopened.sender_snapshot(1).await.unwrap();
        reopened.finish_export(&batch, &outcome).await.unwrap();
        assert!(prepare_rollback(&path).is_err());
        drop(lock);
        let fresh = DurableQueue::open(path.clone(), 3);
        assert_eq!(issues(&fresh), [8, 9]);
        assert_eq!(fresh.dropped_by_reason()["status_400"], 9);
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        assert!(prepare_rollback(&path).is_err());
        std::fs::remove_dir(temporary).unwrap();
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap();
        let legacy: Counts = serde_json::from_slice(&std::fs::read(ledger).unwrap()).unwrap();
        assert_eq!(legacy["status_400"], 9);
    }

    #[test]
    fn rollback_folds_pending_responses_before_reporting_success() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        DurableQueue::open(path.clone(), 2)
            .push_durable(envelope(1))
            .unwrap();
        let pending = ledger.with_added_extension("pending");
        std::fs::create_dir(&pending).unwrap();
        let receipt = pending.join("response.json");
        std::fs::write(&receipt, b"damaged").unwrap();
        assert!(prepare_rollback(&path).is_err());
        std::fs::write(&receipt, br#"{"receiver_rejected":1}"#).unwrap();
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap();
        let counts: std::collections::BTreeMap<String, u64> =
            serde_json::from_slice(&std::fs::read(ledger).unwrap()).unwrap();
        assert_eq!(counts["receiver_rejected"], 1);
        assert!(!receipt.exists());
    }

    /// A compaction that keeps failing must not let the journal grow without
    /// bound: appends stop at a hard line limit and offers report an error.
    #[test]
    fn a_persistently_failing_compaction_keeps_the_journal_bounded() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let capacity = 8;
        let queue = DurableQueue::open(path.clone(), capacity);
        for i in 0..(capacity * 2) as u32 {
            queue.push(envelope(i));
        }
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(temporary).unwrap();
        let mut failures = 0;
        for i in 0..1000u32 {
            if queue.push_durable(envelope(100 + i)).is_err() {
                failures += 1;
            }
        }
        // A fresh sender can still use each reserved ack slot, even after
        // the producer exhausted its budget and evicted its local prefix.
        let sender = DurableQueue::open(path.clone(), capacity);
        assert_eq!(sender.len(), capacity);
        for _ in 0..capacity {
            let snapshot = sender.try_peek_snapshot(1).unwrap();
            assert_eq!(sender.try_ack_snapshot(&snapshot, 1).unwrap(), 1);
        }
        assert!(DurableQueue::open(path.clone(), capacity).is_empty());
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert!(failures > 0, "offers beyond the bound must return an error");
        assert!(
            lines <= capacity * HARD_JOURNAL_LINES_FACTOR + 1,
            "journal grew to {lines} lines"
        );
    }

    /// The rewrite counters are the telemetry for the churn this issue is
    /// about: a full temp + rename replacement (the first write, a compaction)
    /// increments both, and an ordinary ack append increments neither.
    #[test]
    fn rewrite_counters_count_only_full_rewrites() {
        let dir = tempdir().unwrap();
        let capacity = 8;
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        assert_eq!(
            queue.journal_rewrite_stats(),
            JournalRewriteStats::default(),
            "opening a missing file writes nothing"
        );
        queue.push(envelope(1));
        let first = queue.journal_rewrite_stats();
        assert_eq!(first.rewrites, 1, "the first enqueue creates the file");
        assert_eq!(first.bytes, std::fs::metadata(&queue.path).unwrap().len());
        for i in 2..=8 {
            queue.push(envelope(i));
        }
        queue.ack(3);
        assert_eq!(
            queue.journal_rewrite_stats(),
            first,
            "an ordinary ack appends a record; it rewrites nothing"
        );
        for i in 9..=17 {
            queue.push(envelope(i));
        }
        let compacted = std::fs::metadata(&queue.path).unwrap().len();
        for i in 18..=24 {
            queue.push(envelope(i));
        }
        assert_eq!(
            queue.journal_rewrite_stats(),
            JournalRewriteStats {
                rewrites: 2,
                bytes: first.bytes + compacted
            },
            "the one compaction wrote the header and the live queue"
        );
        assert_eq!(queued_issues(&queue), (17..=24).collect::<Vec<u32>>());
    }

    /// #16738: an ack is a journal record now, so a reopen replays it. The
    /// pending FIFO after a partial snapshot ack, a priority eviction and an
    /// identical payload is the same before and after a reopen, before and
    /// after a compaction, overflow counts included.
    #[test]
    fn reopen_replays_the_acked_prefix_before_and_after_a_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let capacity = 4;
        {
            let queue = DurableQueue::open(path.clone(), capacity);
            queue.push(span_envelope(SpanName::RuntimeUsage));
            for n in 1..=3 {
                queue.push(envelope(n));
            }
            let snapshot = queue.peek_snapshot(4);
            // An identical payload arrives while the batch is in flight: the
            // queue is full, so the oldest bulk record behind the protected
            // span goes.
            queue.push(envelope(3));
            assert_eq!(queue.dropped_total(), 1);
            // Half the batch landed: the span and issue 1 were sent.
            queue.ack_snapshot(&snapshot, 2);
            assert_eq!(span_names(&queue), Vec::new());
            assert_eq!(queued_issues(&queue), vec![2, 3, 3]);
            // No compaction ran: the journal still holds every line plus the
            // ack record.
            let shape = journal_shape(&path);
            assert_eq!((shape.envelope_lines, shape.ack_records), (5, 1), "{shape:?}");
        }
        // Dead lines are the journal's normal state now: a reopen replays
        // them away instead of rewriting the file.
        let reopened = DurableQueue::open(path.clone(), capacity);
        assert_eq!(queued_issues(&reopened), vec![2, 3, 3]);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&1));
        assert_eq!(reopened.journal_rewrite_stats(), JournalRewriteStats::default());
        // Fill past 2 x capacity: one compaction rewrites the file from the
        // live queue and folds the replayed evictions into its header.
        for n in 4..=8 {
            reopened.push(envelope(n));
        }
        assert_eq!(reopened.journal_rewrite_stats().rewrites, 1);
        assert_eq!(queued_issues(&reopened), vec![5, 6, 7, 8]);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&5));
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .starts_with(&header(capacity, 4)));
        let after = DurableQueue::open(path, capacity);
        assert_eq!(queued_issues(&after), queued_issues(&reopened));
        assert_eq!(after.dropped_by_reason(), reopened.dropped_by_reason());
    }

    /// A journal written before ack records (a header without `overflow`,
    /// every eviction ledgered as it happened) still opens: its stale lines
    /// are replayed, not recounted, and the ledger's `queue_overflow` carries
    /// over as the header's count when the file is upgraded in place.
    #[test]
    fn a_journal_from_before_ack_records_opens_and_its_ledger_count_carries_over() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n{}\n{}\n",
                r#"{"loom_queue_header":{"capacity":2}}"#,
                line_of(1),
                line_of(2),
                line_of(3),
                line_of(4)
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("q.loss.json"), r#"{"queue_overflow":7,"status_400":2}"#)
            .unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        assert_eq!(issues(&queue), vec![3, 4]);
        assert_eq!(queue.dropped_total(), 9);
        assert_eq!(queue.pressure().dropped_total, 9);
        assert_eq!(
            queue.dropped_by_reason(),
            std::collections::BTreeMap::from([
                ("queue_overflow".to_string(), 7),
                ("status_400".to_string(), 2)
            ]),
            "the stale lines were already counted when they were evicted"
        );
        assert_eq!(queue.journal_rewrite_stats().rewrites, 1, "upgraded in place");
        let journal = std::fs::read_to_string(&path).unwrap();
        assert!(journal.starts_with(&header(2, 7)), "{journal}");
        // The next eviction adds to the carried-over count, durably through
        // the journal's own lines.
        queue.push(envelope(5));
        assert_eq!(queue.dropped_by_reason().get("queue_overflow"), Some(&8));
        let reopened = DurableQueue::open(path.clone(), 2);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&8));
        assert_eq!(issues(&reopened), vec![4, 5]);
        // The takeover's old ledger key may still be on disk (a crash between
        // the two writes, or no ledger write since): a journal of the new
        // format reads its header, never that key.
        std::fs::write(dir.path().join("q.loss.json"), r#"{"queue_overflow":7,"status_400":2}"#)
            .unwrap();
        let again = DurableQueue::open(path, 2);
        assert_eq!(again.dropped_by_reason().get("queue_overflow"), Some(&8));
        assert_eq!(again.dropped_total(), 10);
        assert_eq!(again.pressure().dropped_total, 10);
    }

    #[test]
    fn legacy_offers_after_a_checkpoint_replay_on_the_live_queue() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 2);
        queue
            .push_durable(span_envelope(SpanName::RoleAttempt))
            .unwrap();
        queue.push_durable(envelope(1)).unwrap();
        queue.ack(1);
        // A pre-upgrade append has no queue metadata.
        let append_legacy = |i| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(file, "{}", line_of(i)).unwrap();
        };
        append_legacy(2);
        assert_eq!(issues(&queue), [1, 2]);
        append_legacy(3);
        let reopened = DurableQueue::open(path, 2);
        assert_eq!(issues(&reopened), [2, 3]);
        assert_eq!(reopened.dropped_total(), 1);
    }

    #[test]
    fn a_memory_only_ack_preserves_a_peer_prefix_created_during_export() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        let peer = DurableQueue::open(path.clone(), 8);
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        queue.push(envelope(1));
        let snapshot = queue.try_peek_snapshot(1).unwrap();
        std::fs::remove_dir(&temporary).unwrap();
        peer.push_durable(envelope(2)).unwrap();
        queue.push_durable(envelope(3)).unwrap();
        assert_eq!(issues(&peer), [2, 1, 3]);
        assert_eq!(queue.try_ack_snapshot(&snapshot, 1).unwrap(), 1);
        assert_eq!(issues(&DurableQueue::open(path, 8)), [2, 3]);
    }

    #[test]
    fn recovering_a_lock_merges_buffered_offers_with_foreign_writes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let lock = journal_lock_path(&path);
        let other = DurableQueue::open(path.clone(), 8);
        other.push_durable(envelope(1)).unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        let queue = DurableQueue::open(path.clone(), 8);
        queue.push(envelope(3));
        std::fs::remove_dir(&lock).unwrap();
        other.push_durable(envelope(2)).unwrap();
        assert_eq!(issues(&queue), [1, 2, 3]);
        queue.push_durable(envelope(4)).unwrap();
        assert_eq!(issues(&DurableQueue::open(path, 8)), [1, 2, 3, 4]);
    }

    #[test]
    fn buffered_capacity_evictions_survive_adopting_a_full_journal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let lock = journal_lock_path(&path);
        let writer = DurableQueue::open(path.clone(), 2);
        writer.push_durable(envelope(0)).unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        assert!(queue.push_bounded(envelope(99)).is_err());
        for i in 1..=3 {
            queue.push(envelope(i));
        }
        std::fs::remove_dir(lock).unwrap();
        writer.push_durable(envelope(4)).unwrap();
        assert_eq!(issues(&queue), [2, 3]);
        let recovered = DurableQueue::open(path, 2);
        assert_eq!(issues(&recovered), [2, 3]);
        assert_eq!(recovered.dropped_total(), 3);
    }

    #[test]
    fn snapshot_ack_survives_another_writers_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let sender = DurableQueue::open(path.clone(), 2);
        sender
            .push_durable(span_envelope(SpanName::RoleAttempt))
            .unwrap();
        let snapshot = sender.peek_snapshot(1);
        let writer = DurableQueue::open(path.clone(), 2);
        for n in 1..=6 {
            writer.push_durable(envelope(n)).unwrap();
        }
        assert!(writer.journal_rewrite_stats().rewrites > 0);
        sender.ack_snapshot(&snapshot, 1);
        assert_eq!(issues(&DurableQueue::open(path, 2)), [6]);
    }

    #[test]
    fn unreadable_shrink_baseline_allows_durable_offers_and_retryable_rollback() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        let large = DurableQueue::open(path.clone(), 8);
        for i in 1..=4 {
            large.push_durable(envelope(i)).unwrap();
        }
        std::fs::create_dir(&ledger).unwrap();
        let small = DurableQueue::open(path.clone(), 2);
        small.push_durable(envelope(5)).unwrap();
        let reopened = DurableQueue::open(path.clone(), 2);
        assert_eq!(issues(&reopened), [4, 5]);
        assert_eq!(reopened.dropped_by_reason()[REASON_CAPACITY_SHRINK], 2);
        assert_eq!(reopened.dropped_by_reason()[REASON_QUEUE_OVERFLOW], 1);
        assert!(prepare_rollback(&path).is_err());

        std::fs::remove_dir(&ledger).unwrap();
        std::fs::write(&ledger, r#"{"capacity_shrink":7,"status_400":3}"#).unwrap();
        FAIL_PARENT_SYNC.with(|fail| fail.set(true));
        assert!(prepare_rollback(&path).is_err());
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap();
        let counts = LossLedger::open(ledger).by_reason();
        assert_eq!(counts[REASON_CAPACITY_SHRINK], 9);
        assert_eq!(counts[REASON_QUEUE_OVERFLOW], 1);
        assert_eq!(counts["status_400"], 3);
        assert_eq!(issues(&DurableQueue::open(path, 2)), [4, 5]);
    }

    #[cfg(unix)]
    #[test]
    fn alternating_writers_read_only_appended_offers_and_acknowledgements() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let first = DurableQueue::open(path.clone(), 2000);
        for i in 0..2000 {
            first.push(envelope(i));
        }
        let second = DurableQueue::open(path.clone(), 2000);
        BYTES_READ.with(|n| n.set(0));
        BYTES_WRITTEN.with(|n| n.set(0));
        for i in 2000..2100 {
            let writer = if i % 2 == 0 { &first } else { &second };
            writer.push(envelope(i));
        }
        first.ack(3);
        assert_eq!(issues(&second), (103..2100).collect::<Vec<_>>());
        let read = BYTES_READ.with(Cell::get);
        let written = BYTES_WRITTEN.with(Cell::get);
        assert_eq!(read, written, "read each peer append once, initial journal excluded");
        let reopened = DurableQueue::open(path, 2000);
        assert_eq!(issues(&first), issues(&reopened));
        assert_eq!(reopened.dropped_total(), 100);
    }

    #[test]
    fn mixed_capacities_append_acknowledgements_and_refills() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let sender = DurableQueue::open(path.clone(), 200);
        for i in 0..200 {
            sender.push(envelope(i));
        }
        let before = sender.journal_rewrite_stats();
        let producer = DurableQueue::open(path.clone(), 201);
        BYTES_WRITTEN.with(|n| n.set(0));
        for i in 200..300 {
            let batch = sender.peek_snapshot(1);
            assert_eq!(sender.try_ack_snapshot(&batch, 1).unwrap(), 1);
            producer.push_durable(envelope(i)).unwrap();
        }
        assert_eq!(sender.journal_rewrite_stats(), before);
        assert_eq!(producer.journal_rewrite_stats().rewrites, 0);
        let written = BYTES_WRITTEN.with(Cell::get);
        assert!(written < 300 * line_of(1).len(), "{written} bytes for 100 ack/refill cycles");
        assert_eq!(issues(&DurableQueue::open(path.clone(), 200)), (100..300).collect::<Vec<_>>());

        // The larger reader can replay an eviction at the smaller writer's limit.
        BYTES_WRITTEN.with(|n| n.set(0));
        sender.push_durable(envelope(300)).unwrap();
        BYTES_READ.with(|n| n.set(0));
        assert_eq!(issues(&producer), (101..=300).collect::<Vec<_>>());
        #[cfg(unix)]
        assert_eq!(BYTES_READ.with(Cell::get), BYTES_WRITTEN.with(Cell::get));

        // Growing past the old header must also preserve the FIFO for rollback.
        producer.push_durable(envelope(301)).unwrap();
        prepare_rollback(&path).unwrap();
        let restored = DurableQueue::open(path, 201);
        assert_eq!(issues(&restored), (101..=301).collect::<Vec<_>>());
        assert_eq!(restored.dropped_total(), 1);
    }

    #[test]
    fn short_lived_producers_and_senders_bound_replay_of_acknowledged_history() {
        let replay_bytes = |cycles, keep_one| {
            let dir = tempdir().unwrap();
            let path = dir.path().join("q.jsonl");
            let capacity = 2000;
            if keep_one {
                DurableQueue::open(path.clone(), capacity)
                    .push_durable(envelope(0))
                    .unwrap();
            }
            BYTES_READ.with(|n| n.set(0));
            for i in 1..=cycles {
                DurableQueue::open(path.clone(), capacity)
                    .push_durable(envelope(i))
                    .unwrap();
                let sender = DurableQueue::open(path.clone(), capacity);
                let snapshot = sender.try_peek_snapshot(1).unwrap();
                assert_eq!(sender.try_ack_snapshot(&snapshot, 1).unwrap(), 1);
                assert_eq!(issues(&sender), if keep_one { vec![i] } else { vec![] });
            }
            BYTES_READ.with(Cell::get)
        };

        for keep_one in [false, true] {
            let first = replay_bytes(100, keep_one);
            let twice = replay_bytes(200, keep_one);
            let read_budget = 64 * 200 * line_of(1).len();
            assert!(
                twice < 3 * first && twice < read_budget,
                "doubling cold opens must not quadruple read bytes: {first} -> {twice} (keep_one={keep_one})"
            );
        }
    }

    #[test]
    fn a_smaller_handle_records_only_committed_capacity_trims() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        std::fs::write(loss_ledger_path(&path), r#"{"capacity_shrink":7}"#).unwrap();
        let large = DurableQueue::open(path.clone(), 8);
        let small = DurableQueue::open(path.clone(), 2);
        for i in 1..=4 {
            large.push_durable(envelope(i)).unwrap();
        }
        assert_eq!(issues(&small), [3, 4]);
        large.push_durable(envelope(5)).unwrap();
        assert_eq!(issues(&small), [4, 5]);
        let reopened = DurableQueue::open(path.clone(), 8);
        assert_eq!(issues(&reopened), [1, 2, 3, 4, 5]);
        assert_eq!(reopened.dropped_total(), 7);

        let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        assert!(small.push_durable(envelope(6)).is_err());
        assert_eq!(DurableQueue::open(path.clone(), 8).dropped_total(), 7);
        std::fs::remove_dir(temp).unwrap();
        small.push_durable(envelope(7)).unwrap();
        let reopened = DurableQueue::open(path.clone(), 8);
        assert_eq!(issues(&reopened), [6, 7]);
        assert_eq!(reopened.dropped_by_reason().get(REASON_CAPACITY_SHRINK), Some(&10));
        assert_eq!(reopened.dropped_by_reason().get(REASON_QUEUE_OVERFLOW), Some(&2));
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap();
        let restored = LossLedger::open(loss_ledger_path(&path)).by_reason();
        assert_eq!(restored.get(REASON_CAPACITY_SHRINK), Some(&10));
        assert_eq!(restored.get(REASON_QUEUE_OVERFLOW), Some(&2));
    }

    #[test]
    fn a_failed_ack_rewrite_leaves_the_exported_prefix_retryable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let writer = DurableQueue::open(path.clone(), 8);
        let sender = DurableQueue::open(path.clone(), 2);
        for i in 1..=3 {
            writer.push_durable(envelope(i)).unwrap();
        }
        let snapshot = sender.peek_snapshot(1);
        let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        assert!(sender.try_ack_snapshot(&snapshot, 1).is_err());
        assert_eq!(issues(&sender), [2, 3]);
        assert_eq!(issues(&writer), [1, 2, 3]);
        std::fs::remove_dir(temp).unwrap();
        assert_eq!(sender.try_ack_snapshot(&snapshot, 1).unwrap(), 1);
        assert_eq!(issues(&writer), [3]);
        assert_eq!(writer.dropped_total(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_journal_keeps_the_configured_loss_ledger_through_rollback() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("spool.jsonl");
        let alias = dir.path().join("configured.jsonl");
        std::fs::write(&path, format!("{}\n", line_of(1))).unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let ledger = loss_ledger_path(&alias);
        std::fs::write(&ledger, r#"{"queue_overflow":7,"status_400":2}"#).unwrap();
        let queue = DurableQueue::open(alias.clone(), 1);
        assert_eq!(queue.dropped_total(), 9);
        queue.push_durable(envelope(2)).unwrap();
        prepare_rollback(&alias).unwrap();
        assert_eq!(LossLedger::open(ledger).total(), 10);
        let upgraded = DurableQueue::open(alias, 1);
        assert_eq!(issues(&upgraded), [2]);
        assert_eq!(upgraded.dropped_total(), 10);
    }

    #[test]
    fn overlapping_handles_keep_both_durable_offers_below_capacity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let first = DurableQueue::open(path.clone(), 8);
        first.push_durable(envelope(0)).unwrap();
        first.ack(1);
        let second = DurableQueue::open(path.clone(), 8);
        first.push_durable(envelope(1)).unwrap();
        second.push_durable(envelope(2)).unwrap();

        let reopened = DurableQueue::open(path, 8);
        assert_eq!(issues(&reopened), [1, 2]);
        assert_eq!(reopened.dropped_total(), 0);
    }

    #[test]
    fn stale_snapshot_cannot_ack_a_different_handles_new_record() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let first = DurableQueue::open(path.clone(), 8);
        first.push_durable(envelope(1)).unwrap();
        let snapshot = first.peek_snapshot(1);
        let second = DurableQueue::open(path.clone(), 8);
        second.ack(1);
        second.push_durable(snapshot.envelopes[0].clone()).unwrap();

        first.ack_snapshot(&snapshot, 1);
        assert_eq!(issues(&DurableQueue::open(path, 8)), [1]);
    }

    #[test]
    fn durable_append_syncs_ordinary_replacement_before_success() {
        let dir = tempdir().unwrap();
        for reopen in [false, true] {
            let path = dir.path().join(format!("q-{reopen}.jsonl"));
            let queue = DurableQueue::open(path.clone(), 2);
            for n in 1..=4 {
                queue.push_durable(envelope(n)).unwrap();
            }
            SYNCS.with(|total| total.set(0));
            queue.push(envelope(5));
            assert_eq!(queue.journal_rewrite_stats().rewrites, 2);
            assert_eq!(SYNCS.with(Cell::get), 0);
            let writer = if reopen {
                DurableQueue::open(path.clone(), 2)
            } else {
                queue
            };
            writer.push_durable(envelope(6)).unwrap();
            assert_eq!(SYNCS.with(Cell::get), 2, "file and directory sync");
            writer.push_durable(envelope(7)).unwrap();
            assert_eq!(SYNCS.with(Cell::get), 3, "subsequent append syncs only the file");
            assert_eq!(issues(&DurableQueue::open(path, 2)), [6, 7]);
        }
    }

    #[test]
    fn durable_append_retries_a_failed_directory_sync_after_retain() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        queue.push_durable(envelope(1)).unwrap();
        let second = envelope(2);
        queue.push_durable(second.clone()).unwrap();
        assert_eq!(queue.retain(|record| record == &second), 1);
        let rewrites = queue.journal_rewrite_stats();

        FAIL_PARENT_SYNC.with(|fail| fail.set(true));
        let error = queue.push_durable(envelope(3)).unwrap_err();
        assert!(error.to_string().contains("directory sync"));
        SYNCS.with(|total| total.set(0));
        queue.push_durable(envelope(4)).unwrap();
        assert_eq!(SYNCS.with(Cell::get), 2, "retry syncs file and directory");
        assert_eq!(queue.journal_rewrite_stats(), rewrites);
        assert_eq!(issues(&DurableQueue::open(path, 8)), [2, 3, 4]);
    }

    #[test]
    fn unreadable_legacy_ledger_defers_migration_through_writes_and_restarts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        let saved = dir.path().join("saved.json");
        std::fs::write(&path, format!("{{\"{HEADER_KEY}\":{{\"capacity\":2}}}}\n{}\n", line_of(0)))
            .unwrap();
        let legacy = r#"{"queue_overflow":7,"status_400":2}"#;
        std::fs::write(&saved, legacy).unwrap();
        // A directory at the ledger path produces a read failure even as root.
        std::fs::create_dir(&ledger).unwrap();

        let queue = DurableQueue::open(path.clone(), 2);
        for n in 1..=5 {
            queue.push_durable(envelope(n)).unwrap();
        }
        drop(queue);
        let queue = DurableQueue::open(path.clone(), 2);
        assert_eq!(issues(&queue), [4, 5]);
        assert_eq!(queue.dropped_total(), 4);
        std::fs::remove_dir(&ledger).unwrap();
        std::fs::rename(&saved, &ledger).unwrap();
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), legacy);

        queue.push_durable(envelope(6)).unwrap();
        assert_eq!(queue.dropped_total(), 14);
        for _ in 0..2 {
            let reopened = DurableQueue::open(path.clone(), 2);
            assert_eq!(issues(&reopened), [5, 6]);
            assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&12));
            assert_eq!(reopened.dropped_by_reason().get("status_400"), Some(&2));
            assert_eq!(reopened.pressure().dropped_total, 14);
        }
    }

    #[test]
    fn rollback_retries_a_pending_migration_without_double_counting() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let ledger = loss_ledger_path(&path);
        let legacy = r#"{"queue_overflow":7,"status_400":2}"#;
        std::fs::write(&ledger, legacy).unwrap();
        let record = line_of(1);
        let pending = format!(
            "{}\n{record}\n",
            r#"{"loom_queue_header":{"capacity":8,"overflow":4,"legacy_overflow_pending":true}}"#
        );
        std::fs::write(&path, pending).unwrap();

        FAIL_PARENT_SYNC.with(|fail| fail.set(true));
        assert!(prepare_rollback(&path).is_err());
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), legacy);
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{{\"{HEADER_KEY}\":{{\"capacity\":8}}}}\n{record}\n")
        );
        let by_reason = LossLedger::open(ledger).by_reason();
        assert_eq!(by_reason.get(REASON_QUEUE_OVERFLOW), Some(&11));
        assert_eq!(by_reason.get("status_400"), Some(&2));
    }

    #[test]
    fn failed_migration_survives_a_ledger_write_and_retries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let old = format!("{{\"{HEADER_KEY}\":{{\"capacity\":2}}}}\n{}\n", line_of(1));
        std::fs::write(&path, &old).unwrap();
        std::fs::write(loss_ledger_path(&path), r#"{"queue_overflow":7}"#).unwrap();
        let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        queue.record_losses(&std::collections::BTreeMap::from([("status_400".to_string(), 2)]));
        assert_eq!(queue.dropped_total(), 9);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
        drop(queue);
        std::fs::remove_dir(temp).unwrap();
        for _ in 0..2 {
            let queue = DurableQueue::open(path.clone(), 2);
            assert_eq!(issues(&queue), [1]);
            assert_eq!(queue.dropped_by_reason().get(REASON_QUEUE_OVERFLOW), Some(&7));
            assert_eq!(queue.pressure().dropped_total, 9);
            assert_eq!(queue.dropped_total(), 9);
            assert!(std::fs::read_to_string(&path)
                .unwrap()
                .starts_with(&header(2, 7)));
        }
    }

    #[test]
    fn missing_final_newline_is_healed_before_offer_or_ack() {
        let dir = tempdir().unwrap();
        for tail_is_ack in [false, true] {
            for next_is_ack in [false, true] {
                let path = dir
                    .path()
                    .join(format!("{tail_is_ack}-{next_is_ack}.jsonl"));
                let queue = DurableQueue::open(path.clone(), 8);
                queue.push_durable(envelope(1)).unwrap();
                queue.push_durable(envelope(2)).unwrap();
                if tail_is_ack {
                    queue.ack(1);
                }
                drop(queue);
                let mut bytes = std::fs::read(&path).unwrap();
                assert_eq!(bytes.pop(), Some(b'\n'));
                std::fs::write(&path, bytes).unwrap();
                let queue = DurableQueue::open(path.clone(), 8);
                let mut expected = if tail_is_ack { vec![2] } else { vec![1, 2] };
                assert_eq!(issues(&queue), expected);
                if next_is_ack {
                    queue.ack(1);
                    expected.remove(0);
                } else {
                    queue.push_durable(envelope(3)).unwrap();
                    expected.push(3);
                }
                drop(queue);
                assert_eq!(issues(&DurableQueue::open(path, 8)), expected);
            }
        }
    }

    #[test]
    fn a_torn_utf8_tail_preserves_the_prefix_and_overflow() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let mut journal = format!("{}\n{}\n", header(2, 7), line_of(1)).into_bytes();
        journal.extend_from_slice(b"{\"host_id\":\"L\xc3");
        std::fs::write(&path, journal).unwrap();
        let queue = DurableQueue::open(path.clone(), 2);
        assert_eq!(issues(&queue), [1]);
        assert_eq!(queue.dropped_total(), 7);
        queue.push_durable(envelope(2)).unwrap();
        drop(queue);
        let reopened = DurableQueue::open(path, 2);
        assert_eq!(issues(&reopened), [1, 2]);
        assert_eq!(reopened.dropped_total(), 7);
    }

    #[test]
    fn a_missing_ack_cannot_evict_an_unsent_bulk_record() {
        let dir = tempdir().unwrap();
        for damage in [Some("torn ack"), None] {
            let path = dir.path().join(format!("q-{}.jsonl", damage.is_some()));
            let queue = DurableQueue::open(path.clone(), 2);
            queue.push(span_envelope(SpanName::RoleAttempt));
            queue.push(envelope(1));
            queue.ack(1);
            queue.push_durable(envelope(2)).unwrap();
            drop(queue);
            let journal = std::fs::read_to_string(&path).unwrap();
            let ack = journal.lines().find(|line| line.contains(ACK_KEY)).unwrap();
            let changed = journal
                .replace(&format!("{ack}\n"), &damage.map_or(String::new(), |s| format!("{s}\n")));
            std::fs::write(&path, changed).unwrap();
            let queue = DurableQueue::open(path, 2);
            assert_eq!(issues(&queue), [1, 2]);
            assert_eq!(queue.dropped_total(), 0);
        }
    }

    #[test]
    fn rollback_writes_only_live_envelopes_and_restores_the_legacy_ledger() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 2);
        queue.push(span_envelope(SpanName::RoleAttempt));
        queue.push(envelope(0));
        queue.push(envelope(1)); // evicts bulk 0
        queue.ack(1); // acknowledges only the span
        queue.push_durable(envelope(2)).unwrap();
        queue.record_losses(&std::collections::BTreeMap::from([("status_400".to_string(), 2)]));
        let expected = queue.peek_batch(2);
        drop(queue);
        // Interrupt after writing the ledger but before replacing the journal.
        let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        assert!(prepare_rollback(&path).is_err());
        assert_eq!(DurableQueue::open(path.clone(), 2).dropped_total(), 3);
        std::fs::remove_dir(temp).unwrap();
        prepare_rollback(&path).unwrap();
        prepare_rollback(&path).unwrap(); // already in the old format
        let journal = std::fs::read_to_string(&path).unwrap();
        let mut lines = journal.lines();
        assert_eq!(lines.next(), Some(r#"{"loom_queue_header":{"capacity":2}}"#));
        let envelopes: Vec<TelemetryEnvelope> = lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(envelopes, expected);
        assert_eq!(LossLedger::open(loss_ledger_path(&path)).total(), 3);
        let upgraded = DurableQueue::open(path, 2);
        assert_eq!(issues(&upgraded), [1, 2]);
        assert_eq!(upgraded.dropped_total(), 3);
    }

    /// A crash can leave the last append half written. A torn envelope line
    /// or a torn ack record at the end of the journal is dropped on open —
    /// the lost ack only re-sends its records, never skips any — and the file
    /// is rewritten from the live queue.
    #[test]
    fn a_torn_final_record_is_dropped_and_healed_on_open() {
        let dir = tempdir().unwrap();
        let torn = [
            r#"{"schema_version":12,"emitted_at":"2026-12-03T00:00:00Z","host_id":"host-test","rec"#,
            r#"{"loom_queue_ack":{"bulk":2,"protected"#,
        ];
        for (n, torn) in torn.iter().enumerate() {
            let path = dir.path().join(format!("q{n}.jsonl"));
            std::fs::write(
                &path,
                format!("{}\n{}\n{}\n{}\n{torn}", header(8, 0), line_of(1), line_of(2), line_of(3)),
            )
            .unwrap();
            let queue = DurableQueue::open(path.clone(), 8);
            assert_eq!(issues(&queue), vec![1, 2, 3], "torn {n}");
            let healed = std::fs::read_to_string(&path).unwrap();
            assert!(!healed.contains(torn), "{healed}");
            assert_eq!(healed.lines().count(), 4, "the header plus the live queue");
        }
    }

    #[test]
    fn checkpoint_preserves_unsent_records_when_an_earlier_envelope_is_lost() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        for n in 1..=4 {
            queue.push(envelope(n));
        }
        queue.ack(2);
        drop(queue);
        let journal = std::fs::read_to_string(&path).unwrap();
        let lost = journal.lines().nth(2).unwrap();
        std::fs::write(&path, journal.replace(lost, "torn envelope")).unwrap();
        assert_eq!(issues(&DurableQueue::open(path, 8)), [3, 4]);
    }

    /// At capacity every durable offer evicted, and each eviction rewrote and
    /// synced the loss ledger (file and directory). The journal's own lines
    /// replay those evictions, so a full-queue burst now syncs the journal
    /// once per durable offer (the offer's own guarantee) and twice per
    /// compaction, and never the ledger.
    #[test]
    fn a_full_queue_durable_burst_syncs_once_per_offer_and_never_the_ledger() {
        let dir = tempdir().unwrap();
        let capacity = 200;
        let offers = 400;
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        for i in 0..capacity {
            queue.push_durable(envelope(u32_of(i))).unwrap();
        }
        let before = queue.journal_rewrite_stats();
        SYNCS.with(|total| total.set(0));
        reset_ledger_persists();
        for i in 0..offers {
            queue.push_durable(envelope(u32_of(capacity + i))).unwrap();
        }
        let syncs = SYNCS.with(Cell::get);
        let compactions = queue.journal_rewrite_stats().rewrites - before.rewrites;
        assert!(compactions >= 1, "the burst must cross 2 x capacity to include a compaction");
        assert_eq!(
            ledger_persists(),
            0,
            "no ledger write per eviction (was one file sync + one directory sync each)"
        );
        assert_eq!(
            syncs,
            offers + compactions as usize,
            "one journal sync per durable offer; a compaction replaces its append's sync \
             with the file + directory pair"
        );
        assert_eq!(queue.dropped_by_reason().get("queue_overflow"), Some(&u64_of(offers)));
        assert_eq!(queue.len(), capacity);
        let reopened = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&u64_of(offers)));
    }

    /// The ordinary path never asked for a journal sync, but at capacity it
    /// still synced twice per push through the ledger. An ordinary push at
    /// capacity now syncs nothing at all, across a compaction too.
    #[test]
    fn an_ordinary_push_at_capacity_syncs_nothing() {
        let dir = tempdir().unwrap();
        let capacity = 50;
        let pushes = 150;
        let queue = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        for i in 0..capacity {
            queue.push(envelope(u32_of(i)));
        }
        SYNCS.with(|total| total.set(0));
        reset_ledger_persists();
        for i in 0..pushes {
            queue.push(envelope(u32_of(capacity + i)));
        }
        assert_eq!(ledger_persists(), 0, "no ledger write per eviction");
        assert_eq!(SYNCS.with(Cell::get), 0);
        assert_eq!(queue.dropped_by_reason().get("queue_overflow"), Some(&u64_of(pushes)));
        assert_eq!(
            queue.journal_rewrite_stats().rewrites,
            3,
            "the first write, then a compaction at each 2 x capacity lines"
        );
        let reopened = DurableQueue::open(dir.path().join("q.jsonl"), capacity);
        assert_eq!(reopened.dropped_by_reason().get("queue_overflow"), Some(&u64_of(pushes)));
    }

    #[test]
    fn reopen_after_evictions_does_not_recount_stale_prefix() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 4);
            for i in 1..=7 {
                queue.push(envelope(i));
            }
            assert_eq!(queue.dropped_total(), 3);
        }
        let reopened = DurableQueue::open(path.clone(), 4);
        assert_eq!(reopened.dropped_total(), 3, "stale prefix must not count as capacity_shrink");
        assert_eq!(issues(&reopened), vec![4, 5, 6, 7]);
        let again = DurableQueue::open(path, 4);
        assert_eq!(again.dropped_total(), 3);
        assert_eq!(issues(&again), vec![4, 5, 6, 7]);
    }

    /// #13538 review: an eviction from the middle leaves its line in the
    /// append-only journal, so a reopen that kept the last lines would trim
    /// the protected span at the head and bring the evicted bulk record
    /// back behind it. Recovery replays the journal through the live
    /// queue's own rule instead.
    #[test]
    fn reopen_after_a_middle_eviction_keeps_the_protected_span_and_not_the_victim() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 4);
            queue.push(span_envelope(SpanName::RuntimeUsage));
            for n in 1..=3 {
                queue.push(envelope(n));
            }
            queue.push(envelope(4)); // evicts issue 1, behind the protected span
            assert_eq!(span_names(&queue), vec![SpanName::RuntimeUsage]);
            assert_eq!(queued_issues(&queue), vec![2, 3, 4]);
            // Dropped without an ack or a rewrite: the journal still holds
            // every line, the evicted one among them.
            let journal = std::fs::read_to_string(&path).unwrap();
            assert_eq!(journal.lines().count(), 6, "header plus five envelopes");
        }
        let reopened = DurableQueue::open(path.clone(), 4);
        assert_eq!(span_names(&reopened), vec![SpanName::RuntimeUsage]);
        assert_eq!(queued_issues(&reopened), vec![2, 3, 4]);
        assert_eq!(reopened.dropped_total(), 1, "the evicted line is no fresh loss");
        assert_eq!(reopened.dropped_by_reason().get("capacity_shrink"), None);
        // The reopen rewrote the file to the live queue: a second one is
        // idempotent.
        let again = DurableQueue::open(path, 4);
        assert_eq!(span_names(&again), vec![SpanName::RuntimeUsage]);
        assert_eq!(queued_issues(&again), vec![2, 3, 4]);
        assert_eq!(again.dropped_total(), 1);
    }

    /// The replay is the live queue's own rule, so it also reproduces a
    /// protected span giving way when the queue held nothing else — a
    /// recovery trim that always spared protected spans would bring that
    /// one back instead and lose the bulk record that replaced it.
    #[test]
    fn reopen_replays_a_queue_that_held_only_protected_spans() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 2);
            queue.push(span_envelope(SpanName::RoleAttempt));
            queue.push(span_envelope(SpanName::RuntimeRun));
            queue.push(envelope(1)); // nothing else to evict: RoleAttempt goes
            queue.push(envelope(2)); // evicts issue 1
            assert_eq!(span_names(&queue), vec![SpanName::RuntimeRun]);
            assert_eq!(queued_issues(&queue), vec![2]);
            assert_eq!(queue.dropped_total(), 2);
        }
        let reopened = DurableQueue::open(path, 2);
        assert_eq!(span_names(&reopened), vec![SpanName::RuntimeRun]);
        assert_eq!(queued_issues(&reopened), vec![2]);
        assert_eq!(reopened.dropped_total(), 2, "both evictions, each counted once");
        assert_eq!(reopened.dropped_by_reason().get("capacity_shrink"), None);
    }

    #[test]
    fn acked_records_are_not_resurrected_after_crash_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        {
            let queue = DurableQueue::open(path.clone(), 10);
            for i in 1..=5 {
                queue.push(envelope(i));
            }
            queue.ack(2);
            queue.push(envelope(6));
            // Dropped without a clean shutdown.
        }
        let reopened = DurableQueue::open(path, 10);
        assert_eq!(issues(&reopened), vec![3, 4, 5, 6]);
        assert_eq!(reopened.dropped_total(), 0);
    }

    #[test]
    #[serial]
    fn default_queue_path_env_override_wins() {
        std::env::set_var(QUEUE_PATH_ENV, "/tmp/custom-observability-queue.jsonl");
        let path = default_queue_path(Path::new("/repos/loom"));
        std::env::remove_var(QUEUE_PATH_ENV);
        assert_eq!(path, PathBuf::from("/tmp/custom-observability-queue.jsonl"));
    }

    #[test]
    #[serial]
    fn default_queue_path_falls_back_to_workspace_logs_dir() {
        std::env::remove_var(QUEUE_PATH_ENV);
        let path = default_queue_path(Path::new("/repos/loom"));
        assert_eq!(path, PathBuf::from("/repos/loom/.loom/logs/observability-queue.jsonl"));
    }

    // ------------------------------------------------------------------
    // FanoutQueue (#8756) — the collector-facing fan point. One offered
    // envelope lands in EVERY per-exporter queue; each queue keeps an
    // independent drain state, so one sink's backlog/retry never holds or
    // re-sends another's.
    // ------------------------------------------------------------------

    #[test]
    fn fanout_offer_lands_in_every_queue_file() {
        let dir = tempdir().unwrap();
        let https = Arc::new(DurableQueue::open(dir.path().join("q.https.jsonl"), 10));
        let otlp = Arc::new(DurableQueue::open(dir.path().join("q.otlp.jsonl"), 10));
        let fanout = FanoutQueue::new(vec![https.clone(), otlp.clone()]);
        QueueSink::offer(&fanout, envelope(7));
        assert_eq!(https.len(), 1, "https sink received the envelope");
        assert_eq!(otlp.len(), 1, "otlp sink received the same envelope");
        assert!(dir.path().join("q.https.jsonl").exists());
        assert!(dir.path().join("q.otlp.jsonl").exists());
    }

    #[test]
    fn fanout_drain_states_are_independent() {
        let dir = tempdir().unwrap();
        let https = Arc::new(DurableQueue::open(dir.path().join("q.https.jsonl"), 10));
        let otlp = Arc::new(DurableQueue::open(dir.path().join("q.otlp.jsonl"), 10));
        let fanout = FanoutQueue::new(vec![https.clone(), otlp.clone()]);
        QueueSink::offer(&fanout, envelope(1));
        QueueSink::offer(&fanout, envelope(2));
        // The https sender drains both; the otlp sink is down and drains none.
        https.ack(2);
        assert!(https.is_empty());
        assert_eq!(otlp.len(), 2, "a stopped sink's backlog is retained");
        // On recovery the otlp sender drains its own queue — and only its own.
        otlp.ack(1);
        assert_eq!(otlp.len(), 1, "no cross-sink re-send: https already acked");
    }

    #[test]
    fn fanout_offer_durable_propagates_sync_failures() {
        let dir = tempdir().unwrap();
        let ok = Arc::new(DurableQueue::open(dir.path().join("q.https.jsonl"), 10));
        // A queue whose backing file cannot be persisted: capacity-1 queue
        // backed by a path whose parent does not exist yet still accepts
        // in-memory — so instead use a directory as the file path to force
        // the persist to fail.
        let bad_path = dir.path().join("not-a-file");
        std::fs::create_dir_all(&bad_path).unwrap();
        let bad = Arc::new(DurableQueue::open(bad_path, 10));
        let fanout = FanoutQueue::new(vec![ok.clone(), bad.clone()]);
        assert!(
            QueueSink::offer_durable(&fanout, envelope(1)).is_err(),
            "a persist failure must surface to the caller, not be swallowed"
        );
    }

    #[test]
    fn fanout_empty_list_offers_nowhere() {
        let fanout = FanoutQueue::new(Vec::new());
        QueueSink::offer(&fanout, envelope(1)); // must not panic
        assert!(fanout.queues().is_empty());
    }

    #[test]
    fn torn_append_is_healed_by_the_next_enqueue() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        queue.push(envelope(1));
        queue.push(envelope(2));
        // Simulate a failed append that left a partial line with no newline,
        // and the bookkeeping the failure path performs.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"partial").unwrap();
        queue.lock().file_ready = false;
        queue.push_durable(envelope(3)).unwrap();
        drop(queue);
        let reopened = DurableQueue::open(path, 8);
        assert_eq!(issues(&reopened), vec![1, 2, 3]);
    }

    #[test]
    fn failed_append_distrusts_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("q.jsonl");
        let queue = DurableQueue::open(path.clone(), 8);
        queue.push(envelope(1));
        assert!(queue.lock().file_ready);
        // Replace the file with a directory so the append open fails.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(queue.push_durable(envelope(2)).is_err());
        assert!(!queue.lock().file_ready, "a failed append must force a rewrite");
        std::fs::remove_dir(&path).unwrap();
        queue.push_durable(envelope(3)).unwrap();
        drop(queue);
        let reopened = DurableQueue::open(path, 8);
        assert_eq!(issues(&reopened), vec![1, 2, 3]);
    }
}
