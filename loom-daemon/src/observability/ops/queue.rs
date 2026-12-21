//! Ready-queue depth gauges (Issue #8852, phase 2) for OTLP/SigNoz.
//!
//! Each work-finder tick's ranked ready queue (the rows on
//! `last_work_finder_tick.queue`) is reduced to one `loom.queue.issues` gauge
//! per known disposition. Each gauge is labelled `state` (`running`, `ready`
//! or `blocked`) and `reason` (the disposition's wire name). A second gauge,
//! `loom.queue.listing_failed_repos`, counts the repos whose ready listing
//! failed, which means the counts are incomplete rather than low. A third,
//! `loom.queue.listing_incomplete_repos` (#11139), counts the repos whose
//! listing came back partial: their rows are counted, but not all of them.
//! A fourth, `loom.queue.already_landed` (#11858), splits the
//! `already_landed` rows by the evidence the landed guard found (the row's
//! `detail`: `forge_closed`, `forge_closed_not_planned` or `journal_landed`;
//! `unknown` for a row with none of these), so the split is measurable without
//! the native `queue.snapshot`.
//! A fifth, `loom.queue.host_shard` (#12827), is this host's shard index on
//! the tick's dispatch plan, labelled `shard_count`. It is emitted only when
//! sharding is configured and the index is known: an unsharded host, a tick
//! without a plan, or an unknown index exports no point (absent stays absent,
//! never a `0` that would read as "shard 0").
//!
//! Every disposition is emitted every tick, **zeros included**, so an empty
//! queue reads as `0` and not as a missing series. A missing series then
//! means only one thing: this host stopped ticking or stopped exporting. The
//! labels are two small closed vocabularies. An issue number or a repo never
//! becomes a label; per-issue rows ride the `pick.decision` and
//! `eta.*` kinds instead (the native `queue.snapshot` record was removed in
//! #12813).

use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::types::{QueueDisposition, WorkFinderTickSummary};
use crate::work_finder::TickReport;

fn int(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The `already_landed` evidence tokens `loom.queue.already_landed` names
/// (the landed guard's row details, #11429), plus [`UNKNOWN_EVIDENCE`].
pub const LANDED_EVIDENCE: [&str; 3] =
    ["forge_closed", "forge_closed_not_planned", "journal_landed"];

/// The evidence label for an `already_landed` row whose detail names none.
pub const UNKNOWN_EVIDENCE: &str = "unknown";

/// The tick's queue gauges: one `loom.queue.issues{state,reason}` point per
/// entry of [`QueueDisposition::ALL`], a zero for `undrawn`, and the
/// listing, landed-evidence and shard gauges.
#[must_use]
pub fn queue_points(summary: &WorkFinderTickSummary) -> Vec<MetricPoint> {
    let rows = summary
        .queue
        .iter()
        .map(|row| (Some(row.disposition), row.detail.as_deref()));
    let mut points = batch_points(
        rows,
        summary.seen,
        summary.listing_failed.len(),
        summary.listing_incomplete.len(),
    );
    points.extend(host_shard_point(summary));
    points
}

fn batch_points<'a>(
    rows: impl Iterator<Item = (Option<QueueDisposition>, Option<&'a str>)> + Clone,
    seen: usize,
    failed: usize,
    incomplete: usize,
) -> Vec<MetricPoint> {
    let mut points: Vec<MetricPoint> = QueueDisposition::ALL
        .iter()
        .map(|d| {
            let count = rows
                .clone()
                .filter(|(disposition, _)| *disposition == Some(*d))
                .count();
            MetricPoint::int(MetricName::QueueIssues, int(count))
                .label("state", d.state())
                .label("reason", d.as_str())
        })
        .collect();
    // Both batches update the same series, so the completion zero replaces
    // the listed count even when SigNoz puts both samples in one time bucket.
    let undrawn = rows
        .clone()
        .filter(|(disposition, _)| disposition.is_none())
        .count();
    points.push(
        MetricPoint::int(MetricName::QueueIssues, int(undrawn))
            .label("state", "ready")
            .label("reason", "undrawn"),
    );
    points.push(MetricPoint::int(MetricName::QueueListingFailedRepos, int(failed)));
    // #11139: a partial listing is not a whole one either.
    points.push(MetricPoint::int(MetricName::QueueListingIncompleteRepos, int(incomplete)));
    points.push(MetricPoint::int(MetricName::QueueSeen, int(seen)));
    points.extend(already_landed_points(rows));
    points
}

/// `loom.queue.host_shard{shard_count}` (#12827): the host's shard index
/// from the tick's plan, only when sharding is configured and the index is
/// known. `shard_count` is a label only when the plan names it.
fn host_shard_point(summary: &WorkFinderTickSummary) -> Option<MetricPoint> {
    let shard = summary.plan.as_ref()?.shard;
    if !shard.configured {
        return None;
    }
    let point = MetricPoint::int(MetricName::QueueHostShard, i64::from(shard.host_shard?));
    Some(match shard.shard_count {
        Some(count) => point.label("shard_count", count.to_string()),
        None => point,
    })
}

/// One `loom.queue.already_landed{reason}` point per evidence, zeros
/// included (#11858).
fn already_landed_points<'a>(
    rows: impl Iterator<Item = (Option<QueueDisposition>, Option<&'a str>)> + Clone,
) -> impl Iterator<Item = MetricPoint> {
    let evidence = |detail: Option<&str>| {
        detail
            .and_then(|d| LANDED_EVIDENCE.iter().find(|e| **e == d))
            .copied()
            .unwrap_or(UNKNOWN_EVIDENCE)
    };
    LANDED_EVIDENCE
        .iter()
        .chain(std::iter::once(&UNKNOWN_EVIDENCE))
        .map(move |reason| {
            let count = rows
                .clone()
                .filter(|(disposition, detail)| {
                    *disposition == Some(QueueDisposition::AlreadyLanded)
                        && evidence(*detail) == *reason
                })
                .count();
            MetricPoint::int(MetricName::QueueAlreadyLanded, int(count)).label("reason", *reason)
        })
}

/// Export one tick's queue gauges through the process-wide metric seam, so a
/// test capture records them like every other ops signal. Returns immediately
/// when no ops sink is registered (observability off, or no OTLP exporter).
pub fn record_queue(summary: &WorkFinderTickSummary) {
    super::emit_metrics_at(queue_points(summary), summary.at);
}

/// The listed batch (#14560) uses the draw's raw dispositions. Rows awaiting
/// their first draw count as `undrawn`, and the shard gauge waits for a plan.
/// Returns whether the batch was exported at `at`.
pub fn record_listed_queue(report: &TickReport, at: chrono::DateTime<chrono::Utc>) -> bool {
    let rows = report
        .queue
        .iter()
        .map(|row| (row.disposition, row.detail.as_deref()));
    let points = batch_points(
        rows,
        report.seen,
        report.listing_failed.len(),
        report.listing_incomplete.len(),
    );
    super::emit_metrics_at(points, at)
}
