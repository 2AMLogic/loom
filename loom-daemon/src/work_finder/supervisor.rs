//! The work-finder loop's supervisor (#17310): a loop task that ends by panic
//! is logged and respawned, instead of silently ending dispatch on the host.
//!
//! # Why
//!
//! On Loom 0.20.108, five of eight fleet hosts stopped dispatching for one to
//! seven hours. While the host could not create threads, sibling tasks panicked
//! with `failed to spawn thread: Os { code: 11 … }`; the work-finder loop's task
//! most likely panicked the same way. Unwinding dropped the tick's
//! [`TickGuard`](super::tick_watchdog), which marked the tick complete, so the
//! #16434 watchdog saw nothing in flight. The task ended, nothing respawned it,
//! and the process stayed up, so systemd did nothing either.
//!
//! # Shape
//!
//! [`supervise`] spawns the loop through an injected `spawn`, awaits its
//! `JoinHandle`, and on a panic:
//!
//! - logs one ERROR line carrying the panic message and the newest tick that
//!   began ([`super::tick_watchdog::TickWatch::last_tick`]);
//! - marks the task dead in [`crate::task_liveness`], so
//!   `loom.daemon.task_alive{task="work_finder"}` reads 0 at the next sample,
//!   and counts a `task_faults{reason=panic}`;
//! - waits a [`Backoff`] delay (30 s, doubling to a 10 min cap) so a
//!   deterministic panic cannot spin, then re-registers the task (alive again)
//!   and spawns a fresh loop with [`Start::Respawn`]. The loop's per-tick state
//!   is rebuilt; a respawned loop skips the startup jitter, and the startup
//!   gate once it has been passed.
//!
//! The same mirrors role_runner's "the loop keeps ticking" past a panicked run
//! and auto_update's panicking tick (#10414). Per-tick `catch_unwind` was not
//! used: the tick body borrows a dozen pieces of loop state mutably across
//! awaits, and a respawn with fresh state is the safer recovery from a panic
//! that may have left that state half-updated.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use crate::observability::ops::liveness::{self as ops_liveness, Fault};
use crate::task_liveness;

/// First delay before a respawn.
pub(super) const RESPAWN_INITIAL: Duration = Duration::from_secs(30);
/// The most a respawn waits, however many panics came before.
pub(super) const RESPAWN_CAP: Duration = Duration::from_secs(600);
/// A loop that ran this long before it panicked counts as healthy: the next
/// delay starts over at [`RESPAWN_INITIAL`].
pub(super) const HEALTHY_RUN: Duration = Duration::from_secs(1800);

/// How a spawned loop starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Start {
    /// Daemon start: the loop waits its startup jitter and startup gate.
    First,
    /// After a panic: no jitter; the gate only if it was never passed.
    Respawn,
}

/// The delay before each respawn: doubles per consecutive panic up to `cap`,
/// and starts over once a loop has run for `healthy_run`.
#[derive(Debug, Clone)]
pub(super) struct Backoff {
    initial: Duration,
    cap: Duration,
    healthy_run: Duration,
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(RESPAWN_INITIAL, RESPAWN_CAP, HEALTHY_RUN)
    }
}

impl Backoff {
    pub(super) fn new(initial: Duration, cap: Duration, healthy_run: Duration) -> Self {
        Self {
            initial,
            cap,
            healthy_run,
            next: initial,
        }
    }

    /// The delay before respawning a loop that ran `ran_for` and then died.
    pub(super) fn delay_after(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= self.healthy_run {
            self.next = self.initial;
        }
        let delay = self.next.min(self.cap);
        self.next = delay.saturating_mul(2).min(self.cap);
        delay
    }
}

/// The liveness record the supervisor keeps for the loop.
#[derive(Debug, Clone, Copy)]
pub(super) struct Liveness {
    pub(super) task: &'static str,
    pub(super) interval: Duration,
    pub(super) stale_after: Duration,
}

impl Liveness {
    /// The work-finder loop's record. Its window covers a tick that runs as
    /// long as the #16434 watchdog allows before reporting it (three budgets
    /// plus the pre-span allowance) on top of the default two intervals, and
    /// the startup jitter and gate before the first beat. A wedged tick
    /// therefore reads dead about when the watchdog first reports it.
    pub(super) fn work_finder(interval: Duration) -> Self {
        let longest_tick = crate::step_dispatch::gather_budget::DEFAULT_TICK_DEADLINE
            .saturating_mul(super::tick_watchdog::STALL_FACTOR)
            .saturating_add(super::tick_watchdog::PRE_SPAN_ALLOWANCE);
        Self {
            task: task_liveness::WORK_FINDER,
            interval,
            stale_after: task_liveness::default_stale_after(interval).saturating_add(longest_tick),
        }
    }
}

/// Aborts the loop's task when the supervisor is dropped or aborted, so the
/// loop never outlives the handle the daemon holds.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The text of a panic payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_string())
}

/// The ERROR line for a loop task that ended, and is respawned after `delay`.
fn ended_line(cause: &str, last_tick: Option<u64>, delay: Duration, respawns: u64) -> String {
    let tick = last_tick.map_or_else(|| "none".to_string(), |n| n.to_string());
    format!(
        "work_finder: loop task {cause} (last tick begun: {tick}); dispatch on this host is \
         paused until it respawns in {}s with fresh loop state (respawn {respawns}, #17310)",
        delay.as_secs()
    )
}

/// Run the loop under supervision. Returns only when the loop's task was
/// cancelled from outside (runtime shutdown); a panic, or a loop that returned,
/// is logged and respawned after a [`Backoff`] delay.
pub(super) async fn supervise<S, Sl, F>(
    liveness: Liveness,
    mut spawn: S,
    mut sleep: Sl,
    mut backoff: Backoff,
    last_tick: impl Fn() -> Option<u64>,
) where
    S: FnMut(Start) -> JoinHandle<()>,
    Sl: FnMut(Duration) -> F,
    F: Future<Output = ()>,
{
    let mut start = Start::First;
    let mut respawns: u64 = 0;
    loop {
        task_liveness::register(liveness.task, liveness.interval, liveness.stale_after);
        let started = Instant::now();
        let mut child = AbortOnDrop(spawn(start));
        let (cause, fault) = match (&mut child.0).await {
            Ok(()) => ("returned".to_string(), Fault::Exit),
            Err(e) if e.is_panic() => {
                (format!("panicked: {}", panic_message(e.into_panic().as_ref())), Fault::Panic)
            }
            Err(_) => {
                task_liveness::mark_dead(liveness.task, "loop task cancelled");
                return;
            }
        };
        let delay = backoff.delay_after(started.elapsed());
        respawns = respawns.saturating_add(1);
        log::error!("{}", ended_line(&cause, last_tick(), delay, respawns));
        task_liveness::mark_dead(liveness.task, &cause);
        ops_liveness::fault(liveness.task, fault);
        sleep(delay).await;
        start = Start::Respawn;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "supervisor_tests.rs"]
mod tests;
