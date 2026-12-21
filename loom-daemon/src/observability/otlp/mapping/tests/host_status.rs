//! `host.status` gauges (#12112): names from the signal table, absent never
//! zero, per-volume series labelled `volume`. The daemon's own RSS (#16592)
//! and task counts (#17313) are the gauges outside the table.

use super::*;
use crate::telemetry::kinds::host_status::{HostStatusRecord, VolumeStatus};

fn record() -> HostStatusRecord {
    let mut r = HostStatusRecord {
        captured_at: ts(),
        interval_secs: 5,
        raw: BTreeMap::new(),
        filtered: BTreeMap::new(),
        volumes: Vec::new(),
        daemon_rss_bytes: None,
        cpu_package_energy_joules: None,
        daemon_threads: None,
        user_slice_tasks: None,
        daemon_unit_pids_current: None,
        daemon_unit_pids_max: None,
        daemon_unit_pids_events_max: None,
    };
    r.raw.insert("cpu_utilisation".into(), 0.25);
    r.filtered.insert("cpu_utilisation".into(), 0.2);
    r.raw.insert("mem_used_bytes".into(), 4096.0);
    r.filtered.insert("mem_available_bytes".into(), 9000.0);
    r.volumes.push(VolumeStatus {
        volume: "worktree_root".into(),
        raw: BTreeMap::from([("vol_free_bytes".to_string(), 1e9)]),
        filtered: BTreeMap::from([("vol_free_bytes".to_string(), 1.1e9)]),
    });
    r
}

fn metrics_of(r: HostStatusRecord) -> Vec<opentelemetry_proto::tonic::metrics::v1::Metric> {
    let batch = vec![envelope("host-s", TelemetryRecord::HostStatus(r))];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    request.resource_metrics[0].scope_metrics[0].metrics.clone()
}

#[test]
fn raw_and_filtered_values_become_named_gauges() {
    let metrics = metrics_of(record());
    let names: Vec<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
    for expected in [
        "system.cpu.utilization",
        "loom.host.cpu_utilisation_ewma_30s",
        "system.memory.usage",
        "loom.host.mem_available_bytes_ewma_30s",
        "system.filesystem.usage",
        "loom.host.disk_free_bytes_ewma_300s",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    // Unread signals have no series: absent, never zero.
    for absent in [
        "loom.host.net_rx_bytes_per_sec",
        "system.paging.usage",
        "loom.host.disk_io_busy",
    ] {
        assert!(!names.contains(&absent), "{absent} must be absent: {names:?}");
    }
}

#[test]
fn volume_series_carry_the_volume_label_and_raw_state() {
    let metrics = metrics_of(record());
    let fs = metrics
        .iter()
        .find(|m| m.name == "system.filesystem.usage")
        .unwrap();
    let Some(metric::Data::Gauge(g)) = &fs.data else {
        panic!("gauge expected")
    };
    let attrs: Vec<(&str, String)> = g.data_points[0]
        .attributes
        .iter()
        .map(|kv| {
            let v = match kv.value.as_ref().and_then(|v| v.value.clone()) {
                Some(any_value::Value::StringValue(s)) => s,
                other => panic!("string attr expected, got {other:?}"),
            };
            (kv.key.as_str(), v)
        })
        .collect();
    assert!(attrs.contains(&("state", "free".to_string())), "{attrs:?}");
    assert!(attrs.contains(&("volume", "worktree_root".to_string())), "{attrs:?}");
}

#[test]
fn an_empty_record_produces_no_gauges() {
    let mut r = record();
    r.raw.clear();
    r.filtered.clear();
    r.volumes.clear();
    let batch = vec![envelope("host-s", TelemetryRecord::HostStatus(r))];
    let empty = build_metrics_request(&batch).is_none_or(|req| {
        req.resource_metrics
            .iter()
            .all(|rm| rm.scope_metrics.iter().all(|sm| sm.metrics.is_empty()))
    });
    assert!(empty);
}

// ---- #16592: the daemon's own resident set size ----

fn with_rss(bytes: u64) -> HostStatusRecord {
    let mut r = record();
    r.daemon_rss_bytes = Some(bytes);
    r
}

/// The string value of `key` on one host's `Resource`.
fn resource_string(resource: Option<&Resource>, key: &str) -> Option<String> {
    resource?
        .attributes
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|v| v.value.as_ref())
        .and_then(|v| match v {
            any_value::Value::StringValue(s) => Some(s.clone()),
            _ => None,
        })
}

/// The `loom.daemon.rss_bytes` gauge of a single-host request: its unit and
/// its data point values in batch order.
fn rss_gauge(request: &ExportMetricsServiceRequest) -> (String, Vec<f64>) {
    let [host] = request.resource_metrics.as_slice() else {
        panic!("one host per request under test: {}", request.resource_metrics.len())
    };
    let metric = host.scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == "loom.daemon.rss_bytes")
        .expect("the RSS gauge is exported");
    let Some(metric::Data::Gauge(g)) = &metric.data else {
        panic!("an instantaneous value is a gauge, not a sum or a histogram");
    };
    for point in &g.data_points {
        assert!(
            point.attributes.is_empty(),
            "the series carries no label: the host identity rides the Resource, never a PID"
        );
        assert_eq!(point.time_unix_nano, nanos(ts()));
    }
    let values = g
        .data_points
        .iter()
        .map(|p| match &p.value {
            Some(number_data_point::Value::AsDouble(v)) => *v,
            other => panic!("a double byte count expected, got {other:?}"),
        })
        .collect();
    (metric.unit.clone(), values)
}

#[test]
fn daemon_rss_is_an_instantaneous_byte_gauge_under_the_host_identity() {
    let batch = vec![envelope(
        "host-rss",
        TelemetryRecord::HostStatus(with_rss(123_456_789)),
    )];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // One series per host, keyed by the configured host identity every other
    // host gauge rides: a restarted daemon (a new PID) continues the series.
    let resource = request.resource_metrics[0].resource.as_ref();
    for key in ["host.id", "host.name", "service.instance.id"] {
        assert_eq!(resource_string(resource, key).as_deref(), Some("host-rss"), "{key}");
    }
    let (unit, values) = rss_gauge(&request);
    assert_eq!(unit, "By");
    assert_eq!(values, vec![123_456_789.0]);
    // Instantaneous: no filtered twin of it, and the table signals are intact.
    let names: Vec<&str> = request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("loom.daemon.rss_bytes_")),
        "no `_ewma_` twin: {names:?}"
    );
    for expected in ["system.cpu.utilization", "system.filesystem.usage"] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
}

#[test]
fn a_failed_rss_read_leaves_a_gap_and_the_host_gauges_keep_flowing() {
    let batch = vec![
        envelope("host-rss", TelemetryRecord::HostStatus(with_rss(9_000_000))),
        envelope("host-rss", TelemetryRecord::HostStatus(record())),
        envelope("host-rss", TelemetryRecord::HostStatus(with_rss(4_000_000))),
    ];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // Exactly the two successful reads, in order: the middle tick has no
    // point (absent, never zero) and a later, lower value is exported as it is.
    let (unit, values) = rss_gauge(&request);
    assert_eq!(unit, "By");
    assert_eq!(values, vec![9_000_000.0, 4_000_000.0]);
    let cpu = request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == "system.cpu.utilization")
        .expect("the host signals are exported on every record");
    let Some(metric::Data::Gauge(g)) = &cpu.data else {
        panic!("gauge expected")
    };
    assert_eq!(g.data_points.len(), 3);
}

#[test]
fn a_record_without_an_rss_reading_exports_no_rss_gauge() {
    let metrics = metrics_of(record());
    let names: Vec<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
    assert!(!names.contains(&"loom.daemon.rss_bytes"), "{names:?}");
}

// ---- #17313: the daemon's threads and its user slice's tasks ----

fn with_tasks(record: HostStatusRecord, threads: u64, tasks: u64) -> HostStatusRecord {
    HostStatusRecord {
        daemon_threads: Some(threads),
        user_slice_tasks: Some(tasks),
        ..record
    }
}

/// The gauge called `name` of a single-host request: its unit and its data
/// point values in batch order.
fn count_gauge(request: &ExportMetricsServiceRequest, name: &str) -> (String, Vec<f64>) {
    let [host] = request.resource_metrics.as_slice() else {
        panic!("one host per request under test: {}", request.resource_metrics.len())
    };
    let metric = host.scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == name)
        .unwrap_or_else(|| panic!("the {name} gauge is exported"));
    let Some(metric::Data::Gauge(g)) = &metric.data else {
        panic!("an instantaneous count is a gauge, not a sum or a histogram");
    };
    for point in &g.data_points {
        assert!(
            point.attributes.is_empty(),
            "the series carries no label: the host identity rides the Resource"
        );
        assert_eq!(point.time_unix_nano, nanos(ts()));
    }
    let values = g
        .data_points
        .iter()
        .map(|p| match &p.value {
            Some(number_data_point::Value::AsDouble(v)) => *v,
            other => panic!("a double count expected, got {other:?}"),
        })
        .collect();
    (metric.unit.clone(), values)
}

#[test]
fn thread_and_slice_task_counts_are_instantaneous_gauges_under_the_host_identity() {
    let batch = vec![envelope(
        "host-tasks",
        TelemetryRecord::HostStatus(with_tasks(record(), 87, 561)),
    )];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // One series per host, keyed by the configured host identity every other
    // host gauge rides: a restarted daemon continues the series.
    let resource = request.resource_metrics[0].resource.as_ref();
    for key in ["host.id", "host.name", "service.instance.id"] {
        assert_eq!(resource_string(resource, key).as_deref(), Some("host-tasks"), "{key}");
    }
    assert_eq!(
        count_gauge(&request, "loom.daemon.threads"),
        ("{thread}".to_string(), vec![87.0])
    );
    assert_eq!(
        count_gauge(&request, "loom.host.user_slice_tasks"),
        ("{task}".to_string(), vec![561.0])
    );
    // Instantaneous: no filtered twin of either, and the table signals are
    // intact.
    let names = metric_names(&request);
    for prefix in ["loom.daemon.threads_", "loom.host.user_slice_tasks_"] {
        assert!(!names.iter().any(|n| n.starts_with(prefix)), "no `_ewma_` twin: {names:?}");
    }
    for expected in ["system.cpu.utilization", "system.filesystem.usage"] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
}

#[test]
fn an_unreadable_task_count_leaves_a_gap_and_never_a_zero_point() {
    let batch = vec![
        envelope("host-tasks", TelemetryRecord::HostStatus(with_tasks(record(), 87, 561))),
        envelope("host-tasks", TelemetryRecord::HostStatus(record())),
        envelope("host-tasks", TelemetryRecord::HostStatus(with_tasks(record(), 55, 0))),
    ];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // Exactly the two readable ticks, in order: the middle tick has no point
    // (absent, never zero), and a real zero is exported as one.
    assert_eq!(
        count_gauge(&request, "loom.daemon.threads"),
        ("{thread}".to_string(), vec![87.0, 55.0])
    );
    assert_eq!(
        count_gauge(&request, "loom.host.user_slice_tasks"),
        ("{task}".to_string(), vec![561.0, 0.0])
    );
    // ...while the table signals kept flowing on every tick.
    let cpu = request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == "system.cpu.utilization")
        .expect("the host signals are exported on every record");
    let Some(metric::Data::Gauge(g)) = &cpu.data else {
        panic!("gauge expected")
    };
    assert_eq!(g.data_points.len(), 3);
}

#[test]
fn a_record_without_a_task_count_exports_no_task_gauge() {
    let metrics = metrics_of(record());
    let names: Vec<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
    for absent in ["loom.daemon.threads", "loom.host.user_slice_tasks"] {
        assert!(!names.contains(&absent), "{absent} must be absent: {names:?}");
    }
}

// ---- #17325: the daemon unit's own cgroup pids counters ----

#[test]
fn unit_pids_are_gauges_and_an_absent_one_leaves_a_gap() {
    let pinned = HostStatusRecord {
        daemon_unit_pids_current: Some(70_282),
        daemon_unit_pids_max: Some(70_282),
        daemon_unit_pids_events_max: Some(8245),
        ..record()
    };
    // Unlimited unit: no `pids.max` point, but the other two still flow.
    let unlimited = HostStatusRecord {
        daemon_unit_pids_current: Some(444),
        daemon_unit_pids_events_max: Some(0),
        ..record()
    };
    let batch = vec![
        envelope("host-unit", TelemetryRecord::HostStatus(pinned)),
        envelope("host-unit", TelemetryRecord::HostStatus(unlimited)),
        envelope("host-unit", TelemetryRecord::HostStatus(record())),
    ];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    assert_eq!(
        count_gauge(&request, "loom.daemon.unit_pids_current"),
        ("{task}".to_string(), vec![70_282.0, 444.0])
    );
    assert_eq!(
        count_gauge(&request, "loom.daemon.unit_pids_max"),
        ("{task}".to_string(), vec![70_282.0])
    );
    assert_eq!(
        count_gauge(&request, "loom.daemon.unit_pids_events_max"),
        ("{event}".to_string(), vec![8245.0, 0.0])
    );
    // A record that read none of them exports none of them.
    let names: Vec<String> = metrics_of(record())
        .iter()
        .map(|m| m.name.clone())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("loom.daemon.unit_pids_")),
        "{names:?}"
    );
}

// ---- #17238: CPU package energy ----

fn with_energy(record: HostStatusRecord, joules: f64) -> HostStatusRecord {
    HostStatusRecord {
        cpu_package_energy_joules: Some(joules),
        ..record
    }
}

/// The `loom.host.cpu_package_energy_joules_total` gauge of a single-host
/// request: its unit and its data point values in batch order.
fn energy_gauge(request: &ExportMetricsServiceRequest) -> (String, Vec<f64>) {
    let [host] = request.resource_metrics.as_slice() else {
        panic!("one host per request under test: {}", request.resource_metrics.len())
    };
    let metric = host.scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == "loom.host.cpu_package_energy_joules_total")
        .expect("the package energy gauge is exported");
    let Some(metric::Data::Gauge(g)) = &metric.data else {
        panic!("a cumulative counter is a gauge here, like the other cumulative host counters")
    };
    for point in &g.data_points {
        assert!(
            point.attributes.is_empty(),
            "the series carries no label: one per host, not one per package"
        );
        assert_eq!(point.time_unix_nano, nanos(ts()));
    }
    let values = g
        .data_points
        .iter()
        .map(|p| match &p.value {
            Some(number_data_point::Value::AsDouble(v)) => *v,
            other => panic!("a double joule count expected, got {other:?}"),
        })
        .collect();
    (metric.unit.clone(), values)
}

fn metric_names(request: &ExportMetricsServiceRequest) -> Vec<&str> {
    request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .map(|m| m.name.as_str())
        .collect()
}

#[test]
fn cpu_package_energy_is_a_cumulative_joule_gauge_under_the_host_identity() {
    let batch = vec![envelope(
        "host-energy",
        TelemetryRecord::HostStatus(with_energy(record(), 40_000.5)),
    )];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // One series per host, keyed by the host identity every other host gauge
    // rides: the packages are summed, not labelled.
    let resource = request.resource_metrics[0].resource.as_ref();
    for key in ["host.id", "host.name", "service.instance.id"] {
        assert_eq!(resource_string(resource, key).as_deref(), Some("host-energy"), "{key}");
    }
    let (unit, values) = energy_gauge(&request);
    assert_eq!(unit, "J");
    assert_eq!(values, vec![40_000.5]);
    // Cumulative, so instantaneous: no filtered twin, one series, and the
    // table signals are intact.
    let names = metric_names(&request);
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("loom.host.cpu_package_energy_joules_total_")),
        "no `_ewma_` twin: {names:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(|n| **n == "loom.host.cpu_package_energy_joules_total")
            .count(),
        1
    );
    for expected in ["system.cpu.utilization", "system.filesystem.usage"] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
}

#[test]
fn an_unreadable_energy_tick_leaves_a_gap_and_never_a_zero_point() {
    let batch = vec![
        envelope("host-energy", TelemetryRecord::HostStatus(with_energy(record(), 40_000.0))),
        envelope("host-energy", TelemetryRecord::HostStatus(record())),
        envelope("host-energy", TelemetryRecord::HostStatus(with_energy(record(), 40_075.0))),
    ];
    let request = build_metrics_request(&batch).expect("host.status is a gauge kind");
    // Exactly the two readable ticks, in order: the middle tick has no point
    // (absent, never zero), so a rate across the gap sees no 40 kJ drop or spike.
    let (unit, values) = energy_gauge(&request);
    assert_eq!(unit, "J");
    assert_eq!(values, vec![40_000.0, 40_075.0]);
    let cpu = request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .find(|m| m.name == "system.cpu.utilization")
        .expect("the host signals are exported on every record");
    let Some(metric::Data::Gauge(g)) = &cpu.data else {
        panic!("gauge expected")
    };
    assert_eq!(g.data_points.len(), 3);

    // A value that is not a number is not a reading either.
    let nan = vec![envelope(
        "host-energy",
        TelemetryRecord::HostStatus(with_energy(record(), f64::NAN)),
    )];
    let request = build_metrics_request(&nan).expect("host.status is a gauge kind");
    assert!(!metric_names(&request).contains(&"loom.host.cpu_package_energy_joules_total"));
}
