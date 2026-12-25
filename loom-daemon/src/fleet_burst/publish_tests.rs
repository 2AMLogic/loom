//! The captain's burst publisher (#17558): what its answers carry, read from
//! the ledger and the store's cached definition through the production
//! readers.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Duration, TimeZone as _, Utc};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::*;
use crate::fleet_burst::{ledger_dir, Event, Request, HISTORY_FILE};
use crate::fleet_store::burst::Definition;
use crate::fleet_store::fetch::Policy;
use crate::fleet_store::test_support::{location, sample_compiled, FakeForge};
use crate::fleet_store::FLEET_JSON_PATH;

/// `09:00` UTC on the test day.
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap()
}

fn request(reason: &str) -> Request {
    Request::new("alice", "manual", reason).unwrap()
}

/// The bounds a `burst on` is held to; the overlay comes from the store.
fn bounds() -> Definition {
    Definition {
        overlay: json!({}),
        default_length: Duration::hours(1),
        max_length: Duration::hours(4),
        schedule: None,
    }
}

/// The store's overlay: a stronger model mix.
fn overlay() -> Value {
    json!({"autonomous": {"modelFallback": {"enabled": true}}})
}

/// A fleet: its store on a fake forge, fetched into this captain's snapshot
/// cache, and the captain's loom dir for the ledger.
struct Fleet {
    tmp: TempDir,
    _forge: FakeForge,
}

impl Fleet {
    /// The sample compiled store with `burst` set to `block`, cached.
    fn new(burst: Option<Value>) -> Self {
        let tmp = TempDir::new().unwrap();
        let mut doc = sample_compiled();
        if let Some(burst) = burst {
            doc["burst"] = burst;
        }
        let files: BTreeMap<String, String> =
            [(FLEET_JSON_PATH.to_string(), serde_json::to_string_pretty(&doc).unwrap())].into();
        let forge = FakeForge::new(files);
        fetch::load(&forge, &tmp.path().join("cache"), &location(), Policy::AllowStale, start())
            .unwrap();
        Self { tmp, _forge: forge }
    }

    /// A store whose burst lays a stronger model mix over the fleet.
    fn defined() -> Self {
        Self::new(Some(json!({
            "overlay": overlay(),
            "default_hours": 1,
            "max_hours": 4
        })))
    }

    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cache")
    }

    fn loom_dir(&self) -> PathBuf {
        self.tmp.path().join("loom")
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(ledger_dir(&self.loom_dir(), &location()).unwrap())
    }

    fn publisher(&self) -> Publisher {
        Publisher::new(self.ledger(), self.cache(), location())
    }
}

#[test]
fn with_no_interval_running_nothing_is_published_and_nothing_is_written() {
    let fleet = Fleet::defined();
    assert_eq!(fleet.publisher().current(start()), None);
    assert!(!fleet.loom_dir().exists(), "a read with nothing running creates no ledger");
}

#[test]
fn a_running_interval_publishes_its_overlay_and_deadline_until_it_ends() {
    let fleet = Fleet::defined();
    let ledger = fleet.ledger();
    let decision = ledger
        .on(&bounds(), &request("use the weekly quota"), None, start())
        .unwrap();
    let interval = decision.status.interval.unwrap();

    let publisher = fleet.publisher();
    let published = publisher.current(start() + Duration::minutes(30)).unwrap();
    assert_eq!(published.interval, interval.id);
    assert_eq!(published.until, interval.until);
    assert_eq!(published.overlay, overlay(), "the store's overlay, not the ledger's");

    // An extension moves the deadline every answer carries.
    ledger
        .on(
            &bounds(),
            &request("longer"),
            Some(Duration::minutes(90)),
            start() + Duration::minutes(10),
        )
        .unwrap();
    let extended = publisher.current(start() + Duration::minutes(20)).unwrap();
    assert_eq!(extended.interval, interval.id);
    assert_eq!(extended.until, start() + Duration::minutes(100));
    assert_eq!(extended.overlay, overlay());

    // A manual stop ends it for the next answer.
    ledger
        .off(&request("done"), start() + Duration::minutes(30))
        .unwrap();
    assert_eq!(publisher.current(start() + Duration::minutes(31)), None);

    // So does the deadline, with no command at all: the captain's own read
    // is what writes the expiry down.
    let second = Fleet::defined();
    second
        .ledger()
        .on(&bounds(), &request("again"), None, start())
        .unwrap();
    let publisher = second.publisher();
    assert!(publisher.current(start() + Duration::minutes(59)).is_some());
    assert_eq!(publisher.current(start() + Duration::hours(1)), None);
    assert_eq!(second.ledger().history().unwrap().last().unwrap().event, Event::Expired);
}

/// Nothing is laid over a fleet whose overlay is unknown: a running interval
/// with no readable definition publishes nothing, and says why once per cause.
#[test]
fn an_unreadable_definition_or_history_publishes_nothing_once_per_cause() {
    let fleet = Fleet::defined();
    fleet
        .ledger()
        .on(&bounds(), &request("quota"), None, start())
        .unwrap();
    let publisher = fleet.publisher();
    std::fs::remove_dir_all(fleet.cache()).unwrap();

    let logs = crate::test_log_capture::capture_logs(|| {
        assert_eq!(publisher.current(start() + Duration::minutes(1)), None);
        assert_eq!(publisher.current(start() + Duration::minutes(2)), None);
    });
    let warnings: Vec<_> = logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .collect();
    assert_eq!(warnings.len(), 1, "{logs:?}");
    assert!(warnings[0].1.contains("defines none"), "{logs:?}");

    // A history that cannot be read is the same kind of nothing.
    let broken = Fleet::new(None);
    let dir = ledger_dir(&broken.loom_dir(), &location()).unwrap();
    std::fs::create_dir_all(dir.join(HISTORY_FILE)).unwrap();
    let logs = crate::test_log_capture::capture_logs(|| {
        assert_eq!(broken.publisher().current(start()), None);
    });
    assert!(
        logs.iter()
            .any(|(level, message)| *level == log::Level::Warn
                && message.contains("cannot read the burst history")),
        "{logs:?}"
    );
}

#[test]
fn a_workspace_without_a_fleet_store_has_no_publisher() {
    let tmp = TempDir::new().unwrap();
    let none = Publisher::for_workspace(&json!({}), tmp.path(), &|_| None).unwrap();
    assert!(none.is_none());
    let env =
        Publisher::for_workspace(&json!({"fleet": {"repo": "acme/fleet"}}), tmp.path(), &|_| None)
            .unwrap();
    assert!(env.is_some(), "`fleet.repo` names the fleet");
    assert!(Publisher::for_workspace(
        &json!({"fleet": {"repo": "not a repo"}}),
        tmp.path(),
        &|_| None
    )
    .is_err());
}
