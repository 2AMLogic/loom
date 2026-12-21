//! The work finder's bounded wait for the startup passes (Issue #12222).
//!
//! The work finder used to block its first tick until every startup pass had
//! finished (#6615/#7974). The startup claim-reconciliation pass makes
//! several forge calls per `loom:building` claim, serially over every root,
//! and under step dispatch every in-flight issue keeps `loom:building` while
//! its PR is open: hundreds of claims per host, 20–40+ minutes, on every host
//! on every roll. The whole fleet dispatched nothing for that long.
//!
//! [`wait`] now waits for the passes in two steps:
//!
//! 1. **Uncapped**, for [`StartupPasses::LocalDone`]: the local passes (the
//!    trace-join close, which closes every open entry and so must run before
//!    this process starts a session; profile provisioning). Seconds.
//! 2. **Capped**, for [`StartupPasses::Done`]: at most [`wait_cap`]
//!    ([`WAIT_ENV`], then [`WAIT_KEY`], then [`DEFAULT_WAIT_SECS`]). Past the
//!    cap the work finder ticks anyway and the pass carries on in the
//!    background.
//!
//! Ticking during the claim pass is safe because what the gate protected is
//! now held by the pass itself. The one startup-only decision,
//! `ReclaimReason::NoRecordAtStartup` (reclaim a zero-evidence claim at
//! once), would race a claim this process just made; it now applies only to
//! issues last updated before the pass began
//! (`claim_reconciliation::startup_cutoff`). Every other reclaim reason is the
//! periodic pass's, which always runs alongside the work finder, and the
//! lease, live-claim and closed-issue checks each reclaim still makes are
//! unchanged. The step path also verifies each item's lease before it spawns.
//!
//! Telemetry: the first completed tick publishes [`FIRST_TICK_TOPIC`] (a
//! `daemon.event` record in SigNoz) with the seconds since the startup passes
//! began, how much of that the gate itself held past the startup jitter, the
//! startup jitter, and whether the cap fired. On the OTLP path the record's
//! scalars also ride as typed attributes ([`FIRST_TICK_LOG_ATTRIBUTE_KEYS`],
//! #12230), so the duration is a number per `host.name`, not a field inside
//! `loom.payload`.
//!
//! # Inside the jitter (#14560)
//!
//! The gate and the tick interval used to begin where the startup jitter
//! (#12073) ended, one after the other. Measured on `loom-crew-8` — six
//! restarts on 2026-12-11..17, every one the same — the first tick began 475 s
//! after daemon start: a 355 s jitter, then 90 s here at the cap, then the
//! 30 s left on an interval that had only just started (`timer_wait_ms=29997`
//! on `tick 1 start`). The reconciliation pass had run since daemon start, so
//! it had already had the whole jitter; and #12073's design is that the first
//! gather happens when the jitter ends. [`prologue`] starts the ticker, the
//! jitter and the gate from one instant, so the first tick fires when the
//! jitter ends and the gate holds it only past the jitter. A host without a
//! jitter is unchanged: its first tick is still one interval after start.

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::daemon_startup_reconciliation::StartupPasses;

/// Env override for the cap, in seconds.
pub const WAIT_ENV: &str = "LOOM_STARTUP_RECONCILE_WAIT_SECS";
/// Dotted config key for the cap, in seconds (any config tier).
pub const WAIT_KEY: &str = "autonomous.startupReconcileWaitSecs";
/// Default cap: long enough for a quiet host's pass, short enough that a
/// roll costs the fleet a minute and a half of dispatch, not half an hour.
pub const DEFAULT_WAIT_SECS: u64 = 90;
/// The `daemon.event` topic of the first completed tick.
pub const FIRST_TICK_TOPIC: &str = "daemon.work_finder.first_tick";
/// The typed OTLP log attributes the first-tick record carries besides
/// `loom.topic` / `loom.payload` (#12230): each is the payload field of the
/// same name. The collector's `transform/privacy` allowlist keeps every one
/// (`defaults/observability/collector/config.yaml`, contract-tested).
pub const FIRST_TICK_LOG_ATTRIBUTE_KEYS: &[&str] = &[
    "loom.payload.secs_since_start",
    "loom.payload.gate_wait_secs",
    "loom.payload.jitter_delay_secs",
    "loom.payload.startup_reconcile_cap_fired",
];

/// The cap: env > config > [`DEFAULT_WAIT_SECS`]. An unparsable value at a
/// tier falls through to the next one.
#[must_use]
pub fn wait_cap(root: &Path) -> Duration {
    let env = std::env::var(WAIT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok());
    let secs = env.unwrap_or_else(|| {
        let effective = crate::config_resolver::resolve_effective_config(root);
        crate::config_resolver::get_path(&effective, WAIT_KEY)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_SECS)
    });
    Duration::from_secs(secs)
}

/// How the wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every startup pass had finished.
    Ready,
    /// The cap expired with the forge-bound passes still running.
    CapExpired,
}

impl Outcome {
    /// Whether the cap fired.
    #[must_use]
    pub fn cap_fired(self) -> bool {
        self == Self::CapExpired
    }
}

/// Wait for the local passes (uncapped), then for the rest at most `cap`.
/// A closed channel (the passes' task is gone) counts as finished, as the
/// old `wait_for` did.
pub async fn wait(rx: &mut watch::Receiver<StartupPasses>, cap: Duration) -> Outcome {
    let _ = rx.wait_for(|p| *p >= StartupPasses::LocalDone).await;
    if tokio::time::timeout(cap, rx.wait_for(|p| *p == StartupPasses::Done))
        .await
        .is_ok()
    {
        return Outcome::Ready;
    }
    log::info!(
        "work_finder: startup reconciliation still running after {}s; the first tick will not \
         wait for it — the pass continues in the background and reclaims only claims older than \
         this daemon ({WAIT_ENV} / {WAIT_KEY}, #12222)",
        cap.as_secs()
    );
    Outcome::CapExpired
}

/// The work-finder loop's startup prologue (#14560): the tick interval, the
/// startup jitter and, until a run has passed it, the gate, all started from
/// one instant.
///
/// Returns the ticker with its immediate first tick consumed, and the first
/// tick's record (`None` when there was no gate to wait at). The ticker's next
/// tick is due `interval` after this call began, so where the startup waits
/// outlast that — a jittered fleet host — the first real tick fires as soon as
/// they end; where they do not (no jitter: a dev host, a respawn) it fires one
/// interval after start, as it always did.
pub async fn prologue(
    interval: Duration,
    jitter: impl Future<Output = ()>,
    gate: Option<(&mut watch::Receiver<StartupPasses>, Duration)>,
    since: Instant,
) -> (tokio::time::Interval, Option<FirstTick>) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The interval's first tick fires immediately; skip it so a host without a
    // startup jitter does not tick at boot.
    ticker.tick().await;
    let jitter = async {
        jitter.await;
        tokio::time::Instant::now()
    };
    let gate = async {
        let (rx, cap) = gate?;
        let outcome = wait(rx, cap).await;
        Some((outcome, tokio::time::Instant::now()))
    };
    let (jitter_ended, gate) = tokio::join!(jitter, gate);
    let first = gate.map(|(outcome, released)| {
        FirstTick::new(since, outcome, released.saturating_duration_since(jitter_ended))
    });
    (ticker, first)
}

/// Reports the first completed tick once (#12222).
#[derive(Debug)]
pub struct FirstTick {
    since: Instant,
    gate_wait: Duration,
    outcome: Option<Outcome>,
}

impl FirstTick {
    /// `since` is when the startup passes began (about daemon start);
    /// `gate_wait` is how long the gate held the first tick past the startup
    /// jitter: zero when the jitter outlasted it (#14560).
    #[must_use]
    pub fn new(since: Instant, outcome: Outcome, gate_wait: Duration) -> Self {
        Self {
            since,
            gate_wait,
            outcome: Some(outcome),
        }
    }

    /// Call at the end of every completed tick; logs and publishes only the
    /// first time.
    pub fn completed(&mut self, bus: &crate::event_bus::EventBus) {
        let Some(outcome) = self.outcome.take() else {
            return;
        };
        let elapsed = self.since.elapsed();
        let jitter = crate::startup_jitter::armed_delay_secs();
        log::info!(
            "work_finder: first tick completed {:.1}s after daemon start (startup jitter {}s, \
             startup gate held it {:.1}s past that, startup reconciliation cap fired: {}) \
             (#12222, #14560)",
            elapsed.as_secs_f64(),
            jitter.unwrap_or(0),
            self.gate_wait.as_secs_f64(),
            outcome.cap_fired()
        );
        let _ = bus.publish_generic(
            FIRST_TICK_TOPIC,
            first_tick_payload(elapsed, self.gate_wait, jitter, outcome),
        );
    }
}

/// The [`FIRST_TICK_TOPIC`] payload: seconds to one decimal; the jitter is
/// omitted when the gate was never armed.
fn first_tick_payload(
    elapsed: Duration,
    gate_wait: Duration,
    jitter_secs: Option<u64>,
    outcome: Outcome,
) -> serde_json::Value {
    let tenths = |d: Duration| (d.as_secs_f64() * 10.0).round() / 10.0;
    let mut payload = serde_json::json!({
        "secs_since_start": tenths(elapsed),
        "gate_wait_secs": tenths(gate_wait),
        "startup_reconcile_cap_fired": outcome.cap_fired(),
    });
    if let Some(jitter) = jitter_secs {
        payload["jitter_delay_secs"] = serde_json::json!(jitter);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reconciliation pass that never signals ready: the wait ends at the
    /// cap, not later.
    #[tokio::test(start_paused = true)]
    async fn a_pass_that_never_finishes_releases_the_tick_at_the_cap() {
        let (tx, mut rx) = watch::channel(StartupPasses::LocalDone);
        let start = tokio::time::Instant::now();
        let outcome = wait(&mut rx, Duration::from_secs(90)).await;
        assert_eq!(outcome, Outcome::CapExpired);
        assert_eq!(start.elapsed(), Duration::from_secs(90));
        drop(tx);
    }

    /// A fast pass: the wait ends as soon as it is ready.
    #[tokio::test(start_paused = true)]
    async fn a_fast_pass_releases_the_tick_when_ready() {
        let (tx, mut rx) = watch::channel(StartupPasses::Running);
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            tx.send_replace(StartupPasses::LocalDone);
            tokio::time::sleep(Duration::from_secs(3)).await;
            tx.send_replace(StartupPasses::Done);
            tx
        });
        let start = tokio::time::Instant::now();
        let outcome = wait(&mut rx, Duration::from_secs(90)).await;
        assert_eq!(outcome, Outcome::Ready);
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        drop(sender.await.unwrap());
    }

    /// The local passes are never capped: a tick waits for them however long.
    #[tokio::test(start_paused = true)]
    async fn the_local_passes_are_waited_for_uncapped() {
        let (tx, mut rx) = watch::channel(StartupPasses::Running);
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(300)).await;
            tx.send_replace(StartupPasses::LocalDone);
            tx
        });
        let start = tokio::time::Instant::now();
        let outcome = wait(&mut rx, Duration::from_secs(90)).await;
        assert_eq!(outcome, Outcome::CapExpired);
        assert_eq!(start.elapsed(), Duration::from_secs(390));
        drop(sender.await.unwrap());
    }

    /// Already done: no delay at all.
    #[tokio::test(start_paused = true)]
    async fn an_already_finished_pass_does_not_delay() {
        let (_tx, mut rx) = watch::channel(StartupPasses::Done);
        let start = tokio::time::Instant::now();
        assert_eq!(wait(&mut rx, Duration::from_secs(90)).await, Outcome::Ready);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    /// A dropped sender (the passes' task is gone) never wedges the tick.
    #[tokio::test(start_paused = true)]
    async fn a_closed_channel_counts_as_finished() {
        let (tx, mut rx) = watch::channel(StartupPasses::Running);
        drop(tx);
        assert_eq!(wait(&mut rx, Duration::from_secs(90)).await, Outcome::Ready);
    }

    struct CapturingSink(std::sync::Mutex<Vec<crate::telemetry::TelemetryEnvelope>>);

    impl crate::observability::queue::QueueSink for CapturingSink {
        fn offer(&self, envelope: crate::telemetry::TelemetryEnvelope) {
            self.0.lock().unwrap().push(envelope);
        }
        fn offer_durable(
            &self,
            envelope: crate::telemetry::TelemetryEnvelope,
        ) -> std::io::Result<()> {
            self.offer(envelope);
            Ok(())
        }
    }

    /// #12230: the first completed tick reaches the export queue — through
    /// the same `daemon.event` bus subscriber every other `daemon.*` event
    /// uses — exactly once, stamped with the host and carrying its durations.
    #[tokio::test]
    async fn the_first_tick_is_recorded_once_for_export_with_host_and_durations() {
        use crate::telemetry::TelemetryRecord;
        let bus = crate::event_bus::EventBus::new();
        let sink = std::sync::Arc::new(CapturingSink(std::sync::Mutex::new(Vec::new())));
        let collector =
            crate::observability::daemon_event::spawn_task(&bus, sink.clone(), "worker-7".into());
        let since = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        let mut first = FirstTick::new(since, Outcome::CapExpired, Duration::from_secs(3));
        first.completed(&bus);
        first.completed(&bus);
        bus.publish_generic("daemon.drain.started", serde_json::json!({}))
            .unwrap();
        // The drain event is the marker that the collector has consumed
        // everything published before it.
        let recorded = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let got = sink.0.lock().unwrap().clone();
                if got.iter().any(|e| {
                    matches!(&e.record, TelemetryRecord::DaemonEvent(r) if r.topic == "daemon.drain.started")
                }) {
                    return got;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the collector records the events");
        collector.abort();
        let first_ticks: Vec<_> = recorded
            .iter()
            .filter_map(|e| match &e.record {
                TelemetryRecord::DaemonEvent(r) if r.topic == FIRST_TICK_TOPIC => {
                    Some((e.host_id.clone(), r.payload.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(first_ticks.len(), 1, "exactly one first-tick record: {recorded:?}");
        let (host, payload) = &first_ticks[0];
        assert_eq!(host, "worker-7");
        assert!(payload["secs_since_start"].as_f64().unwrap() >= 5.0);
        assert_eq!(payload["gate_wait_secs"], 3.0);
        assert_eq!(payload["startup_reconcile_cap_fired"], true);
    }

    #[test]
    fn the_payload_omits_an_unarmed_jitter() {
        let p = first_tick_payload(
            Duration::from_millis(94_249),
            Duration::from_millis(1_960),
            None,
            Outcome::Ready,
        );
        assert_eq!(
            p,
            serde_json::json!({
                "secs_since_start": 94.2,
                "gate_wait_secs": 2.0,
                "startup_reconcile_cap_fired": false,
            })
        );
        let p = first_tick_payload(Duration::ZERO, Duration::ZERO, Some(42), Outcome::Ready);
        assert_eq!(p["jitter_delay_secs"], 42);
    }

    #[test]
    #[serial_test::serial]
    fn the_cap_reads_env_then_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var(WAIT_ENV, "17");
        assert_eq!(wait_cap(tmp.path()), Duration::from_secs(17));
        std::env::set_var(WAIT_ENV, "junk");
        assert_eq!(wait_cap(tmp.path()), Duration::from_secs(DEFAULT_WAIT_SECS));
        std::env::remove_var(WAIT_ENV);
        assert_eq!(wait_cap(tmp.path()), Duration::from_secs(DEFAULT_WAIT_SECS));
    }

    /// `loom-crew-8`'s deployed values, read off its own `daemon.log`.
    const JITTER: Duration = Duration::from_secs(355);
    const CAP: Duration = Duration::from_secs(90);
    const INTERVAL: Duration = Duration::from_secs(120);

    /// The control: the same three waits composed as they were — the ticker
    /// started when the jitter ended, the gate after it — put the first tick at
    /// the measured 475 s (#14560).
    #[tokio::test(start_paused = true)]
    async fn the_waits_in_series_put_the_first_tick_at_the_measured_475_seconds() {
        let (_tx, mut rx) = watch::channel(StartupPasses::LocalDone);
        let start = tokio::time::Instant::now();
        tokio::time::sleep(JITTER).await;
        let mut ticker = tokio::time::interval(INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        assert_eq!(wait(&mut rx, CAP).await, Outcome::CapExpired);
        assert_eq!(start.elapsed(), JITTER + CAP);
        ticker.tick().await;
        assert_eq!(start.elapsed(), JITTER + CAP + (INTERVAL - CAP));
    }

    /// #14560: a jittered fleet host ticks when the jitter ends. The pass had
    /// run since daemon start, so the gate — still at its cap — holds the
    /// first tick for nothing, and the interval no longer restarts after it.
    #[tokio::test(start_paused = true)]
    async fn a_jittered_host_ticks_when_the_jitter_ends() {
        let (_tx, mut rx) = watch::channel(StartupPasses::LocalDone);
        let start = tokio::time::Instant::now();
        let (mut ticker, first) =
            prologue(INTERVAL, tokio::time::sleep(JITTER), Some((&mut rx, CAP)), Instant::now())
                .await;
        assert_eq!(start.elapsed(), JITTER);
        let first = first.expect("the gate ran");
        assert_eq!(first.outcome, Some(Outcome::CapExpired));
        assert_eq!(first.gate_wait, Duration::ZERO);
        // The first real tick is already due; the cadence after it is the interval.
        ticker.tick().await;
        assert_eq!(start.elapsed(), JITTER);
        ticker.tick().await;
        assert_eq!(start.elapsed(), JITTER + INTERVAL);
    }

    /// A jitter shorter than the gate's wait: the gate holds the first tick
    /// for exactly the part of its wait past the jitter.
    #[tokio::test(start_paused = true)]
    async fn the_gate_holds_the_first_tick_only_past_the_jitter() {
        let (_tx, mut rx) = watch::channel(StartupPasses::LocalDone);
        let start = tokio::time::Instant::now();
        let jitter = Duration::from_secs(60);
        let (mut ticker, first) =
            prologue(INTERVAL, tokio::time::sleep(jitter), Some((&mut rx, CAP)), Instant::now())
                .await;
        let first = first.expect("the gate ran");
        assert_eq!(first.outcome, Some(Outcome::CapExpired));
        assert_eq!(first.gate_wait, CAP - jitter);
        assert_eq!(start.elapsed(), CAP);
        ticker.tick().await;
        assert_eq!(start.elapsed(), INTERVAL);
    }

    /// A pass that finishes inside the jitter: the gate is ready and holds
    /// nothing.
    #[tokio::test(start_paused = true)]
    async fn a_pass_that_finishes_inside_the_jitter_is_ready() {
        let (tx, mut rx) = watch::channel(StartupPasses::LocalDone);
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            tx.send_replace(StartupPasses::Done);
        });
        let start = tokio::time::Instant::now();
        let (_ticker, first) =
            prologue(INTERVAL, tokio::time::sleep(JITTER), Some((&mut rx, CAP)), Instant::now())
                .await;
        let first = first.expect("the gate ran");
        assert_eq!(first.outcome, Some(Outcome::Ready));
        assert_eq!(first.gate_wait, Duration::ZERO);
        assert_eq!(start.elapsed(), JITTER);
        sender.await.unwrap();
    }

    /// The gate's own contract survives the prologue: the local passes are
    /// waited for uncapped, however long the jitter already lasted.
    #[tokio::test(start_paused = true)]
    async fn the_local_passes_are_still_waited_for_uncapped() {
        let (tx, mut rx) = watch::channel(StartupPasses::Running);
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(300)).await;
            tx.send_replace(StartupPasses::LocalDone);
            tx
        });
        let start = tokio::time::Instant::now();
        let (mut ticker, first) =
            prologue(INTERVAL, tokio::time::sleep(JITTER), Some((&mut rx, CAP)), Instant::now())
                .await;
        let first = first.expect("the gate ran");
        assert_eq!(first.outcome, Some(Outcome::CapExpired));
        assert_eq!(first.gate_wait, Duration::from_secs(390) - JITTER);
        assert_eq!(start.elapsed(), Duration::from_secs(390));
        ticker.tick().await;
        assert_eq!(start.elapsed(), Duration::from_secs(390));
        drop(sender.await.unwrap());
    }

    /// A host without a jitter — a dev host, the unit-test default — keeps its
    /// first tick one interval after start, whether the passes are ready or not.
    #[tokio::test(start_paused = true)]
    async fn a_host_without_a_jitter_ticks_one_interval_after_start() {
        for (passes, gate_wait) in [
            (StartupPasses::Done, Duration::ZERO),
            (StartupPasses::LocalDone, CAP),
        ] {
            let (_tx, mut rx) = watch::channel(passes);
            let start = tokio::time::Instant::now();
            let (mut ticker, first) =
                prologue(INTERVAL, std::future::ready(()), Some((&mut rx, CAP)), Instant::now())
                    .await;
            let first = first.expect("the gate ran");
            assert_eq!(first.gate_wait, gate_wait, "{passes:?}");
            assert_eq!(start.elapsed(), gate_wait, "{passes:?}");
            ticker.tick().await;
            assert_eq!(start.elapsed(), INTERVAL, "{passes:?}");
        }
    }

    /// A respawned loop that has passed the gate (#17310) waits for nothing.
    #[tokio::test(start_paused = true)]
    async fn a_loop_with_no_gate_to_wait_at_ticks_one_interval_after_start() {
        let start = tokio::time::Instant::now();
        let (mut ticker, first) =
            prologue(INTERVAL, std::future::ready(()), None, Instant::now()).await;
        assert!(first.is_none());
        assert_eq!(start.elapsed(), Duration::ZERO);
        ticker.tick().await;
        assert_eq!(start.elapsed(), INTERVAL);
    }
}
