//! OTLP gauges for `host.status` (#12112): the raw and EWMA-filtered host
//! signals, plus the daemon's own resident set size (#16592). The signal
//! names, units and time constants come from the one [`SIGNALS`] table; a
//! signal missing from a record's map has no data point (absent, never zero).
//!
//! `daemon_rss_bytes` is not a table signal: it measures the daemon process
//! rather than the host and is exported as the instantaneous gauge
//! `loom.daemon.rss_bytes`, with no filtered twin. It rides the same host
//! `Resource` as every other host gauge, so the per-host series is selected by
//! `host.id` and survives a daemon restart (a new PID on the same host is the
//! same series). A tick whose read failed has no point.
//!
//! `cpu_package_energy_joules` (#17238) is the other one outside the table: a
//! cumulative counter, exported the way `host.health` exports its own
//! cumulative counters (`loom.host.swap_in_bytes_total`) — one gauge-typed
//! point per tick, `loom.host.cpu_package_energy_joules_total`, unit `J`, no
//! filtered twin and no point for a tick that could not read every package.
//!
//! The task counts of #17313 are outside the table for the same reason as the
//! RSS, and ride the same host `Resource` the same way:
//! [`HostStatusRecord::daemon_threads`] is `loom.daemon.threads` and
//! [`HostStatusRecord::user_slice_tasks`] is `loom.host.user_slice_tasks`, one
//! gauge-typed point per readable tick, no filtered twin.
//!
//! The daemon unit's own cgroup counters (#17325) are too, and ride it the
//! same way: [`HostStatusRecord::daemon_unit_pids_current`] is
//! `loom.daemon.unit_pids_current`,
//! [`HostStatusRecord::daemon_unit_pids_max`] is
//! `loom.daemon.unit_pids_max` and
//! [`HostStatusRecord::daemon_unit_pids_events_max`] is
//! `loom.daemon.unit_pids_events_max`; one gauge-typed point per readable
//! tick, no filtered twin. A `pids.max` of `max` (unlimited) is not a number
//! and has no point.

use std::collections::BTreeMap;

use opentelemetry_proto::tonic::metrics::v1::number_data_point;

use super::{kv_string, MetricSample};
use crate::telemetry::kinds::host_status::{HostStatusRecord, SignalScope, SignalSpec, SIGNALS};

fn gauge(
    spec: &SignalSpec,
    name: &'static str,
    state: Option<&'static str>,
    volume: Option<&str>,
    value: f64,
    time_unix_nano: u64,
) -> MetricSample {
    let mut attributes = Vec::new();
    if let Some(state) = state {
        attributes.push(kv_string("state", state));
    }
    if let Some(volume) = volume {
        attributes.push(kv_string("volume", volume));
    }
    MetricSample {
        name,
        description: spec.description,
        unit: spec.unit,
        attributes,
        value: number_data_point::Value::AsDouble(value),
        time_unix_nano,
    }
}

fn push_scope(
    out: &mut Vec<MetricSample>,
    scope: SignalScope,
    raw: &BTreeMap<String, f64>,
    filtered: &BTreeMap<String, f64>,
    volume: Option<&str>,
    time_unix_nano: u64,
) {
    for spec in SIGNALS.iter().filter(|s| s.scope == scope) {
        if let (Some(name), Some(v)) = (spec.raw_name, raw.get(spec.key)) {
            out.push(gauge(spec, name, spec.raw_state, volume, *v, time_unix_nano));
        }
        if let Some(v) = filtered.get(spec.key) {
            out.push(gauge(spec, spec.filtered_name, None, volume, *v, time_unix_nano));
        }
    }
}

/// The gauge samples for one `host.status` record.
pub(super) fn samples(r: &HostStatusRecord, time_unix_nano: u64) -> Vec<MetricSample> {
    let mut out = Vec::new();
    if let Some(bytes) = r.daemon_rss_bytes {
        out.push(MetricSample {
            name: "loom.daemon.rss_bytes",
            description: "Resident set size of the loom-daemon process on this host, sampled \
                          instantaneously (not filtered); no point for a tick whose read failed.",
            unit: "By",
            attributes: Vec::new(),
            value: number_data_point::Value::AsDouble(bytes as f64),
            time_unix_nano,
        });
    }
    if let Some(joules) = r.cpu_package_energy_joules.filter(|j| j.is_finite()) {
        out.push(MetricSample {
            name: "loom.host.cpu_package_energy_joules_total",
            description: "Cumulative energy drawn by this host's CPU packages (Linux powercap \
                          intel-rapl:<n> zones, each once), unwrapped across counter wraps; \
                          never decreases while the daemon runs, and a reset or a gap adds \
                          nothing for that interval. No point for a tick that could not read \
                          every package.",
            unit: "J",
            attributes: Vec::new(),
            value: number_data_point::Value::AsDouble(joules),
            time_unix_nano,
        });
    }
    // The daemon's thread count, its user slice's task count and its own
    // cgroup's pids counters: one instantaneous, unlabelled gauge each per
    // readable tick.
    for (name, description, unit, count) in [
        (
            "loom.daemon.threads",
            "Thread count of the loom-daemon process on this host (Threads from /proc/self/status), \
             sampled instantaneously (not filtered); no point for a tick whose read failed.",
            "{thread}",
            r.daemon_threads,
        ),
        (
            "loom.host.user_slice_tasks",
            "Tasks (processes and threads) charged to the invoking user's systemd slice (cgroup v2 \
             pids.current of user-<uid>.slice): the daemon and every agent subtree under it, \
             sampled instantaneously (not filtered); no point for a tick whose read failed.",
            "{task}",
            r.user_slice_tasks,
        ),
        (
            "loom.daemon.unit_pids_current",
            "Tasks (processes and threads) charged to the cgroup the loom-daemon process runs in \
             (cgroup v2 pids.current of the cgroup /proc/self/cgroup resolves to): the daemon unit, \
             agent subtrees included, sampled instantaneously (not filtered); no point for a tick \
             whose read failed.",
            "{task}",
            r.daemon_unit_pids_current,
        ),
        (
            "loom.daemon.unit_pids_max",
            "Task limit of the cgroup the loom-daemon process runs in (cgroup v2 pids.max, i.e. \
             TasksMax); no point when the limit is `max` (unlimited) or the read failed.",
            "{task}",
            r.daemon_unit_pids_max,
        ),
        (
            "loom.daemon.unit_pids_events_max",
            "Fork/clone refusals charged to the cgroup the loom-daemon process runs in (the `max` \
             counter of cgroup v2 pids.events), as read: it only grows while the cgroup lives; no \
             point for a tick whose read failed.",
            "{event}",
            r.daemon_unit_pids_events_max,
        ),
    ] {
        if let Some(count) = count {
            out.push(MetricSample {
                name,
                description,
                unit,
                attributes: Vec::new(),
                value: number_data_point::Value::AsDouble(count as f64),
                time_unix_nano,
            });
        }
    }
    push_scope(&mut out, SignalScope::Host, &r.raw, &r.filtered, None, time_unix_nano);
    for v in &r.volumes {
        push_scope(
            &mut out,
            SignalScope::Volume,
            &v.raw,
            &v.filtered,
            Some(&v.volume),
            time_unix_nano,
        );
    }
    out
}
