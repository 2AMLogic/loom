//! Run one CLI invocation as a child of a fresh role attempt and read its closing span.

use std::process::{Command, Output};

use chrono::Utc;
use loom_daemon::telemetry::trace::journal::Journal;
use loom_daemon::telemetry::trace::{SpanName, SpanStatus, TraceAttributes, TraceContext};

pub fn run_in_attempt(command: &mut Command) -> (Output, TraceAttributes) {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("trace");
    let journal = Journal::for_context(&context);
    let attempt = journal
        .start(
            TraceContext::derived("forge-output-test", &["attempt"]),
            None,
            SpanName::RoleAttempt,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let out = command
        .env("LOOM_TRACEPARENT", attempt.record.context.traceparent())
        .env("LOOM_TRACE_CONTEXT_FILE", &context)
        .output()
        .unwrap();
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    let span = journal
        .completed()
        .unwrap()
        .into_iter()
        .find(|span| span.context == attempt.record.context)
        .unwrap();
    (out, span.attributes)
}
