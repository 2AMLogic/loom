//! The host's side of a session container's copy of a trace journal (#18045).
//!
//! A writer inside a container that cannot reach the host's journal writes a
//! copy instead. Two things make that copy usable:
//!
//! - **The seed.** A forge output folds into an *active `loom.role_attempt`
//!   ancestor* of the writer ([`Journal::record_forge_output`]), found in the
//!   journal being written. So the copy starts with the chain from the
//!   launch's `LOOM_TRACEPARENT` span up to that attempt: identifiers, names
//!   and start times only, no attribute. The writers in the image need no
//!   change.
//! - **The absorb.** The copy is not appended as it stands: its attempt entry
//!   is a snapshot that would override what the host recorded meanwhile. Only
//!   its `loom.output.*` values are folded into the host's *current* attempt,
//!   and only the spans it completed are appended, all under the host
//!   journal's own lock and size cap.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom, Write};

use anyhow::Result;

use super::{forge_output, ActiveSpan, Entry, Journal, MAX_ENTRY_BYTES, MAX_JOURNAL_BYTES};
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};

/// What a container's copy of a journal starts from.
pub struct Seed {
    /// The span the launch's writers parent on (`LOOM_TRACEPARENT`).
    caller: TraceContext,
    /// The open `loom.role_attempt` above it, when the host journal has one.
    attempt: Option<TraceContext>,
    /// Span ids the host put in the copy: the container never closes them.
    ids: BTreeSet<String>,
    lines: String,
}

impl Seed {
    /// A copy that starts empty: spans are still relayed, forge outputs have
    /// no attempt to fold into.
    pub fn empty(caller: TraceContext) -> Self {
        Self {
            caller,
            attempt: None,
            ids: BTreeSet::new(),
            lines: String::new(),
        }
    }

    /// The copy's first journal lines.
    pub fn lines(&self) -> &str {
        &self.lines
    }
}

impl Journal {
    /// The [`Seed`] for a launch whose writers parent on `caller`. A journal
    /// that does not exist is not created.
    pub fn relay_seed(&self, caller: &TraceContext, cancelled: &dyn Fn() -> bool) -> Result<Seed> {
        let mut seed = Seed::empty(caller.clone());
        // Take a snapshot of complete records. A seed has nothing to append:
        // creating the journal or repairing and syncing its tail would hold
        // the launch and other writers behind a durability barrier.
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(seed),
            Err(error) => return Err(error.into()),
        };
        Self::try_lock_for(|| file.try_lock_shared(), "trace journal busy", cancelled)?;
        anyhow::ensure!(Self::is_at_path(&file, &self.path), "trace journal retired during seed");
        anyhow::ensure!(file.metadata()?.len() <= MAX_JOURNAL_BYTES, "trace journal full");
        let (entries, _) = Self::read_entries(&mut file)?;
        drop(file);
        let records: BTreeMap<String, SpanRecord> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Started(active) => Some(&active.record),
                Entry::Completed(record) => Some(record),
                Entry::Owner { .. } | Entry::Supervisor { .. } => None,
            })
            .filter(|record| record.context.trace_id == caller.trace_id)
            .map(|record| (record.context.span_id.as_str().to_owned(), record.clone()))
            .collect();
        let Some(attempt) = forge_output::find_active_role_attempt(entries, caller) else {
            return Ok(seed);
        };
        let attempt = attempt.record.context;
        let mut id = caller.span_id.as_str().to_owned();
        // Bounded by the ancestor walk that just found the attempt.
        while let Some(record) = records.get(&id) {
            if !seed.ids.insert(id.clone()) {
                break;
            }
            seed.lines
                .push_str(&serde_json::to_string(&skeleton(record))?);
            seed.lines.push('\n');
            if record.context == attempt {
                break;
            }
            let Some(parent) = &record.parent_span_id else {
                break;
            };
            id = parent.as_str().to_owned();
        }
        seed.attempt = Some(attempt);
        Ok(seed)
    }

    /// Land what a container journaled in its `copy`, which started as
    /// `seed`: the attempt's forge outputs, then the spans it completed, as
    /// far as [`MAX_JOURNAL_BYTES`] allows. A line that is not a whole entry
    /// is left out. Returns how many entries were appended.
    pub fn absorb_relayed(
        &self,
        seed: &Seed,
        copy: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<usize> {
        anyhow::ensure!(!cancelled(), "trace journal collection cancelled");
        let mut outputs = TraceAttributes::new();
        let mut completed = Vec::new();
        for line in copy.split_inclusive(|byte| *byte == b'\n') {
            if line.len() > MAX_ENTRY_BYTES || line.last() != Some(&b'\n') {
                continue;
            }
            match serde_json::from_slice::<Entry>(line) {
                Ok(Entry::Started(active))
                    if seed.attempt.as_ref() == Some(&active.record.context) =>
                {
                    outputs = active.record.attributes;
                    outputs.retain(|key, _| forge_output::KEYS.contains(&key.as_str()));
                }
                Ok(Entry::Completed(record))
                    if record.context.trace_id == seed.caller.trace_id
                        && !seed.ids.contains(record.context.span_id.as_str())
                        && record.validate().is_ok() =>
                {
                    completed.push(Entry::Completed(record.bounded()));
                }
                _ => {}
            }
        }
        if outputs.is_empty() && completed.is_empty() {
            return Ok(0);
        }
        let mut file = self.lock_cancellable(cancelled)?;
        // Read before any append: this also cuts off an interrupted write's
        // unterminated tail, which a new line would otherwise be glued to.
        let host = Self::entries(&mut file)?;
        // A span the host knows, open or completed, is the host's: a relayed
        // completion under its id would close or duplicate it.
        let mut known: BTreeSet<String> = host
            .iter()
            .filter_map(|entry| match entry {
                Entry::Started(active) => Some(&active.record.context),
                Entry::Completed(record) => Some(&record.context),
                Entry::Owner { .. } | Entry::Supervisor { .. } => None,
            })
            .map(|context| context.span_id.as_str().to_owned())
            .collect();
        completed.retain(|entry| match entry {
            Entry::Completed(record) => known.insert(record.context.span_id.as_str().to_owned()),
            _ => false,
        });
        let mut entries = Vec::new();
        if !outputs.is_empty() {
            let attempt = Self::active_entries(host).into_iter().find(|span| {
                span.record.name == SpanName::RoleAttempt
                    && seed.attempt.as_ref() == Some(&span.record.context)
            });
            if let Some(mut attempt) = attempt {
                forge_output::merge(&mut attempt.record.attributes, &outputs);
                attempt.record = attempt.record.bounded();
                entries.push(Entry::Started(attempt));
            }
        }
        entries.append(&mut completed);
        // One lock, one write, one barrier: a long run's spans must not hold
        // the lock past what a host writer waits for it.
        let mut room = MAX_JOURNAL_BYTES.saturating_sub(file.metadata()?.len());
        let mut bytes = Vec::new();
        let mut appended = 0;
        for entry in &entries {
            let mut line = serde_json::to_vec(entry)?;
            line.push(b'\n');
            let size = line.len() as u64;
            if line.len() > MAX_ENTRY_BYTES || size > room {
                continue;
            }
            room -= size;
            bytes.append(&mut line);
            appended += 1;
        }
        if appended > 0 {
            anyhow::ensure!(!cancelled(), "trace journal collection cancelled");
            file.seek(SeekFrom::End(0))?;
            file.write_all(&bytes)?;
            file.sync_data()?;
        }
        Ok(appended)
    }
}

/// `record` with nothing but what an ancestor walk reads: no attribute, event
/// or link of the host's crosses into the container.
fn skeleton(record: &SpanRecord) -> Entry {
    Entry::Started(ActiveSpan {
        record: SpanRecord {
            context: record.context.clone(),
            parent_span_id: record.parent_span_id.clone(),
            name: record.name,
            started_at: record.started_at,
            ended_at: record.started_at,
            status: SpanStatus::Unset,
            attributes: TraceAttributes::new(),
            events: Vec::new(),
            links: Vec::new(),
        },
        owner_pid: 0,
        owner_observed_at: None,
        supervisor_pid: None,
        supervisor_observed_at: None,
    })
}
