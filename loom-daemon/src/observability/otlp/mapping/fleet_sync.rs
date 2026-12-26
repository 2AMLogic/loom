//! OTLP mapping for `loom.fleet.sync` (#17854): one log record per fleet-sync
//! pass, stamped when the pass ran. An `error` outcome is `WARN`, an `ok` one
//! `INFO` — a pass served from the cache included, whose degradation rides as
//! `loom.fleet.sync.cached` plus a `loom.fleet.sync.reason` rather than as a
//! warning, the same level `fleet_sync::report` logs it at. The body is the
//! record's JSON; the scalars ride as `loom.fleet.sync.*` attributes, with the
//! store as `loom.fleet.store.repo` and the commit read as
//! `loom.fleet.store.commit` (absent when the pass read none — never a
//! placeholder).

use opentelemetry_proto::tonic::logs::v1::SeverityNumber;

use super::session_output::LogParts;
use super::{kv_bool, kv_string, nanos};
use crate::telemetry::kinds::fleet_sync::FleetSyncOutcome;
use crate::telemetry::TelemetryRecord;

pub(super) fn log_parts(record: &TelemetryRecord) -> Option<LogParts> {
    let TelemetryRecord::FleetSync(r) = record else {
        return None;
    };
    if !r.loom.is_valid() {
        return None;
    }
    let mut attributes = vec![
        kv_string("loom.fleet.sync.outcome", r.outcome.as_str()),
        kv_string("loom.fleet.sync.pass", &r.pass),
        kv_bool("loom.fleet.sync.cached", r.cached),
        kv_string("loom.fleet.store.repo", &r.store_repo),
        kv_string("loom.fleet.sync.version", &r.loom.version),
        kv_string("loom.fleet.sync.revision", &r.loom.revision),
        kv_bool("loom.fleet.sync.provenance_complete", r.loom.complete),
    ];
    if let Some(reason) = r.reason {
        attributes.push(kv_string("loom.fleet.sync.reason", reason.as_str()));
    }
    if let Some(stage) = r.stage {
        attributes.push(kv_string("loom.fleet.sync.stage", stage.as_str()));
    }
    if let Some(commit) = &r.commit {
        attributes.push(kv_string("loom.fleet.store.commit", commit));
    }
    let severity = match r.outcome {
        FleetSyncOutcome::Ok => SeverityNumber::Info,
        FleetSyncOutcome::Error => SeverityNumber::Warn,
    };
    Some(LogParts {
        event_name: "loom.fleet.sync",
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
    use crate::telemetry::kinds::fleet_sync::{
        FleetSyncOutcome, FleetSyncReason, FleetSyncRecord, FleetSyncStage,
        FLEET_SYNC_LOG_ATTRIBUTE_KEYS,
    };
    use crate::telemetry::provenance::Provenance;
    use crate::telemetry::TelemetryEnvelope;

    fn record() -> FleetSyncRecord {
        FleetSyncRecord {
            pass: "timer".into(),
            outcome: FleetSyncOutcome::Error,
            reason: Some(FleetSyncReason::ForgeUnreachable),
            stage: Some(FleetSyncStage::Config),
            cached: false,
            store_repo: "acme/fleet".into(),
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
            host: "build-1".into(),
            at: Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap(),
            loom: Provenance {
                version: "0.20.185".into(),
                revision: "9d8e226ce0123456789abcdef0123456789abcde".into(),
                tree_state: "clean".into(),
                complete: true,
            },
        }
    }

    fn log(r: FleetSyncRecord) -> opentelemetry_proto::tonic::logs::v1::LogRecord {
        log_record_for(&TelemetryEnvelope::new("build-1", TelemetryRecord::FleetSync(r)))
            .expect("maps to a log record")
    }

    fn value(l: &opentelemetry_proto::tonic::logs::v1::LogRecord, key: &str) -> String {
        let kv = l
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .unwrap_or_else(|| panic!("{key} is emitted"));
        match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s)) => {
                s.clone()
            }
            Some(opentelemetry_proto::tonic::common::v1::any_value::Value::BoolValue(b)) => {
                b.to_string()
            }
            other => panic!("{key} must be a string or bool, got {other:?}"),
        }
    }

    fn body(l: &opentelemetry_proto::tonic::logs::v1::LogRecord) -> serde_json::Value {
        let body = l.body.clone().unwrap();
        let opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(s) =
            body.value.unwrap()
        else {
            panic!("the body is the record's JSON text");
        };
        serde_json::from_str(&s).unwrap()
    }

    fn has(l: &opentelemetry_proto::tonic::logs::v1::LogRecord, key: &str) -> bool {
        l.attributes.iter().any(|kv| kv.key == key)
    }

    #[test]
    fn an_error_is_one_warning_with_its_reason_stage_and_the_commit_read() {
        let r = record();
        let l = log(r.clone());
        assert_eq!(l.event_name, "loom.fleet.sync");
        assert_eq!(l.severity_number, SeverityNumber::Warn as i32);
        assert_eq!(l.time_unix_nano, nanos(r.at));
        assert_eq!(value(&l, "loom.kind"), "loom.fleet.sync");
        assert_eq!(value(&l, "loom.fleet.sync.outcome"), "error");
        assert_eq!(value(&l, "loom.fleet.sync.reason"), "forge-unreachable");
        assert_eq!(value(&l, "loom.fleet.sync.stage"), "config");
        assert_eq!(value(&l, "loom.fleet.sync.pass"), "timer");
        assert_eq!(value(&l, "loom.fleet.sync.cached"), "false");
        assert_eq!(value(&l, "loom.fleet.store.repo"), "acme/fleet");
        assert_eq!(
            value(&l, "loom.fleet.store.commit"),
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(body(&l), serde_json::to_value(&r).unwrap());
    }

    #[test]
    fn a_clean_live_pass_is_one_info_record_with_no_reason_stage_or_placeholder() {
        let mut r = record();
        r.outcome = FleetSyncOutcome::Ok;
        r.reason = None;
        r.stage = None;
        r.commit = None;
        let l = log(r.clone());
        assert_eq!(l.severity_number, SeverityNumber::Info as i32);
        assert_eq!(value(&l, "loom.fleet.sync.outcome"), "ok");
        assert_eq!(value(&l, "loom.fleet.sync.cached"), "false");
        for absent in [
            "loom.fleet.sync.reason",
            "loom.fleet.sync.stage",
            "loom.fleet.store.commit",
        ] {
            assert!(!has(&l, absent), "{absent} is omitted, not placeholdered");
        }
        let body = body(&l);
        assert!(body.get("commit").is_none(), "{body}");
        assert!(body.get("reason").is_none(), "{body}");
        assert!(body.get("stage").is_none(), "{body}");
        assert!(!body.to_string().contains("unknown"), "{body}");
    }

    #[test]
    fn a_cached_pass_is_info_with_cached_true_and_the_fetch_failure_reason() {
        let mut r = record();
        r.outcome = FleetSyncOutcome::Ok;
        r.reason = Some(FleetSyncReason::ReaderUnavailable);
        r.stage = Some(FleetSyncStage::Config);
        r.cached = true;
        let l = log(r);
        assert_eq!(l.severity_number, SeverityNumber::Info as i32);
        assert_eq!(value(&l, "loom.fleet.sync.cached"), "true");
        assert_eq!(value(&l, "loom.fleet.sync.reason"), "reader-unavailable");
    }

    #[test]
    fn every_attribute_is_declared() {
        let keys: Vec<String> = log(record())
            .attributes
            .iter()
            .map(|kv| kv.key.clone())
            .collect();
        for key in FLEET_SYNC_LOG_ATTRIBUTE_KEYS {
            assert!(keys.iter().any(|k| k == key), "{key} is emitted");
        }
        for key in &keys {
            assert!(
                FLEET_SYNC_LOG_ATTRIBUTE_KEYS.contains(&key.as_str())
                    || ["loom.record_id", "loom.kind"].contains(&key.as_str()),
                "{key} is not allowlisted"
            );
        }
    }

    #[test]
    fn a_record_without_valid_provenance_is_not_exported() {
        let mut r = record();
        r.loom.revision = "not-a-sha".into();
        assert!(
            log_record_for(&TelemetryEnvelope::new("build-1", TelemetryRecord::FleetSync(r)))
                .is_none()
        );
    }

    #[test]
    fn the_collector_keeps_every_fleet_sync_attribute() {
        const CONFIG: &str =
            include_str!("../../../../../defaults/observability/collector/config.yaml");
        let keep = CONFIG
            .lines()
            .find(|l| l.contains("keep_keys(attributes, [") && l.contains("loom.ci.chunk_index"))
            .unwrap();
        for key in FLEET_SYNC_LOG_ATTRIBUTE_KEYS {
            assert!(keep.contains(&format!("\"{key}\"")), "collector drops {key}");
        }
    }
}
