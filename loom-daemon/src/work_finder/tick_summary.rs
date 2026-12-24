//! Last-tick publication (Issue #4761) and per-tick OTLP export (Issue
//! #8860), split out of `work_finder.rs` so both tick loops share one
//! publication seam.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use super::{dispatch_plan, ready_queue, TickReport};
use crate::types::WorkFinderTickSummary;

/// Process-global slot holding the most recent completed tick's summary.
///
/// Mirrors the "loop publishes, status reads" discipline
/// [`crate::auto_update::global_status_snapshot`] and
/// `crate::host_breaker::global_snapshot` (removed, #12406) already use: the work-finder loop
/// writes here at the end of every tick, and `build_daemon_status` reads it
/// back so a cross-process consumer (`loom-daemon health`) can see the last
/// tick's dispatch/skip breakdown without scraping the daemon log.
///
/// `None` (the initial value) honestly means "no tick has completed in this
/// process yet" — never "nothing was dispatched".
static LAST_TICK: OnceLock<Mutex<Option<WorkFinderTickSummary>>> = OnceLock::new();

fn last_tick_slot() -> &'static Mutex<Option<WorkFinderTickSummary>> {
    LAST_TICK.get_or_init(|| Mutex::new(None))
}

/// Publish `report` (as run under `max_concurrent`, completed at `at`) as the
/// most recent work-finder tick (Issue #4761). Called by both the
/// single-workspace and multi-workspace loops so the two can never diverge on
/// what "the last tick" means.
pub fn publish_tick_summary_at(
    report: &TickReport,
    max_concurrent: usize,
    at: chrono::DateTime<chrono::Utc>,
) {
    publish_tick_summary_with_roots_at(report, max_concurrent, at, &[]);
}

/// [`publish_tick_summary_at`] that also names each queue row's repo from
/// `roots` (workspace index -> repo root, Issue #8852).
pub fn publish_tick_summary_with_roots_at(
    report: &TickReport,
    max_concurrent: usize,
    at: chrono::DateTime<chrono::Utc>,
    roots: &[PathBuf],
) {
    store_tick_summary(tick_summary(report, max_concurrent, at, roots, None));
}

/// Make `summary` the most recent tick's.
fn store_tick_summary(summary: WorkFinderTickSummary) {
    *last_tick_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(summary);
}

/// The wire summary of `report` (pure; [`publish_tick_summary_with_roots_at`]
/// stores it). With `plan` inputs (the multi-workspace loop), the rows are
/// annotated with the dispatch plan and the summary carries its `plan` block
/// (Issue #9288).
#[must_use]
pub fn tick_summary(
    report: &TickReport,
    max_concurrent: usize,
    at: chrono::DateTime<chrono::Utc>,
    roots: &[PathBuf],
    plan: Option<&dispatch_plan::PlanInputs>,
) -> WorkFinderTickSummary {
    let mut queue = ready_queue::finish(&report.queue, roots);
    let plan = plan.map(|inputs| dispatch_plan::annotate(report, &mut queue, inputs));
    WorkFinderTickSummary {
        queue,
        plan,
        listing_failed: ready_queue::repo_names(&report.listing_failed, roots),
        listing_incomplete: ready_queue::repo_names(&report.listing_incomplete, roots),
        at,
        max_concurrent,
        seen: report.seen,
        dispatched: report.dispatched,
        skipped_labeled: report.skipped_labeled,
        skipped_in_flight: report.skipped_in_flight,
        skipped_quarantined: report.skipped_quarantined,
        skipped_workspace_commands_missing: report.skipped_workspace_commands_missing,
        skipped_pr_open: report.skipped_pr_open,
        skipped_backoff: report.skipped_backoff,
        skipped_pr_open_backoff: report.skipped_pr_open_backoff,
        skipped_noop_cooldown: report.skipped_noop_cooldown,
        skipped_declined: report.skipped_declined,
        // #7972: `skipped_prless_retry` is deliberately NOT carried on the
        // cross-process `WorkFinderTickSummary` yet — a wire field is not worth
        // displacing unrelated code for. The counter IS on `TickReport` and
        // appears as `prless-retry-skip` on the per-tick summary log line.
        skipped_recheck_interval: report.skipped_recheck_interval,
        skipped_host_constraint: report.skipped_host_constraint,
        deferred_capacity: report.deferred_capacity,
        deferred_build_backoff: report.deferred_build_backoff,
        errors: report.errors,
        halted: report.halted,
        held_roots: report.held_roots,
        halt_partial: report.halt_partial,
        build_backoff_held: report.build_backoff_held,
        collisions: report.collisions,
        cap: None,
        burst: None,
    }
}

/// The latest cap the work-finder loop observed (Issue #10214), recorded by
/// the loop and stamped onto the published summary by [`publish_tick`], so
/// the frozen tick loop needs no new parameter.
static LAST_CAP: OnceLock<Mutex<Option<crate::types::CapView>>> = OnceLock::new();

/// Record this tick's cap (Issue #10214).
pub fn record_cap(cap: crate::types::CapView) {
    *LAST_CAP
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cap);
}

/// The latest recorded cap terms, or `None` before the first tick.
#[must_use]
pub fn last_cap() -> Option<crate::types::CapView> {
    *LAST_CAP
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Export a tick skipped whole by the GitHub rate-limit breaker (#12083) as an
/// empty `pick.decision` naming why, so the skip is a record, not silence,
/// and (#17721) as its `loom.dispatch.held` points with `rate_limited` set,
/// so it is told from a tick that evaluated a listing and found `eligible = 0`.
pub fn publish_rate_limit_skip(at: chrono::DateTime<chrono::Utc>) {
    crate::observability::pick_decision::emit_skipped_work_finder(
        crate::observability::pick_decision::RATE_LIMIT_HELD,
        at,
    );
    crate::observability::ops::dispatch::record_rate_limit_skip(at);
}

/// [`publish_tick_summary_at`] stamped with the current wall clock.
pub fn publish_tick_summary(report: &TickReport, max_concurrent: usize) {
    publish_tick_summary_at(report, max_concurrent, chrono::Utc::now());
}

/// Read back the most recently published tick summary, or `None` when no tick
/// has completed in this process (Issue #4761).
#[must_use]
pub fn last_tick_summary() -> Option<WorkFinderTickSummary> {
    last_tick_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Test-only reset of the process-global last-tick slot.
#[cfg(test)]
pub(super) fn reset_last_tick_summary() {
    *last_tick_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// End-of-tick seam for both work-finder loops: publish the summary for
/// `loom-daemon health` (#4761), then export the tick as OTLP telemetry
/// (#8860 — a no-op unless an OTLP exporter is running), including the
/// ready-queue depth gauges (#8852 phase 2) and dwell signals (#8856).
/// `started_at` is when the tick's candidate evaluation began; `roots` names
/// each ready-queue row's repo (#8852 — empty for the single-workspace loop);
/// `plan` is the multi-workspace loop's dispatch-plan context (#9288 — `None`
/// for the single-workspace loop, which records no rows); `burst` is the
/// fleet burst the daemon applied as the tick completed (#17560), stamped
/// into the summary as this tick's own snapshot.
/// Returns the completion stamp and its monotonic counterpart for the local log.
pub fn publish_tick(
    report: &TickReport,
    max_concurrent: usize,
    started_at: chrono::DateTime<chrono::Utc>,
    roots: &[PathBuf],
    plan: Option<&dispatch_plan::PlanInputs>,
    burst: crate::types::BurstView,
) -> (chrono::DateTime<chrono::Utc>, std::time::Instant) {
    // Captured once and threaded through both the summary and the tick span
    // (Issue #9222): `ops::disposition` matches a later sample's
    // `WorkFinderTickSummary::at` against `dispatch::last_tick_context()` to
    // decide whether to parent its spans to this tick, which only works if
    // the two "this tick completed at" instants are bit-identical rather than
    // two separate `Utc::now()` reads a few lines apart.
    let completed_at = chrono::Utc::now();
    let completed = std::time::Instant::now();
    let mut summary = tick_summary(report, max_concurrent, completed_at, roots, plan);
    summary.cap = last_cap().filter(|c| c.configured == max_concurrent);
    summary.burst = Some(burst);
    crate::observability::ops::queue::record_queue(&summary);
    // #11840: the tick's canonical `loom.dispatch.result`, classified once
    // here from the report itself (not re-derived from the reduced summary).
    let dispatch_result = crate::observability::ops::dispatch::tick_result(report);
    // #10212: the ranked candidates and what the tick did with each.
    crate::observability::pick_decision::emit_work_finder(
        &summary,
        started_at,
        completed_at,
        (report.workspace_draw.as_ref(), &report.vi_demotions, report.item_draw.as_ref()),
        roots,
        dispatch_result,
    );
    store_tick_summary(summary);
    crate::observability::ops::dispatch::record_tick(
        report,
        max_concurrent,
        started_at,
        completed_at,
        roots,
    );
    // #8856: queue dwell and starvation, from the same per-issue rows.
    crate::observability::ops::dwell::record_tick(report, roots, started_at);
    // #8929: idle slots, and idle slot-seconds while ready work waited.
    crate::observability::ops::turnaround::record_tick(report, max_concurrent);
    // #11847: busy slots by role (sweep occupancy and role-runner agents).
    crate::observability::ops::busy_slots::record_tick(report, roots);
    (completed_at, completed)
}

/// Fleet reads raw gauges in one-minute UTC buckets. Its `anyLast` aggregate
/// can take either of two inserts in one bucket, regardless of source time.
/// Keep the listing until its minute closes. A quick draw cancels it, while a
/// slow draw can export the observation before dispatch returns.
pub struct PendingListedQueue {
    cancel: std::sync::mpsc::Sender<()>,
    publication: std::thread::JoinHandle<Option<chrono::DateTime<chrono::Utc>>>,
}

impl PendingListedQueue {
    /// Capture the queue at `at`. A minute that already contains this
    /// process's previous completion belongs to that completion as well.
    pub fn start(report: &TickReport, at: chrono::DateTime<chrono::Utc>) -> Option<Self> {
        use chrono::{DateTime, Utc};
        use std::sync::mpsc;

        let sink = crate::observability::ops::global_ops_sink()?;
        let minute = at.timestamp().div_euclid(60);
        if last_tick_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|last| last.at.timestamp().div_euclid(60) >= minute)
        {
            return None;
        }
        let next_minute = DateTime::from_timestamp((minute + 1) * 60, 0)?;
        let points = crate::observability::ops::queue::listed_points(report);
        let (cancel, draw) = mpsc::channel();
        // The synchronous draw can block the runtime thread on a claim.
        // This timer can still deliver, and dropping the sender wakes it on
        // normal completion or unwind. Failure to spawn only costs telemetry.
        let publication = std::thread::Builder::new()
            .name("loom-listed-queue".into())
            .spawn(move || loop {
                let remaining = (next_minute - Utc::now()).to_std().unwrap_or_default();
                if draw.recv_timeout(remaining) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return None;
                }
                if Utc::now() >= next_minute {
                    sink.emit_metrics_over(points, None, at);
                    return Some(at);
                }
            })
            .inspect_err(|e| {
                log::warn!("work_finder: could not start queue publication timer: {e}")
            })
            .ok()?;
        Some(Self {
            cancel,
            publication,
        })
    }

    /// Cancel an open minute, or join an export already in progress, before
    /// taking the completion timestamp. The log gets only an exported stamp.
    pub fn finish(self) -> Option<chrono::DateTime<chrono::Utc>> {
        drop(self.cancel);
        self.publication.join().unwrap_or_else(|_| {
            log::warn!("work_finder: listed queue publisher panicked");
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial(work_finder_last_tick)]
    fn publication_returns_its_completion_and_a_skip_preserves_it() {
        reset_last_tick_summary();
        let started_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        let (completed_at, _) = publish_tick(
            &TickReport::default(),
            1,
            started_at,
            &[],
            None,
            crate::types::BurstView::default(),
        );
        assert_eq!(last_tick_summary().unwrap().at, completed_at);

        // #17721: the skip is exported as its hold alone — `rate_limited` set,
        // every other held reason `0`, and nothing a listing would feed.
        let (_, captured) = crate::observability::ops::capture::capture(|| {
            publish_rate_limit_skip(completed_at + chrono::Duration::seconds(60));
        });
        assert_eq!(captured.metrics, crate::observability::ops::dispatch::held_points(true, &[]));
        assert!(!captured.metrics.iter().any(|p| matches!(
            p.name,
            crate::telemetry::ops::MetricName::DispatchMaxConcurrent
                | crate::telemetry::ops::MetricName::DispatchEligible
                | crate::telemetry::ops::MetricName::DispatchDecisions
        )));
        assert_eq!(last_tick_summary().unwrap().at, completed_at);
        reset_last_tick_summary();
    }

    /// #17560: the published summary carries the burst this tick ran under
    /// as its own snapshot, on the wire, and never re-reads it: the next
    /// tick's summary reports the next state, and a pre-#17560 payload (no
    /// `burst` key) still parses.
    #[test]
    #[serial(work_finder_last_tick)]
    fn the_published_tick_carries_its_own_burst_snapshot() {
        use crate::types::BurstView;
        use chrono::TimeZone as _;

        reset_last_tick_summary();
        let started_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        let until = chrono::Utc
            .with_ymd_and_hms(2026, 12, 21, 10, 0, 0)
            .unwrap();
        let active = BurstView {
            active: true,
            interval: Some("20261221T090000Z-1".to_string()),
            until: Some(until),
        };
        publish_tick(&TickReport::default(), 1, started_at, &[], None, active.clone());
        let summary = last_tick_summary().unwrap();
        assert_eq!(summary.burst, Some(active.clone()));
        let wire = serde_json::to_value(&summary).unwrap();
        assert_eq!(
            wire["burst"],
            serde_json::json!({"active": true, "interval": "20261221T090000Z-1", "until": "2026-12-21T10:00:00Z"})
        );
        // A snapshot: reading it back after the burst ended changes nothing.
        assert_eq!(last_tick_summary().unwrap().burst, Some(active));

        publish_tick(&TickReport::default(), 1, started_at, &[], None, BurstView::default());
        let summary = last_tick_summary().unwrap();
        assert_eq!(summary.burst, Some(BurstView::default()), "the next tick reports baseline");
        assert_eq!(
            serde_json::to_value(&summary).unwrap()["burst"],
            serde_json::json!({"active": false}),
            "no deadline at baseline"
        );

        let mut older = serde_json::to_value(&summary).unwrap();
        older.as_object_mut().unwrap().remove("burst");
        let parsed: WorkFinderTickSummary = serde_json::from_value(older).unwrap();
        assert_eq!(parsed.burst, None, "a pre-#17560 payload reads as unknown, not baseline");
        reset_last_tick_summary();
    }

    /// #14560: the listed batch is every disposition (zeros included, so an
    /// empty pool still reads `0`), the rows no draw has reached counted
    /// ready, the holds the draw already knows kept, and the listing
    /// quality beside them on the same clock. It leaves `health`'s
    /// completed-tick slot alone.
    #[test]
    #[serial(work_finder_last_tick)]
    fn the_listed_batch_counts_the_undrawn_pool_as_ready_and_leaves_the_summary_slot() {
        use crate::observability::ops::{capture::without_global_sink, queue::listed_points};
        use crate::telemetry::ops::MetricValue;
        use crate::types::QueueDisposition;
        use crate::work_finder::ready_queue::TickQueueRow;

        reset_last_tick_summary();
        let mut report = TickReport {
            seen: 5,
            listing_incomplete: vec![1],
            ..TickReport::default()
        };
        let row = |number: u32, disposition: Option<QueueDisposition>| TickQueueRow {
            key: crate::work_finder::PriorityCandidate {
                number,
                workspace_idx: 0,
                ..Default::default()
            },
            disposition,
            detail: None,
            updated_at: None,
            held_until: None,
            story_points: None,
            step: None,
        };
        report.queue = vec![
            row(1, None),
            row(2, None),
            row(3, Some(QueueDisposition::DeferredCapacity)),
            row(4, Some(QueueDisposition::WorkspaceHalted)),
            row(5, Some(QueueDisposition::HostConstraint)),
        ];
        assert!(without_global_sink(|| PendingListedQueue::start(&report, chrono::Utc::now()))
            .is_none());
        let points = listed_points(&report);
        assert!(last_tick_summary().is_none(), "no completed tick was published");

        let issues: Vec<_> = points
            .iter()
            .filter(|p| p.name == crate::telemetry::ops::MetricName::QueueIssues)
            .collect();
        assert_eq!(issues.len(), QueueDisposition::ALL.len() + 1, "plus the undrawn point");
        let count = |reason: &str| -> i64 {
            issues
                .iter()
                .filter(|p| p.labels.get("reason") == Some(&reason.to_string()))
                .map(|p| match p.value {
                    MetricValue::Int(v) => v,
                    MetricValue::Double(_) => panic!("a count"),
                })
                .sum()
        };
        assert_eq!(count("deferred_capacity"), 1, "only the writer hold; undrawn is not capacity");
        assert_eq!(count("undrawn"), 2);
        assert_eq!(count("workspace_halted"), 1);
        assert_eq!(count("host_constraint"), 1);
        assert_eq!(count("dispatched"), 0);
        let named = |name: crate::telemetry::ops::MetricName| -> i64 {
            points
                .iter()
                .filter(|p| p.name == name)
                .map(|p| match p.value {
                    MetricValue::Int(v) => v,
                    MetricValue::Double(_) => panic!("a count"),
                })
                .sum()
        };
        assert_eq!(named(crate::telemetry::ops::MetricName::QueueListingIncompleteRepos), 1);
        assert_eq!(named(crate::telemetry::ops::MetricName::QueueListingFailedRepos), 0);
        assert_eq!(named(crate::telemetry::ops::MetricName::QueueSeen), 5);
        assert_eq!(named(crate::telemetry::ops::MetricName::DispatchCandidates), 5);
        // #17721: the two undrawn rows and the capacity wait are runnable;
        // the halted and the host-constrained rows are not.
        assert_eq!(named(crate::telemetry::ops::MetricName::DispatchEligible), 3);
        assert!(!points
            .iter()
            .any(|p| p.name == crate::telemetry::ops::MetricName::DispatchMaxConcurrent));
        assert!(
            !points
                .iter()
                .any(|p| p.name == crate::telemetry::ops::MetricName::QueueHostShard),
            "no plan at the listed seam, so no shard point"
        );
    }
}
