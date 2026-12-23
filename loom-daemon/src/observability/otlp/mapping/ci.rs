//! OTLP mapping for the CI record family (Issue #8824): `ci.run` / `ci.job`
//! become log records, `ci.duration` becomes one data point of the
//! `loom.ci.{run,job}.duration_ms` delta histograms. The attribute and label
//! vocabulary is owned by [`crate::telemetry::ci`] — this module only renders
//! it, so the gateway allowlist contract has a single source.
//!
//! `ci.job.log` (#8825) is a log record too, and the one kind whose **body**
//! is not its event name: it carries the chunk's raw log text, unscrubbed,
//! because the gateway is the redaction boundary. That mapping is rendered in
//! the parent module (`body_override` in `log_record_for`) and contract-tested
//! here.

use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::SeverityNumber;
use opentelemetry_proto::tonic::metrics::v1::HistogramDataPoint;

use super::{kv, kv_string, nanos};
use crate::telemetry::ci::{CiAttr, CiDurationRecord};
use crate::telemetry::TelemetryRecord;

/// Explicit histogram bucket bounds, in milliseconds: 1s … 6h. CI jobs span
/// seconds (lint) to hours (release builds), so the bounds are roughly
/// logarithmic across that range.
pub(super) const DURATION_BOUNDS_MS: &[f64] = &[
    1_000.0,
    5_000.0,
    10_000.0,
    30_000.0,
    60_000.0,
    120_000.0,
    300_000.0,
    600_000.0,
    1_200_000.0,
    1_800_000.0,
    3_600_000.0,
    7_200_000.0,
    21_600_000.0,
];

fn attr_value(value: CiAttr) -> AnyValue {
    AnyValue {
        value: Some(match value {
            CiAttr::Str(s) => any_value::Value::StringValue(s),
            CiAttr::Int(i) => any_value::Value::IntValue(i),
            CiAttr::Bool(b) => any_value::Value::BoolValue(b),
        }),
    }
}

/// A failed/timed-out run or job is an error; everything else is info.
fn severity_for(conclusion: Option<&str>) -> SeverityNumber {
    match conclusion {
        Some("failure" | "timed_out" | "startup_failure") => SeverityNumber::Error,
        _ => SeverityNumber::Info,
    }
}

/// `(event_name, severity, event time, attributes)` for a `ci.run` /
/// `ci.job` / `ci.job.log` record; `None` for every other kind. The event
/// time is the run/job's own `completed_at`, not the envelope's emission
/// instant — a backfilled record must land at the moment CI finished.
pub(super) fn log_parts(
    record: &TelemetryRecord,
) -> Option<(&'static str, SeverityNumber, u64, Vec<KeyValue>)> {
    let (name, repo, visibility, conclusion, completed_at, ci_attributes) = match record {
        TelemetryRecord::CiRun(r) => (
            "ci.run",
            &r.repo,
            r.visibility,
            r.conclusion.as_deref(),
            r.completed_at,
            r.log_attributes(),
        ),
        TelemetryRecord::CiJob(r) => (
            "ci.job",
            &r.repo,
            r.visibility,
            r.conclusion.as_deref(),
            r.completed_at,
            r.log_attributes(),
        ),
        // Issue #8825. A log chunk carries no conclusion of its own (its job's
        // `ci.job` record does), so it is always Info severity — severity must
        // never be inferred from the log text, which is unscrubbed at this
        // point in the pipeline.
        TelemetryRecord::CiJobLog(r) => {
            ("ci.job.log", &r.repo, r.visibility, None, r.completed_at, r.log_attributes())
        }
        _ => return None,
    };
    let mut attributes = vec![
        kv_string("loom.repo", repo.clone()),
        kv_string("loom.repo.visibility", visibility.as_str()),
    ];
    attributes.extend(
        ci_attributes
            .into_iter()
            .map(|(key, value)| kv(key, attr_value(value))),
    );
    Some((name, severity_for(conclusion), nanos(completed_at), attributes))
}

/// One histogram data point for a `ci.duration` record: count 1, sum = the
/// duration, the matching bucket incremented, labels from
/// [`CiDurationRecord::metric_labels`] only.
pub(super) fn histogram_point(record: &CiDurationRecord) -> HistogramDataPoint {
    let value = record.duration_ms as f64;
    let mut bucket_counts = vec![0_u64; DURATION_BOUNDS_MS.len() + 1];
    let bucket = DURATION_BOUNDS_MS
        .iter()
        .position(|bound| value <= *bound)
        .unwrap_or(DURATION_BOUNDS_MS.len());
    bucket_counts[bucket] = 1;
    HistogramDataPoint {
        attributes: record
            .metric_labels()
            .into_iter()
            .map(|(key, value)| kv_string(key, value))
            .collect(),
        start_time_unix_nano: nanos(record.started_at),
        time_unix_nano: nanos(record.completed_at),
        count: 1,
        sum: Some(value),
        bucket_counts,
        explicit_bounds: DURATION_BOUNDS_MS.to_vec(),
        min: Some(value),
        max: Some(value),
        ..Default::default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;

    use chrono::{DateTime, Utc};
    use opentelemetry_proto::tonic::common::v1::any_value;
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;

    use super::super::{build_logs_request, build_metrics_request};
    use super::DURATION_BOUNDS_MS;
    use crate::observability::otlp::{signal_for, transport::Signal};
    use crate::telemetry::ci::{
        CiDurationMetric, CiDurationRecord, CiJobLogRecord, CiJobRecord, CiRunRecord,
        CI_LOG_ATTRIBUTE_KEYS, CI_METRIC_LABEL_KEYS,
    };
    use crate::telemetry::{RepoVisibility, TelemetryEnvelope, TelemetryRecord};

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn duration(
        metric: CiDurationMetric,
        job: Option<&CiJobRecord>,
        started_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
        duration_ms: i64,
    ) -> CiDurationRecord {
        CiDurationRecord {
            metric,
            repo: "org/alpha".into(),
            visibility: RepoVisibility::Private,
            run_id: 7,
            run_attempt: 1,
            job_id: job.map(|job| job.job_id),
            workflow: "CI".into(),
            job: job.map(|job| job.job.clone()),
            runner: job.and_then(|job| job.runner.clone()),
            conclusion: job.and_then(|job| job.conclusion.clone()),
            started_at,
            completed_at,
            duration_ms,
            observed_at: None,
        }
    }

    /// One completed run of `org/alpha` and one of its jobs, as the four
    /// `ci.*` envelopes a producer emits for them: the `ci.run` and `ci.job`
    /// records and their two `ci.duration` samples (2 min for the run, 45 s
    /// for the job).
    fn envelopes() -> Vec<TelemetryEnvelope> {
        let run = CiRunRecord {
            repo: "org/alpha".into(),
            visibility: RepoVisibility::Private,
            run_id: 7,
            run_attempt: 1,
            workflow: "CI".into(),
            git_ref: Some("main".into()),
            head_sha: "abc".into(),
            event: "push".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            triggered_by: Some("octocat".into()),
            started_at: at("2026-09-20T09:00:10Z"),
            completed_at: at("2026-09-20T09:02:10Z"),
            duration_ms: 120_000,
            queued_ms: Some(10_000),
            trigger_reason: Some("new_commit".into()),
            observed_at: None,
        };
        let job = CiJobRecord {
            repo: "org/alpha".into(),
            visibility: RepoVisibility::Private,
            run_id: 7,
            job_id: 71,
            workflow: "CI".into(),
            job: "test".into(),
            runner: Some("ubuntu-latest".into()),
            attempts: 1,
            status: "completed".into(),
            conclusion: Some("timed_out".into()),
            timed_out: true,
            started_at: at("2026-09-20T09:00:10Z"),
            completed_at: at("2026-09-20T09:00:55Z"),
            duration_ms: 45_000,
            queued_ms: None,
            dependency_wait_ms: Some(59_000),
            shard_index: None,
            shard_total: None,
            shard_kind: "none".into(),
            observed_at: None,
        };
        let run_duration = duration(
            CiDurationMetric::Run,
            None,
            run.started_at,
            run.completed_at,
            run.duration_ms,
        );
        let job_duration = duration(
            CiDurationMetric::Job,
            Some(&job),
            job.started_at,
            job.completed_at,
            job.duration_ms,
        );
        vec![
            TelemetryEnvelope::new("host-a", TelemetryRecord::CiRun(run)),
            TelemetryEnvelope::new("host-a", TelemetryRecord::CiDuration(run_duration)),
            TelemetryEnvelope::new("host-a", TelemetryRecord::CiJob(job)),
            TelemetryEnvelope::new("host-a", TelemetryRecord::CiDuration(job_duration)),
        ]
    }

    #[test]
    fn ci_records_route_to_logs_and_metrics() {
        let signals: Vec<Signal> = envelopes().iter().map(signal_for).collect();
        assert_eq!(signals, vec![Signal::Logs, Signal::Metrics, Signal::Logs, Signal::Metrics]);
    }

    #[test]
    fn ci_log_records_carry_exactly_the_declared_attributes_at_completion_time() {
        let request = build_logs_request(&envelopes()).unwrap();
        let records: Vec<_> = request.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(records.len(), 2);
        let mut ci_keys = BTreeSet::new();
        for record in &records {
            for kv in &record.attributes {
                assert!(
                    kv.key.starts_with("loom.ci.")
                        || kv.key == "loom.record_id"
                        || kv.key == "loom.kind"
                        || kv.key == "loom.repo"
                        || kv.key == "loom.repo.visibility",
                    "unexpected attribute {}",
                    kv.key
                );
                if kv.key.starts_with("loom.ci.") {
                    ci_keys.insert(kv.key.clone());
                }
            }
        }
        let declared: BTreeSet<String> = CI_LOG_ATTRIBUTE_KEYS
            .iter()
            .map(|k| (*k).to_string())
            .collect();
        assert!(ci_keys.is_subset(&declared));
        let job = records.iter().find(|r| r.event_name == "ci.job").unwrap();
        let completed = at("2026-09-20T09:00:55Z");
        assert_eq!(
            job.time_unix_nano,
            u64::try_from(completed.timestamp_nanos_opt().unwrap()).unwrap()
        );
    }

    /// A `ci.job.log` chunk (#8825) maps to a **log** record whose body is the
    /// chunk's raw text — *not* its event name, the way every other kind's
    /// body is — and to no metric at all. The secret-shaped line survives the
    /// daemon on purpose: redaction happens at the gateway, and a scrubber
    /// here would make it ambiguous which of the two is authoritative.
    #[test]
    fn ci_job_log_chunks_become_log_records_whose_body_is_the_raw_chunk_text() {
        // Three chunks of one log, so the multi-chunk reconstruction path is
        // what is asserted.
        let chunks = [
            "09:00:11 token: ghp_FIXTUREAAAAAAAAAAAA\n".to_string(),
            "09:00:12 done\n".to_string(),
            "[truncated at 1024 bytes]\n".to_string(),
        ];
        let completed_at = at("2026-09-20T09:00:55Z");
        let count = u32::try_from(chunks.len()).unwrap();
        let envelopes: Vec<TelemetryEnvelope> = chunks
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let index = u32::try_from(index).unwrap();
                let is_marker = index + 1 == count;
                let record = CiJobLogRecord {
                    repo: "org/alpha".into(),
                    visibility: RepoVisibility::Private,
                    run_id: 7,
                    job_id: 71,
                    workflow: "CI".into(),
                    job: "test".into(),
                    chunk_index: index,
                    chunk_count: count,
                    log_bytes_total: 2048,
                    // Every chunk of a capped log reads as truncated, not just
                    // the marker: one record read in isolation must never look
                    // like a complete log.
                    truncated: true,
                    truncation_note: is_marker.then(|| "per-job log cap".to_string()),
                    completed_at,
                    text: text.clone(),
                };
                TelemetryEnvelope::new("host-a", TelemetryRecord::CiJobLog(record))
            })
            .collect();
        assert!(envelopes.len() > 1, "the fixture must exercise more than one chunk");
        assert!(envelopes.iter().all(|env| signal_for(env) == Signal::Logs));
        assert!(
            build_metrics_request(&envelopes).is_none(),
            "a log chunk must not become a metric of any kind"
        );

        let request = build_logs_request(&envelopes).unwrap();
        let records = request.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(records.len(), envelopes.len());
        let completed = u64::try_from(completed_at.timestamp_nanos_opt().unwrap()).unwrap();
        let mut body = String::new();
        for (index, record) in records.iter().enumerate() {
            assert_eq!(record.event_name, "ci.job.log");
            assert_eq!(record.time_unix_nano, completed, "chunks land at job completion");
            let Some(any_value::Value::StringValue(chunk)) =
                record.body.as_ref().and_then(|body| body.value.clone())
            else {
                panic!("chunk {index} has no string body");
            };
            assert_eq!(chunk, chunks[index], "the body IS the chunk text");
            body.push_str(&chunk);
            for kv in &record.attributes {
                assert!(
                    CI_LOG_ATTRIBUTE_KEYS.contains(&kv.key.as_str())
                        || kv.key == "loom.record_id"
                        || kv.key == "loom.kind"
                        || kv.key == "loom.repo"
                        || kv.key == "loom.repo.visibility",
                    "unexpected attribute {}",
                    kv.key
                );
                // No attribute may carry log text: the gateway rewrites
                // bodies only, so an attribute would ride past the scrubber.
                if let Some(any_value::Value::StringValue(value)) =
                    kv.value.as_ref().and_then(|v| v.value.clone())
                {
                    assert!(
                        !value.contains("ghp_"),
                        "attribute {} carries log text: {value}",
                        kv.key
                    );
                }
            }
        }
        assert_eq!(body, chunks.concat(), "ordering by chunk_index reproduces the log");
        assert!(body.contains("ghp_FIXTUREAAAAAAAAAAAA"), "the daemon does not scrub");
    }

    #[test]
    fn ci_durations_become_delta_histograms_with_allowlisted_labels() {
        let request = build_metrics_request(&envelopes()).unwrap();
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        let names: BTreeSet<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, BTreeSet::from(["loom.ci.job.duration_ms", "loom.ci.run.duration_ms"]));
        for metric in metrics {
            let Some(Data::Histogram(histogram)) = &metric.data else {
                panic!("{} must be a histogram", metric.name);
            };
            let point = &histogram.data_points[0];
            assert_eq!(point.count, 1);
            assert_eq!(point.bucket_counts.iter().sum::<u64>(), 1);
            assert_eq!(point.explicit_bounds, DURATION_BOUNDS_MS.to_vec());
            for kv in &point.attributes {
                assert!(
                    CI_METRIC_LABEL_KEYS.contains(&kv.key.as_str()),
                    "label {} not allowlisted",
                    kv.key
                );
            }
            let expected = if metric.name == "loom.ci.run.duration_ms" {
                120_000.0
            } else {
                45_000.0
            };
            assert_eq!(point.sum, Some(expected));
        }
    }
}
