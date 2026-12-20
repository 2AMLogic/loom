//! The ops sink for a standalone process that is not the daemon (#12449).
//!
//! [`super::spawn_task`] registers the process-global ops sink inside the
//! daemon, alongside the collector and every other producer. A separate
//! long-running command (the fleet-dispatch captain server) wants only the
//! ops path: its spans and counters, over the same OTLP exporters the
//! workspace config names, with no collector and no event bus.
//!
//! [`start`] runs the same per-entry policy pass and ingest-key resolution as
//! the daemon (an entry the daemon would refuse is refused here too), opens a
//! durable queue per OTLP exporter under a file name tagged with the
//! process's `tag` (never the daemon's own queue file, which a daemon on the
//! same host owns), spawns a sender for each, and registers the global ops
//! sink. HTTPS (native ingest) entries are skipped: ops signals are
//! OTLP-only. Returns the sender handles, empty when nothing started.
//!
//! [`deliver`] is the one-shot form (#12806), for a process too short-lived
//! to run a sender: the watchdog's alerts. It writes one record durably into
//! the same tagged queue files and flushes them once, bounded by a timeout;
//! what it could not flush stays queued for the next call. It reports which
//! exporters drained, so a caller can tell a dead exporter from a live one
//! (#12831), and it is single-flight: while an earlier flush still runs
//! (it outlived its timeout) no second call touches the queue files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use super::ingest_key::{resolve_for_planned, PlannedKey};
use super::queue::DurableQueue;
use super::{
    entry_endpoint, ops, otlp, resolve_batch_size, resolve_enabled, resolve_endpoint,
    resolve_exporters, resolve_flush_interval_secs, resolve_queue_capacity, sender, ExportStatus,
    ExporterKind, ObservabilityConfig,
};
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};

/// One OTLP exporter a standalone process may run: its position in the
/// config (the queue file's index), endpoint and built exporter.
struct Planned {
    index: usize,
    endpoint: String,
    exporter: otlp::OtlpExporter,
}

/// The OTLP exporters `config` would run in a process tagged `tag`, with the
/// daemon's own per-entry policy and ingest-key resolution. Empty when
/// observability is off or no OTLP entry survives.
fn plan(config: &ObservabilityConfig, tag: &str) -> Vec<Planned> {
    if !resolve_enabled(config) {
        return Vec::new();
    }
    let shared = resolve_endpoint(config);
    let entries = resolve_exporters(config);
    let planned: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == ExporterKind::Otlp)
        .filter_map(|e| match entry_endpoint(e, shared.as_ref()) {
            Ok(endpoint) => Some((e, endpoint)),
            Err((_, detail)) => {
                log::warn!("{tag}: OTLP exporter refused — {detail}");
                None
            }
        })
        .collect();
    if planned.is_empty() {
        return Vec::new();
    }
    let key = match resolve_for_planned(config, &planned) {
        PlannedKey::Key(k) => Some(k),
        PlannedKey::NotNeeded => None,
        PlannedKey::Missing(detail) => {
            log::warn!("{tag}: ingest key unavailable ({detail}); exporters that need it are off");
            None
        }
    };
    let mut out = Vec::new();
    for (index, (entry, endpoint)) in planned.into_iter().enumerate() {
        if key.is_none() && entry.headers_file.is_none() {
            continue;
        }
        match otlp::OtlpExporter::with_max_batch_bytes(
            endpoint.clone(),
            key.clone(),
            entry.headers_file.as_deref(),
            entry.max_batch_bytes,
        ) {
            Ok(exporter) => out.push(Planned {
                index,
                endpoint,
                exporter,
            }),
            Err(e) => log::warn!("{tag}: OTLP exporter for {endpoint} not started: {e}"),
        }
    }
    out
}

/// The queue file for exporter `index` of a process tagged `tag`.
fn queue_path(workspace_root: &Path, tag: &str, index: usize) -> PathBuf {
    workspace_root
        .join(".loom")
        .join("logs")
        .join(format!("{tag}-ops-queue.{index}.jsonl"))
}

fn open_queue(workspace_root: &Path, tag: &str, index: usize, capacity: usize) -> DurableQueue {
    let path = queue_path(workspace_root, tag, index);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    DurableQueue::open(path, capacity)
}

/// Start OTLP export of ops signals for a standalone process at
/// `workspace_root`, its queue files tagged `tag`.
#[must_use]
pub fn start(
    config: &ObservabilityConfig,
    workspace_root: &Path,
    tag: &str,
) -> Vec<tokio::task::JoinHandle<()>> {
    let planned = plan(config, tag);
    if planned.is_empty() {
        return Vec::new();
    }
    let host_id = crate::sweep_registry::host_identity();
    let batch = resolve_batch_size(config);
    let flush = Duration::from_secs(resolve_flush_interval_secs(config));
    let capacity = resolve_queue_capacity(config);
    let mut handles = Vec::new();
    let mut queues = Vec::new();
    for Planned {
        index,
        endpoint,
        exporter,
    } in planned
    {
        let queue = Arc::new(open_queue(workspace_root, tag, index, capacity));
        let status = Arc::new(ExportStatus::started(
            &host_id,
            &endpoint,
            ExporterKind::Otlp.name(),
            flush.as_secs(),
        ));
        status.attach_queue(queue.clone());
        handles.push(sender::spawn_task(queue.clone(), exporter, batch, flush, status));
        queues.push(queue);
    }
    if let Some(sink) = ops::sink_for_otlp_queues(queues, &host_id) {
        ops::register_global_ops_sink(sink);
        log::info!("{tag}: exporting ops spans and counters over OTLP");
    }
    handles
}

/// Register the process-global ops sink for a short-lived process tagged
/// `tag`, without spawning senders: every `emit_span` / `emit_record` lands
/// in the same tagged queue files, and a [`flush_pending`] (this process, at
/// exit) or a later process's flush drains them. `false` when no OTLP
/// exporter is configured: nothing was registered and emission stays a no-op.
/// This is the one-shot counterpart of [`start`] (#14129): the worker's
/// `filing-lock` subcommand lives for about a second, too short for senders.
#[must_use]
pub fn register_sink(config: &ObservabilityConfig, workspace_root: &Path, tag: &str) -> bool {
    let planned = plan(config, tag);
    if planned.is_empty() {
        return false;
    }
    let host_id = crate::sweep_registry::host_identity();
    let capacity = resolve_queue_capacity(config);
    let queues = planned
        .iter()
        .map(|p| Arc::new(open_queue(workspace_root, tag, p.index, capacity)))
        .collect::<Vec<_>>();
    match ops::sink_for_otlp_queues(queues, &host_id) {
        Some(sink) => {
            ops::register_global_ops_sink(sink);
            true
        }
        None => false,
    }
}

/// Jobs and the sender share each exporter's journal. All ordinary ops
/// producers (including GhInvocation during credential lookup) enqueue to
/// this writer without opening or locking a journal on the admission thread.
/// The writer persists reports even while a long-running job is in flight.
struct JobIntake {
    sender: mpsc::Sender<JobMessage>,
}

enum JobMessage {
    Record(Box<TelemetryEnvelope>, Option<mpsc::Sender<std::io::Result<()>>>),
    Drain(mpsc::Sender<std::io::Result<()>>),
}

fn intake_closed() -> std::io::Error {
    std::io::Error::other("session telemetry writer stopped")
}

impl JobIntake {
    fn start(paths: Vec<PathBuf>, capacity: usize) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("session-ops-intake".into())
            .spawn(move || {
                let mut queues: Option<Vec<DurableQueue>> = None;
                for message in receiver {
                    match message {
                        JobMessage::Record(envelope, completed) => {
                            let queues = queues.get_or_insert_with(|| {
                                paths
                                    .iter()
                                    .map(|path| DurableQueue::open(path.clone(), capacity))
                                    .collect()
                            });
                            let result = queues
                                .iter()
                                .map(|queue| queue.push_durable((*envelope).clone()))
                                .fold(Ok(()), Result::and);
                            if let Some(completed) = completed {
                                let _ = completed.send(result);
                            } else if let Err(error) = result {
                                log::warn!("could not queue session telemetry: {error}");
                            }
                        }
                        JobMessage::Drain(completed) => {
                            let result = queues
                                .iter()
                                .flatten()
                                .map(DurableQueue::sync_for_reopen)
                                .fold(Ok(()), Result::and);
                            let _ = completed.send(result);
                        }
                    }
                }
            })?;
        Ok(Self { sender })
    }

    /// Confirm earlier offers reached their journals before the exit flush
    /// opens separate queue handles. The lease and reporters are done.
    fn drain(&self, deadline: Instant) -> std::io::Result<()> {
        let (completed, wait) = mpsc::channel();
        self.sender
            .send(JobMessage::Drain(completed))
            .map_err(|_| intake_closed())?;
        wait.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "session telemetry writer did not acknowledge queued records before the flush deadline",
                ),
                mpsc::RecvTimeoutError::Disconnected => intake_closed(),
            })?
    }
}

impl super::queue::QueueSink for JobIntake {
    fn offer(&self, envelope: TelemetryEnvelope) {
        if self
            .sender
            .send(JobMessage::Record(Box::new(envelope), None))
            .is_err()
        {
            log::warn!("could not queue session telemetry: {}", intake_closed());
        }
    }

    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        let (completed, wait) = mpsc::channel();
        self.sender
            .send(JobMessage::Record(Box::new(envelope), Some(completed)))
            .map_err(|_| intake_closed())?;
        wait.recv().map_err(|_| intake_closed())?
    }
}

// The session CLI registers a single process-global sink. Share its writer
// on repeat registration, so the same sink's pending records are drained.
static JOB_INTAKE: OnceLock<Option<Arc<JobIntake>>> = OnceLock::new();

pub(crate) struct JobExport {
    config: ObservabilityConfig,
    root: PathBuf,
    tag: String,
    planned: Vec<Planned>,
    intake: Arc<JobIntake>,
}

impl JobExport {
    pub(crate) fn register(config: ObservabilityConfig, root: &Path, tag: String) -> Option<Self> {
        let planned = plan(&config, &tag);
        if planned.is_empty() {
            return None;
        }
        let intake = JOB_INTAKE
            .get_or_init(|| {
                let paths = planned
                    .iter()
                    .map(|p| queue_path(root, &tag, p.index))
                    .collect();
                match JobIntake::start(paths, resolve_queue_capacity(&config)) {
                    Ok(intake) => Some(Arc::new(intake)),
                    Err(error) => {
                        log::warn!("could not start session telemetry writer: {error}");
                        None
                    }
                }
            })
            .as_ref()?
            .clone();
        ops::register_global_ops_sink(ops::OpsSink::new(
            intake.clone(),
            crate::sweep_registry::host_identity(),
        ));
        Some(Self {
            config,
            root: root.to_owned(),
            tag,
            planned,
            intake,
        })
    }

    pub(crate) fn flush(self, timeout: Duration) -> std::io::Result<Delivery> {
        let deadline = Instant::now() + timeout;
        self.intake.drain(deadline)?;
        if Instant::now() >= deadline {
            return Ok(Delivery::Queued);
        }
        let sender_tag = format!("export-{}", self.tag);
        let lock_path = queue_path(&self.root, &sender_tag, 0).with_extension("lock");
        let Some(sender_lock) = crate::fs_util::FileLock::try_lock_exclusive(&lock_path)? else {
            return Ok(Delivery::Queued);
        };
        Ok(flush(
            &self.config,
            &self.root,
            &self.tag,
            self.planned,
            deadline,
            sender_lock,
            Some(sender_tag),
        )
        .delivery())
    }
}

/// What one [`deliver`] or [`flush_pending`] call came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Every exporter's queue is empty: the record (and anything an earlier
    /// call left) was exported.
    Exported,
    /// The record is durably queued but not all of it was exported within the
    /// timeout; the next [`deliver`] (or [`flush_pending`]) retries it.
    Queued,
}

/// Per exporter (by its index in the config's OTLP entries), what a
/// [`deliver`] came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The targeted exporters whose queue drained: they have the record.
    pub drained: Vec<usize>,
    /// The targeted exporters still holding it (failed, or out of time).
    pub pending: Vec<usize>,
}

impl Report {
    /// Everything targeted drained.
    #[must_use]
    pub fn delivery(&self) -> Delivery {
        if self.pending.is_empty() {
            Delivery::Exported
        } else {
            Delivery::Queued
        }
    }
}

/// Set while a flush thread runs: it can outlive its caller's timeout, and a
/// second writer on the same queue files would rewrite them from a stale
/// in-memory copy and drop a record (#12831).
static FLUSH_BUSY: AtomicBool = AtomicBool::new(false);

/// Held by whoever may write the queue files; released on drop.
struct Busy;

impl Busy {
    fn acquire() -> Option<Busy> {
        // Lazy: an eagerly built `Busy` would clear the flag on its drop.
        (!FLUSH_BUSY.swap(true, Ordering::AcqRel)).then(|| Busy)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        FLUSH_BUSY.store(false, Ordering::Release);
    }
}

/// Queue `record` durably for a process tagged `tag`, then try once, for at
/// most `timeout`, to export what each targeted exporter has queued. For a
/// process too short-lived to run a sender (the watchdog, #12806).
///
/// `only` names the exporters that get the record (all when `None`).
/// Everywhere, `supersedes` first removes the queued records it matches, so a
/// record about an incident replaces the older ones instead of piling up
/// behind a dead exporter, and an exporter left out never sends a stale one.
///
/// # Errors
/// No OTLP exporter is configured, no queue could be written durably, or an
/// earlier flush still runs (nothing was touched; try again later).
pub fn deliver(
    config: &ObservabilityConfig,
    workspace_root: &Path,
    tag: &str,
    record: &TelemetryRecord,
    only: Option<&[usize]>,
    supersedes: impl Fn(&TelemetryRecord) -> bool,
    timeout: Duration,
) -> Result<Report, String> {
    let deadline = Instant::now() + timeout;
    let Some(busy) = Busy::acquire() else {
        return Err("an earlier flush is still running".to_string());
    };
    let planned = plan(config, tag);
    if planned.is_empty() {
        return Err("no OTLP exporter is configured".to_string());
    }
    deliver_planned(config, workspace_root, tag, planned, record, only, supersedes, deadline, busy)
}

#[allow(clippy::too_many_arguments)]
fn deliver_planned(
    config: &ObservabilityConfig,
    workspace_root: &Path,
    tag: &str,
    planned: Vec<Planned>,
    record: &TelemetryRecord,
    only: Option<&[usize]>,
    supersedes: impl Fn(&TelemetryRecord) -> bool,
    deadline: Instant,
    busy: Busy,
) -> Result<Report, String> {
    let capacity = resolve_queue_capacity(config);
    let host_id = crate::sweep_registry::host_identity();
    let mut targets = Vec::new();
    let mut unqueued = Vec::new();
    let mut last_error = String::new();
    let mut prune_error: Option<String> = None;
    for p in planned {
        let path = queue_path(workspace_root, tag, p.index);
        let targeted = only.is_none_or(|only| only.contains(&p.index));
        let offer = targeted.then(|| TelemetryEnvelope::new(host_id.clone(), record.clone()));
        match DurableQueue::prune_and_offer(
            &path,
            capacity,
            deadline,
            |e| !supersedes(&e.record),
            offer,
        ) {
            Ok(()) if targeted => targets.push(p),
            Err(error) if targeted => {
                last_error = format!("{}: {error}", path.display());
                unqueued.push(p.index);
            }
            Err(error) => {
                log::warn!("{tag}: failed to prune {}: {error}", path.display());
                prune_error = Some(format!("{}: {error}", path.display()));
            }
            Ok(()) => {}
        }
    }
    if targets.is_empty() && !unqueued.is_empty() {
        return Err(format!("could not queue the record durably ({last_error})"));
    }
    // A queue we could not prune may still export a superseded record later.
    // Surface that so the caller keeps its retry marker and the original
    // recipient list instead of treating the call as settled.
    if let Some(error) = prune_error {
        return Err(format!("could not prune superseded records ({error})"));
    }
    let mut report = flush(config, workspace_root, tag, targets, deadline, busy, None);
    // A queue that would not take the record is still owed it.
    report.pending.extend(unqueued);
    Ok(report)
}

/// Try once, for at most `timeout`, to export whatever earlier [`deliver`]
/// calls of a process tagged `tag` left queued. `None` when no OTLP exporter
/// is configured; [`Delivery::Queued`] while an earlier flush still runs.
#[must_use]
pub fn flush_pending(
    config: &ObservabilityConfig,
    workspace_root: &Path,
    tag: &str,
    timeout: Duration,
) -> Option<Delivery> {
    let deadline = Instant::now() + timeout;
    let planned = plan(config, tag);
    if planned.is_empty() {
        return None;
    }
    let Some(busy) = Busy::acquire() else {
        return Some(Delivery::Queued);
    };
    Some(flush(config, workspace_root, tag, planned, deadline, busy, None).delivery())
}

/// Drain each planned exporter's queue on a private runtime and thread.
/// The caller waits until its deadline. The thread holds the sender guard
/// until it finishes. A queue whose export fails keeps its records.
fn flush(
    config: &ObservabilityConfig,
    workspace_root: &Path,
    tag: &str,
    planned: Vec<Planned>,
    deadline: Instant,
    guard: impl Send + 'static,
    prior_queue_tag: Option<String>,
) -> Report {
    let indices: Vec<usize> = planned.iter().map(|p| p.index).collect();
    if indices.is_empty() || Instant::now() >= deadline {
        return Report {
            pending: indices,
            ..Report::default()
        };
    }
    let capacity = resolve_queue_capacity(config);
    let batch = resolve_batch_size(config);
    let flush_secs = resolve_flush_interval_secs(config);
    let host_id = crate::sweep_registry::host_identity();
    let root = workspace_root.to_path_buf();
    let tag = tag.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(format!("{tag}-otlp-flush"))
        .spawn(move || {
            let _guard = guard;
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            for p in planned {
                let status = ExportStatus::started(
                    &host_id,
                    &p.endpoint,
                    ExporterKind::Otlp.name(),
                    flush_secs,
                );
                // Earlier session jobs rotated a batch into a separate export
                // journal. Drain that backlog first. Keep both journals at
                // their original paths with their locks and loss ledgers.
                let prior = prior_queue_tag.as_deref().filter(|prior| {
                    queue_path(&root, prior, p.index)
                        .try_exists()
                        .unwrap_or(true)
                });
                let drained = prior.into_iter().chain([tag.as_str()]).all(|queue_tag| {
                    let queue = open_queue(&root, queue_tag, p.index, capacity);
                    loop {
                        match rt.block_on(sender::try_flush(&queue, &p.exporter, batch, &status)) {
                            sender::FlushOutcome::Sent(_) => {}
                            sender::FlushOutcome::Empty => break true,
                            sender::FlushOutcome::Failed => break false,
                        }
                    }
                });
                // Reported as each finishes, so a live exporter is not held
                // up behind a dead one that eats the timeout.
                let _ = tx.send((p.index, drained));
            }
        });
    let mut report = Report::default();
    if spawned.is_err() {
        report.pending = indices;
        return report;
    }
    while report.drained.len() + report.pending.len() < indices.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((index, true)) => report.drained.push(index),
            Ok((index, false)) => report.pending.push(index),
            Err(_) => break,
        }
    }
    let missing: Vec<usize> = indices
        .into_iter()
        .filter(|i| !report.drained.contains(i) && !report.pending.contains(i))
        .collect();
    report.pending.extend(missing);
    report
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::observability::RawExporterEntry;
    use serial_test::serial;
    use std::io::{Read, Write};

    const TAG: &str = "ops-test";
    const T: Duration = Duration::from_secs(10);

    /// A loopback OTLP receiver answering 200 to everything.
    fn live_endpoint() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(n) = s.read(&mut chunk) else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                  content-length: 2\r\nconnection: close\r\n\r\n{}",
                            );
                            return;
                        }
                    }
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A loopback port nothing listens on.
    fn dead_endpoint() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
    }

    /// Exporter 0 is `first`, exporter 1 is `second`.
    fn config(dir: &Path, first: &str, second: &str) -> ObservabilityConfig {
        let key = dir.join("ingest.key");
        std::fs::write(&key, "k\n").unwrap();
        let raw = |endpoint: &str| RawExporterEntry {
            max_batch_bytes: None,
            kind: "otlp".to_string(),
            endpoint: Some(endpoint.to_string()),
            headers_file: None,
        };
        ObservabilityConfig {
            enabled: Some(true),
            ingest_key_file: Some(key.to_string_lossy().into_owned()),
            exporters: Some(vec![raw(first), raw(second)]),
            ..Default::default()
        }
    }

    fn record(rule: &str, state: &str) -> TelemetryRecord {
        let alert = crate::alerts::Alert::new(
            rule,
            "loom-daemon",
            "t",
            crate::alerts::Severity::Critical,
            if state == "open" {
                crate::alerts::State::Open
            } else {
                crate::alerts::State::Resolved
            },
        );
        TelemetryRecord::AlertTransition(crate::alerts::record(&alert, "h", chrono::Utc::now()))
    }

    fn same_rule(rule: &'static str) -> impl Fn(&TelemetryRecord) -> bool {
        move |r| matches!(r, TelemetryRecord::AlertTransition(q) if q.rule == rule)
    }

    fn queued(dir: &Path, index: usize) -> Vec<String> {
        open_queue(dir, TAG, index, 100)
            .peek_batch(100)
            .into_iter()
            .map(|e| match e.record {
                TelemetryRecord::AlertTransition(q) => format!("{}:{}", q.rule, q.state),
                _ => "other".to_string(),
            })
            .collect()
    }

    /// Two OTLP exporters (`resolve_exporters` keeps one per kind today, so
    /// the config path cannot plan two): index 0 at `first`, 1 at `second`.
    fn put(
        dir: &Path,
        endpoints: [&str; 2],
        record: &TelemetryRecord,
        only: Option<&[usize]>,
        rule: &'static str,
    ) -> Result<Report, String> {
        let planned = endpoints
            .iter()
            .enumerate()
            .map(|(index, endpoint)| Planned {
                index,
                endpoint: (*endpoint).to_string(),
                exporter: otlp::OtlpExporter::with_headers_file(
                    (*endpoint).to_string(),
                    Some("k".to_string()),
                    None,
                )
                .unwrap(),
            })
            .collect();
        let busy = Busy::acquire().expect("nothing else flushing");
        deliver_planned(
            &config(dir, endpoints[0], endpoints[1]),
            dir,
            TAG,
            planned,
            record,
            only,
            same_rule(rule),
            Instant::now() + T,
            busy,
        )
    }

    #[test]
    #[serial]
    fn a_dead_exporter_does_not_stop_the_live_one_and_the_report_says_which() {
        let d = tempfile::tempdir().unwrap();
        let (dead, live) = (dead_endpoint(), live_endpoint());
        let report = put(d.path(), [&dead, &live], &record("r", "open"), None, "r").unwrap();
        assert_eq!(report.drained, vec![1]);
        assert_eq!(report.pending, vec![0]);
        assert_eq!(report.delivery(), Delivery::Queued);
        assert_eq!(queued(d.path(), 0), vec!["r:open"]);
        assert!(queued(d.path(), 1).is_empty());
        // The resolve goes to the exporter that has the open: delivered, even
        // though the other one stays dead.
        let report =
            put(d.path(), [&dead, &live], &record("r", "resolved"), Some(&[1]), "r").unwrap();
        assert_eq!(report.drained, vec![1]);
        assert!(report.pending.is_empty());
        assert_eq!(report.delivery(), Delivery::Exported);
        assert!(queued(d.path(), 0).is_empty(), "the open the dead one holds is dropped");
    }

    #[test]
    #[serial]
    fn a_record_goes_only_to_the_named_exporters_and_replaces_the_queued_one() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (dead_endpoint(), dead_endpoint());
        put(d.path(), [&a, &b], &record("r", "open"), None, "r").unwrap();
        assert_eq!(queued(d.path(), 0), vec!["r:open"]);
        assert_eq!(queued(d.path(), 1), vec!["r:open"]);
        // Re-sending replaces, not piles up.
        put(d.path(), [&a, &b], &record("r", "open"), None, "r").unwrap();
        assert_eq!(queued(d.path(), 0), vec!["r:open"]);
        // The resolve goes to exporter 1 only; exporter 0's queued open is
        // dropped, not left to go out after the incident ended.
        let report = put(d.path(), [&a, &b], &record("r", "resolved"), Some(&[1]), "r").unwrap();
        assert_eq!(report.pending, vec![1]);
        assert!(queued(d.path(), 0).is_empty());
        assert_eq!(queued(d.path(), 1), vec!["r:resolved"]);
        // An unrelated rule's queued record is left alone.
        put(d.path(), [&a, &b], &record("other", "open"), None, "other").unwrap();
        put(d.path(), [&a, &b], &record("r", "resolved"), Some(&[]), "r").unwrap();
        assert_eq!(queued(d.path(), 0), vec!["other:open"]);
        assert_eq!(queued(d.path(), 1), vec!["other:open"]);
    }

    #[test]
    #[serial]
    fn a_second_writer_is_refused_while_a_flush_runs() {
        let d = tempfile::tempdir().unwrap();
        let cfg = config(d.path(), &dead_endpoint(), &live_endpoint());
        let busy = Busy::acquire().expect("nothing else flushing");
        let err = deliver(&cfg, d.path(), TAG, &record("r", "open"), None, same_rule("r"), T)
            .unwrap_err();
        assert!(err.contains("still running"), "{err}");
        assert_eq!(flush_pending(&cfg, d.path(), TAG, T), Some(Delivery::Queued));
        assert!(!queue_path(d.path(), TAG, 0).exists(), "the queue file was not touched");
        drop(busy);
        assert!(deliver(&cfg, d.path(), TAG, &record("r", "open"), None, same_rule("r"), T).is_ok());
    }

    #[test]
    #[serial]
    fn prune_only_delivery_commits_the_trim_that_removed_a_superseded_alert() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut cfg = config(root, &dead_endpoint(), &dead_endpoint());
        cfg.queue_capacity = Some(2);
        let path = queue_path(root, TAG, 0);
        let queue = DurableQueue::open(path.clone(), 8);
        for rule in ["resolved-rule", "other-a", "other-b"] {
            queue
                .push_durable(TelemetryEnvelope::new("h", record(rule, "open")))
                .unwrap();
        }
        let resolve = || {
            deliver(
                &cfg,
                root,
                TAG,
                &record("resolved-rule", "resolved"),
                Some(&[]),
                same_rule("resolved-rule"),
                T,
            )
        };
        let temporary = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        std::fs::create_dir(&temporary).unwrap();
        assert!(resolve().is_err(), "a failed trim must leave the watchdog's delivery retryable");
        assert_eq!(queue.peek_batch(8).len(), 3);
        std::fs::remove_dir(temporary).unwrap();
        assert_eq!(resolve().unwrap().delivery(), Delivery::Exported);
        assert_eq!(queued(root, 0), ["other-a:open", "other-b:open"]);
        assert_eq!(DurableQueue::open(path, 8).dropped_by_reason()["capacity_shrink"], 1);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn deliver_returns_a_retryable_error_while_a_peer_holds_the_queue_lock() {
        let d = tempfile::tempdir().unwrap();
        let path = queue_path(d.path(), TAG, 0);
        let lock =
            crate::fs_util::FileLock::lock_exclusive(&path.with_extension("jsonl.lock")).unwrap();
        let cfg = config(d.path(), &live_endpoint(), &dead_endpoint());
        let alert = record("r", "open");
        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let result = deliver(
                    &cfg,
                    d.path(),
                    TAG,
                    &alert,
                    None,
                    same_rule("r"),
                    Duration::from_millis(60),
                );
                tx.send(result).unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(1));
            drop(lock);
            result
        });
        let error = result.expect("delivery waited for the peer").unwrap_err();
        assert!(error.contains("queue delivery deadline expired"), "{error}");
        assert!(!path.exists(), "the timed-out offer never reached the journal");
        let retry = deliver(&cfg, d.path(), TAG, &alert, None, same_rule("r"), T).unwrap();
        assert_eq!(retry.delivery(), Delivery::Exported);
    }

    #[test]
    #[serial]
    fn a_flush_that_outlives_its_timeout_keeps_the_queue_files_to_itself() {
        let d = tempfile::tempdir().unwrap();
        // Accepts and never answers: the flush thread outlives a short timeout.
        let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://127.0.0.1:{}", hang.local_addr().unwrap().port());
        let held = std::thread::spawn(move || {
            let conns: Vec<_> = hang.incoming().take(1).collect();
            std::thread::sleep(Duration::from_secs(3));
            drop(conns);
        });
        let cfg = config(d.path(), &endpoint, &dead_endpoint());
        let report = deliver(
            &cfg,
            d.path(),
            TAG,
            &record("r", "open"),
            None,
            same_rule("r"),
            Duration::from_millis(300),
        )
        .unwrap();
        assert_eq!(report.delivery(), Delivery::Queued);
        // Same tick, another alert: refused while the first flush still runs.
        let second = deliver(&cfg, d.path(), TAG, &record("q", "open"), None, same_rule("q"), T);
        assert!(second.is_err());
        assert_eq!(queued(d.path(), 0), vec!["r:open"], "no record dropped or added");
        held.join().unwrap();
    }

    #[test]
    #[serial]
    fn session_job_flush_times_out_waiting_for_a_blocked_writer() {
        use crate::observability::queue::QueueSink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = config(root, &live_endpoint(), &dead_endpoint());
        let path = queue_path(root, TAG, 0);
        let lock =
            crate::fs_util::FileLock::lock_exclusive(&path.with_extension("jsonl.lock")).unwrap();
        let intake = Arc::new(JobIntake::start(vec![path], 10).unwrap());
        intake.offer(TelemetryEnvelope::new("host", record("blocked", "open")));
        let job = JobExport {
            planned: plan(&config, TAG),
            config,
            root: root.to_owned(),
            tag: TAG.to_owned(),
            intake: intake.clone(),
        };
        let (done, result) = mpsc::channel();
        let flush = std::thread::spawn(move || {
            done.send(job.flush(Duration::from_millis(100))).unwrap();
        });
        let finished_while_locked = result.recv_timeout(Duration::from_secs(2));
        drop(lock);
        flush.join().unwrap();
        let error = finished_while_locked.unwrap().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        intake.drain(Instant::now() + T).unwrap();
        assert_eq!(queued(root, 0), ["blocked:open"]);
    }

    #[test]
    #[serial]
    fn session_job_flush_retries_a_failed_journal_write_before_reporting_delivery() {
        use crate::observability::ops::reaper::{
            seat_reclaim_span, SeatAttempt, SEAT_TRIGGER_ADMISSION,
        };
        use crate::observability::queue::QueueSink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = queue_path(root, TAG, 0);
        let lock = path.with_extension("jsonl.lock");
        std::fs::create_dir_all(&lock).unwrap();
        let intake = Arc::new(JobIntake::start(vec![path.clone()], 10).unwrap());
        let span = seat_reclaim_span(
            &SeatAttempt {
                account: "seat-a",
                outcome: "reclaimed",
                trigger: SEAT_TRIGGER_ADMISSION,
                image: None,
                bytes: 0,
                scratch_removed: 0,
                worktrees_removed: 0,
                trees_removed: 0,
                clones_removed: 0,
                elapsed: Duration::ZERO,
                walk_unreachable: None,
            },
            "host",
            chrono::Utc::now(),
        );
        let envelope = TelemetryEnvelope::new("host", TelemetryRecord::Span(span));
        intake.offer(envelope.clone());
        let flush_to = |endpoint: &str| {
            let config = config(root, endpoint, endpoint);
            JobExport {
                planned: plan(&config, TAG),
                config,
                root: root.to_owned(),
                tag: TAG.to_owned(),
                intake: intake.clone(),
            }
            .flush(T)
        };
        let offline = dead_endpoint();
        let failed = flush_to(&offline);
        std::fs::remove_dir(&lock).unwrap();
        // Another process commits while this writer still has a buffered
        // offer. Both records must survive a reopen, in order, exactly once.
        let peer = TelemetryEnvelope::new("peer", record("other-job", "open"));
        DurableQueue::open(path.clone(), 10)
            .push_durable(peer.clone())
            .unwrap();
        assert_eq!(flush_to(&offline).unwrap(), Delivery::Queued);
        assert_eq!(DurableQueue::open(path.clone(), 10).peek_batch(10), [peer, envelope]);
        assert!(failed.is_err(), "{failed:?}");
        let collector = crate::fleet_dispatch::test_server::TestServer::start(|_, _| {
            (200, serde_json::json!({}))
        });
        assert_eq!(flush_to(&collector.url()).unwrap(), Delivery::Exported);
        let traces = collector.requests_to("/v1/traces");
        assert_eq!(traces.len(), 1);
        let spans = traces[0]["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0]["name"], "loom.seat_reclaim");
        assert!(DurableQueue::open(path, 10).is_empty());
    }

    #[test]
    #[serial]
    fn session_job_exports_preserve_queue_overflow_across_flushes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut config = config(root, &live_endpoint(), &dead_endpoint());
        config.queue_capacity = Some(1);
        let prior = open_queue(root, &format!("export-{TAG}"), 0, 1);
        prior
            .push_durable(TelemetryEnvelope::new("host", record("older-job", "open")))
            .unwrap();
        let intake = Arc::new(JobIntake::start(vec![queue_path(root, TAG, 0)], 1).unwrap());
        for expected_losses in 1..=2 {
            use crate::observability::queue::QueueSink;
            for rule in ["evicted", "survivor"] {
                intake.offer(TelemetryEnvelope::new("host", record(rule, "open")));
            }
            let job = JobExport {
                config: config.clone(),
                planned: plan(&config, TAG),
                root: root.to_owned(),
                tag: TAG.to_owned(),
                intake: intake.clone(),
            };
            assert_eq!(job.flush(T).unwrap(), Delivery::Exported);
            assert!(prior.peek_batch(1).is_empty());
            let queue = open_queue(root, TAG, 0, 1);
            assert!(queue.is_empty());
            assert_eq!(queue.dropped_by_reason().get("queue_overflow"), Some(&expected_losses));
        }
    }

    /// #14129: the one-shot counterpart of `start` registers the global sink
    /// with no senders, a span emitted through the global path (the worker's
    /// filing tier does exactly this) lands in the tagged queue file, and the
    /// exit `flush_pending` exports it. One exporter in effect:
    /// `resolve_exporters` dedupes by kind, so a second OTLP entry would
    /// never be planned, and only index 0's queue file exists.
    #[test]
    #[serial]
    fn register_sink_makes_a_one_shot_process_emit_and_flush_drains_it() {
        let d = tempfile::tempdir().unwrap();
        let cfg = config(d.path(), &live_endpoint(), &dead_endpoint());
        assert!(register_sink(&cfg, d.path(), TAG), "an OTLP config registers");
        assert!(ops::global_ops_sink().is_some(), "the global sink is registered");
        let facts = crate::fleet_dispatch::client::CallFacts {
            endpoint: crate::fleet_dispatch::proto::FILING_LOCK_PATH,
            result: "granted",
            latency: Duration::ZERO,
            ..Default::default()
        };
        ops::emit_span(crate::fleet_dispatch::client::span(&facts, chrono::Utc::now()));
        assert!(
            queued(d.path(), 0).iter().all(|q| q == "other"),
            "the span was offered to the queue: {:?}",
            queued(d.path(), 0)
        );
        assert_eq!(
            flush_pending(&cfg, d.path(), TAG, T),
            Some(Delivery::Exported),
            "the exporter drained"
        );
        assert!(queued(d.path(), 0).is_empty());
    }

    #[test]
    #[serial]
    fn register_sink_without_an_otlp_exporter_registers_nothing() {
        let d = tempfile::tempdir().unwrap();
        let cfg = ObservabilityConfig::default();
        assert!(!register_sink(&cfg, d.path(), TAG));
    }
}
