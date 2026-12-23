//! The `loom.burst` span (#17557): one per burst edge.
//!
//! Every record the captain appends to its burst history
//! ([`super::Record`]: a start, an extension, a manual stop, an expiry, a
//! refusal or a scheduled occurrence's skip) is exported as one instant span,
//! its own root, through the ops sink, built from that record alone. A request the captain gate turns away
//! (`not_captain` / `no_captain`) has no history to go to and is exported
//! the same way from the host that refused it.
//!
//! The span is stamped at the instant the edge took effect. For an expiry
//! that is the deadline, however much later the captain wrote it down, so a
//! before-and-after comparison can use the span's own time.

use chrono::{DateTime, SecondsFormat, Utc};

use super::Record;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};

/// Span attribute keys the burst span carries beyond the lifecycle
/// allowlist. Listed in [`crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS`]
/// and the gateway collector's `keep_keys`.
pub const KEYS: [&str; 13] = [
    "loom.burst.event",
    "loom.burst.interval",
    "loom.burst.by",
    "loom.burst.source",
    "loom.burst.reason",
    "loom.burst.started_at",
    "loom.burst.until",
    "loom.burst.previous_until",
    "loom.burst.requested_s",
    "loom.burst.refusal",
    "loom.burst.recorded_at",
    "loom.burst.occurrence",
    "loom.burst.skip",
];

/// The longest attribute value the export bound keeps, in bytes
/// ([`crate::telemetry::trace::bounded_attributes`]).
const MAX_VALUE_BYTES: usize = 256;

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// `text` cut to what an exported attribute may hold, on a character
/// boundary. A longer reason is kept whole in the history.
fn bounded(text: &str) -> String {
    let mut end = text.len().min(MAX_VALUE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The span for `record`. Pure; keyed on the record's own facts, so the same
/// record always yields the same ids.
#[must_use]
pub fn span(record: &Record) -> SpanRecord {
    let name = SpanName::Burst;
    let instant = crate::telemetry::trace::instant(record.at);
    let seq = record.seq.to_string();
    let context = TraceContext::derived(
        name.as_str(),
        &[
            record.event.as_str(),
            record.interval.as_deref().unwrap_or("-"),
            record.by.as_str(),
            instant.as_str(),
            seq.as_str(),
        ],
    );
    let mut a = TraceAttributes::new();
    a.insert("loom.burst.event".into(), record.event.as_str().to_string());
    if let Some(interval) = &record.interval {
        a.insert("loom.burst.interval".into(), interval.clone());
    }
    a.insert("loom.burst.by".into(), bounded(&record.by));
    a.insert("loom.burst.source".into(), bounded(&record.source));
    a.insert("loom.burst.reason".into(), bounded(&record.reason));
    for (key, at) in [
        ("loom.burst.started_at", record.started_at),
        ("loom.burst.until", record.until),
        ("loom.burst.previous_until", record.previous_until),
        ("loom.burst.recorded_at", record.recorded_at),
    ] {
        if let Some(at) = at {
            a.insert(key.into(), stamp(at));
        }
    }
    if let Some(seconds) = record.requested_seconds {
        a.insert("loom.burst.requested_s".into(), seconds.to_string());
    }
    if let Some(refusal) = record.refusal {
        a.insert("loom.burst.refusal".into(), refusal.as_str().to_string());
    }
    if let Some(occurrence) = &record.occurrence {
        a.insert("loom.burst.occurrence".into(), occurrence.clone());
    }
    if let Some(skip) = record.skip {
        a.insert("loom.burst.skip".into(), skip.as_str().to_string());
    }
    crate::telemetry::trace::provenance::stamp(&mut a);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: record.at,
        ended_at: record.at,
        // A refusal is the ledger working as intended, not a failure.
        status: SpanStatus::Ok,
        attributes: a,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Export one span per record through the ops sink. Never fails; nothing is
/// built without a sink.
pub fn emit(records: &[Record]) {
    if !crate::observability::ops::spans_exported() {
        return;
    }
    for record in records {
        crate::observability::ops::emit_span(span(record));
    }
}
