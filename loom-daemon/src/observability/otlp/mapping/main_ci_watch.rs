//! OTLP mapping for `main_ci_watch.event` (#16710): one log record per
//! protected-merge landing, revert or unresolved watch, stamped at the moment
//! the watch reached it. The body is the record's JSON; the scalars ride as
//! `loom.main_ci_watch.*` attributes, with `loom.repo` / `loom.pr_number`
//! naming the merge it belongs to. A landing is `INFO`; a revert and an
//! unresolved watch are `WARN` — both mean a protected merge went wrong.

use opentelemetry_proto::tonic::logs::v1::SeverityNumber;

use super::session_output::LogParts;
use super::{kv_bool, kv_int, kv_string, nanos};
use crate::telemetry::kinds::main_ci_watch::event;
use crate::telemetry::TelemetryRecord;

pub(super) fn log_parts(record: &TelemetryRecord) -> Option<LogParts> {
    let TelemetryRecord::MainCiWatch(r) = record else {
        return None;
    };
    if !r.loom.is_valid() {
        return None;
    }
    let severity = if r.event == event::LANDED {
        SeverityNumber::Info
    } else {
        SeverityNumber::Warn
    };
    let mut attributes = vec![
        kv_string("loom.main_ci_watch.event", &r.event),
        kv_string("loom.main_ci_watch.head_sha", &r.head),
        kv_string("loom.main_ci_watch.landed_sha", &r.landed_sha),
        kv_string("loom.main_ci_watch.version", &r.loom.version),
        kv_string("loom.main_ci_watch.revision", &r.loom.revision),
        kv_bool("loom.main_ci_watch.provenance_complete", r.loom.complete),
    ];
    if let Some(reason) = &r.reason {
        attributes.push(kv_string("loom.main_ci_watch.reason", reason));
    }
    if let Some(pr) = r.revert_pr {
        attributes.push(kv_int("loom.main_ci_watch.revert_pr", i64::from(pr)));
    }
    if let Some(sha) = &r.revert_sha {
        attributes.push(kv_string("loom.main_ci_watch.revert_sha", sha));
    }
    if let Some(secs) = r.secs_since_landing {
        attributes.push(kv_int("loom.main_ci_watch.secs_since_landing", secs));
    }
    attributes.push(kv_string("loom.repo", &r.repo));
    attributes.push(kv_int("loom.pr_number", i64::from(r.pr)));
    Some(LogParts {
        event_name: "main_ci_watch.event",
        severity,
        source_at: nanos(r.at),
        observed_at: nanos(r.at),
        attributes,
        body: serde_json::to_string(r).ok()?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::super::log_record_for;
    use super::*;
    use crate::telemetry::kinds::main_ci_watch::{
        event, MainCiWatchRecord, MAIN_CI_WATCH_LOG_ATTRIBUTE_KEYS,
    };
    use crate::telemetry::provenance::Provenance;
    use crate::telemetry::TelemetryEnvelope;

    fn provenance() -> Provenance {
        Provenance {
            version: "0.20.84".into(),
            revision: "9d8e226ce0123456789abcdef0123456789abcde".into(),
            tree_state: "clean".into(),
            complete: true,
        }
    }

    fn landed() -> MainCiWatchRecord {
        MainCiWatchRecord {
            event: event::LANDED.to_string(),
            repo: "example/repo".into(),
            pr: 42,
            head: "a".repeat(40),
            landed_sha: "b".repeat(40),
            reason: None,
            failed: None,
            revert_pr: None,
            revert_sha: None,
            secs_since_landing: Some(0),
            at: Utc.with_ymd_and_hms(2026, 12, 4, 1, 0, 0).unwrap(),
            loom: provenance(),
        }
    }

    fn reverted() -> MainCiWatchRecord {
        MainCiWatchRecord {
            event: event::REVERTED.to_string(),
            failed: Some(vec!["CI Result".into()]),
            revert_pr: Some(43),
            revert_sha: Some("c".repeat(40)),
            secs_since_landing: Some(3600),
            ..landed()
        }
    }

    fn value(log: &opentelemetry_proto::tonic::logs::v1::LogRecord, key: &str) -> String {
        let kv = log
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .unwrap_or_else(|| panic!("{key} is emitted"));
        match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s)) => {
                s.clone()
            }
            Some(opentelemetry_proto::tonic::common::v1::any_value::Value::IntValue(i)) => {
                i.to_string()
            }
            other => panic!("{key} must be a string or int, got {other:?}"),
        }
    }

    #[test]
    fn a_landing_is_one_info_record_with_the_merge_identity() {
        let r = landed();
        let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::MainCiWatch(r.clone()));
        let log = log_record_for(&envelope).unwrap();
        assert_eq!(log.event_name, "main_ci_watch.event");
        assert_eq!(log.severity_number, SeverityNumber::Info as i32);
        assert_eq!(log.time_unix_nano, nanos(r.at));
        assert_eq!(value(&log, "loom.kind"), "main_ci_watch.event");
        assert_eq!(value(&log, "loom.main_ci_watch.event"), "landed");
        assert_eq!(value(&log, "loom.repo"), "example/repo");
        assert_eq!(value(&log, "loom.pr_number"), "42");
        assert_eq!(value(&log, "loom.main_ci_watch.head_sha"), "a".repeat(40));
        assert_eq!(value(&log, "loom.main_ci_watch.landed_sha"), "b".repeat(40));
        assert!(!log
            .attributes
            .iter()
            .any(|kv| kv.key == "loom.main_ci_watch.reason"));
        let body = log.body.unwrap();
        assert!(
            matches!(body.value, Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(ref s)) if s.contains("\"landed_sha\":\"bbbb")),
            "the body is the record's JSON: {body:?}"
        );
    }

    #[test]
    fn a_revert_is_a_warning_linked_back_to_the_merge() {
        let r = reverted();
        let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::MainCiWatch(r));
        let log = log_record_for(&envelope).unwrap();
        assert_eq!(log.severity_number, SeverityNumber::Warn as i32);
        assert_eq!(value(&log, "loom.main_ci_watch.event"), "reverted");
        assert_eq!(value(&log, "loom.main_ci_watch.revert_pr"), "43");
        assert_eq!(value(&log, "loom.main_ci_watch.revert_sha"), "c".repeat(40));
        assert_eq!(value(&log, "loom.main_ci_watch.secs_since_landing"), "3600");
        assert_eq!(value(&log, "loom.main_ci_watch.landed_sha"), "b".repeat(40));
    }

    #[test]
    fn every_attribute_is_declared_and_emitted() {
        // No single event carries every field (a landing has no revert, a
        // revert no reason), so the declared keys are covered by the union
        // of the three events.
        let mut unresolved = reverted();
        unresolved.event = event::UNRESOLVED.to_string();
        unresolved.reason = Some("revert_not_landed".into());
        let mut keys: Vec<String> = Vec::new();
        for r in [landed(), reverted(), unresolved] {
            let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::MainCiWatch(r));
            keys.extend(
                log_record_for(&envelope)
                    .unwrap()
                    .attributes
                    .into_iter()
                    .map(|kv| kv.key.clone()),
            );
        }
        for key in MAIN_CI_WATCH_LOG_ATTRIBUTE_KEYS {
            assert!(keys.iter().any(|k| k == key), "{key} is emitted");
        }
        for key in &keys {
            assert!(
                MAIN_CI_WATCH_LOG_ATTRIBUTE_KEYS.contains(&key.as_str())
                    || [
                        "loom.record_id",
                        "loom.fact_id",
                        "loom.kind",
                        "loom.repo",
                        "loom.pr_number"
                    ]
                    .contains(&key.as_str()),
                "{key} is not allowlisted"
            );
        }
    }

    #[test]
    fn unread_fields_are_omitted_not_defaulted() {
        let mut r = landed();
        r.secs_since_landing = None;
        let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::MainCiWatch(r));
        let keys: Vec<String> = log_record_for(&envelope)
            .unwrap()
            .attributes
            .iter()
            .map(|kv| kv.key.clone())
            .collect();
        for absent in [
            "loom.main_ci_watch.reason",
            "loom.main_ci_watch.revert_pr",
            "loom.main_ci_watch.revert_sha",
            "loom.main_ci_watch.secs_since_landing",
        ] {
            assert!(!keys.iter().any(|k| k == absent), "{absent}");
        }
    }

    #[test]
    fn invalid_provenance_exports_nothing() {
        let mut r = landed();
        r.loom.revision = String::new();
        let envelope = TelemetryEnvelope::new("host-1", TelemetryRecord::MainCiWatch(r));
        assert!(log_record_for(&envelope).is_none());
    }

    #[test]
    fn the_collector_keeps_every_main_ci_watch_attribute() {
        const CONFIG: &str =
            include_str!("../../../../../defaults/observability/collector/config.yaml");
        let keep = CONFIG
            .lines()
            .find(|l| l.contains("keep_keys(attributes, [") && l.contains("loom.ci.chunk_index"))
            .unwrap();
        for key in MAIN_CI_WATCH_LOG_ATTRIBUTE_KEYS {
            assert!(keep.contains(&format!("\"{key}\"")), "collector drops {key}");
        }
    }
}
