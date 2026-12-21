//! The captain's burst scheduler (#17559): the store's calendar, read from a
//! compiled-store fixture, run against a temporary ledger under a controlled
//! clock. A gated calendar reads a fixture pool, written through the
//! production sidecar writer and read through the production reader.
//!
//! A "restart" is a new [`Scheduler`] over the same ledger: the scheduler
//! keeps nothing in memory that the history does not.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone as _, Utc};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::*;
use crate::fleet_burst::{defined_in, Defined, Event, Ledger, Record, Skip};
use crate::fleet_captain::{resolve_gate, CaptainGate};
use crate::tokens_pool::check::{AccountResult, ProbeReport};
use crate::tokens_pool::ranking_weekly::write_weekly_utilization_sidecar;

const CAPTAIN: &str = "loom-captain-1";

/// Monday 2026-12-21 00:00 UTC plus `days`, `hours` and `minutes.
fn at(days: u32, hours: u32, minutes: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap()
        + Duration::days(i64::from(days))
        + Duration::hours(i64::from(hours))
        + Duration::minutes(i64::from(minutes))
}

/// The definition a compiled store gives when its `burst` block is `block`
/// (`null`: no block), through the production reader.
fn defined(block: Value) -> Defined {
    let mut doc = crate::fleet_store::test_support::sample_compiled();
    if !block.is_null() {
        doc["burst"] = block;
    }
    let doc = crate::fleet_store::compiled::parse(&doc.to_string()).unwrap();
    crate::fleet_store::burst::from_compiled(&doc)
        .unwrap()
        .map(Defined::Yes)
        .unwrap_or(Defined::No)
}

/// A manual-only definition with a one-hour default and a four-hour maximum.
fn manual_only() -> Defined {
    defined(json!({"overlay": {}, "default_hours": 1, "max_hours": 4}))
}

/// The definition whose calendar is `schedule`.
fn scheduled(schedule: Value) -> Defined {
    defined(json!({
        "overlay": {},
        "default_hours": 1,
        "max_hours": 4,
        "schedule": schedule
    }))
}

/// Tuesday 02:00 UTC, `hours` long.
fn tuesday(hours: u64) -> Value {
    json!({"weekly": "tue 02:00", "hours": hours})
}

struct Fixture {
    tmp: TempDir,
    tokens: PathBuf,
    source: Arc<Switchable>,
    gate: CaptainGate,
    pool: bool,
}

impl Fixture {
    /// A captain's fixture over a fresh ledger, whose store reads `defined`
    /// and whose pool is weighed.
    fn new(defined: Defined) -> Self {
        let tmp = TempDir::new().unwrap();
        Self {
            tokens: tmp.path().join("tokens"),
            source: Arc::new(Switchable::new(defined)),
            gate: armed(),
            pool: true,
            tmp,
        }
    }

    /// The same fleet, on a host the `gate` names.
    fn on_host(mut self, gate: CaptainGate) -> Self {
        self.gate = gate;
        self
    }

    /// The same fleet, on a captain built without a pool.
    fn without_pool(mut self) -> Self {
        self.pool = false;
        self
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(self.tmp.path().join("fleet-burst"))
    }

    /// A new process: a scheduler over the same ledger and store.
    fn scheduler(&self) -> Scheduler {
        Scheduler::new(
            self.gate.clone(),
            self.ledger(),
            self.source.clone(),
            self.pool.then(|| self.tokens.clone()),
        )
    }

    /// A new process that has read the store, as `fleet-dispatch serve` does
    /// before its first sweep.
    fn captain(&self) -> Scheduler {
        let scheduler = self.scheduler();
        scheduler.reload();
        scheduler
    }

    fn events(&self) -> Vec<Event> {
        self.ledger()
            .history()
            .unwrap()
            .iter()
            .map(|r| r.event)
            .collect()
    }

    /// The record about `occurrence`, when there is one.
    fn about(&self, occurrence: &str) -> Option<Record> {
        self.ledger()
            .history()
            .unwrap()
            .into_iter()
            .find(|r| r.occurrence.as_deref() == Some(occurrence))
    }

    /// Sweep every ten minutes from `from` for `hours`, a new process on
    /// each sweep (a restart every time), and collect what was recorded.
    fn run(&self, from: DateTime<Utc>, hours: u32) -> Vec<Record> {
        (0..hours * 6)
            .flat_map(|tick| {
                self.captain()
                    .tick(from + Duration::minutes(i64::from(tick) * 10))
            })
            .collect()
    }
}

/// A store whose definition a test changes between reloads.
struct Switchable(Mutex<Defined>);

impl Switchable {
    fn new(defined: Defined) -> Self {
        Self(Mutex::new(defined))
    }

    fn set(&self, defined: Defined) {
        *self.0.lock().unwrap() = defined;
    }
}

impl DefinitionSource for Switchable {
    fn load(&self) -> Defined {
        self.0.lock().unwrap().clone()
    }
}

fn armed() -> CaptainGate {
    resolve_gate(Some(CAPTAIN), CAPTAIN)
}

/// A pool as the captain's probe leaves it at `probed_at`: a `.ranking` and
/// the weekly sidecar written beside it for `readings` of
/// `(account, 7d utilization, 7d reset)`.
fn pool(
    dir: &Path,
    ranking: &str,
    readings: &[(&str, f64, Option<&str>)],
    probed_at: DateTime<Utc>,
) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(".ranking"), ranking).unwrap();
    let accounts = readings
        .iter()
        .map(|(name, utilization, reset)| {
            let mut account = AccountResult::new(*name, "available");
            account.s7d_utilization = Some(*utilization);
            account.s7d_reset = reset.map(str::to_string);
            account
        })
        .collect();
    write_weekly_utilization_sidecar(
        &ProbeReport {
            ranked_at: String::new(),
            accounts,
        },
        dir,
        probed_at,
    )
    .unwrap();
    // The pair was written at `probed_at`: the ranking's own mtime says so
    // too, whatever day the test runs on.
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(".ranking"))
        .unwrap()
        .set_modified(probed_at.into())
        .unwrap();
}

const COOL: &str = "a|available|0.10|2026-12-22T07:00:00Z\nb|available|0.20|2026-12-22T07:00:00Z\n";

fn cool_pool(dir: &Path, probed_at: DateTime<Utc>) {
    pool(
        dir,
        COOL,
        &[
            ("a", 0.3, Some("2026-12-25T07:00:00Z")),
            ("b", 0.5, Some("2026-12-25T07:00:00Z")),
        ],
        probed_at,
    );
}

#[test]
fn a_manual_only_or_undefined_store_starts_nothing_across_a_week() {
    for defined in [
        manual_only(),
        Defined::No,
        Defined::Invalid("burst".to_string()),
        Defined::Unreadable("burst".to_string()),
    ] {
        let fixture = Fixture::new(defined.clone());
        let recorded = fixture.run(at(0, 0, 0), 8 * 24);
        assert!(recorded.is_empty(), "{defined:?}");
        assert!(!fixture.ledger().history_path().exists(), "no ledger is ever written");
        assert!(!fixture.ledger().status(at(1, 2, 0)).unwrap().status.active);
    }
}

#[test]
fn a_scheduled_occurrence_starts_and_expires_with_no_operator_command() {
    let fixture = Fixture::new(scheduled(tuesday(1)));
    let scheduler = fixture.captain();
    // Monday: the entry's latest occurrence is last week's, past its window.
    let monday = scheduler.tick(at(0, 12, 0));
    assert_eq!(monday.len(), 1);
    assert_eq!((monday[0].event, monday[0].skip), (Event::Skipped, Some(Skip::WindowMissed)));
    assert_eq!(monday[0].occurrence.as_deref(), Some("2026-12-15T02:00:00Z"));
    assert!(!fixture.ledger().status(at(0, 12, 0)).unwrap().status.active);

    // Until the instant, nothing; at it, one bounded interval.
    for minutes in [0, 10, 20] {
        let at = at(1, 1, minutes);
        assert!(scheduler.tick(at).is_empty());
        assert!(!fixture.ledger().status(at).unwrap().status.active);
    }
    let due = at(1, 2, 0);
    let started = scheduler.tick(due);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].event, Event::Started);
    let status = fixture.ledger().status(due).unwrap().status;
    assert!(status.active);
    let interval = status.interval.unwrap();
    assert_eq!((interval.started_at, interval.until), (due, at(1, 3, 0)));
    assert_eq!((interval.by.as_str(), interval.source.as_str()), ("captain", "schedule"));

    // Repeated sweeps, each a new process, add nothing, and the interval
    // ends at its absolute deadline with nobody asking.
    let recorded = fixture.run(at(1, 2, 10), 2);
    let events: Vec<Event> = recorded.iter().map(|r| r.event).collect();
    assert_eq!(events, [Event::Expired]);
    assert_eq!(recorded[0].occurrence.as_deref(), Some("2026-12-22T02:00:00Z"));
    assert_eq!(recorded[0].at, at(1, 3, 0));
    assert!(!fixture.ledger().status(at(1, 3, 0)).unwrap().status.active);
    assert!(!fixture.ledger().status(at(1, 3, 10)).unwrap().status.active);
    assert_eq!(
        fixture.events(),
        [Event::Skipped, Event::Started, Event::Expired],
        "one decision and one start for the occurrence, one expiry"
    );
    assert_eq!(
        fixture
            .ledger()
            .history()
            .unwrap()
            .iter()
            .filter(|r| r.event == Event::Started)
            .count(),
        1
    );
}

#[test]
fn only_the_captain_runs_the_calendar() {
    for gate in [
        resolve_gate(Some("loom-worker-9"), CAPTAIN),
        CaptainGate::NoCaptainDeclared,
    ] {
        let fixture = Fixture::new(scheduled(tuesday(1))).on_host(gate);
        // Across the occurrence and on: nothing started, nothing written.
        let recorded = fixture.run(at(1, 1, 0), 3);
        assert!(recorded.is_empty());
        assert!(!fixture.ledger().history_path().exists());
        assert!(!fixture.ledger().status(at(1, 2, 30)).unwrap().status.active);
    }
}

#[test]
fn a_gate_passes_a_cool_fresh_pool_and_starts() {
    let fixture =
        Fixture::new(scheduled(json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6}})));
    cool_pool(&fixture.tokens, at(1, 1, 50));
    fixture.captain();
    // Sweeps to half past: last week's missed window, then the occurrence,
    // which runs for its hour.
    let recorded = fixture.run(at(1, 0, 0), 3);
    let events: Vec<Event> = recorded.iter().map(|r| r.event).collect();
    assert_eq!(events, [Event::Skipped, Event::Started]);
    let interval = fixture
        .ledger()
        .status(at(1, 2, 30))
        .unwrap()
        .status
        .interval
        .unwrap();
    assert_eq!((interval.started_at, interval.until), (at(1, 2, 0), at(1, 3, 0)));
    // And expires with nobody asking.
    let recorded = fixture.run(at(1, 3, 0), 1);
    assert_eq!(recorded.iter().map(|r| r.event).collect::<Vec<_>>(), [Event::Expired]);
}

#[test]
fn a_hot_pool_skips_the_occurrence_once_across_ticks_and_a_restart() {
    let fixture =
        Fixture::new(scheduled(json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6}})));
    let hot = "a|available|0.10|2026-12-22T07:00:00Z\nb|rate_limited|0.90|2026-12-22T03:00:00Z\n";
    pool(
        &fixture.tokens,
        hot,
        &[
            ("a", 0.3, Some("2026-12-25T07:00:00Z")),
            ("b", 0.72, Some("2026-12-25T07:00:00Z")),
        ],
        at(1, 1, 50),
    );
    let scheduler = fixture.captain();
    // Monday's tick records last week's missed window only.
    scheduler.tick(at(0, 12, 0));
    let now = at(1, 2, 0);
    let skipped = scheduler.tick(now);
    assert_eq!(skipped.len(), 1);
    assert_eq!((skipped[0].event, skipped[0].skip), (Event::Skipped, Some(Skip::Utilization)));
    assert_eq!(
        (skipped[0].occurrence.as_deref(), skipped[0].source.as_str(), skipped[0].at),
        (Some("2026-12-22T02:00:00Z"), "schedule", now)
    );
    assert!(
        skipped[0]
            .reason
            .contains("account b's weekly utilisation is 0.72"),
        "{}",
        skipped[0].reason
    );
    assert!(!fixture.ledger().status(now).unwrap().status.active);

    // The pool cools down. A week of sweeps, each a new process: one skip,
    // no start: an eligible reading between occurrences starts nothing.
    cool_pool(&fixture.tokens, at(1, 2, 5));
    let recorded = fixture.run(at(1, 2, 10), 7 * 24 - 3);
    assert!(recorded.is_empty(), "{recorded:?}");
    assert_eq!(fixture.events(), [Event::Skipped, Event::Skipped]);
    // Next week's occurrence is a new decision, on a fresh cool reading.
    cool_pool(&fixture.tokens, at(8, 1, 50));
    let next = fixture.captain().tick(at(8, 2, 0));
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].event, Event::Started);
    assert_eq!(next[0].occurrence.as_deref(), Some("2026-12-29T02:00:00Z"));
}

#[test]
fn a_gate_without_evidence_skips_once() {
    let gated = json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6}});
    // A captain built without a pool.
    let bare = Fixture::new(scheduled(gated.clone())).without_pool();
    let mut recorded = bare.run(at(1, 0, 0), 6);
    assert_eq!(recorded.len(), 2, "last week's missed window, then the occurrence");
    let last = recorded.pop().unwrap();
    assert_eq!((last.event, last.skip), (Event::Skipped, Some(Skip::NoObservation)));

    // A pool with a `.ranking` but no weekly sidecar.
    let fixture = Fixture::new(scheduled(gated));
    std::fs::create_dir_all(&fixture.tokens).unwrap();
    std::fs::write(fixture.tokens.join(".ranking"), COOL).unwrap();
    let scheduler = fixture.captain();
    let now = at(1, 2, 0);
    assert_eq!(scheduler.tick(now)[0].skip, Some(Skip::NoObservation));
    assert!(scheduler.tick(now + Duration::minutes(10)).is_empty());
    assert!(fixture
        .captain()
        .tick(now + Duration::minutes(20))
        .is_empty());
    assert_eq!(fixture.events(), [Event::Skipped]);
    assert_eq!(fixture.about("2026-12-22T02:00:00Z").unwrap().skip, Some(Skip::NoObservation));
}

#[test]
fn a_stale_sidecar_is_skipped_not_weighed() {
    let fixture =
        Fixture::new(scheduled(json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6}})));
    // A cool pool, probed two hours before the occurrence: the default
    // allows one hour.
    cool_pool(&fixture.tokens, at(1, 0, 0));
    let scheduler = fixture.captain();
    let skipped = scheduler.tick(at(1, 2, 0)).remove(0);
    assert_eq!((skipped.event, skipped.skip), (Event::Skipped, Some(Skip::StaleObservation)));
    assert!(skipped.reason.contains("2h old"), "{}", skipped.reason);
    // Exactly at the bound runs; a minute under it (two hours against 119)
    // is skipped.
    let fresh = Fixture::new(scheduled(
        json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6, "max_age_minutes": 120}}),
    ));
    cool_pool(&fresh.tokens, at(1, 0, 0));
    assert_eq!(fresh.captain().tick(at(1, 2, 0)).remove(0).event, Event::Started);
    let late = Fixture::new(scheduled(
        json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6, "max_age_minutes": 119}}),
    ));
    cool_pool(&late.tokens, at(1, 0, 0));
    let scheduler = late.captain();
    assert_eq!(scheduler.tick(at(1, 2, 0)).remove(0).skip, Some(Skip::StaleObservation));
}

#[test]
fn low_five_hour_usage_without_a_seven_day_reading_is_skipped() {
    let fixture =
        Fixture::new(scheduled(json!({"weekly": "tue 02:00", "gate": {"utilization_below": 0.6}})));
    // `a` is nearly unused on its 5h window but the probe took no 7d reading.
    pool(
        &fixture.tokens,
        "a|available|0.05|2026-12-22T07:00:00Z\nb|available|0.20|2026-12-22T07:00:00Z\n",
        &[("b", 0.5, Some("2026-12-25T07:00:00Z"))],
        at(1, 1, 50),
    );
    let scheduler = fixture.captain();
    let skipped = scheduler.tick(at(1, 2, 0)).remove(0);
    assert_eq!(skipped.skip, Some(Skip::MissingReading));
    assert!(skipped.reason.contains("account a has no weekly reading"), "{}", skipped.reason);
    // One skip across later sweeps, each a new process.
    assert!(fixture.run(at(1, 2, 10), 3).is_empty());
    assert_eq!(fixture.events(), [Event::Skipped], "one skip for the occurrence");

    // Naming the measured account alone makes the pool weighable.
    let named = Fixture::new(scheduled(json!({
        "weekly": "tue 02:00",
        "gate": {"utilization_below": 0.6, "accounts": ["b"]}
    })));
    pool(
        &named.tokens,
        "a|available|0.05|2026-12-22T07:00:00Z\nb|available|0.20|2026-12-22T07:00:00Z\n",
        &[("b", 0.5, Some("2026-12-25T07:00:00Z"))],
        at(1, 1, 50),
    );
    let scheduler = named.captain();
    assert_eq!(scheduler.tick(at(1, 2, 0)).remove(0).event, Event::Started);
}

#[test]
fn a_weekly_reset_is_not_taken_from_the_five_hour_window() {
    let strict = |required: bool| {
        scheduled(json!({
            "weekly": "tue 02:00",
            "gate": {"utilization_below": 0.6, "weekly_reset_required": required}
        }))
    };
    // A valid weekly fraction whose only reset is the 5h one `.ranking`
    // carries: the sidecar has no 7d reset for it.
    let fixture = Fixture::new(strict(true));
    pool(
        &fixture.tokens,
        "a|available|0.10|2026-12-22T07:00:00Z\n",
        &[("a", 0.3, None)],
        at(1, 1, 50),
    );
    let scheduler = fixture.captain();
    let skipped = scheduler.tick(at(1, 2, 0)).remove(0);
    assert_eq!(skipped.skip, Some(Skip::WeeklyReset));
    assert!(
        skipped.reason.contains("account a has no seven-day reset"),
        "{}",
        skipped.reason
    );
    assert!(fixture.run(at(1, 2, 10), 2).is_empty(), "one skip");
    assert_eq!(fixture.about("2026-12-22T02:00:00Z").unwrap().skip, Some(Skip::WeeklyReset));

    // Not required: the same reading runs.
    let lenient = Fixture::new(strict(false));
    pool(
        &lenient.tokens,
        "a|available|0.10|2026-12-22T07:00:00Z\n",
        &[("a", 0.3, None)],
        at(1, 1, 50),
    );
    assert_eq!(lenient.captain().tick(at(1, 2, 0)).remove(0).event, Event::Started);

    // Required, with the reset paired and still ahead: it runs. A reset that
    // has passed is not evidence of this week's window.
    let paired = Fixture::new(strict(true));
    pool(
        &paired.tokens,
        "a|available|0.10|2026-12-22T07:00:00Z\n",
        &[("a", 0.3, Some("2026-12-25T07:00:00Z"))],
        at(1, 1, 50),
    );
    assert_eq!(paired.captain().tick(at(1, 2, 0)).remove(0).event, Event::Started);
    let rolled = Fixture::new(strict(true));
    pool(
        &rolled.tokens,
        "a|exhausted|0.10|2026-12-22T01:00:00Z\n",
        &[("a", 0.3, Some("2026-12-22T01:00:00Z"))],
        at(1, 1, 50),
    );
    let skipped = rolled.captain().tick(at(1, 2, 0)).remove(0);
    assert_eq!(skipped.skip, Some(Skip::WeeklyReset));
    assert!(skipped.reason.contains("passed at 2026-12-22T01:00:00Z"), "{}", skipped.reason);
}

#[test]
fn two_entries_fall_due_on_one_tick_and_decide_in_order() {
    let fixture =
        Fixture::new(scheduled(json!({"weekly": ["tue 02:00", "tue 04:00"], "hours": 1})));
    let scheduler = fixture.captain();
    assert_eq!(scheduler.tick(at(0, 12, 0)).len(), 2, "last week's two, both missed");
    assert_eq!(
        scheduler.tick(at(1, 2, 0))[0].occurrence.as_deref(),
        Some("2026-12-22T02:00:00Z")
    );
    // At four: the first has expired on the way, and the second starts.
    let both: Vec<Event> = scheduler
        .tick(at(1, 4, 0))
        .iter()
        .map(|r| r.event)
        .collect();
    assert_eq!(both, [Event::Expired, Event::Started]);
    assert_eq!(
        fixture.events(),
        [
            Event::Skipped,
            Event::Skipped,
            Event::Started,
            Event::Expired,
            Event::Started
        ]
    );
}

/// Every reload replaces the last read (fail closed): a store that cannot be
/// read, defines a malformed schedule, or no longer defines one at all
/// schedules nothing from that reload on, and a usable read brings the
/// calendar back for an occurrence whose window is still open.
#[test]
fn every_reload_replaces_the_definition_and_an_unusable_one_schedules_nothing() {
    let fixture = Fixture::new(scheduled(tuesday(1)));
    let scheduler = fixture.captain();
    for unusable in [
        Defined::Unreadable("network is unreachable".into()),
        Defined::Invalid("`burst.schedule.weekly` is missing".into()),
        Defined::No,
        manual_only(),
    ] {
        fixture.source.set(unusable.clone());
        scheduler.reload();
        assert_eq!(scheduler.definition(), Some(unusable));
        // Into this week's occurrence: nothing is decided from it.
        assert!(scheduler.tick(at(1, 2, 10)).is_empty());
    }
    assert!(!fixture.ledger().history_path().exists());
    // And back: the occurrence is decided as if nothing happened.
    fixture.source.set(scheduled(tuesday(1)));
    scheduler.reload();
    assert_eq!(scheduler.tick(at(1, 2, 30)).remove(0).event, Event::Started);
}

/// The store reader bridges a forge outage with its cache only while the
/// forge confirmed that cache current within the bound; an older cache, or
/// no read at all, is unreadable.
#[test]
fn a_cached_definition_is_trusted_only_within_its_bound() {
    use crate::fleet_store::fetch::{Freshness, Loaded};
    use crate::fleet_store::FLEET_JSON_PATH;

    let now = at(1, 2, 0);
    let mut doc = crate::fleet_store::test_support::sample_compiled();
    doc["burst"] =
        json!({"overlay": {}, "default_hours": 1, "max_hours": 4, "schedule": tuesday(1)});
    let read = |freshness: Freshness, confirmed: DateTime<Utc>| {
        let mut snapshot = crate::fleet_store::test_support::snapshot_of(
            &[(FLEET_JSON_PATH.to_string(), doc.to_string())].into(),
        );
        snapshot.manifest.confirmed_at = confirmed;
        Ok(Loaded {
            snapshot,
            freshness,
        })
    };
    let cached = || Freshness::Cached {
        why: "the forge did not answer".into(),
    };
    let bound = CACHED_DEFINITION_MAX_AGE;
    // Confirmed live: its age does not matter.
    assert_eq!(
        defined_from_read(read(Freshness::Live { changed: false }, now - Duration::days(9)), now),
        scheduled(tuesday(1))
    );
    // Cached, up to the bound: still the calendar.
    assert_eq!(defined_from_read(read(cached(), now - bound), now), scheduled(tuesday(1)));
    // Cached, past it: unreadable, so nothing is scheduled from it.
    assert!(matches!(
        defined_from_read(read(cached(), now - bound - Duration::seconds(1)), now),
        Defined::Unreadable(why) if why.contains("last confirmed current")
    ));
    // Cached, confirmed in the future (the clock stepped back): its age is
    // unknown, so it is not trusted.
    assert!(matches!(
        defined_from_read(read(cached(), now + Duration::seconds(1)), now),
        Defined::Unreadable(why) if why.contains("in the future")
    ));
    // Confirmed live: a future confirmation does not matter either.
    assert_eq!(
        defined_from_read(read(Freshness::Live { changed: false }, now + Duration::days(1)), now),
        scheduled(tuesday(1))
    );
    // No read at all.
    assert!(matches!(
        defined_from_read(Err(anyhow::anyhow!("no cache")), now),
        Defined::Unreadable(why) if why.contains("no cache")
    ));
}

#[test]
fn the_definition_source_reads_the_store_through_the_production_fetch() {
    use crate::fleet_store::fetch::Policy;
    use crate::fleet_store::test_support::{location, FakeForge};
    use crate::fleet_store::FLEET_JSON_PATH;

    // `defined_in` is what a snapshot yields, from a fetch into a real cache.
    let tmp = TempDir::new().unwrap();
    let mut doc = crate::fleet_store::test_support::sample_compiled();
    doc["burst"] =
        json!({"overlay": {}, "default_hours": 1, "max_hours": 4, "schedule": tuesday(2)});
    let files = [(FLEET_JSON_PATH.to_string(), doc.to_string())].into();
    let forge = FakeForge::new(files);
    let loaded = crate::fleet_store::fetch::load(
        &forge,
        &tmp.path().join("cache"),
        &location(),
        Policy::AllowStale,
        Utc::now(),
    )
    .unwrap();
    assert_eq!(defined_in(&loaded.snapshot), scheduled(tuesday(2)));
    // A store whose document is broken is refused by its reader, and the
    // reason travels.
    let broken = crate::fleet_store::test_support::snapshot_of(
        &[(FLEET_JSON_PATH.to_string(), "{".to_string())].into(),
    );
    assert!(matches!(defined_in(&broken), Defined::Invalid(why) if why.contains("not valid JSON")));
}
