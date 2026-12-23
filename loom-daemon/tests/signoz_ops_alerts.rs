//! Proof for the SigNoz alert rules added by #10973 (the 2026-10-08 loom-worker-1
//! disk-full incident): `alerts/host-disk-low.json`, `alerts/host-disk-critical.json`,
//! and `alerts/work-finder-stale.json`.
//!
//! Two groups, as in `signoz_queue_starvation_alert.rs`. The static tests read the
//! committed JSON only and run in ordinary CI. The replay tests run each rule's
//! embedded query verbatim on `clickhouse local` in the pinned image over a
//! synthetic `signoz_metrics` / `signoz_logs` read surface, substituting SigNoz's
//! `{{.start_timestamp_*}}` / `{{.end_timestamp_*}}` the way its evaluator does,
//! then apply the committed `op` / `matchType` / `target`. They need Docker, are
//! `#[ignore]`d, and CI runs them with `--ignored`. No rule evaluator or
//! notification has run; this establishes the queries and thresholds, not delivery.
//!
//! The disk rules key on the direct OTLP gauges (`loom.host.worktree_root_free_gb`,
//! `loom.host.worktree_volume.{free,total}_bytes`), labelled `host.name` with a
//! `host.id` fallback, and carry a time-to-full arm (least-squares slope of free GB
//! over the 1 h window): warning under 6 h, critical under 1 h (operator direction
//! on #10973). Replay: free GB on the incident host falls from 120 GB at 14:00Z to 0
//! at 15:20Z (total 386 GB) and stays 0; a second host drains 20 GB/h from 99 GB, the
//! rate the operator measured on loom-worker-1 after its 19:00Z recovery.
//!
//! The work-finder rule fires when a host still heartbeating has not exported
//! `loom.dispatch.max_concurrent` for more than 2x its own observed completion
//! interval (floored at 300 s). Replays cover the 2026-10-08 stall and paired
//! queue batches on healthy and stalled ten-minute finders.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/clickhouse_local.rs"]
mod clickhouse_local;
#[path = "common/hub_image.rs"]
mod hub_image;

use std::collections::BTreeMap;

use clickhouse_local::CLICKHOUSE_IMAGE;

const QUEUE_ISSUES: &str = "loom.queue.issues";
const FLEET_SEEN: &str = "loom.dispatch.candidates";
const COMPLETED_TICK: &str = "loom.dispatch.max_concurrent";
const DISK_LOW: &str =
    include_str!("../../defaults/observability/signoz/alerts/host-disk-low.json");
const DISK_CRITICAL: &str =
    include_str!("../../defaults/observability/signoz/alerts/host-disk-critical.json");
const WORK_FINDER: &str =
    include_str!("../../defaults/observability/signoz/alerts/work-finder-stale.json");
const TEMPLATE: &str =
    include_str!("../../defaults/observability/signoz/alerts/queue-starvation.json");

/// 2026-10-08T14:00:00Z in unix seconds.
const T0: i64 = 1_791_468_000;
const TOTAL_GB: f64 = 386.0;

fn parse(s: &str) -> serde_json::Value {
    serde_json::from_str(s).expect("alert JSON must parse")
}

fn query(rule: &serde_json::Value) -> String {
    rule["condition"]["compositeQuery"]["chQueries"]["A"]["query"]
        .as_str()
        .expect("chQueries.A.query")
        .to_owned()
}

/// `evalWindow` / `frequency` like `10m0s` or `24h0m0s`, in minutes.
fn minutes(spec: &str) -> i64 {
    let (h, rest) = spec
        .split_once('h')
        .map_or((0, spec), |(h, r)| (h.parse::<i64>().expect("hours"), r));
    let m = rest.trim_end_matches("0s").trim_end_matches('m');
    h * 60 + m.parse::<i64>().expect("evalWindow like 10m0s")
}

// ---------------------------------------------------------------- static ----

#[test]
fn new_alerts_share_the_template_schema() {
    let template = parse(TEMPLATE);
    let keys =
        |v: &serde_json::Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    for (name, raw) in [
        ("host-disk-low", DISK_LOW),
        ("host-disk-critical", DISK_CRITICAL),
        ("work-finder-stale", WORK_FINDER),
    ] {
        let rule = parse(raw);
        assert_eq!(keys(&rule), keys(&template), "{name}: top-level keys differ from template");
        assert_eq!(keys(&rule["condition"]), keys(&template["condition"]), "{name}: condition");
        assert_eq!(rule["ruleType"], "threshold_rule", "{name}");
        assert_eq!(rule["version"], "v4", "{name}");
        assert_eq!(rule["disabled"], false, "{name}: ships disabled = silent");
        assert_eq!(rule["condition"]["compositeQuery"]["chQueries"]["A"]["disabled"], false);
        assert!(rule["labels"]["loom_signal"].is_string(), "{name}: loom_signal label");
        assert!(
            rule["annotations"]["summary"].is_string()
                && rule["annotations"]["description"].is_string()
        );
        let q = query(&rule);
        let placeholders = match rule["alertType"].as_str().unwrap() {
            "METRIC_BASED_ALERT" => ["{{.start_timestamp_ms}}", "{{.end_timestamp_ms}}"],
            "LOGS_BASED_ALERT" => ["{{.start_timestamp_nano}}", "{{.end_timestamp_nano}}"],
            other => panic!("{name}: alertType {other} not modelled"),
        };
        for p in placeholders {
            assert!(q.contains(p), "{name}: query lacks {p}; it would scan all history");
        }
        assert!(
            q.contains("GROUP BY ts, host") || q.contains("GROUP BY host"),
            "{name}: must be attributable per host"
        );
        let eval = minutes(rule["evalWindow"].as_str().unwrap());
        let freq = minutes(rule["frequency"].as_str().unwrap());
        assert!(freq <= eval, "{name}: frequency {freq}m > evalWindow {eval}m leaves gaps");
    }
}

#[test]
fn disk_alerts_key_on_the_direct_metric_with_time_to_full() {
    for (raw, free, pct, ttf, sev) in [
        (DISK_LOW, "30", "0.1", "6", "warning"),
        (DISK_CRITICAL, "5", "0.03", "1", "critical"),
    ] {
        let rule = parse(raw);
        let q = query(&rule);
        assert_eq!(rule["alertType"], "METRIC_BASED_ALERT");
        assert!(!q.contains("loom-ui-d1-export"), "no d1-export hop (operator, #10973)");
        assert!(q.contains("'loom.host.worktree_root_free_gb'"));
        // host.name, falling back to host.id for the series family with an empty host.name.
        assert!(q.contains("JSONExtractString(labels, 'host.name') != ''"));
        assert!(q.contains("JSONExtractString(labels, 'host.id')"));
        // unknown != zero: a host with no reading yields NULL, never 0 GB.
        assert!(q.contains("maxOrNullIf(value, metric = 'loom.host.worktree_root_free_gb'"));
        // "every reading breaches" over the last 10 min is max(free) < threshold.
        assert!(q.contains(&format!("recent_max_gb < {free},")), "absolute GB {free}");
        assert!(q.contains(&format!("/ total_bytes < {pct},")), "fraction {pct}");
        assert!(
            q.contains(&format!("latest_gb / -gb_per_hour < {ttf})")),
            "time to full {ttf} h"
        );
        assert!(q.contains("simpleLinearRegressionIf"), "slope over the window");
        assert_eq!(rule["evalWindow"], "60m0s", "time to full uses the slope over 1 h");
        assert_eq!(rule["labels"]["severity"], sev);
        assert_eq!(rule["condition"]["op"], "1");
        assert_eq!(rule["condition"]["target"], 0);
    }
}

/// Every metric the rules read is one the daemon emits under that exact name.
/// A rename would otherwise leave the disk rules silent and make the work-finder
/// rule treat every host as "never ticked", which it does not judge.
#[test]
fn every_metric_the_rules_read_is_emitted_by_the_daemon() {
    let emitted = [
        include_str!("../src/telemetry/ops.rs"),
        include_str!("../src/observability/otlp/mapping.rs"),
    ]
    .concat();
    for metric in [
        "loom.host.worktree_root_free_gb",
        "loom.host.worktree_volume.free_bytes",
        "loom.host.worktree_volume.total_bytes",
        "loom.host.uptime_seconds",
        COMPLETED_TICK,
    ] {
        assert!(emitted.contains(&format!("\"{metric}\"")), "daemon no longer emits {metric}");
        let quoted = format!("'{metric}'");
        assert!(
            [DISK_LOW, DISK_CRITICAL, WORK_FINDER]
                .iter()
                .any(|r| query(&parse(r)).contains(&quoted)),
            "{metric} is listed here but no rule reads it"
        );
    }
}

#[test]
fn work_finder_rule_judges_live_hosts_on_their_own_interval() {
    let rule = parse(WORK_FINDER);
    let q = query(&rule);
    assert_eq!(rule["alertType"], "METRIC_BASED_ALERT");
    assert!(q.contains(&format!("metric = '{COMPLETED_TICK}'")));
    assert!(!q.contains(QUEUE_ISSUES), "two queue batches cannot measure the interval");
    assert!(!q.contains(FLEET_SEEN), "the Fleet listed count can also arrive twice");
    assert!(q.contains("metric = 'loom.host.uptime_seconds'"), "liveness is host.health");
    assert!(q.contains("greatest(300, 2 * "), "2x the observed interval, floored at 300 s");
    assert!(q.contains("WHERE length(ticks) > 0"), "a disabled finder is not judged");
    assert!(q.contains("last_health_ms >= end_ms - 600000"), "a dead host is not judged");
    assert_eq!(rule["labels"]["severity"], "critical");
}

/// Run a slow draw across a minute boundary and a fast draw within a single
/// minute through the queue publisher. Each element is one OTLP envelope.
fn fleet_queue_batches() -> &'static [loom_daemon::telemetry::MetricPointsRecord] {
    use chrono::{TimeDelta, Utc};
    use loom_daemon::observability::{ops, queue::DurableQueue};
    use loom_daemon::telemetry::{ops::MetricName, MetricPointsRecord, TelemetryRecord};
    use loom_daemon::types::QueueDisposition;
    use loom_daemon::work_finder::{
        self, ready_queue::TickQueueRow, PendingListedQueue, TickReport,
    };
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    static BATCHES: OnceLock<Vec<MetricPointsRecord>> = OnceLock::new();
    BATCHES.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(DurableQueue::open(dir.path().join("ops.jsonl"), 128));
        ops::register_global_ops_sink(ops::OpsSink::new(queue.clone(), "fixture"));
        let report = TickReport {
            queue: (1..=2)
                .map(|number| TickQueueRow {
                    key: work_finder::PriorityCandidate {
                        number,
                        ..Default::default()
                    },
                    disposition: None,
                    detail: None,
                    updated_at: None,
                    held_until: None,
                    story_points: None,
                    step: None,
                })
                .collect(),
            seen: 2,
            ..Default::default()
        };

        // Start with a closed source minute so the timer can fire while the
        // draw is still in flight, without sleeping for a minute in the test.
        let slow_listed = Utc::now() - TimeDelta::seconds(65);
        let previous_complete = slow_listed - TimeDelta::minutes(2);
        let empty = TickReport::default();
        ops::queue::record_queue(&work_finder::tick_summary(
            &empty,
            2,
            previous_complete,
            &[],
            None,
        ));
        ops::dispatch::record_tick(&empty, 2, previous_complete, previous_complete, &[]);
        work_finder::publish_tick_summary_at(&empty, 2, previous_complete);
        let pending = PendingListedQueue::start(&report, slow_listed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !queue.peek_batch(128).iter().any(|e| {
            matches!(&e.record, TelemetryRecord::MetricPoints(r) if r.captured_at == slow_listed)
        }) {
            assert!(Instant::now() < deadline, "slow listing must arrive before completion");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pending.finish(), Some(slow_listed));
        let mut drawn = report.clone();
        drawn.dispatched = 1;
        drawn.deferred_capacity = 1;
        drawn.queue[0].disposition = Some(QueueDisposition::Dispatched);
        drawn.queue[1].disposition = Some(QueueDisposition::DeferredCapacity);
        let (slow_complete, _) =
            work_finder::publish_tick(&drawn, 2, slow_listed, &[], None, Default::default());
        assert!(
            PendingListedQueue::start(&report, slow_complete).is_none(),
            "the following tick must leave the preceding completion's minute alone"
        );

        // Exercise cancellation with a still-open deadline independent of
        // how close the test runner is to a real UTC minute boundary.
        let next_minute = slow_complete.timestamp().div_euclid(60) + 1;
        let fast_listed = chrono::DateTime::from_timestamp(next_minute * 60 + 10, 0).unwrap();
        let fast_complete = fast_listed + TimeDelta::seconds(5);
        let pending = PendingListedQueue::start(&report, fast_listed).unwrap();
        assert_eq!(pending.finish(), None, "the fast completion supersedes its listing");
        drawn.dispatched = 2;
        drawn.deferred_capacity = 0;
        drawn.queue[1].disposition = Some(QueueDisposition::Dispatched);
        ops::queue::record_queue(&work_finder::tick_summary(&drawn, 2, fast_complete, &[], None));
        ops::dispatch::record_tick(&drawn, 2, fast_listed, fast_complete, &[]);

        let records: Vec<_> = queue
            .peek_batch(128)
            .into_iter()
            .filter_map(|e| match e.record {
                TelemetryRecord::MetricPoints(record) => Some(record),
                _ => None,
            })
            .collect();
        let cadence: Vec<_> = records
            .iter()
            .filter(|r| {
                r.points
                    .iter()
                    .any(|p| p.name == MetricName::DispatchMaxConcurrent)
            })
            .map(|r| r.captured_at)
            .collect();
        assert_eq!(
            cadence,
            [previous_complete, slow_complete, fast_complete],
            "only completed ticks emit cadence, with the completion clock"
        );
        let fleet_seen: Vec<_> = records
            .iter()
            .flat_map(|r| {
                r.points
                    .iter()
                    .filter(|p| p.name == MetricName::DispatchCandidates)
                    .map(move |_| r.captured_at)
            })
            .collect();
        assert_eq!(
            fleet_seen,
            [previous_complete, slow_listed, slow_complete, fast_complete],
            "Fleet's seen gauge must be emitted once per queue batch"
        );
        let batches: Vec<_> = records
            .into_iter()
            .filter(|r| r.points.iter().any(|p| p.name == MetricName::QueueIssues))
            .collect();
        assert_eq!(
            batches.iter().map(|r| r.captured_at).collect::<Vec<_>>(),
            [previous_complete, slow_listed, slow_complete, fast_complete]
        );
        batches
    })
}

#[test]
fn fleet_queue_publishes_the_listed_snapshot_only_in_its_own_minute() {
    use loom_daemon::telemetry::ops::{MetricName, MetricValue};
    for (batch, expected) in
        fleet_queue_batches()
            .iter()
            .zip([(0, 0, 0), (2, 0, 0), (0, 1, 1), (0, 0, 2)])
    {
        let count = |reason| {
            batch
                .points
                .iter()
                .find(|p| p.name == MetricName::QueueIssues && p.labels["reason"] == reason)
                .unwrap()
                .value
        };
        for (reason, value) in [
            ("undrawn", expected.0),
            ("deferred_capacity", expected.1),
            ("dispatched", expected.2),
        ] {
            assert_eq!(count(reason), MetricValue::Int(value), "{reason}");
        }
        let seen = expected.0 + expected.1 + expected.2;
        for name in [MetricName::DispatchCandidates, MetricName::QueueSeen] {
            let point = batch.points.iter().find(|p| p.name == name).unwrap();
            assert!(point.labels.is_empty(), "Fleet groups seen by host and instance only");
            assert_eq!(point.value, MetricValue::Int(seen), "{name:?}");
        }
        // #17721: the eligible gauge rides the same batches, unlabelled, and
        // counts the runnable rows — undrawn, waiting on a slot, dispatched.
        let eligible = batch
            .points
            .iter()
            .find(|p| p.name == MetricName::DispatchEligible)
            .unwrap();
        assert!(eligible.labels.is_empty());
        assert_eq!(eligible.value, MetricValue::Int(seen), "eligible");
    }
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn replayed_fleet_queue_uses_completion_after_fast_and_slow_draws() {
    use loom_daemon::telemetry::ops::{MetricName, MetricValue};
    use std::fmt::Write;

    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let mut sql = String::from(
        "CREATE TABLE samples (metric String, state String, reason String, ms Int64, value Int64)
         ENGINE = MergeTree ORDER BY (metric, state, reason, ms);
         SYSTEM STOP MERGES samples;
         SET max_threads = 4, merge_tree_min_rows_for_concurrent_read = 1,
             merge_tree_min_bytes_for_concurrent_read = 1;\n",
    );
    let batches = fleet_queue_batches();
    let fast_completion = batches[3].captured_at;
    // Replay the reviewed behavior as a control in another minute: the same
    // listed values arrive in their own INSERT five seconds before completion.
    let control_completion = fast_completion + chrono::TimeDelta::minutes(1);
    let control = [
        (&batches[1], control_completion - chrono::TimeDelta::seconds(5)),
        (&batches[3], control_completion),
    ];
    for (batch, at) in batches.iter().map(|b| (b, b.captured_at)).chain(control) {
        // Separate INSERTs reproduce independent parts, as at the gateway.
        let rows: Vec<_> = batch
            .points
            .iter()
            .filter(|p| matches!(p.name, MetricName::QueueIssues | MetricName::DispatchCandidates))
            .map(|p| {
                let (state, reason) = if p.name == MetricName::QueueIssues {
                    assert_eq!(p.labels.len(), 2, "Fleet groups queue series by state and reason");
                    (p.labels["state"].as_str(), p.labels["reason"].as_str())
                } else {
                    assert!(p.labels.is_empty(), "Fleet reads seen without attribute groups");
                    ("", "")
                };
                let MetricValue::Int(v) = p.value else {
                    panic!("integer gauge")
                };
                format!(
                    "('{}','{state}','{reason}',{},{v})",
                    p.name.as_str(),
                    at.timestamp_millis()
                )
            })
            .collect();
        writeln!(sql, "INSERT INTO samples VALUES {};", rows.join(",")).unwrap();
        // Fleet's query A sums each reason's newest 60-second bucket and
        // dates the total to the oldest contributor. Query B reads its listed
        // count from DispatchCandidates with the same latest aggregation.
        // A missing completion zero or a stale seen point would leave the
        // displayed fields on different source minutes.
        let expected_minute = at.timestamp().div_euclid(60) * 60;
        writeln!(
            sql,
            "SELECT maxIf(v, metric='{FLEET_SEEN}'),
                    sumIf(v, metric='{QUEUE_ISSUES}' AND state='ready'),
                    sumIf(v, metric='{QUEUE_ISSUES}' AND state='running'),
                    min(toUnixTimestamp(newest)) = {expected_minute}, max(n)
            FROM (SELECT metric, state, reason, argMax(sample, minute) AS v,
                         max(minute) AS newest, max(points) AS n
                  FROM (SELECT metric, state, reason, anyLast(value) AS sample, count() AS points,
                               toStartOfMinute(toDateTime(intDiv(ms, 1000))) AS minute
                        FROM samples GROUP BY metric, state, reason, minute)
                  GROUP BY metric, state, reason);"
        )
        .unwrap();
    }
    let out = clickhouse_local::clickhouse(&sql, "TSV");
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 6);
    assert_eq!(
        &lines[..5],
        [
            "0\t0\t0\t1\t1",
            "2\t2\t0\t1\t1",
            "2\t1\t1\t1\t1",
            "2\t0\t2\t1\t1",
            "2\t2\t0\t1\t1"
        ]
    );
    // Either value can win the control. Its two observations for each series
    // in the same bucket are the deterministic witness of that ambiguity.
    assert_eq!(lines[5].split('\t').next_back(), Some("2"));
}

// ---------------------------------------------------------------- replay ----

const METRICS_SCHEMA: &str = "CREATE DATABASE signoz_metrics;\n\
CREATE TABLE signoz_metrics.samples_v4 (metric_name LowCardinality(String), fingerprint UInt64, \
unix_milli Int64, value Float64) ENGINE = Memory;\n\
CREATE TABLE signoz_metrics.time_series_v4 (metric_name LowCardinality(String), \
fingerprint UInt64, unix_milli Int64, labels String) ENGINE = Memory;\n";

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// A synthetic SigNoz metrics store: one `time_series_v4` row per series
/// (fingerprint) and its `samples_v4` points.
#[derive(Default)]
struct Metrics {
    sql: String,
    samples: Vec<String>,
    series: BTreeMap<String, u64>,
}

impl Metrics {
    /// Fingerprint of (metric, host.name, host.id, extra label), registering the
    /// series on first use. An empty `name` models the series family whose
    /// `host.name` is empty (operator note on #10973).
    fn fp(&mut self, metric: &str, name: &str, id: &str, extra: &str) -> u64 {
        let key = format!("{metric}|{name}|{id}|{extra}");
        if let Some(fp) = self.series.get(&key) {
            return *fp;
        }
        let fp = self.series.len() as u64 + 1;
        self.series.insert(key, fp);
        let labels = format!(
            "{{\"__name__\":\"{metric}\",\"host.name\":\"{name}\",\"host.id\":\"{id}\",\"state\":\"{extra}\"}}"
        );
        // SigNoz writes one time_series_v4 row per series per hour: two rows here,
        // so a join that did not de-duplicate fingerprints would double every point.
        for hour in [0, 1] {
            self.sql += &format!(
                "INSERT INTO signoz_metrics.time_series_v4 VALUES ('{metric}', {fp}, {}, '{}');\n",
                (T0 + hour * 3600) * 1000,
                esc(&labels)
            );
        }
        fp
    }

    fn point(&mut self, metric: &str, host: &str, ts_sec: i64, value: f64) {
        self.point_with(metric, host, &format!("id-{host}"), "", ts_sec, value);
    }

    fn point_with(&mut self, metric: &str, name: &str, id: &str, extra: &str, ts: i64, v: f64) {
        let fp = self.fp(metric, name, id, extra);
        self.samples
            .push(format!("('{metric}', {fp}, {}, {v})", ts * 1000));
    }

    /// One `host.health` disk sample: `free` GB (`None` = unmeasurable, no point),
    /// with the volume byte gauges when `total` is known.
    fn disk(&mut self, host: &str, ts: i64, free: Option<f64>, total: Option<f64>) {
        if let Some(f) = free {
            self.point("loom.host.worktree_root_free_gb", host, ts, f);
            if total.is_some() {
                self.point("loom.host.worktree_volume.free_bytes", host, ts, f * 1e9);
            }
        }
        if let Some(t) = total {
            self.point("loom.host.worktree_volume.total_bytes", host, ts, t * 1e9);
        }
    }

    /// The schema, the series rows, then every sample in one INSERT (one
    /// statement per sample made the replay several times slower).
    fn script(&self) -> String {
        format!(
            "{METRICS_SCHEMA}{}INSERT INTO signoz_metrics.samples_v4 VALUES {};\n",
            self.sql,
            self.samples.join(", ")
        )
    }
}

const FREE_GB: &str = "loom.host.worktree_root_free_gb";

/// 14:00Z to 17:00Z, one disk sample per host per minute.
fn disk_fixture() -> String {
    let mut m = Metrics::default();
    for min in 0..180 {
        let ts = T0 + min * 60;
        let mf = min as f64;
        // The incident host: 120 GB falling 1.5 GB/min (90 GB/h) to a flat 0 at 15:20Z.
        m.disk("loom-worker-1", ts, Some((120.0 - 1.5 * mf).max(0.0)), Some(TOTAL_GB));
        // Healthy host.
        m.disk("loom-worker-2", ts, Some(250.0), Some(TOTAL_GB));
        // Volume size unknown: judged on the absolute arm only.
        m.disk("loom-worker-3", ts, Some(20.0), None);
        // Free space unmeasurable: must never page as zero.
        m.disk("loom-worker-4", ts, None, Some(TOTAL_GB));
        // The operator's post-recovery drain: 99 GB falling 20 GB/h.
        m.disk("loom-worker-8", ts, Some(99.0 - mf / 3.0), Some(TOTAL_GB));
        // Recovering after a reclaim: 40 GB rising 1 GB/min.
        m.disk("loom-worker-9", ts, Some(40.0 + mf), Some(TOTAL_GB));
        // Flat 4 GB: critical on the absolute arm with a zero slope.
        m.disk("loom-worker-11", ts, Some(4.0), Some(TOTAL_GB));
        // Flat 35 GB of 386 GB (9.1%): warning on the percent arm only.
        m.disk("loom-worker-12", ts, Some(35.0), Some(TOTAL_GB));
        // Empty host.name: labelled by host.id.
        m.point_with(FREE_GB, "", "host-e1d4c843", "", ts, 2.0);
    }
    m.script()
}

/// Hosts whose series, over the window ending at `end`, satisfy the committed
/// op/matchType (all-the-times / at-least-once) against the committed target.
fn firing(raw: &str, fixture: &str, end_sec: i64) -> Vec<String> {
    let rule = parse(raw);
    let window = minutes(rule["evalWindow"].as_str().unwrap()) * 60;
    let (start, end) = (end_sec - window, end_sec);
    let q = query(&rule)
        .replace("{{.start_timestamp_nano}}", &(start * 1_000_000_000).to_string())
        .replace("{{.end_timestamp_nano}}", &(end * 1_000_000_000).to_string())
        .replace("{{.start_timestamp_ms}}", &(start * 1000).to_string())
        .replace("{{.end_timestamp_ms}}", &(end * 1000).to_string());
    let out = clickhouse_local::clickhouse_json(&format!("{fixture}\n{q};"));
    let mut by_host: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        by_host
            .entry(row["host"].as_str().unwrap().to_owned())
            .or_default()
            .push(row["value"].as_f64().unwrap());
    }
    let target = rule["condition"]["target"].as_f64().unwrap();
    assert_eq!(rule["condition"]["op"], "1", "test models 'above' only");
    let all = match rule["condition"]["matchType"].as_str().unwrap() {
        "2" => true,
        "1" => false,
        other => panic!("matchType {other} not modelled"),
    };
    by_host
        .into_iter()
        .filter(|(_, v)| {
            if all {
                v.iter().all(|x| *x > target)
            } else {
                v.iter().any(|x| *x > target)
            }
        })
        .map(|(h, _)| h)
        .collect()
}

fn at(hh: i64, mm: i64) -> i64 {
    T0 + (hh - 14) * 3600 + mm * 60
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn replayed_free_gb_falling_to_zero_trips_warning_then_critical() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let f = disk_fixture();
    // Always firing on level alone, whatever the slope: worker-3 (20 GB, warning),
    // worker-11 (4 GB, both), worker-12 (9.1%, warning), host-e1d4c843 (2 GB, both).
    let level_low = [
        "host-e1d4c843",
        "loom-worker-11",
        "loom-worker-12",
        "loom-worker-3",
    ];
    let level_crit = ["host-e1d4c843", "loom-worker-11"];
    let with = |base: &[&str], extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = base.iter().chain(extra).map(|s| (*s).to_owned()).collect();
        v.sort();
        v
    };

    // 14:10 -- the incident host has 9 minutes of history: too short a span for a
    // slope, and 105+ GB is above every level. Not yet.
    assert_eq!(firing(DISK_LOW, &f, at(14, 10)), with(&level_low, &[]));
    assert_eq!(firing(DISK_CRITICAL, &f, at(14, 10)), with(&level_crit, &[]));
    // 14:30 -- 29 minutes of history, still under the 30 minute minimum span.
    assert_eq!(firing(DISK_CRITICAL, &f, at(14, 30)), with(&level_crit, &[]));
    // 14:31 -- 30 minutes at -90 GB/h with 75 GB left: full in ~50 min, so the
    // critical time-to-full arm pages 50 minutes BEFORE the disk is full, and
    // the warning with it. worker-8 (20 GB/h, 89 GB) projects ~4.4 h: warning only.
    assert_eq!(
        firing(DISK_LOW, &f, at(14, 31)),
        with(&level_low, &["loom-worker-1", "loom-worker-8"])
    );
    assert_eq!(firing(DISK_CRITICAL, &f, at(14, 31)), with(&level_crit, &["loom-worker-1"]));
    // 15:30 -- flat 0 GB for the last 10 minutes: both arms page.
    assert_eq!(firing(DISK_CRITICAL, &f, at(15, 30)), with(&level_crit, &["loom-worker-1"]));
    // 17:00 -- 0 GB with a flat slope for the whole hour: the level arm alone keeps
    // the critical page up. worker-8 is at 40 GB (10.3%, above every level), but
    // ~2 h from full: warning on time-to-full alone, never critical.
    assert_eq!(
        firing(DISK_LOW, &f, at(17, 0)),
        with(&level_low, &["loom-worker-1", "loom-worker-8"])
    );
    assert_eq!(firing(DISK_CRITICAL, &f, at(17, 0)), with(&level_crit, &["loom-worker-1"]));
    // Never: worker-2 (healthy), worker-4 (unmeasured), worker-9 (recovering).
}

/// Two readings per host per minute. `loom-worker-6` alternates 0 GB and a
/// recovered 100 GB inside every minute, so only half its readings breach and its
/// slope is flat: neither rule may page. `loom-worker-7` reports 0 GB twice a
/// minute, so every reading breaches and both rules page.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn replayed_mixed_readings_within_a_minute_do_not_page() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let mut m = Metrics::default();
    for min in 0..120 {
        let ts = T0 + min * 60;
        m.disk("loom-worker-6", ts, Some(0.0), Some(TOTAL_GB));
        m.disk("loom-worker-6", ts + 30, Some(100.0), Some(TOTAL_GB));
        m.disk("loom-worker-7", ts, Some(0.0), Some(TOTAL_GB));
        m.disk("loom-worker-7", ts + 30, Some(0.0), Some(TOTAL_GB));
    }
    let f = m.script();
    for end in [at(14, 10), at(15, 0), at(15, 30)] {
        assert_eq!(firing(DISK_LOW, &f, end), ["loom-worker-7"]);
        assert_eq!(firing(DISK_CRITICAL, &f, end), ["loom-worker-7"]);
    }
}

fn queue_batch(m: &mut Metrics, name: &str, id: &str, ts: i64) {
    for state in ["ready", "running"] {
        m.point_with(QUEUE_ISSUES, name, id, state, ts, 1.0);
    }
    m.point_with(FLEET_SEEN, name, id, "", ts, 2.0);
}

fn tick(m: &mut Metrics, name: &str, id: &str, ts: i64) {
    queue_batch(m, name, id, ts);
    m.point_with(COMPLETED_TICK, name, id, "", ts, 0.0);
}

fn heartbeat(m: &mut Metrics, name: &str, id: &str, ts: i64) {
    m.point_with("loom.host.uptime_seconds", name, id, "", ts, (ts - T0) as f64);
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn replayed_work_finder_stall_on_a_live_host_pages_within_one_interval() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let mut m = Metrics::default();
    // 12:00Z to 16:00Z, one heartbeat per minute per live host.
    for min in -120..120 {
        let ts = T0 + min * 60;
        let id = |h: &str| format!("id-{h}");
        // The incident: loom-worker-1's finder ticks every 60 s until 14:04Z and
        // then stops, while host.health keeps flowing.
        if ts <= at(14, 4) {
            tick(&mut m, "loom-worker-1", &id("loom-worker-1"), ts);
        }
        heartbeat(&mut m, "loom-worker-1", &id("loom-worker-1"), ts);
        // Healthy.
        tick(&mut m, "loom-worker-2", &id("loom-worker-2"), ts);
        heartbeat(&mut m, "loom-worker-2", &id("loom-worker-2"), ts);
        // Work finder disabled: heartbeats, never ticks. Not judged.
        heartbeat(&mut m, "loom-worker-3", &id("loom-worker-3"), ts);
        // A 300 s interval, stopping after 15:00Z: deadline 2 x 300 s.
        if min % 5 == 0 && ts <= at(15, 0) {
            tick(&mut m, "loom-worker-4", &id("loom-worker-4"), ts);
        }
        heartbeat(&mut m, "loom-worker-4", &id("loom-worker-4"), ts);
        // A dead host: ticks and heartbeats both stop at 14:30Z. Not this rule's.
        if ts <= at(14, 30) {
            tick(&mut m, "loom-worker-5", &id("loom-worker-5"), ts);
            heartbeat(&mut m, "loom-worker-5", &id("loom-worker-5"), ts);
        }
        // Empty host.name, finder stalled since 13:00Z: labelled by host.id.
        if ts <= at(13, 0) {
            tick(&mut m, "", "host-e1d4c843", ts);
        }
        heartbeat(&mut m, "", "host-e1d4c843", ts);
    }
    let f = m.script();
    // 14:05 / 14:09 -- the last tick is 1 and 5 min old: within the 300 s floor.
    assert_eq!(firing(WORK_FINDER, &f, at(14, 5)), ["host-e1d4c843"]);
    assert_eq!(firing(WORK_FINDER, &f, at(14, 9)), ["host-e1d4c843"]);
    // 14:10 -- 6 min without a tick on a 60 s finder: pages, within one 5 min
    // evaluation of the deadline.
    assert_eq!(firing(WORK_FINDER, &f, at(14, 10)), ["host-e1d4c843", "loom-worker-1"]);
    // 15:08 -- worker-4's last tick is 8 min old, under 2 x its 300 s interval.
    assert_eq!(firing(WORK_FINDER, &f, at(15, 8)), ["host-e1d4c843", "loom-worker-1"]);
    // 15:11 -- 11 min: past 600 s, pages. worker-5 stopped heartbeating, and
    // worker-3 never ticked: neither is judged.
    assert_eq!(
        firing(WORK_FINDER, &f, at(15, 11)),
        ["host-e1d4c843", "loom-worker-1", "loom-worker-4"]
    );
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn replayed_paired_queue_batches_keep_the_ten_minute_stall_deadline() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let mut m = Metrics::default();
    let end = T0 + 144 * 600;
    for (host, completed) in [("healthy", 144), ("stalled", 142)] {
        for i in 0..completed {
            let start = T0 + i * 600;
            queue_batch(&mut m, host, host, start + 60);
            tick(&mut m, host, host, start + 65);
        }
        heartbeat(&mut m, host, host, end - 60);
    }
    // An in-progress listing can keep the visible count fresh without
    // proving that the work finder has completed another tick.
    queue_batch(&mut m, "stalled", "stalled", end - 120);
    let fixture = m.script();
    // Healthy last completed 535 s ago, within the 1200 s deadline. A
    // stale-rule regression that learns from all queue samples sees a 5 s
    // median gap and applies the 300 s floor, paging the healthy host too.
    assert_eq!(firing(WORK_FINDER, &fixture, end), ["stalled"]);
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
