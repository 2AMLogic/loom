//! OTLP mapping for `step.stderr` (#16734): one `ERROR` log record whose body
//! is the failed step's bounded, producer-scrubbed diagnostic stderr tail,
//! joined to the failing `loom.sweep` span via the envelope's `trace_context`.

use opentelemetry_proto::tonic::logs::v1::SeverityNumber;

use super::session_output::LogParts;
use super::{kv_int, kv_string, nanos};
use crate::telemetry::kinds::step_stderr::{REDACTION_KEY, TRUNCATED_BYTES_KEY};
use crate::telemetry::TelemetryRecord;

/// The [`LogParts`] for a `step.stderr` record; `None` for every other kind.
pub(super) fn log_parts(record: &TelemetryRecord) -> Option<LogParts> {
    let TelemetryRecord::StepStderr(r) = record else {
        return None;
    };
    let mut attributes = vec![
        kv_string("loom.sweep_id", r.sweep_id.clone()),
        kv_string("loom.role", r.role.clone()),
        kv_string("loom.stage", r.stage.clone()),
        kv_string("loom.failure_class", r.failure_class.clone()),
        kv_string("loom.step.failure_category", r.failure_category.clone()),
        kv_string(REDACTION_KEY, r.redaction.clone()),
    ];
    if let Some(repo) = &r.repo {
        attributes.push(kv_string("loom.repo", repo.clone()));
        attributes.push(kv_string("loom.repo.visibility", r.visibility.as_str()));
    }
    if let Some(issue) = r.issue {
        attributes.push(kv_int("loom.issue", i64::from(issue)));
    }
    if let Some(pr) = r.pr_number {
        attributes.push(kv_int("loom.pr_number", i64::from(pr)));
    }
    if let Some(runtime) = r.runtime.as_deref().filter(|s| !s.is_empty()) {
        attributes.push(kv_string("loom.runtime", runtime));
    }
    if r.truncated_bytes > 0 {
        attributes.push(kv_int(
            TRUNCATED_BYTES_KEY,
            i64::try_from(r.truncated_bytes).unwrap_or(i64::MAX),
        ));
    }
    let at = nanos(r.observed_at);
    Some(LogParts {
        event_name: "step.stderr",
        severity: SeverityNumber::Error,
        source_at: at,
        observed_at: at,
        attributes,
        body: r.text.clone(),
    })
}
