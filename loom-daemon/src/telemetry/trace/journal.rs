//! Process-safe execution journals. Children never open the daemon export queue.
use super::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// #16148: the model a closing `loom.role_attempt` carries, off its run spans.
pub mod role_model;
/// #16652: the runtime session identity a closing `loom.role_attempt` carries,
/// off its run spans.
pub mod role_session;

/// #16653: the forge outputs a closing `loom.role_attempt` carries.
pub mod forge_output;
/// #18045: seeding and absorbing a session container's copy of a journal.
pub mod relay;

pub const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_ENTRY_BYTES: usize = 32 * 1024;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);

// Test-only counters for the durability barriers this module issues *besides*
// the per-boundary journal write (Issue #8643). Thread-local, so tests running
// in parallel never observe one another's counts.
#[cfg(test)]
thread_local! {
    static PARENT_DIR_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CURSOR_COMMITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_barrier(counter: &'static std::thread::LocalKey<std::cell::Cell<usize>>) {
    counter.with(|slot| slot.set(slot.get() + 1));
}

/// Test-only daemon stops inside [`Journal::recover_abandoned`] (#15911): a
/// test arms one, and the pass returns there as if the process had died,
/// leaving exactly the lines a crash at that point leaves. Thread-local, so
/// parallel tests never stop one another's recovery.
#[cfg(test)]
pub(crate) mod recovery_stop {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Stop {
        /// The markers are owed; no span has closed.
        AfterMarkersOwed,
        /// The spans are closed; no marker is paid.
        AfterSpansClosed,
    }

    thread_local! {
        static ARMED: std::cell::Cell<Option<Stop>> = const { std::cell::Cell::new(None) };
    }

    /// Stop the next recovery on this thread at `stop`.
    pub(crate) fn arm(stop: Stop) {
        ARMED.with(|slot| slot.set(Some(stop)));
    }

    /// Whether the armed stop is `at`; disarms it when it is.
    pub(super) fn reached(at: Stop) -> bool {
        ARMED.with(|slot| {
            let hit = slot.get() == Some(at);
            if hit {
                slot.set(None);
            }
            hit
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSpan {
    pub record: SpanRecord,
    pub owner_pid: u32,
    #[serde(default)]
    pub owner_observed_at: Option<DateTime<Utc>>,
    /// The process responsible for recording the authoritative terminal result.
    /// Worker ownership may change without releasing this supervisor's claim.
    #[serde(default)]
    pub supervisor_pid: Option<u32>,
    #[serde(default)]
    pub supervisor_observed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "span")]
enum Entry {
    Started(ActiveSpan),
    Completed(SpanRecord),
    Supervisor {
        context: TraceContext,
        pid: u32,
        observed_at: DateTime<Utc>,
    },
    Owner {
        context: TraceContext,
        pid: u32,
        #[serde(default)]
        observed_at: Option<DateTime<Utc>>,
    },
}

#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
}
impl Journal {
    pub fn for_context(path: &Path) -> Self {
        Self {
            path: path.with_extension("jsonl"),
        }
    }
    pub fn from_path(path: PathBuf) -> Self {
        Self { path }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// How many times [`Self::lock`] reopens a journal that was retired out
    /// from under the descriptor it had just locked (#15911).
    const LINK_RETRIES: usize = 3;
    fn lock(&self) -> Result<File> {
        self.lock_cancellable(&|| false)
    }
    fn lock_cancellable(&self, cancelled: &dyn Fn() -> bool) -> Result<File> {
        let file = self.lock_file(cancelled)?;
        anyhow::ensure!(file.metadata()?.len() <= MAX_JOURNAL_BYTES, "trace journal full");
        Ok(file)
    }
    fn lock_file(&self, cancelled: &dyn Fn() -> bool) -> Result<File> {
        let parent = self.path.parent().context("journal has no parent")?;
        std::fs::create_dir_all(parent)?;
        // #15911: `retire_if_drained` unlinks a drained journal while holding
        // its lock. A writer that opened the path inside that window then
        // locks an inode nothing links to, and its append — a run's usage
        // span, written just after the backfill retired the journal —
        // vanishes with the descriptor, having reported success. So the
        // locked file is checked against the path and reopened when it is
        // no longer the one there.
        for _ in 0..Self::LINK_RETRIES {
            let mut options = OpenOptions::new();
            options.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(&self.path)?;
            Self::try_lock_for(|| file.try_lock(), "trace journal busy", cancelled)?;
            if !Self::is_at_path(&file, &self.path) {
                continue;
            }
            let len = file.metadata()?.len();
            // A parent-directory fsync durably links a *newly created* journal;
            // once the file holds a record that link is already stable, so
            // repeating it on every lock spends a barrier and buys nothing
            // (Issue #8643). The condition is "the journal is still empty", not
            // "this call created the file", and that difference is what keeps the
            // skip durability-neutral: creation happens before the lock is held,
            // so another process can legitimately open a file this one created and
            // has not yet fsynced. Whoever appends the FIRST record necessarily
            // holds the lock on a zero-length journal and therefore fsyncs the
            // directory before that record exists — no record is ever made durable
            // ahead of the directory entry a reader has to reach it through.
            if len == 0 {
                File::open(parent)?.sync_all()?;
                #[cfg(test)]
                count_barrier(&PARENT_DIR_SYNCS);
            }
            return Ok(file);
        }
        anyhow::bail!("trace journal retired while being locked")
    }
    /// Whether `file` is still the inode named at `path` — false once a retire
    /// unlinked it. Not asked where an inode has no identity to compare.
    fn is_at_path(file: &File, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(open) = file.metadata() else {
                return false;
            };
            std::fs::metadata(path)
                .is_ok_and(|at_path| at_path.dev() == open.dev() && at_path.ino() == open.ino())
        }
        #[cfg(not(unix))]
        {
            let _ = (file, path);
            true
        }
    }
    fn entries(file: &mut File) -> Result<Vec<Entry>> {
        let (entries, tail) = Self::read_entries(file)?;
        if let Some(complete_bytes) = tail {
            // The lock excludes a writer still appending. Repair its crashed
            // predecessor's tail before another record can be appended.
            file.set_len(complete_bytes)?;
            file.sync_data()?;
            log::warn!("observability: recovered incomplete trace journal tail");
        }
        Ok(entries)
    }

    /// Complete records and the offset of any unterminated final record.
    fn read_entries(file: &mut File) -> Result<(Vec<Entry>, Option<u64>)> {
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new(&mut *file);
        let mut entries = Vec::new();
        let mut complete_bytes = 0_u64;
        loop {
            let mut line = Vec::new();
            let size = reader
                .by_ref()
                .take(MAX_ENTRY_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)?;
            if size == 0 {
                return Ok((entries, None));
            }
            anyhow::ensure!(size <= MAX_ENTRY_BYTES, "trace journal entry exceeds bound");
            if line.last() != Some(&b'\n') {
                return Ok((entries, Some(complete_bytes)));
            }
            entries.push(serde_json::from_slice(&line)?);
            complete_bytes += size as u64;
        }
    }
    fn append(file: &mut File, entry: &Entry) -> Result<()> {
        let mut bytes = serde_json::to_vec(entry)?;
        bytes.push(b'\n');
        anyhow::ensure!(
            bytes.len() <= MAX_ENTRY_BYTES
                && file.metadata()?.len() + bytes.len() as u64 <= MAX_JOURNAL_BYTES,
            "trace journal full"
        );
        file.seek(SeekFrom::End(0))?;
        file.write_all(&bytes)?;
        file.sync_data()?;
        Ok(())
    }
    pub fn start(
        &self,
        context: TraceContext,
        parent: Option<&TraceContext>,
        name: SpanName,
        at: DateTime<Utc>,
        attributes: TraceAttributes,
    ) -> Result<ActiveSpan> {
        self.start_linked(context, parent, name, at, attributes, Vec::new())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn start_linked(
        &self,
        context: TraceContext,
        parent: Option<&TraceContext>,
        name: SpanName,
        at: DateTime<Utc>,
        attributes: TraceAttributes,
        links: Vec<super::SpanLink>,
    ) -> Result<ActiveSpan> {
        let mut file = self.lock()?;
        let entries = Self::entries(&mut file)?;
        if let Some(active) = entries.iter().find_map(|e| match e {
            Entry::Started(a) if a.record.context == context => Some(a),
            _ => None,
        }) {
            return Ok(active.clone());
        }
        let mut attributes = attributes;
        super::provenance::stamp(&mut attributes);
        if name == SpanName::RoleAttempt {
            let role = attributes.get("loom.role");
            // Count distinct attempt spans: a span's `Started` record is
            // re-appended on every annotation / recorded forge output (#16653),
            // so counting entries would skip attempt numbers.
            let attempt = entries
                .iter()
                .filter_map(|e| match e {
                    Entry::Started(s)
                        if s.record.name == name
                            && s.record.attributes.get("loom.role") == role =>
                    {
                        Some(s.record.context.span_id.as_str())
                    }
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                + 1;
            attributes
                .entry("loom.attempt".into())
                .or_insert_with(|| attempt.to_string());
        }
        let record = SpanRecord {
            context,
            parent_span_id: parent.map(|p| p.span_id.clone()),
            name,
            started_at: at,
            ended_at: at,
            status: SpanStatus::Unset,
            attributes,
            events: Vec::new(),
            links,
        }
        .bounded();
        // Container PIDs are not host PIDs. Zero prevents daemon orphan probes
        // from guessing; the authoritative parent/reaper closes them.
        let pid = if std::env::var_os("LOOM_SPAWN_CONTAINERIZED").is_some() {
            0
        } else {
            std::process::id()
        };
        let observed_at = Some(Utc::now());
        let active = ActiveSpan {
            record,
            owner_observed_at: observed_at,
            owner_pid: pid,
            supervisor_pid: Some(pid),
            supervisor_observed_at: observed_at,
        };
        Self::append(&mut file, &Entry::Started(active.clone()))?;
        Ok(active)
    }
    pub fn finish(
        &self,
        active: &ActiveSpan,
        at: DateTime<Utc>,
        status: SpanStatus,
        attributes: TraceAttributes,
    ) -> Result<()> {
        let mut file = self.lock()?;
        let entries = Self::entries(&mut file)?;
        if entries
            .iter()
            .any(|e| matches!(e, Entry::Completed(r) if r.context == active.record.context))
        {
            return Ok(());
        }
        let mut record = active.record.clone();
        record.ended_at = at.max(record.started_at);
        record.status = status;
        if active.record.name == SpanName::RoleAttempt {
            forge_output::carry_recorded(&mut record, &entries);
        }
        record.attributes.extend(attributes);
        if active.record.name == SpanName::RoleAttempt {
            Self::carry_launched(&mut record, &role_model::by_parent(&entries));
            Self::carry_launched_session(&mut record, &role_session::by_parent(&entries));
        }
        Self::append(&mut file, &Entry::Completed(record.bounded()))
    }
    /// Fold one [`forge_output::ForgeOutput`] into the active enclosing
    /// `loom.role_attempt` span for `caller` (#16653).
    ///
    /// Uses the same `Entry::Started` re-append as [`Self::annotate_active`]
    /// so no new journal entry variant is introduced; returns `false` when no
    /// active `RoleAttempt` ancestor exists in `caller`'s trace.
    pub fn record_forge_output(
        &self,
        caller: &TraceContext,
        output: &forge_output::ForgeOutput,
    ) -> Result<bool> {
        let mut file = self.lock()?;
        let Some(mut attempt) =
            forge_output::find_active_role_attempt(Self::entries(&mut file)?, caller)
        else {
            return Ok(false);
        };
        forge_output::fold(&mut attempt.record.attributes, output);
        attempt.record = attempt.record.bounded();
        Self::append(&mut file, &Entry::Started(attempt))?;
        Ok(true)
    }
    pub fn set_owner(&self, context: &TraceContext, pid: u32) -> Result<()> {
        let mut file = self.lock()?;
        Self::entries(&mut file)?;
        Self::append(
            &mut file,
            &Entry::Owner {
                context: context.clone(),
                pid,
                observed_at: Some(Utc::now()),
            },
        )
    }
    /// Adoption transfers only supervision, never the observed worker identity.
    pub fn set_supervisor(&self, context: &TraceContext, pid: u32) -> Result<()> {
        let mut file = self.lock()?;
        Self::entries(&mut file)?;
        Self::append(
            &mut file,
            &Entry::Supervisor {
                context: context.clone(),
                pid,
                observed_at: Utc::now(),
            },
        )
    }
    /// Add `attributes` to the open span `context` names, when it is still
    /// open and is `name` (Issue #15418: a seat drawn inside the adapter
    /// reaches the `loom.runtime.run` span the launcher opened before it).
    ///
    /// A span's `Started` entry is its mutable state until it completes, so
    /// this appends that entry again with the attributes folded in — the same
    /// record shape every reader already handles, with no new entry type an
    /// older binary would choke on. Readers fold a span's entries in order
    /// ([`Self::active_entries`]) and [`Self::drain`] exports only
    /// completions, so the re-appended entry is invisible to export and the
    /// next [`Self::finish`] of the span carries the attributes.
    ///
    /// A completed span is final: it is left alone and `false` is returned, as
    /// for a span this journal does not hold open under that name.
    pub fn annotate_active(
        &self,
        context: &TraceContext,
        name: SpanName,
        attributes: &TraceAttributes,
    ) -> Result<bool> {
        let mut file = self.lock()?;
        let Some(mut span) = Self::active_entries(Self::entries(&mut file)?)
            .into_iter()
            .find(|span| span.record.context == *context && span.record.name == name)
        else {
            return Ok(false);
        };
        span.record.attributes.extend(
            attributes
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        span.record = span.record.bounded();
        Self::append(&mut file, &Entry::Started(span))?;
        Ok(true)
    }

    /// The model and effort this journal's `loom.runtime.run` spans agreed on
    /// (#16734), or `None` when they named neither. A step's `loom.sweep`
    /// close reads them to say which model ran: its runs are all the one
    /// launch's, whatever span they sit under, so every run in the journal
    /// counts here and not only the ones under one parent.
    pub fn launch_facts(&self) -> Result<Option<role_model::LaunchFacts>> {
        self.step_failure_facts().map(|(launch, _)| launch)
    }

    /// `(launch_facts, build_gate_failed)` from one pass over the journal
    /// (#16734): `build_gate_failed` is `true` when the latest completed
    /// `build_gate.run` span in the journal closed with `SpanStatus::Error`.
    pub fn step_failure_facts(&self) -> Result<(Option<role_model::LaunchFacts>, bool)> {
        if !self.path.exists() {
            return Ok((None, false));
        }
        let mut file = self.lock()?;
        let mut runs: Vec<SpanRecord> = Vec::new();
        let mut build_gate_failed = false;
        for entry in Self::entries(&mut file)? {
            match entry {
                Entry::Started(active) if active.record.name == SpanName::RuntimeRun => {
                    runs.push(active.record);
                }
                Entry::Completed(record) => {
                    if record.name == SpanName::BuildGateRun {
                        build_gate_failed =
                            record.status == crate::telemetry::trace::SpanStatus::Error;
                    } else if record.name == SpanName::RuntimeRun {
                        runs.push(record);
                    }
                }
                Entry::Started(_) | Entry::Owner { .. } | Entry::Supervisor { .. } => {}
            }
        }
        let facts = role_model::launch_facts(runs.iter());
        Ok(((!facts.is_empty()).then_some(facts), build_gate_failed))
    }
    /// Every completed span still in the journal (drained or not), oldest
    /// first.
    pub fn completed(&self) -> Result<Vec<SpanRecord>> {
        let mut file = self.lock()?;
        Ok(Self::entries(&mut file)?
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::Completed(record) => Some(record),
                _ => None,
            })
            .collect())
    }
    /// Journal an already-complete span in one write (Issue #8908: a late
    /// `loom.runtime.usage` child whose interval is already known). An
    /// invalid record is refused rather than journalled.
    pub fn append_completed(&self, record: SpanRecord) -> Result<()> {
        record.validate().map_err(anyhow::Error::msg)?;
        let mut file = self.lock()?;
        Self::append(&mut file, &Entry::Completed(record.bounded()))
    }
    pub fn has_checkpoint_observations(&self) -> Result<bool> {
        let mut file = self.lock()?;
        Ok(Self::entries(&mut file)?.iter().any(|entry| matches!(entry, Entry::Completed(span) if span.attributes.get("loom.timing_source").is_some_and(|v| matches!(v.as_str(), "checkpoint_write_observed" | "owned_start_checkpoint_completion")))))
    }
    /// The journal's open spans. A usage-owed marker (see [`Self::owe_usage`])
    /// is not a span anyone runs or closes, so it is never listed here.
    pub fn active(&self) -> Result<Vec<ActiveSpan>> {
        let mut file = self.lock()?;
        Ok(Self::active_entries(Self::entries(&mut file)?))
    }
    fn active_entries(entries: Vec<Entry>) -> Vec<ActiveSpan> {
        Self::fold_open(&entries)
            .into_values()
            .filter(|span| !Self::is_owed_marker(&span.record))
            .collect()
    }

    /// Whether an open record is a usage-owed marker (#15911): the
    /// `loom.runtime.usage_missing` span the owed close pass would otherwise
    /// write, journalled as `Started`. No other writer starts a span of that
    /// name: every real one is journalled already complete.
    fn is_owed_marker(record: &SpanRecord) -> bool {
        record.name == SpanName::RuntimeUsageMissing
    }

    /// The usage this journal still owes (#15911): each usage-owed marker that
    /// nothing has satisfied. A marker is satisfied by a completed
    /// `loom.runtime.usage` or `loom.runtime.usage_missing` span under the
    /// same parent — one of them carries the marker's own span id, because a
    /// close pass's `usage_missing` span and the marker are derived from the
    /// same parent and scope — so the single append that records the usage,
    /// or why it is missing, is also the one that clears the debt. There is
    /// no separate clearing write for a crash to fall between.
    fn owed_entries(entries: &[Entry]) -> Vec<ActiveSpan> {
        let satisfied: std::collections::BTreeSet<&str> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Completed(record)
                    if matches!(
                        record.name,
                        SpanName::RuntimeUsage | SpanName::RuntimeUsageMissing
                    ) =>
                {
                    record.parent_span_id.as_ref().map(|p| p.as_str())
                }
                _ => None,
            })
            .collect();
        Self::fold_open(entries)
            .into_values()
            .filter(|span| {
                Self::is_owed_marker(&span.record)
                    && span
                        .record
                        .parent_span_id
                        .as_ref()
                        .is_none_or(|parent| !satisfied.contains(parent.as_str()))
            })
            .collect()
    }

    /// The usage-owed markers still unsatisfied (#15911), with their owners.
    pub fn owed(&self) -> Result<Vec<ActiveSpan>> {
        let mut file = self.lock()?;
        Ok(Self::owed_entries(&Self::entries(&mut file)?))
    }

    /// Record, durably and before the spans it guards close, that a close
    /// pass owes `marker`'s parent its usage (#15911). `marker` is the
    /// `loom.runtime.usage_missing` span recovery writes if that close pass
    /// never runs, so it already names the reason (`run_interrupted`); this
    /// process owns it. Until a usage or `usage_missing` span under the same
    /// parent is journalled the journal does not retire, and once this
    /// process is gone recovery completes `marker` as it stands. Returns
    /// `false`, writing nothing, when the debt is already recorded or paid.
    pub fn owe_usage(&self, marker: SpanRecord) -> Result<bool> {
        anyhow::ensure!(
            Self::is_owed_marker(&marker),
            "a usage-owed marker is a loom.runtime.usage_missing span"
        );
        marker.validate().map_err(anyhow::Error::msg)?;
        let mut file = self.lock()?;
        let entries = Self::entries(&mut file)?;
        let recorded = entries.iter().any(|entry| match entry {
            Entry::Started(span) => span.record.context == marker.context,
            Entry::Completed(record) => {
                record.context == marker.context
                    || (matches!(
                        record.name,
                        SpanName::RuntimeUsage | SpanName::RuntimeUsageMissing
                    ) && record.parent_span_id == marker.parent_span_id)
            }
            Entry::Owner { .. } | Entry::Supervisor { .. } => false,
        });
        if recorded {
            return Ok(false);
        }
        Self::append(&mut file, &Entry::Started(Self::owned_by_this_process(marker)))?;
        Ok(true)
    }

    /// `record` as an open entry this process owns and supervises. A
    /// usage-owed marker always names the daemon's own pid, never the
    /// containerized `0` [`Self::start_linked`] writes for a child: the debt
    /// is the daemon's, and a pid recovery cannot judge would never be paid.
    fn owned_by_this_process(record: SpanRecord) -> ActiveSpan {
        let observed_at = Some(Utc::now());
        ActiveSpan {
            record: record.bounded(),
            owner_pid: std::process::id(),
            owner_observed_at: observed_at,
            supervisor_pid: Some(std::process::id()),
            supervisor_observed_at: observed_at,
        }
    }

    /// Every record still open after folding `entries` in order, keyed by
    /// span id, with owner and supervisor transfers applied.
    fn fold_open(entries: &[Entry]) -> BTreeMap<String, ActiveSpan> {
        let mut active = BTreeMap::new();
        for entry in entries {
            match entry.clone() {
                Entry::Started(mut a) => {
                    // Legacy journals already persisted the original creator in
                    // Started, before any Owner transfer. Preserve that identity.
                    if a.supervisor_pid.is_none() {
                        a.supervisor_pid = Some(a.owner_pid);
                        a.supervisor_observed_at = a.owner_observed_at;
                    }
                    active.insert(a.record.context.span_id.as_str().to_owned(), a);
                }
                Entry::Completed(r) => {
                    active.remove(r.context.span_id.as_str());
                }
                Entry::Supervisor {
                    context,
                    pid,
                    observed_at,
                } => {
                    if let Some(span) = active.get_mut(context.span_id.as_str()) {
                        span.supervisor_pid = Some(pid);
                        span.supervisor_observed_at = Some(observed_at);
                    }
                }
                Entry::Owner {
                    context,
                    pid,
                    observed_at,
                } => {
                    if let Some(span) = active.get_mut(context.span_id.as_str()) {
                        span.owner_pid = pid;
                        span.owner_observed_at = observed_at;
                    }
                }
            }
        }
        active
    }
    /// Recovery and supervisor adoption serialize on the same journal lock.
    /// Never complete from a stale snapshot taken before an adoption or finish.
    ///
    /// Returns `true` when this call closed or settled anything, `false`
    /// when the locked re-check found an open span or a usage debt still
    /// owned (or nothing to do).
    ///
    /// Test-only (#15911): it names no unread run, so it is recovery without
    /// the markers. Production recovery is [`Self::recover_abandoned`], which
    /// owes those markers before it closes anything.
    #[cfg(test)]
    pub fn finish_abandoned(
        &self,
        abandoned: impl Fn(&ActiveSpan) -> bool,
        attributes: TraceAttributes,
    ) -> Result<bool> {
        self.recover_abandoned(abandoned, attributes, |_| Vec::new())
    }

    /// Recovery's one locked pass over a journal whose every owner and
    /// supervisor is gone (#15911). `abandoned` is applied, under the lock, to
    /// each open span and each unpaid usage-owed marker; any one still owned
    /// leaves the journal untouched — a live supervisor's run is never closed
    /// or marked. Otherwise, in this order, each line synced before the next:
    ///
    /// 1. `unread` is shown every span as it will stand once closed and names
    ///    the `usage_missing` markers the runs no close pass read are owed;
    ///    each new one is journalled as owed by this process
    ///    ([`Self::owe_usage`]) **before** any span closes;
    /// 2. the open spans close with `attributes`;
    /// 3. every owed marker — the ones just written and any a dead close pass
    ///    or an earlier, interrupted recovery left — is completed as it stands,
    ///    which pays it.
    ///
    /// A stop after step 1 leaves open spans and owed markers; after step 2,
    /// owed markers alone. Either way the journal cannot retire, and the next
    /// recovery (the owner, this process, being gone by then) finishes the
    /// rest. A marker already recorded or paid is not written again, so two
    /// recoveries of one journal, serialized on this lock, leave one marker
    /// per run, never two.
    pub fn recover_abandoned(
        &self,
        abandoned: impl Fn(&ActiveSpan) -> bool,
        attributes: TraceAttributes,
        unread: impl FnOnce(&[SpanRecord]) -> Vec<SpanRecord>,
    ) -> Result<bool> {
        let mut file = self.lock()?;
        let entries = Self::entries(&mut file)?;
        let launched = role_model::by_parent(&entries);
        let launched_sessions = role_session::by_parent(&entries);
        let mut owed = Self::owed_entries(&entries);
        let completed: Vec<SpanRecord> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Completed(record) => Some(record.clone()),
                _ => None,
            })
            .collect();
        let open_markers: std::collections::BTreeSet<String> = Self::fold_open(&entries)
            .into_values()
            .filter(|span| Self::is_owed_marker(&span.record))
            .map(|span| span.record.context.span_id.as_str().to_owned())
            .collect();
        let active = Self::active_entries(entries);
        if (active.is_empty() && owed.is_empty())
            || !active.iter().all(&abandoned)
            || !owed.iter().all(&abandoned)
        {
            return Ok(false);
        }
        let now = Utc::now();
        let closing: Vec<SpanRecord> = active
            .into_iter()
            .map(|span| {
                let mut record = span.record;
                record.ended_at = now.max(record.started_at);
                record.status = SpanStatus::Unset;
                record.attributes.extend(attributes.clone());
                if record.name == SpanName::RoleAttempt {
                    Self::carry_launched(&mut record, &launched);
                    Self::carry_launched_session(&mut record, &launched_sessions);
                }
                record.bounded()
            })
            .collect();
        let mut closed = completed.clone();
        closed.extend(closing.iter().cloned());
        // Already-owed markers are counted as recorded, so `unread` and
        // this check together never name one run twice.
        closed.extend(owed.iter().map(|span| span.record.clone()));
        let known: std::collections::BTreeSet<&str> = completed
            .iter()
            .map(|record| record.context.span_id.as_str())
            .collect();
        for marker in unread(&closed) {
            let id = marker.context.span_id.as_str();
            if !Self::is_owed_marker(&marker)
                || known.contains(id)
                || open_markers.contains(id)
                || owed
                    .iter()
                    .any(|span| span.record.context == marker.context)
                || marker.validate().is_err()
            {
                continue;
            }
            let marker = Self::owned_by_this_process(marker);
            Self::append(&mut file, &Entry::Started(marker.clone()))?;
            owed.push(marker);
        }
        #[cfg(test)]
        if recovery_stop::reached(recovery_stop::Stop::AfterMarkersOwed) {
            return Ok(true);
        }
        for record in closing {
            Self::append(&mut file, &Entry::Completed(record))?;
        }
        #[cfg(test)]
        if recovery_stop::reached(recovery_stop::Stop::AfterSpansClosed) {
            return Ok(true);
        }
        for span in owed {
            let mut record = span.record;
            record.status = SpanStatus::Ok;
            Self::append(&mut file, &Entry::Completed(record.bounded()))?;
        }
        Ok(true)
    }
    /// #16148 / #16598: a closing `loom.role_attempt` carries what its own
    /// `loom.runtime.run` spans agree on — `loom.model`, and `loom.pool.key`
    /// beside it — read off the entries the close already holds, so whichever
    /// code closes the attempt (the role runner, a step's sweep close, a
    /// rejected launch, recovery) the facts land, with no second read of the
    /// journal. `launched` is [`role_model::by_parent`] over those entries,
    /// taken before a fold consumes them. Each key is copied on its own
    /// terms: a close that already names one keeps its own, and a launch that
    /// named none leaves that key absent. Every other span closes as it was.
    fn carry_launched(record: &mut SpanRecord, launched: &BTreeMap<String, role_model::Launched>) {
        let Some(launched) = launched.get(record.context.span_id.as_str()) else {
            return;
        };
        if let Some(model) = &launched.model {
            record
                .attributes
                .entry(role_model::MODEL.to_owned())
                .or_insert_with(|| model.clone());
        }
        if let Some(label) = &launched.pool_key {
            record
                .attributes
                .entry(role_model::POOL_KEY.to_owned())
                .or_insert_with(|| label.clone());
        }
    }
    /// #16652: mirror of [`Self::carry_launched`] for runtime session
    /// metadata (`loom.runtime.session_id` and `loom.runtime.session_store`).
    fn carry_launched_session(
        record: &mut SpanRecord,
        sessions: &BTreeMap<String, Option<role_session::RuntimeSession>>,
    ) {
        // Make this decision under the same lock as the close. Only a
        // childless attempt can supply its own identity.
        match sessions.get(record.context.span_id.as_str()) {
            Some(Some(session)) => session.stamp(&mut record.attributes),
            Some(None) => {
                for key in role_session::KEYS {
                    record.attributes.remove(key);
                }
            }
            None => {}
        }
    }
    fn drain_lock(&self) -> Result<File> {
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(self.path.with_extension("drain-lock"))?;
        Self::try_lock_for(|| lock.try_lock(), "trace journal drain busy", &|| false)?;
        Ok(lock)
    }

    /// Poll `try_lock` for a bounded interval so a lock held only briefly (for
    /// example by a forked child's inherited descriptor until it execs) is
    /// waited out instead of failing at once (Issue #10302).
    fn try_lock_for(
        try_lock: impl Fn() -> std::result::Result<(), std::fs::TryLockError>,
        context: &'static str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            anyhow::ensure!(!cancelled(), "trace journal lock cancelled");
            match try_lock() {
                Ok(()) => return Ok(()),
                Err(error) if std::time::Instant::now() >= deadline => {
                    log::warn!("observability: {context}: lock retry budget exhausted; record deferred or omitted");
                    return Err(error).context(context);
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
    }

    /// Called only by the daemon after drain: retire completed executions once
    /// every completed span is durably in its queue. Active work is retained,
    /// and so is a journal that still owes a run its usage (#15911): the
    /// debt is paid by a span in this very file, which retiring would lose.
    pub fn retire_if_drained(&self) -> Result<bool> {
        let _drain_lock = self.drain_lock()?;
        let mut file = self.lock()?;
        let entries = Self::entries(&mut file)?;
        if !Self::owed_entries(&entries).is_empty() {
            return Ok(false);
        }
        let mut active = std::collections::BTreeSet::new();
        let mut started = std::collections::BTreeSet::new();
        let mut completed_parents = Vec::new();
        for entry in entries {
            match entry {
                // A paid usage-owed marker is no open span; an unpaid one
                // already kept the journal above.
                Entry::Started(span) if Self::is_owed_marker(&span.record) => {}
                Entry::Started(span) => {
                    let id = span.record.context.span_id.as_str().to_owned();
                    started.insert(id.clone());
                    active.insert(id);
                }
                Entry::Completed(span) => {
                    active.remove(span.context.span_id.as_str());
                    completed_parents.push(span.parent_span_id);
                }
                Entry::Owner { .. } | Entry::Supervisor { .. } => {}
            }
        }
        // The execution root is the span parented outside this journal: none
        // at all, or a story root (#9037) that no execution journals itself.
        // An orphan whose journalled parent never started (the root's own
        // start failed) counts too; before #9038 such a journal never retired.
        let completed_root = completed_parents.iter().any(|parent| {
            parent
                .as_ref()
                .is_none_or(|p| !started.contains(p.as_str()))
        });
        let cursor_path = self.path.with_extension("cursor");
        let cursor = std::fs::read_to_string(&cursor_path)?.parse::<u64>()?;
        if !completed_root || !active.is_empty() || cursor != file.metadata()?.len() {
            return Ok(false);
        }
        // Queue durability precedes all deletion. A crash during cleanup can
        // replay already queued stable IDs, but cannot lose an unqueued span.
        match std::fs::remove_file(self.path.with_extension("json")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::remove_file(&self.path)?;
        std::fs::remove_file(cursor_path)?;
        std::fs::remove_file(self.path.with_extension("drain-lock"))?;
        File::open(self.path.parent().context("journal has no parent")?)?.sync_all()?;
        Ok(true)
    }

    /// Retire a journal nothing will ever finish (#13439), after a successful
    /// drain. A zero-byte journal untouched for `empty_after` is removed with
    /// its sidecars; a fully drained journal (cursor at EOF) untouched for
    /// `quarantine_after` is moved with its sidecars into a `stale/` directory
    /// beside it, which the backfill scan does not enter. A journal with
    /// undrained bytes is never touched, so no span is lost. The caller has
    /// already established that no running step owns the journal.
    pub fn retire_stale(
        &self,
        empty_after: std::time::Duration,
        quarantine_after: std::time::Duration,
    ) -> Result<bool> {
        let _drain_lock = self.drain_lock()?;
        let mut file = self.lock()?;
        let meta = file.metadata()?;
        let idle = meta
            .modified()?
            .elapsed()
            .unwrap_or(std::time::Duration::ZERO);
        let parent = self.path.parent().context("journal has no parent")?;
        let cursor_path = self.path.with_extension("cursor");
        let json_path = self.path.with_extension("json");
        if meta.len() == 0 {
            if idle < empty_after {
                return Ok(false);
            }
            for sidecar in [&json_path, &cursor_path] {
                match std::fs::remove_file(sidecar) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            std::fs::remove_file(&self.path)?;
            let _ = std::fs::remove_file(self.path.with_extension("drain-lock"));
            File::open(parent)?.sync_all()?;
            return Ok(true);
        }
        if idle < quarantine_after {
            return Ok(false);
        }
        let cursor = std::fs::read_to_string(&cursor_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        if cursor != Some(meta.len()) {
            return Ok(false);
        }
        // #15911: an unpaid usage debt keeps the journal where recovery
        // looks; `stale/` is never scanned, so the debt would go unpaid. A
        // journal whose lines do not parse holds no debt recovery could pay
        // (it reads through the same parser), so it is quarantined as before.
        if Self::entries(&mut file).is_ok_and(|entries| !Self::owed_entries(&entries).is_empty()) {
            return Ok(false);
        }
        self.quarantine()?;
        Ok(true)
    }

    /// Move the journal and sidecars together under the drain and writer locks.
    fn quarantine(&self) -> Result<()> {
        let parent = self.path.parent().context("journal has no parent")?;
        let stale = parent.join("stale");
        std::fs::create_dir_all(&stale)?;
        let name = self
            .path
            .file_stem()
            .and_then(|n| n.to_str())
            .context("journal has no name")?;
        let mut tag = String::new();
        while stale.join(format!("{name}{tag}.jsonl")).exists() {
            tag = format!("-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default());
        }
        std::fs::rename(&self.path, stale.join(format!("{name}{tag}.jsonl")))?;
        for ext in ["json", "cursor"] {
            let sidecar = self.path.with_extension(ext);
            match std::fs::rename(sidecar, stale.join(format!("{name}{tag}.{ext}"))) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let _ = std::fs::remove_file(self.path.with_extension("drain-lock"));
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    /// Atomically replace the byte cursor and durably link the replacement:
    /// two barriers (the temp file's `sync_all`, the parent directory's
    /// `fsync`) every time it is called, which is why [`Self::drain`] commits
    /// per *delivered* record rather than per journal entry.
    fn commit_cursor(cursor_path: &Path, cursor: u64) -> Result<()> {
        let parent = cursor_path.parent().context("cursor has no parent")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        write!(temporary, "{cursor}")?;
        temporary.as_file().sync_all()?;
        temporary.persist(cursor_path).map_err(|e| e.error)?;
        File::open(parent)?.sync_all()?;
        #[cfg(test)]
        count_barrier(&CURSOR_COMMITS);
        Ok(())
    }

    /// Byte cursor advances only after the caller durably accepts a complete span.
    /// A crash after acceptance but before cursor persistence replays stable IDs.
    ///
    /// The cursor is committed once per **delivered** record plus once for the
    /// batch's undelivered tail — not once per journal entry (Issue #8643).
    /// Entries that deliver nothing (`Started`, `Owner`, `Supervisor`) are
    /// re-read and re-skipped on replay, never re-delivered, so batching the
    /// cursor across them costs nothing on a crash. Batching it across
    /// *delivered* records would instead re-offer up to a whole batch, and the
    /// backend only deduplicates `sweep.completed`/`sweep.outcome` by
    /// `(kind, sweep_id)` — `trace.span` has no such index, so a replayed span
    /// duplicates its row. The at-most-one-replayed-record contract therefore
    /// stays exactly as it was.
    pub fn drain(&self, accept: impl FnMut(SpanRecord) -> Result<()>) -> Result<usize> {
        let _drain_lock = self.drain_lock()?;
        self.drain_batch(accept)
    }

    /// Backfill may quarantine a failed drain while it still owns the batch.
    /// A competing drainer can never advance the cursor between failure and
    /// quarantine. A lock timeout only defers this pass. Returns `None` when
    /// the journal was quarantined.
    pub(crate) fn drain_or_quarantine(
        &self,
        accept: impl FnMut(SpanRecord) -> Result<()>,
        quarantine_after: std::time::Duration,
        running_step: impl FnOnce() -> bool,
    ) -> Result<Option<usize>> {
        let _drain_lock = self.drain_lock()?;
        let error = match self.drain_batch(accept) {
            Ok(n) => return Ok(Some(n)),
            Err(error) if error.is::<std::fs::TryLockError>() => return Err(error),
            Err(error) => error,
        };

        // Even an oversized or empty journal can have a failed batch. Keep
        // the bytes and the cursor together for the full retry window.
        let file = self.lock_file(&|| false)?;
        if file.metadata()?.modified()?.elapsed().unwrap_or_default() < quarantine_after
            || running_step()
        {
            return Err(error);
        }
        self.quarantine()?;
        log::warn!(
            "observability: retired stale undrainable trace journal {}: drain rejected its contents",
            self.path.display()
        );
        Ok(None)
    }

    fn drain_batch(&self, mut accept: impl FnMut(SpanRecord) -> Result<()>) -> Result<usize> {
        let mut file = self.lock()?;
        let cursor_path = self.path.with_extension("cursor");
        let cursor = std::fs::read_to_string(&cursor_path)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        anyhow::ensure!(cursor <= file.metadata()?.len(), "trace cursor exceeds journal");
        file.seek(SeekFrom::Start(cursor))?;
        let mut reader = BufReader::new(&mut file);
        let mut batch = Vec::new();
        let mut end = cursor;
        for _ in 0..512 {
            let mut line = Vec::new();
            let size = reader
                .by_ref()
                .take(MAX_ENTRY_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)?;
            if size == 0 || line.last() != Some(&b'\n') {
                break;
            }
            anyhow::ensure!(size <= MAX_ENTRY_BYTES, "trace entry exceeds bound");
            let entry = serde_json::from_slice::<Entry>(&line)?;
            end += size as u64;
            batch.push((end, entry));
        }
        // Queue fsync may be slow. Release the writer lock before any queue or
        // cursor I/O so live tool calls can continue appending during export.
        drop(reader);
        drop(file);
        let mut count = 0;
        let mut committed = cursor;
        let mut scanned = cursor;
        for (end, entry) in batch {
            scanned = end;
            if let Entry::Completed(record) = entry {
                record.validate().map_err(anyhow::Error::msg)?;
                accept(record.bounded())?;
                count += 1;
                Self::commit_cursor(&cursor_path, end)?;
                committed = end;
            }
        }
        // One commit for the undelivered tail, so the cursor still reaches EOF
        // and `retire_if_drained` can retire a fully drained journal.
        if scanned > committed {
            Self::commit_cursor(&cursor_path, scanned)?;
        }
        Ok(count)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "journal_tests.rs"]
mod tests;
