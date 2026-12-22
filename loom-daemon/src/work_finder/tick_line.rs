//! The multi-workspace loop's `work_finder: tick` INFO line, split out of the
//! size-frozen `work_finder.rs`.

use super::tick_watchdog::Stall;
use super::TickReport;
use crate::eager_reclaim::EagerReclaimReport;
use crate::step_dispatch::gather_budget::millis;
use chrono::{DateTime, SecondsFormat, Utc};
use std::future::Future;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Local log breadcrumbs that remain available when an export batch is lost.
pub(super) struct TickTiming<'a> {
    pub(super) number: u64,
    pub(super) host_id: &'a str,
    pub(super) process_id: Uuid,
    pub(super) began: Instant,
}

/// The awaited pre-span steps that can hold the span's start back, so a long
/// `pre_span_ms` can be attributed to one of them (#14560). Everything else in
/// `pre_span_ms` is synchronous local work.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PreSpanPhases {
    /// Wall time awaiting [`crate::eager_reclaim::tick`] (free-space probe, plus
    /// a whole reclaim pass when one was due).
    pub(super) reclaim: Duration,
    /// Whether the report confirms that a reclaim pass ran.
    pub(super) reclaim_ran: bool,
    /// Wall time of the CPU-idle fallback sample; zero when a published idle
    /// record made it unnecessary.
    pub(super) cpu_fallback: Duration,
}

pub(super) async fn sample_pre_span(
    reclaim_pass: impl Future<Output = Option<EagerReclaimReport>>,
    filtered_idle: impl FnOnce() -> Option<f64>,
    raw_idle: impl Future<Output = Option<f64>>,
) -> (Option<f64>, PreSpanPhases) {
    let reclaim_started = Instant::now();
    let reclaim_ran = reclaim_pass
        .await
        .is_some_and(|report| report.skipped.is_none());
    let reclaim = reclaim_started.elapsed();
    let (idle, cpu_fallback) = match filtered_idle() {
        Some(idle) => (Some(idle), Duration::ZERO),
        None => {
            let started = Instant::now();
            let idle = raw_idle.await;
            (idle, started.elapsed())
        }
    };
    (
        idle,
        PreSpanPhases {
            reclaim,
            reclaim_ran,
            cpu_fallback,
        },
    )
}

/// The instants the completion line names (#14562, #14560).
#[derive(Debug, Clone, Copy)]
pub(super) struct Completion {
    /// The wall clock when the tick's span started.
    pub(super) started_at: DateTime<Utc>,
    /// The wall clock the completion publication stamped (#9222).
    pub(super) completed_at: DateTime<Utc>,
    pub(super) span_started: Instant,
    pub(super) span_completed: Instant,
    /// When the completion publication returned.
    pub(super) published: Instant,
    /// The awaited pre-span steps (#14591).
    pub(super) phases: PreSpanPhases,
    /// Source time of the pre-draw queue observation (#14560), when exported.
    pub(super) listed: Option<DateTime<Utc>>,
}

impl TickTiming<'_> {
    pub(super) fn start_line(
        &self,
        deadline: Duration,
        wait_started: Instant,
        previous_published: Option<Instant>,
    ) -> String {
        let previous_post_publish_ms = previous_published.map_or_else(
            || "none".to_owned(),
            |at| millis(wait_started.saturating_duration_since(at)).to_string(),
        );
        format!(
            "work_finder: tick {} start (deadline {}s, #12074) host_id={:?} process_instance_id={} \
             timer_wait_ms={} previous_post_publish_ms={previous_post_publish_ms}",
            self.number,
            deadline.as_secs(),
            self.host_id,
            self.process_id,
            millis(self.began.saturating_duration_since(wait_started)),
        )
    }

    pub(super) fn completion_line(&self, c: &Completion) -> String {
        let Completion {
            started_at,
            completed_at,
            span_started,
            span_completed,
            published,
            phases,
            listed,
        } = *c;
        format!(
            "work_finder: tick {} complete host_id={:?} process_instance_id={} span_started_at={} \
             completed_at={} pre_span_ms={} reclaim_ms={} reclaim_ran={} cpu_fallback_ms={} \
             span_ms={} publish_ms={} listed_at={}",
            self.number,
            self.host_id,
            self.process_id,
            started_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            completed_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            millis(span_started.saturating_duration_since(self.began)),
            millis(phases.reclaim),
            phases.reclaim_ran,
            millis(phases.cpu_fallback),
            millis(span_completed.saturating_duration_since(span_started)),
            millis(published.saturating_duration_since(span_completed)),
            listed.map_or_else(
                || "none".to_owned(),
                |at| at.to_rfc3339_opts(SecondsFormat::Nanos, true)
            ),
        )
    }

    pub(super) fn rate_limit_skip_line(&self, skipped_at: DateTime<Utc>, ended: Instant) -> String {
        let reason = crate::observability::pick_decision::RATE_LIMIT_HELD;
        format!(
            "work_finder: tick {} skipped host_id={:?} process_instance_id={} outcome={reason} \
             skipped_at={} skip_ms={}",
            self.number,
            self.host_id,
            self.process_id,
            skipped_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            millis(ended.saturating_duration_since(self.began)),
        )
    }
}

/// The token that distinguishes the watchdog's stall line from every other
/// `work_finder:` line. Those all mean the loop is alive; this one means it is
/// not, so `health`'s log-corroboration probe must skip it (#16434).
pub const STALL_LINE_MARKER: &str = " stalled host_id=";

/// The watchdog's ERROR line for a tick that started and never completed
/// (#16434). It names the tick and its age so an operator can pair it with the
/// tick's `start` line.
pub(super) fn stall_line(host_id: &str, process_id: Uuid, stall: &Stall) -> String {
    format!(
        "work_finder: tick {} stalled host_id={:?} process_instance_id={} age_s={} deadline_s={} \
         ({}x the tick deadline + {}s pre-dispatch allowance, #16434) — started but not complete: blocked on a call the #12074 \
         deadline cannot interrupt (#16431); no later tick runs until it returns. Report only: the \
         daemon is not exited, as a restart's safety for in-flight sweeps is unverified",
        stall.tick,
        host_id,
        process_id,
        stall.age.as_secs(),
        stall.budget.as_secs(),
        stall.factor,
        stall.allowance.as_secs(),
    )
}

/// The tick-level figures the line reports beside `report`'s counters.
#[derive(Debug, Clone)]
pub struct TickLine {
    /// The cap: the operator's `maxConcurrent` (#12406).
    pub max_concurrent: usize,
    pub pool_size: usize,
    pub token_limit: usize,
    pub min_workspace_healthy: usize,
    pub workspaces: usize,
    /// The fleet burst the daemon applied as this tick completed (#17560):
    /// the same snapshot the published summary carries.
    pub burst: crate::types::BurstView,
}

/// Whether the tick did anything worth an INFO line.
#[must_use]
pub fn worth_logging(report: &TickReport) -> bool {
    report.dispatched > 0
        || report.errors > 0
        || report.skipped_quarantined > 0
        || report.skipped_workspace_commands_missing > 0
        || report.skipped_backoff > 0
        || report.skipped_pr_open_backoff > 0
        || report.skipped_noop_cooldown > 0
        || report.skipped_declined > 0
        || report.skipped_prless_retry > 0
        || report.skipped_recheck_interval > 0
        || report.skipped_host_constraint > 0
        || report.skipped_pr_open > 0
}

/// The line itself.
#[must_use]
pub fn render(report: &TickReport, t: &TickLine) -> String {
    format!(
        "work_finder: tick — cap {} (pool={}, healthy={} [fallback_root probe only], \
         min_workspace_healthy={} [minimum across every registered workspace's own resolved \
         pool, #7527]); {} workspace(s), \
         {} seen, {} dispatched, {} labeled-skip, {} in-flight-skip, \
         {} quarantine-skip, {} workspace-commands-missing-skip, \
         {} backoff-skip, {} pr-open-backoff, {} noop-cooldown-skip, \
         {} declined-skip, {} prless-retry-skip, \
         {} recheck-interval-skip, \
         {} host-constraint-skip, \
         {} pr-open-skip, \
         {} deferred (capacity), {} deferred (build back-off, #9410), \
         {} error(s), {} cross-host-collision(s); burst {} (#17560)",
        t.max_concurrent,
        t.pool_size,
        t.token_limit,
        t.min_workspace_healthy,
        t.workspaces,
        report.seen,
        report.dispatched,
        report.skipped_labeled,
        report.skipped_in_flight,
        report.skipped_quarantined,
        report.skipped_workspace_commands_missing,
        report.skipped_backoff,
        report.skipped_pr_open_backoff,
        report.skipped_noop_cooldown,
        report.skipped_declined,
        report.skipped_prless_retry,
        report.skipped_recheck_interval,
        report.skipped_host_constraint,
        report.skipped_pr_open,
        report.deferred_capacity,
        report.deferred_build_backoff,
        report.errors,
        report.collisions,
        t.burst.describe(),
    )
}

/// Log the line at INFO when the tick did anything.
pub fn log(report: &TickReport, t: &TickLine) {
    if worth_logging(report) {
        log::info!("{}", render(report, t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stall_line_carries_the_marker_health_skips() {
        let stall = super::super::tick_watchdog::Stall {
            tick: 17,
            age: std::time::Duration::from_secs(1200),
            budget: std::time::Duration::from_secs(90),
            factor: 3,
            allowance: std::time::Duration::from_secs(900),
        };
        let line = stall_line("host-a", Uuid::nil(), &stall);
        assert!(line.contains(STALL_LINE_MARKER), "{line}");
    }

    #[test]
    fn the_tick_line_names_the_cap() {
        let report = TickReport {
            dispatched: 1,
            ..TickReport::default()
        };
        let t = TickLine {
            max_concurrent: 12,
            pool_size: 4,
            token_limit: 4,
            min_workspace_healthy: 4,
            workspaces: 1,
            burst: Default::default(),
        };
        assert!(worth_logging(&report));
        let line = render(&report, &t);
        assert!(line.starts_with("work_finder: tick — cap 12 "), "{line}");
        assert!(line.contains("1 dispatched"), "{line}");
        assert!(line.ends_with("; burst baseline (#17560)"), "a baseline tick says so: {line}");
        assert!(!worth_logging(&TickReport::default()));
    }

    /// #17560: the line reports the burst this tick ran under, with the
    /// deadline exactly as `burst status` writes it, or the baseline.
    #[test]
    fn the_tick_line_names_the_burst_and_its_deadline() {
        use chrono::TimeZone as _;
        let report = TickReport::default();
        let mut t = TickLine {
            max_concurrent: 1,
            pool_size: 1,
            token_limit: 1,
            min_workspace_healthy: 1,
            workspaces: 1,
            burst: crate::types::BurstView {
                active: true,
                interval: Some("20261221T090000Z-1".to_string()),
                until: Some(Utc.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap()),
            },
        };
        let line = render(&report, &t);
        assert!(line.ends_with("; burst active until 2026-12-21T10:00:00Z (#17560)"), "{line}");
        t.burst = Default::default();
        assert!(render(&report, &t).ends_with("; burst baseline (#17560)"));
    }

    fn reclaim_report(skipped: Option<&str>) -> EagerReclaimReport {
        EagerReclaimReport {
            repo_root: "/fixture".into(),
            skipped: skipped.map(str::to_owned),
            floor_gb: 64,
            free_gb_before: Some(32),
            free_gb_after: Some(32),
            tiers_run: u8::from(skipped.is_none()),
            worktree_reap_ran: false,
            worktrees_removed: 0,
            deep_clean: None,
            docker: None,
            scratch: None,
            scratch_roots_pending: false,
            seats: None,
            seats_pending: false,
            target_orphans: None,
            at: Utc::now(),
            git_tmp: None,
            idle_targets: None,
        }
    }

    #[tokio::test]
    async fn reclaim_phase_distinguishes_skips_from_a_completed_pass() {
        let wait = Duration::from_millis(5);
        for (report, ran) in [
            (None, false),
            (Some(reclaim_report(Some("disabled"))), false),
            (Some(reclaim_report(Some("cooldown"))), false),
            (Some(reclaim_report(None)), true),
        ] {
            let (_, phases) = sample_pre_span(
                async {
                    tokio::time::sleep(wait).await;
                    report
                },
                || Some(0.5),
                async { panic!("filtered idle was available") },
            )
            .await;
            assert_eq!(phases.reclaim_ran, ran);
            assert!(phases.reclaim >= wait);
        }
    }

    /// #14777 AC: a tick reaches its next dispatch phase while an injected
    /// seat walk is still blocked. The reclaim phase the tick awaits is the
    /// real scheduling seam (`schedule_with_for_test` is
    /// `schedule_from_tick`'s body with an injectable clock and walk): the
    /// pre-span completes with the walk still in flight, and only the test's
    /// release lets the worker exit.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_tick_advances_while_an_injected_seat_walk_is_still_blocked() {
        use crate::tokens_pool::private_workspace::seat_reclaim::{
            reset_state_for_test, schedule_with_for_test, walk_in_flight_for_test,
            SeatReclaimReport, SeatScheduling,
        };
        reset_state_for_test();
        let tmp = tempfile::tempdir().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release = std::sync::Mutex::new(release_rx);
        let body = std::sync::Arc::new(move |_: std::path::PathBuf| {
            let _ = release.lock().unwrap().recv();
            SeatReclaimReport {
                skipped: None,
                seats: Vec::new(),
            }
        });

        let (_, phases) = sample_pre_span(
            async {
                assert_eq!(
                    schedule_with_for_test(tmp.path(), Utc::now(), body),
                    SeatScheduling::Pending
                );
                None
            },
            || Some(0.5),
            async { panic!("filtered idle was available") },
        )
        .await;
        assert!(!phases.reclaim_ran);
        assert!(
            walk_in_flight_for_test(),
            "the walk must still be blocked after the tick's pre-span completed"
        );

        // Failure guard, not the property under test: release the worker and
        // bound the wait for its exit.
        drop(release_tx);
        let mut exited = false;
        for _ in 0..2_000 {
            if !walk_in_flight_for_test() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(exited, "the released walk must exit");
    }

    #[tokio::test]
    async fn cpu_phase_measures_only_the_raw_fallback() {
        let wait = Duration::from_millis(5);
        let (idle, phases) = sample_pre_span(
            async { None },
            || {
                std::thread::sleep(wait);
                Some(0.5)
            },
            async { panic!("filtered idle was available") },
        )
        .await;
        assert_eq!(idle, Some(0.5));
        assert_eq!(phases.cpu_fallback, Duration::ZERO);

        let (idle, phases) = sample_pre_span(async { None }, || None, async {
            tokio::time::sleep(wait).await;
            Some(0.25)
        })
        .await;
        assert_eq!(idle, Some(0.25));
        assert!(phases.cpu_fallback >= wait);
    }

    #[test]
    fn completion_gaps_separate_tail_wait_pre_span_and_publication() {
        let previous_publish = Instant::now();
        let wait_started = previous_publish + Duration::from_secs(37);
        let began = wait_started + Duration::from_secs(61);
        let span_started = began + Duration::from_secs(541);
        let span_completed = span_started + Duration::from_secs(99);
        let published = span_completed + Duration::from_millis(7);
        let timing = TickTiming {
            number: 42,
            host_id: "host-fixture",
            process_id: Uuid::nil(),
            began,
        };
        let start =
            timing.start_line(Duration::from_secs(90), wait_started, Some(previous_publish));
        assert_eq!(
            start,
            "work_finder: tick 42 start (deadline 90s, #12074) host_id=\"host-fixture\" \
             process_instance_id=00000000-0000-0000-0000-000000000000 timer_wait_ms=61000 \
             previous_post_publish_ms=37000"
        );

        let start_wall = DateTime::parse_from_rfc3339("2026-11-19T05:00:12.000000123Z")
            .unwrap()
            .to_utc();
        let instants = Completion {
            started_at: start_wall,
            completed_at: start_wall + chrono::Duration::seconds(99),
            span_started,
            span_completed,
            published,
            phases: PreSpanPhases {
                reclaim: Duration::from_secs(530),
                reclaim_ran: true,
                cpu_fallback: Duration::from_millis(250),
            },
            listed: Some(start_wall + chrono::Duration::milliseconds(12_345)),
        };
        let completion = timing.completion_line(&instants);
        assert_eq!(
            completion,
            "work_finder: tick 42 complete host_id=\"host-fixture\" \
             process_instance_id=00000000-0000-0000-0000-000000000000 \
             span_started_at=2026-11-19T05:00:12.000000123Z \
             completed_at=2026-11-19T05:01:51.000000123Z pre_span_ms=541000 reclaim_ms=530000 \
             reclaim_ran=true cpu_fallback_ms=250 span_ms=99000 publish_ms=7 \
             listed_at=2026-11-19T05:00:24.345000123Z"
        );
        // #14560: the listed gauges pair with this line by their clock; a
        // tick that published none says so rather than repeating another.
        let unpublished = timing.completion_line(&Completion {
            listed: None,
            ..instants
        });
        assert!(unpublished.ends_with("publish_ms=7 listed_at=none"), "{unpublished}");
    }

    #[test]
    fn a_rate_limit_skip_has_a_terminal_line_without_a_completion() {
        let began = Instant::now();
        let timing = TickTiming {
            number: 43,
            host_id: "host-fixture",
            process_id: Uuid::nil(),
            began,
        };
        let start = timing.start_line(Duration::from_secs(90), began, None);
        assert!(start.ends_with("timer_wait_ms=0 previous_post_publish_ms=none"));

        let skipped_at = DateTime::parse_from_rfc3339("2026-11-19T05:02:30Z")
            .unwrap()
            .to_utc();
        let skipped = timing.rate_limit_skip_line(skipped_at, began + Duration::from_millis(13));
        assert_eq!(
            skipped,
            "work_finder: tick 43 skipped host_id=\"host-fixture\" \
             process_instance_id=00000000-0000-0000-0000-000000000000 outcome=rate_limit_held \
             skipped_at=2026-11-19T05:02:30.000000000Z skip_ms=13"
        );
        assert!(!start.contains("complete"));
        assert!(!skipped.contains("completed_at"));
    }
}
