//! The blocked-tick watchdog (#16434): a work-finder tick that never completes
//! is reported instead of passing silently.
//!
//! The #12074 tick deadline bounds a tick's forge *reads*; it cannot interrupt
//! a thread blocked on a `std::sync::Mutex` (the self-deadlock of #16431), and
//! systemd judges liveness by the process. On 2026-12-01 every dispatching host
//! logged `work_finder: tick N start` with no completion for 90+ minutes while
//! role ticks, heartbeats and telemetry kept running — the stall was invisible.
//!
//! # Shape
//!
//! - [`TickWatch`] is the lock-free record. The tick loop publishes the tick's
//!   number, start and budget through atomics at tick start and clears it at
//!   completion (the [`TickGuard`]'s `Drop`), so a deadlocked tick holds
//!   nothing the reader needs.
//! - [`spawn`] starts one dedicated `std::thread` — never a tokio task, which
//!   would share the runtime a starved loop can stall — that wakes every
//!   [`CHECK_EVERY`] and asks [`Watchdog::check`] whether the in-flight tick
//!   has outlived [`STALL_FACTOR`] times its budget. If so it logs one ERROR
//!   naming the tick number and its age ([`tick_line::stall_line`]), again at
//!   most once per [`RELOG_EVERY`].
//! - It only reports. Exiting so systemd restarts the daemon would kill every
//!   in-flight sweep on the host, and whether that is safe is unverified, so
//!   the watchdog never exits the process (AC 3 of #16434).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::tick_line;
use crate::step_dispatch::gather_budget::millis;

/// How many times its budget a tick may run before it is reported stalled.
pub(super) const STALL_FACTOR: u32 = 3;

/// Time a tick may spend before the #12074 read deadline's clock starts, on top
/// of its [`STALL_FACTOR`] times budget. The age clock starts at the top of the
/// tick body but the budget's only after the awaited, unbounded pre-dispatch
/// work (`eager_reclaim::tick`'s reclaim pass, the CPU sample), so a healthy
/// tick on a disk-pressured host can spend minutes there (a 530 s reclaim pass
/// is this repo's own fixture, `tick_line.rs`). Without the allowance such a
/// tick is reported as a deadlock it is not.
pub(super) const PRE_SPAN_ALLOWANCE: Duration = Duration::from_secs(900);

/// How often the watchdog thread wakes to look at the in-flight tick.
pub(super) const CHECK_EVERY: Duration = Duration::from_secs(10);

/// The least time between two ERROR lines about the same stalled tick.
pub(super) const RELOG_EVERY: Duration = Duration::from_secs(60);

/// A tick the watchdog found running past [`STALL_FACTOR`] times its budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stall {
    /// The tick's number, as its `work_finder: tick N start` line names it.
    pub(super) tick: u64,
    /// How long the tick had been running when it was seen.
    pub(super) age: Duration,
    /// The tick's budget: the #12074 tick deadline it was given.
    pub(super) budget: Duration,
    /// The multiple of `budget` the age had outlived.
    pub(super) factor: u32,
    /// The pre-dispatch allowance added to that multiple.
    pub(super) allowance: Duration,
}

/// The origin [`TickWatch`] records starts against: `Instant` has no atomic
/// form, millis since this do.
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn since_epoch(at: Instant) -> u64 {
    millis(at.saturating_duration_since(*EPOCH.get_or_init(Instant::now)))
}

/// The lock-free record of the work-finder tick in flight (#16434).
///
/// `state` is the sequence word. `begin` stores `started_ms` and `budget_ms`
/// first and publishes them with a `Release` store of `state`; the reader loads
/// `state` with `Acquire`, so those stores are visible to it, and loads `state`
/// once more after reading them: a tick that began or completed in between
/// changes `state`, and the look is dropped rather than pairing one tick's
/// number with another's start.
#[derive(Debug, Default)]
pub(super) struct TickWatch {
    /// Bit 0 set: a tick is in flight. The bits above it: the tick's number.
    state: AtomicU64,
    /// When the in-flight tick started, in millis since [`EPOCH`].
    started_ms: AtomicU64,
    /// The in-flight tick's budget, in millis.
    budget_ms: AtomicU64,
    /// The in-flight tick's pre-dispatch allowance, in millis.
    allowance_ms: AtomicU64,
}

impl TickWatch {
    /// A record with no tick in flight.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Record tick `tick` as started with `budget`, plus `allowance` for the
    /// work before the budget's own clock starts; the returned guard marks it
    /// complete when it drops, on every exit from the tick body.
    #[must_use = "dropping the guard at once records the tick as complete"]
    pub(super) fn begin(&self, tick: u64, budget: Duration, allowance: Duration) -> TickGuard<'_> {
        self.started_ms
            .store(since_epoch(Instant::now()), Ordering::Relaxed);
        self.budget_ms.store(millis(budget), Ordering::Relaxed);
        self.allowance_ms
            .store(millis(allowance), Ordering::Relaxed);
        self.state.store((tick << 1) | 1, Ordering::Release);
        TickGuard { watch: self, tick }
    }

    fn complete(&self, tick: u64) {
        self.state.store(tick << 1, Ordering::Release);
    }

    /// The number of the newest tick that began, in flight or not; `None`
    /// before the first. A panicking tick's guard has already marked it
    /// complete by the time anyone asks, so this is how the loop's supervisor
    /// names the tick a panic most likely came from (#17310).
    pub(super) fn last_tick(&self) -> Option<u64> {
        let state = self.state.load(Ordering::Acquire);
        (state != 0).then_some(state >> 1)
    }

    /// The in-flight tick at `now`, when it has outlived `factor` times its
    /// budget plus its allowance. A stalled tick never holds anything this reads.
    pub(super) fn stalled(&self, now: Instant, factor: u32) -> Option<Stall> {
        let state = self.state.load(Ordering::Acquire);
        if state & 1 == 0 {
            return None;
        }
        let started_ms = self.started_ms.load(Ordering::Relaxed);
        let budget_ms = self.budget_ms.load(Ordering::Relaxed);
        let allowance_ms = self.allowance_ms.load(Ordering::Relaxed);
        if self.state.load(Ordering::Acquire) != state {
            return None;
        }
        let age = Duration::from_millis(since_epoch(now).saturating_sub(started_ms));
        let budget = Duration::from_millis(budget_ms);
        let allowance = Duration::from_millis(allowance_ms);
        (age > budget.saturating_mul(factor).saturating_add(allowance)).then_some(Stall {
            tick: state >> 1,
            age,
            budget,
            factor,
            allowance,
        })
    }
}

/// Marks its tick complete when dropped, on every exit from the tick body.
#[derive(Debug)]
pub(super) struct TickGuard<'a> {
    watch: &'a TickWatch,
    tick: u64,
}

impl Drop for TickGuard<'_> {
    fn drop(&mut self) {
        self.watch.complete(self.tick);
    }
}

/// The watchdog's verdict state: at most one line per [`RELOG_EVERY`] about
/// the same tick, however often it looks.
#[derive(Debug)]
struct Watchdog {
    relog_every: Duration,
    /// The tick last reported, and when.
    reported: Option<(u64, Instant)>,
}

impl Watchdog {
    fn new(relog_every: Duration) -> Self {
        Self {
            relog_every,
            reported: None,
        }
    }

    /// The stall to report now, if any.
    fn check(&mut self, watch: &TickWatch, now: Instant) -> Option<Stall> {
        let stall = watch.stalled(now, STALL_FACTOR)?;
        match self.reported {
            Some((tick, at))
                if tick == stall.tick && now.saturating_duration_since(at) < self.relog_every =>
            {
                None
            }
            _ => {
                self.reported = Some((stall.tick, now));
                Some(stall)
            }
        }
    }
}

/// Start the watchdog thread for the work-finder loop, returning the record
/// the loop reports its ticks through.
pub(super) fn spawn(host_id: &str, process_id: Uuid) -> Arc<TickWatch> {
    let watch = Arc::new(TickWatch::new());
    let host_id = host_id.to_owned();
    let watched = Arc::clone(&watch);
    let spawned = std::thread::Builder::new()
        .name("work-finder-tick-watchdog".into())
        .spawn(move || run(&watched, &host_id, process_id, CHECK_EVERY, RELOG_EVERY, report_error));
    if let Err(e) = spawned {
        log::warn!(
            "work_finder: could not start the tick watchdog ({e}); a tick that never completes \
             will go unreported (#16434)"
        );
    }
    watch
}

/// The watchdog thread's body: look at the in-flight tick, report a stall,
/// sleep, repeat.
fn run(
    watch: &TickWatch,
    host_id: &str,
    process_id: Uuid,
    check_every: Duration,
    relog_every: Duration,
    mut report: impl FnMut(String),
) {
    let mut watchdog = Watchdog::new(relog_every);
    loop {
        std::thread::sleep(check_every);
        if let Some(stall) = watchdog.check(watch, Instant::now()) {
            report(tick_line::stall_line(host_id, process_id, &stall));
        }
    }
}

/// Log a watchdog line at ERROR.
fn report_error(line: String) {
    log::error!("{line}");
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const BUDGET: Duration = Duration::from_secs(10);

    #[test]
    fn a_tick_that_never_completes_is_reported() {
        let watch = Arc::new(TickWatch::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_watch = Arc::clone(&watch);
        std::thread::spawn(move || {
            let check_every = Duration::from_millis(5);
            run(&thread_watch, "host-a", Uuid::nil(), check_every, check_every, |line| {
                let _ = tx.send(line);
            });
        });
        // The simulated blocked tick: started, never completed.
        let _stuck = watch.begin(7, Duration::from_millis(20), Duration::ZERO);
        let line = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the watchdog must report a tick that never completes");
        assert!(line.starts_with("work_finder: tick 7 stalled host_id=\"host-a\""), "{line}");
    }

    #[test]
    fn last_tick_survives_the_guard_dropping_on_a_panic() {
        let watch = TickWatch::new();
        assert_eq!(watch.last_tick(), None);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _tick = watch.begin(12, BUDGET, Duration::ZERO);
            panic!("tick body panicked");
        }));
        assert!(unwound.is_err());
        assert_eq!(watch.stalled(Instant::now() + BUDGET * 100, STALL_FACTOR), None);
        assert_eq!(watch.last_tick(), Some(12));
    }

    #[test]
    fn a_slow_tick_that_finishes_in_time_is_not_reported() {
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let tick = watch.begin(3, BUDGET, Duration::ZERO);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 2), None);
        drop(tick);
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 50), None);
    }

    #[test]
    fn a_tick_slow_in_its_pre_dispatch_phase_then_completing_is_not_reported() {
        // The shape of the false positive: reclaim runs well past 3x budget
        // before the deadline's clock even starts, then the tick completes.
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let tick = watch.begin(9, BUDGET, PRE_SPAN_ALLOWANCE);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 4 + Duration::from_secs(530)), None);
        drop(tick);
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 50), None);
    }

    #[test]
    fn a_tick_past_its_budget_multiple_and_allowance_is_reported() {
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let _stuck = watch.begin(10, BUDGET, PRE_SPAN_ALLOWANCE);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        let stall = watchdog
            .check(&watch, t0 + BUDGET * 3 + PRE_SPAN_ALLOWANCE + Duration::from_secs(5))
            .unwrap();
        assert_eq!(stall.allowance, PRE_SPAN_ALLOWANCE);
    }

    #[test]
    fn a_tick_past_the_multiple_of_its_budget_is_reported_with_its_age() {
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let _stuck = watch.begin(17, BUDGET * 9, Duration::ZERO);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 18), None);
        let stall = watchdog.check(&watch, t0 + BUDGET * 36).unwrap();
        assert_eq!(stall.tick, 17);
        assert_eq!(stall.factor, STALL_FACTOR);
        assert_eq!(stall.budget, BUDGET * 9);
        assert!((BUDGET * 36).abs_diff(stall.age) < Duration::from_millis(5));
    }

    #[test]
    fn a_stalled_tick_is_reported_again_at_most_once_per_interval() {
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let _stuck = watch.begin(5, BUDGET, Duration::ZERO);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        let first = watchdog.check(&watch, t0 + BUDGET * 4).unwrap();
        assert_eq!(watchdog.check(&watch, t0 + BUDGET * 4 + RELOG_EVERY / 2), None);
        let again = watchdog
            .check(&watch, t0 + BUDGET * 4 + RELOG_EVERY)
            .unwrap();
        assert_eq!(again.tick, first.tick);
        assert!(again.age > first.age);
    }

    #[test]
    fn a_new_tick_is_reported_on_its_first_sight() {
        let watch = TickWatch::new();
        let t0 = Instant::now();
        let first = watch.begin(1, BUDGET, Duration::ZERO);
        let mut watchdog = Watchdog::new(RELOG_EVERY);
        assert!(watchdog.check(&watch, t0 + BUDGET * 4).is_some());
        drop(first);
        let _second = watch.begin(2, BUDGET, Duration::ZERO);
        let stalled_at = Instant::now() + BUDGET * 4;
        let stall = watchdog
            .check(&watch, stalled_at)
            .expect("a new tick is not held back by the previous tick's report");
        assert_eq!(stall.tick, 2);
    }

    #[test]
    fn the_stall_line_is_logged_at_error_naming_the_tick_and_its_age() {
        let stall = Stall {
            tick: 17,
            age: Duration::from_secs(540),
            budget: Duration::from_secs(90),
            factor: STALL_FACTOR,
            allowance: PRE_SPAN_ALLOWANCE,
        };
        let line = tick_line::stall_line("host-a", Uuid::nil(), &stall);
        let logs = crate::test_log_capture::capture_logs(|| report_error(line));
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].0, log::Level::Error);
        assert!(
            logs[0].1.starts_with(
                "work_finder: tick 17 stalled host_id=\"host-a\" \
                 process_instance_id=00000000-0000-0000-0000-000000000000 age_s=540 deadline_s=90 \
                 (3x the tick deadline + 900s pre-dispatch allowance, #16434)"
            ),
            "{}",
            logs[0].1
        );
    }
}
