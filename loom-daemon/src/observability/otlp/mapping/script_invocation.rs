//! OTLP mapping for `script.invocation` (#17622): one INFO log record per run
//! of a recorded operator script, stamped at the run's own start time (the
//! journal line's `at`), not when the daemon read the journal. The body is the
//! record's JSON; the scalars ride as `loom.script.*` attributes. A record
//! that is not exportable (a script outside the closed set, a malformed id,
//! invalid provenance) maps to nothing.

use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::logs::v1::SeverityNumber;

use super::{kv_string, nanos};
use crate::telemetry::TelemetryRecord;

/// `(event_name, severity, record time, attributes, body)`; `None` for every
/// other kind.
pub(super) fn log_parts(
    record: &TelemetryRecord,
) -> Option<(&'static str, SeverityNumber, u64, Vec<KeyValue>, String)> {
    let TelemetryRecord::ScriptInvocation(r) = record else {
        return None;
    };
    if !r.is_exportable() {
        return None;
    }
    let attributes = vec![
        kv_string("loom.script.name", r.script.clone()),
        kv_string("loom.script.invocation_id", r.invocation_id.clone()),
    ];
    let body = serde_json::to_string(r).ok()?;
    Some(("script.invocation", SeverityNumber::Info, nanos(r.at), attributes, body))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::{TimeZone, Utc};
    use opentelemetry_proto::tonic::common::v1::any_value;
    use opentelemetry_proto::tonic::logs::v1::LogRecord;

    use super::super::log_record_for;
    use super::*;
    use crate::telemetry::kinds::script_invocation::{
        ScriptInvocationRecord, SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS,
    };
    use crate::telemetry::TelemetryEnvelope;

    fn record() -> ScriptInvocationRecord {
        let at = Utc.with_ymd_and_hms(2026, 12, 22, 9, 30, 0).unwrap();
        ScriptInvocationRecord::new("check-shutdown.sh", at).unwrap()
    }

    fn value(log: &LogRecord, key: &str) -> String {
        let kv = log
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .unwrap_or_else(|| panic!("{key} is emitted"));
        match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            Some(any_value::Value::StringValue(s)) => s.clone(),
            other => panic!("{key} must be a string, got {other:?}"),
        }
    }

    #[test]
    fn every_attribute_is_declared_and_stamped_at_the_run_time() {
        let r = record();
        // The daemon reads the journal later than the script ran.
        let envelope =
            TelemetryEnvelope::new("host-1", TelemetryRecord::ScriptInvocation(r.clone()));
        let log = log_record_for(&envelope).unwrap();
        assert_eq!(log.event_name, "script.invocation");
        assert_eq!(log.severity_number, SeverityNumber::Info as i32);
        assert_eq!(log.time_unix_nano, nanos(r.at), "the run's time, not the read's");
        assert_eq!(value(&log, "loom.kind"), "script.invocation");
        assert_eq!(value(&log, "loom.script.name"), "check-shutdown.sh");
        assert_eq!(value(&log, "loom.script.invocation_id"), r.invocation_id);
        let body = log.body.clone().unwrap();
        assert!(
            matches!(body.value, Some(any_value::Value::StringValue(ref s)) if s == &serde_json::to_string(&r).unwrap()),
            "the body is the record's JSON: {body:?}"
        );
        let keys: Vec<&str> = log.attributes.iter().map(|kv| kv.key.as_str()).collect();
        for key in SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS {
            assert!(keys.contains(key), "{key} is emitted");
        }
        for key in keys {
            assert!(
                SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS.contains(&key)
                    || ["loom.record_id", "loom.kind"].contains(&key),
                "{key} is not allowlisted"
            );
        }
    }

    #[test]
    fn a_record_that_is_not_exportable_maps_to_nothing() {
        let mut r = record();
        r.script = "/home/someone/private.sh".into();
        let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::ScriptInvocation(r));
        assert!(log_record_for(&envelope).is_none());
    }

    #[test]
    fn the_collector_keeps_every_script_attribute() {
        const CONFIG: &str =
            include_str!("../../../../../defaults/observability/collector/config.yaml");
        let keep = CONFIG
            .lines()
            .find(|l| l.contains("keep_keys(attributes, [") && l.contains("loom.ci.chunk_index"))
            .unwrap();
        for key in SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS {
            assert!(keep.contains(&format!("\"{key}\"")), "collector drops {key}");
        }
    }
}
