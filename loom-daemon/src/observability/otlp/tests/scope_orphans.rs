//! Exercise the collector's paired envelopes through the HTTP exporter, not
//! just the two independent request builders (#18128).

use super::*;
use crate::observability::{collector::offer_host_health, queue::DurableQueue};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn sample(minute: u32, total: Option<u32>, scopes: Vec<Value>) -> TelemetryEnvelope {
    let mut value = serde_json::to_value(host_health_envelope()).unwrap();
    value["emitted_at"] = json!(format!("2026-09-21T12:{minute:02}:02Z"));
    let record = &mut value["record"];
    record["captured_at"] = json!(format!("2026-09-21T12:{minute:02}:01Z"));
    record["agent_scopes_total"] = json!(total);
    record["agent_scopes"] = json!(scopes);
    serde_json::from_value(value).unwrap()
}

fn attribute<'a>(record: &'a Value, key: &str) -> &'a str {
    record["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|kv| kv["key"] == key)
        .unwrap()["value"]["stringValue"]
        .as_str()
        .unwrap()
}

struct Sample {
    gauges: BTreeMap<String, u64>,
    log: Value,
    body: Value,
}

async fn export(envelope: TelemetryEnvelope) -> Sample {
    let sink = MockSink::start();
    let exporter = OtlpExporter::new(sink.base_url(), "fixture-key".into()).unwrap();
    let emitted = mapping::nanos(envelope.emitted_at).to_string();
    let dir = tempfile::tempdir().unwrap();
    let queue = DurableQueue::open(dir.path().join("q.jsonl"), 10);
    offer_host_health(&queue, envelope);
    let batch = queue.peek_batch(10);
    let outcome = exporter.emit_batch_outcome(&batch).await;
    assert!(outcome.error.is_none());
    assert_eq!(outcome.exported, batch.len());
    let requests = sink.requests();
    assert_eq!(requests.len(), batch.len());
    assert_eq!(requests[0].path, "/v1/metrics");
    let payload: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let resource = &payload["resourceMetrics"][0];
    assert_eq!(attribute(&resource["resource"], "host.id"), "host-otlp-test");
    let mut gauges = BTreeMap::new();
    for metric in resource["scopeMetrics"][0]["metrics"].as_array().unwrap() {
        let points = metric["gauge"]["dataPoints"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["timeUnixNano"], emitted);
        assert!(!points[0].to_string().contains("loom-agent-"));
        gauges.insert(
            metric["name"].as_str().unwrap().to_owned(),
            points[0]["asInt"].as_str().unwrap().parse().unwrap(),
        );
    }
    let mut log = Value::Null;
    let mut body = Value::Null;
    if let Some(request) = requests.get(1) {
        assert_eq!(request.path, "/v1/logs");
        let payload: Value = serde_json::from_slice(&request.body).unwrap();
        let resource = &payload["resourceLogs"][0];
        assert_eq!(attribute(&resource["resource"], "host.id"), "host-otlp-test");
        let records = resource["scopeLogs"][0]["logRecords"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        log = records[0].clone();
        assert_eq!(log["timeUnixNano"], emitted);
        assert_eq!(log["eventName"], "scope.orphans");
        assert_eq!(attribute(&log, "loom.kind"), "scope.orphans");
        assert!(!attribute(&log, "loom.record_id").is_empty());
        body = serde_json::from_str(log["body"]["stringValue"].as_str().unwrap()).unwrap();
    }
    Sample { gauges, log, body }
}

const TOTAL: &str = "loom.host.agent_scopes";
const COUNT: &str = "loom.host.agent_scopes_orphaned";
const AGE: &str = "loom.host.agent_scope_orphan_max_age_seconds";

#[test]
fn collector_keeps_the_snapshot_identity_and_structured_body() {
    const CONFIG: &str =
        include_str!("../../../../../defaults/observability/collector/config.yaml");
    let privacy = CONFIG.split_once("  transform/privacy:\n").unwrap().1;
    let (logs, rest) = privacy.split_once("    trace_statements:").unwrap();
    let metrics = rest.split_once("    metric_statements:").unwrap().1;
    let kept = |section: &str, context: &str, key: &str| {
        let rule = section
            .split_once(&format!("- context: {context}\n"))
            .unwrap()
            .1
            .lines()
            .find(|l| l.contains("keep_keys(attributes, ["))
            .unwrap();
        assert!(rule.split('"').skip(1).step_by(2).any(|k| k == key), "{context} drops {key}");
    };
    kept(logs, "resource", "host.id");
    kept(metrics, "resource", "host.id");
    kept(logs, "log", "loom.kind");
    kept(logs, "log", "loom.record_id");
    // The earlier scrubbers only rewrite bodies with their own markers
    // (collector_filelog.rs). This log has none of those attributes.
    assert!(logs
        .split_once("- context: log\n")
        .unwrap()
        .1
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .all(|statement| statement.starts_with("keep_keys(attributes, [")));
}

#[tokio::test]
async fn empty_registry_live_agent_orphan_clear_and_late_delivery() {
    let live =
        json!({"scope": "loom-agent-live.scope", "agent_alive": true, "oldest_comm": "claude"});
    let orphan = json!({
        "scope": "loom-agent-x.scope", "age_sec": 18000, "oldest_pid": 23,
        "oldest_comm": "ngspice", "oldest_age_sec": 17995, "cpu_usec": 9123456,
        "transcript_age_sec": 17890
    });
    let mut input = orphan.clone();
    input["agent_alive"] = json!(false);
    let first = sample(0, Some(2), vec![live.clone(), input]);
    let initial = export(first.clone()).await;
    assert_eq!(initial.gauges["loom.host.active_sweeps"], 0);
    assert_eq!(initial.gauges[TOTAL], 2);
    assert_eq!(initial.gauges[COUNT], 1);
    assert_eq!(initial.gauges[AGE], 18000);
    assert_eq!(initial.log["attributes"].as_array().unwrap().len(), 2);
    assert_eq!(
        initial.body,
        json!({
            "captured_at": "2026-09-21T12:00:01Z", "total": 2, "listed": 2,
            "truncated": false, "orphans": [orphan]
        })
    );
    assert!(!initial.log.to_string().contains("loom-agent-live"));

    let clear = export(sample(5, Some(1), vec![live])).await;
    assert_eq!(clear.gauges[TOTAL], 1);
    assert_eq!(clear.gauges[COUNT], 0);
    assert!(!clear.gauges.contains_key(AGE));
    assert_eq!(clear.body["orphans"], json!([]));
    assert_eq!(clear.body["truncated"], false);
    let late = export(first).await;
    assert_eq!(late.log, initial.log, "retries keep the timestamp and record id");
    let latest = [initial, clear, late]
        .into_iter()
        .max_by_key(|s| {
            s.log["timeUnixNano"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .unwrap();
    assert_eq!(latest.body["orphans"], json!([]));
}

#[tokio::test]
async fn truncated_unknown_fields_measured_empty_and_unmeasured_are_distinct() {
    let mut scopes: Vec<_> = (0..50)
        .map(|i| {
            json!({
                "scope": format!("loom-agent-{i}.scope"), "agent_alive": i > 1
            })
        })
        .collect();
    scopes[1]["cpu_usec"] = json!(0);
    scopes[1]["oldest_comm"] = json!("/tmp/cmd -p");
    let partial = export(sample(10, Some(55), scopes)).await;
    assert_eq!(partial.gauges[TOTAL], 55);
    assert_eq!(partial.gauges[COUNT], 2);
    assert!(!partial.gauges.contains_key(AGE));
    assert_eq!(
        partial.body,
        json!({
            "captured_at": "2026-09-21T12:10:01Z", "total": 55, "listed": 50, "truncated": true,
            "orphans": [{"scope": "loom-agent-0.scope"}, {"scope": "loom-agent-1.scope", "cpu_usec": 0}]
        })
    );

    let empty = export(sample(15, Some(0), vec![])).await;
    assert_eq!(empty.gauges[TOTAL], 0);
    assert_eq!(empty.gauges[COUNT], 0);
    assert!(!empty.gauges.contains_key(AGE));
    assert_eq!(empty.body["truncated"], false);
    assert_eq!(empty.body["orphans"], json!([]));
    let unknown = export(sample(20, None, vec![])).await;
    assert!(unknown.gauges.contains_key("loom.host.uptime_seconds"));
    assert!([TOTAL, COUNT, AGE]
        .iter()
        .all(|k| !unknown.gauges.contains_key(*k)));
    assert!(unknown.log.is_null());
}

#[tokio::test]
async fn oversized_replay_bounds_the_list_before_selecting_orphans() {
    let scopes = (0..55)
        .map(|i| json!({"scope": format!("loom-agent-{i}.scope"), "agent_alive": i == 0}))
        .collect();
    let result = export(sample(25, Some(55), scopes)).await;
    assert_eq!(result.gauges[TOTAL], 55);
    assert_eq!(result.gauges[COUNT], 49);
    assert_eq!(result.body["listed"], 50);
    assert_eq!(result.body["truncated"], true);
    let orphans = result.body["orphans"].as_array().unwrap();
    assert_eq!(orphans.len(), 49);
    assert_eq!(orphans[48]["scope"], "loom-agent-49.scope");
}

#[tokio::test]
async fn log_retry_leaves_accepted_gauges_settled() {
    use crate::observability::{
        sender::{try_flush, FlushOutcome},
        ExportStatus,
    };
    let sink = MockSink::with_responses(vec![
        (200, "{}".into(), Duration::ZERO),
        (503, "{}".into(), Duration::ZERO),
    ]);
    let exporter = OtlpExporter::new(sink.base_url(), "fixture-key".into()).unwrap();
    let status = ExportStatus::started("host-otlp-test", &sink.base_url(), "otlp", 30);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.jsonl");
    let queue = DurableQueue::open(path.clone(), 10);
    offer_host_health(&queue, sample(5, Some(0), vec![]));
    assert_eq!(try_flush(&queue, &exporter, 10, &status).await, FlushOutcome::Failed);
    drop(queue);
    let reopened = DurableQueue::open(path, 10);
    assert_eq!(try_flush(&reopened, &exporter, 10, &status).await, FlushOutcome::Sent(1));
    let requests = sink.requests();
    assert_eq!(
        requests.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        ["/v1/metrics", "/v1/logs", "/v1/logs"]
    );
    assert_eq!(requests[1].body, requests[2].body);
}
