//! The captain's burst ledger (#17557), under a controlled clock. A
//! "restart" is a new [`Ledger`] over the same directory: the ledger keeps
//! nothing in memory, so that is all a new process is.

#![allow(clippy::unwrap_used)]

use chrono::TimeZone as _;
use serde_json::json;
use tempfile::TempDir;

use super::*;

/// `hh:mm` UTC on the test day.
fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, hour, minute, 0).unwrap()
}

fn definition(default_hours: i64, max_hours: i64) -> Definition {
    Definition {
        overlay: json!({"autonomous": {"modelFallback": {"enabled": true}}}),
        default_length: Duration::hours(default_hours),
        max_length: Duration::hours(max_hours),
        schedule: None,
    }
}

fn request(by: &str, reason: &str) -> Request {
    Request::new(by, SOURCE_MANUAL, reason).unwrap()
}

fn events(ledger: &Ledger) -> Vec<Event> {
    ledger.history().unwrap().iter().map(|r| r.event).collect()
}

fn count(ledger: &Ledger, event: Event) -> usize {
    events(ledger).iter().filter(|e| **e == event).count()
}

#[test]
fn an_omitted_length_starts_one_interval_of_the_configured_default() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    assert!(!ledger.status(at(8, 0)).unwrap().status.active);
    assert!(!dir.path().join(HISTORY_FILE).exists(), "a read creates nothing");

    let decision = ledger
        .on(&definition(1, 4), &request("alice", "use the weekly quota"), None, at(9, 0))
        .unwrap();
    assert_eq!(decision.outcome, Outcome::Started);
    let interval = decision.status.interval.unwrap();
    assert_eq!(interval.started_at, at(9, 0));
    assert_eq!(interval.until, at(10, 0));
    assert_eq!(
        (interval.by.as_str(), interval.source.as_str(), interval.reason.as_str()),
        ("alice", "manual", "use the weekly quota")
    );
    assert_eq!(decision.recorded.len(), 1);
    assert_eq!(decision.recorded[0].requested_seconds, Some(3600));

    // An explicit length is used as given.
    let other = TempDir::new().unwrap();
    let explicit = Ledger::new(other.path())
        .on(
            &definition(1, 4),
            &request("alice", "longer"),
            Some(Duration::minutes(150)),
            at(9, 0),
        )
        .unwrap();
    assert_eq!(explicit.status.interval.unwrap().until, at(11, 30));
}

#[test]
fn a_restart_before_the_deadline_reads_the_original_start_and_deadline() {
    let dir = TempDir::new().unwrap();
    Ledger::new(dir.path())
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();

    let restarted = Ledger::new(dir.path());
    let status = restarted.status(at(9, 45)).unwrap().status;
    assert!(status.active);
    let interval = status.interval.unwrap();
    assert_eq!((interval.started_at, interval.until), (at(9, 0), at(10, 0)));
    assert_eq!(events(&restarted), vec![Event::Started]);
}

#[test]
fn the_interval_is_over_at_exactly_its_deadline_with_no_off() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    ledger
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();
    let last_second = at(10, 0) - Duration::seconds(1);
    assert!(ledger.status(last_second).unwrap().status.active);

    let observed = ledger.status(at(10, 0)).unwrap();
    assert!(!observed.status.active);
    assert_eq!(observed.status.interval, None);
    let ended = observed.status.last_ended.unwrap().ended.unwrap();
    assert_eq!((ended.cause, ended.at), (EndCause::Expired, at(10, 0)));
    assert_eq!(observed.recorded.len(), 1);
    assert_eq!(observed.recorded[0].event, Event::Expired);
}

#[test]
fn a_restart_after_the_deadline_reads_inactive_twice_and_records_one_expiry() {
    let dir = TempDir::new().unwrap();
    // The captain starts a burst and is stopped before it expires.
    Ledger::new(dir.path())
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();

    // It comes back after the deadline. Both reads say inactive.
    let restarted = Ledger::new(dir.path());
    let first = restarted.status(at(10, 20)).unwrap();
    let second = restarted.status(at(10, 25)).unwrap();
    assert!(!first.status.active && !second.status.active);
    assert_eq!(first.recorded.len(), 1, "the first read writes the expiry down");
    assert!(second.recorded.is_empty(), "the second finds it written");
    assert_eq!(events(&restarted), vec![Event::Started, Event::Expired]);

    let expiry = &restarted.history().unwrap()[1];
    assert_eq!(expiry.at, at(10, 0), "it took effect at the deadline");
    assert_eq!(expiry.recorded_at, Some(at(10, 20)));
    assert_eq!((expiry.by.as_str(), expiry.source.as_str()), ("captain", "deadline"));
    assert_eq!(expiry.interval, restarted.history().unwrap()[0].interval);

    // Another restart, and a clock set back before the deadline, change nothing.
    let again = Ledger::new(dir.path());
    assert!(
        !again.status(at(9, 30)).unwrap().status.active,
        "an ended interval never revives"
    );
    assert_eq!(count(&again, Event::Expired), 1);
}

#[test]
fn concurrent_readers_after_the_deadline_record_the_expiry_once() {
    let dir = TempDir::new().unwrap();
    Ledger::new(dir.path())
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let (path, barrier) = (dir.path().to_path_buf(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                Ledger::new(path).status(at(11, 0)).unwrap()
            })
        })
        .collect();
    let recorded: usize = readers
        .into_iter()
        .map(|r| {
            let observed = r.join().unwrap();
            assert!(!observed.status.active);
            observed.recorded.len()
        })
        .sum();
    assert_eq!(recorded, 1);
    assert_eq!(count(&Ledger::new(dir.path()), Event::Expired), 1);
}

#[test]
fn a_second_on_extends_the_active_interval_and_records_it() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 4);
    ledger
        .on(&definition, &request("alice", "quota"), None, at(9, 0))
        .unwrap();

    // Half an hour in, the default hour from now ends at 10:30.
    let extended = ledger
        .on(&definition, &request("bob", "builds still queued"), None, at(9, 30))
        .unwrap();
    assert_eq!(
        extended.outcome,
        Outcome::Extended {
            previous_until: at(10, 0)
        }
    );
    let interval = extended.status.interval.unwrap();
    assert_eq!(interval.started_at, at(9, 0), "the interval keeps its start");
    assert_eq!(interval.until, at(10, 30));
    assert_eq!(
        (interval.by.as_str(), interval.reason.as_str()),
        ("alice", "quota"),
        "and who started it, and why"
    );
    assert_eq!(interval.extensions.len(), 1);
    let extension = &interval.extensions[0];
    assert_eq!(
        (extension.by.as_str(), extension.reason.as_str(), extension.at),
        ("bob", "builds still queued", at(9, 30))
    );
    assert_eq!((extension.previous_until, extension.until), (at(10, 0), at(10, 30)));

    let history = ledger.history().unwrap();
    assert_eq!(events(&ledger), vec![Event::Started, Event::Extended]);
    assert_eq!(history[1].interval, history[0].interval, "one interval, not a second");
    assert_eq!(history[1].previous_until, Some(at(10, 0)));
    assert_eq!(history[1].until, Some(at(10, 30)));
    assert!(ledger.status(at(10, 15)).unwrap().status.active);
    assert!(!ledger.status(at(10, 30)).unwrap().status.active);
}

#[test]
fn an_extension_to_the_maximum_is_accepted_and_one_past_it_is_refused() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 2);
    ledger
        .on(&definition, &request("alice", "quota"), None, at(9, 0))
        .unwrap();

    // 09:30 + 1h30m ends at 11:00: two hours from the start, the maximum.
    let to_max = ledger
        .on(
            &definition,
            &request("alice", "to the limit"),
            Some(Duration::minutes(90)),
            at(9, 30),
        )
        .unwrap();
    assert_eq!(
        to_max.outcome,
        Outcome::Extended {
            previous_until: at(10, 0)
        }
    );
    assert_eq!(to_max.status.interval.as_ref().unwrap().until, at(11, 0));

    // Any later deadline passes the bound, even one short of `max` from now.
    let past = ledger
        .on(
            &definition,
            &request("mallory", "a bit more"),
            Some(Duration::minutes(91)),
            at(9, 30),
        )
        .unwrap();
    assert_eq!(past.outcome, Outcome::Refused(Refusal::OverMaximum));
    let interval = past.status.interval.unwrap();
    assert_eq!((interval.started_at, interval.until), (at(9, 0), at(11, 0)));
    assert_eq!(interval.extensions.len(), 1, "no extension was added");

    assert_eq!(events(&ledger), vec![Event::Started, Event::Extended, Event::Refused]);
    let refusal = ledger.history().unwrap().pop().unwrap();
    assert_eq!(refusal.refusal, Some(Refusal::OverMaximum));
    assert_eq!((refusal.by.as_str(), refusal.reason.as_str()), ("mallory", "a bit more"));
    assert_eq!(refusal.requested_seconds, Some(91 * 60));
    assert_eq!(refusal.at, at(9, 30));
    assert_eq!(refusal.until, Some(at(11, 0)), "it names the deadline that stands");
    assert_eq!(refusal.previous_until, None);
}

#[test]
fn a_start_longer_than_the_maximum_is_refused_and_nothing_starts() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let refused = ledger
        .on(
            &definition(1, 2),
            &request("alice", "all day"),
            Some(Duration::hours(3)),
            at(9, 0),
        )
        .unwrap();
    assert_eq!(refused.outcome, Outcome::Refused(Refusal::OverMaximum));
    assert!(!refused.status.active);
    assert_eq!(refused.status.last_ended, None);
    assert_eq!(events(&ledger), vec![Event::Refused]);
    assert_eq!(ledger.history().unwrap()[0].interval, None);

    // Exactly the maximum starts.
    let started = ledger
        .on(
            &definition(1, 2),
            &request("alice", "two hours"),
            Some(Duration::hours(2)),
            at(9, 0),
        )
        .unwrap();
    assert_eq!(started.outcome, Outcome::Started);
    assert_eq!(started.status.interval.unwrap().until, at(11, 0));
}

#[test]
fn an_on_that_would_not_move_the_deadline_later_is_refused() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 4);
    ledger
        .on(&definition, &request("alice", "quota"), Some(Duration::hours(3)), at(9, 0))
        .unwrap();
    for (length, clock) in [
        (Duration::hours(1), at(9, 30)), // earlier than 12:00
        (Duration::hours(3), at(9, 0)),  // the same request again, the same instant
    ] {
        let refused = ledger
            .on(&definition, &request("bob", "again"), Some(length), clock)
            .unwrap();
        assert_eq!(refused.outcome, Outcome::Refused(Refusal::NotLater));
        assert_eq!(refused.status.interval.unwrap().until, at(12, 0), "never shortened");
    }
    assert_eq!(count(&ledger, Event::Extended), 0);
    assert_eq!(count(&ledger, Event::Refused), 2);

    // A length that is not above zero is refused before anything else.
    let refused = ledger
        .on(&definition, &request("bob", "zero"), Some(Duration::zero()), at(9, 30))
        .unwrap();
    assert_eq!(refused.outcome, Outcome::Refused(Refusal::InvalidLength));
}

#[test]
fn off_ends_the_interval_and_nothing_brings_it_back() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    ledger
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();

    let stopped = ledger
        .off(&request("bob", "pools are busy"), at(9, 20))
        .unwrap();
    assert_eq!(stopped.outcome, Outcome::Stopped);
    assert!(!stopped.status.active);
    let last = stopped.status.last_ended.unwrap();
    let ended = last.ended.unwrap();
    assert_eq!((ended.cause, ended.at), (EndCause::Stopped, at(9, 20)));
    assert_eq!((ended.by.as_str(), ended.reason.as_str()), ("bob", "pools are busy"));
    assert_eq!(last.until, at(10, 0), "the deadline it had is kept for the record");

    // Before the old deadline, after it, and after a restart: still ended,
    // and the passed deadline adds no expiry to a stopped interval.
    for clock in [at(9, 21), at(10, 0), at(12, 0)] {
        assert!(!Ledger::new(dir.path()).status(clock).unwrap().status.active);
    }
    assert_eq!(events(&ledger), vec![Event::Started, Event::Stopped]);

    // A second off has nothing to end and records nothing.
    let again = ledger.off(&request("bob", "twice"), at(9, 25)).unwrap();
    assert_eq!(again.outcome, Outcome::NotActive);
    assert!(again.recorded.is_empty());
    assert_eq!(events(&ledger), vec![Event::Started, Event::Stopped]);
}

#[test]
fn an_on_after_the_deadline_records_the_expiry_then_starts_a_new_interval() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 4);
    let first = ledger
        .on(&definition, &request("alice", "monday"), None, at(9, 0))
        .unwrap();
    let second = ledger
        .on(&definition, &request("alice", "again"), None, at(13, 0))
        .unwrap();
    assert_eq!(second.outcome, Outcome::Started, "not an extension of an expired interval");
    assert_eq!(
        second.recorded.iter().map(|r| r.event).collect::<Vec<_>>(),
        vec![Event::Expired, Event::Started]
    );
    let (first, second) = (first.status.interval.unwrap(), second.status.interval.unwrap());
    assert_ne!(first.id, second.id);
    assert_eq!((second.started_at, second.until), (at(13, 0), at(14, 0)));
    assert!(second.extensions.is_empty());

    // An off at or after a deadline finds the interval already expired.
    let late = ledger.off(&request("bob", "too late"), at(14, 0)).unwrap();
    assert_eq!(late.outcome, Outcome::NotActive);
    assert_eq!(
        events(&ledger),
        vec![
            Event::Started,
            Event::Expired,
            Event::Started,
            Event::Expired
        ]
    );
    let seqs: Vec<u64> = ledger.history().unwrap().iter().map(|r| r.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
}

#[test]
fn the_history_only_ever_grows() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 2);
    let path = ledger.history_path();
    let mut before = Vec::new();
    let mut step = |act: &dyn Fn()| {
        act();
        let after = std::fs::read(&path).unwrap();
        assert!(after.len() > before.len(), "each decision appends");
        assert!(after.starts_with(&before), "and rewrites nothing before it");
        before = after;
    };
    step(&|| {
        drop(
            ledger
                .on(&definition, &request("a", "start"), None, at(9, 0))
                .unwrap(),
        )
    });
    step(&|| {
        drop(
            ledger
                .on(&definition, &request("a", "more"), None, at(9, 30))
                .unwrap(),
        )
    });
    step(&|| {
        drop(
            ledger
                .on(&definition, &request("a", "too much"), Some(Duration::hours(2)), at(9, 40))
                .unwrap(),
        );
    });
    step(&|| drop(ledger.off(&request("a", "enough"), at(9, 50)).unwrap()));
    step(&|| {
        drop(
            ledger
                .on(&definition, &request("a", "second"), None, at(11, 0))
                .unwrap(),
        )
    });
    step(&|| drop(ledger.status(at(12, 0)).unwrap()));
    assert_eq!(
        events(&ledger),
        vec![
            Event::Started,
            Event::Extended,
            Event::Refused,
            Event::Stopped,
            Event::Started,
            Event::Expired
        ]
    );
    // One JSON object per line, each with the time, who, through what and why.
    for line in String::from_utf8(before).unwrap().lines() {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        for key in ["seq", "event", "at", "by", "source", "reason"] {
            assert!(!record[key].is_null(), "{key} in {line}");
        }
    }
}

#[test]
fn a_line_cut_short_is_skipped_and_the_next_record_starts_a_fresh_line() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let definition = definition(1, 4);
    ledger
        .on(&definition, &request("alice", "quota"), None, at(9, 0))
        .unwrap();
    // A crash mid-append: half a record and no newline.
    let mut text = std::fs::read_to_string(ledger.history_path()).unwrap();
    text.push_str(r#"{"seq":2,"event":"stopped","at":"2026-12-21T09:1"#);
    std::fs::write(ledger.history_path(), &text).unwrap();

    let status = ledger.status(at(9, 30)).unwrap().status;
    assert!(status.active, "the half-written stop never happened");
    assert_eq!(status.interval.unwrap().until, at(10, 0));

    ledger
        .off(&request("bob", "now for real"), at(9, 40))
        .unwrap();
    assert_eq!(events(&ledger), vec![Event::Started, Event::Stopped]);
    assert!(!ledger.status(at(9, 41)).unwrap().status.active);
}

#[test]
fn records_of_a_later_version_are_carried_and_ignored() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    ledger
        .on(&definition(1, 4), &request("alice", "quota"), None, at(9, 0))
        .unwrap();
    let mut text = std::fs::read_to_string(ledger.history_path()).unwrap();
    text.push_str(
        "{\"seq\":2,\"event\":\"deferred\",\"at\":\"2026-12-21T09:05:00Z\",\"by\":\"captain\",\
         \"source\":\"schedule\",\"reason\":\"gate\",\"occurrence\":\"w51\"}\n",
    );
    std::fs::write(ledger.history_path(), &text).unwrap();

    assert_eq!(events(&ledger), vec![Event::Started, Event::Unknown]);
    assert!(ledger.status(at(9, 30)).unwrap().status.active);
    let stopped = ledger.off(&request("bob", "done"), at(9, 40)).unwrap();
    assert_eq!(stopped.recorded[0].seq, 3, "numbering continues past it");
    // A record this version knows, with fields it does not, still reads.
    let mut text = std::fs::read_to_string(ledger.history_path()).unwrap();
    text.push_str(
        "{\"seq\":4,\"event\":\"skipped\",\"at\":\"2026-12-21T09:50:00Z\",\"by\":\"captain\",\
         \"source\":\"schedule\",\"reason\":\"gate\",\"occurrence\":\"w52\",\"skip\":\"cooldown\",\
         \"later\":\"field\"}\n",
    );
    std::fs::write(ledger.history_path(), &text).unwrap();
    let skipped = ledger.history().unwrap().pop().unwrap();
    assert_eq!((skipped.event, skipped.skip), (Event::Skipped, Some(Skip::Cooldown)));
    assert_eq!(skipped.occurrence.as_deref(), Some("w52"));
    assert!(!ledger.status(at(9, 55)).unwrap().status.active);
}

#[test]
fn a_refusal_decided_outside_the_ledger_is_recorded_and_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let ledger = Ledger::new(dir.path());
    let refused = ledger
        .refuse(&request("alice", "quota"), Refusal::NoDefinition, None, at(9, 0))
        .unwrap();
    assert_eq!(refused.outcome, Outcome::Refused(Refusal::NoDefinition));
    assert!(!refused.status.active);
    assert_eq!(refused.status.last_ended, None);
    let record = &ledger.history().unwrap()[0];
    assert_eq!((record.event, record.refusal), (Event::Refused, Some(Refusal::NoDefinition)));
    assert_eq!((record.interval.as_ref(), record.requested_seconds), (None, None));
}

#[test]
fn a_request_names_who_and_why_on_one_line() {
    assert!(Request::new("alice", SOURCE_MANUAL, "  use the quota  ").is_ok());
    assert_eq!(request("  alice ", " why ").by, "alice");
    for (by, reason, names) in [
        ("", "why", "by must not be empty"),
        ("alice", "   ", "reason must not be empty"),
        ("alice", "one\ntwo", "reason must be one line"),
        ("al\tice", "why", "by must be one line"),
    ] {
        let error = Request::new(by, SOURCE_MANUAL, reason).unwrap_err();
        assert!(error.contains(names), "{error}");
    }
    let long = "x".repeat(MAX_REASON_CHARS + 1);
    assert!(Request::new("alice", SOURCE_MANUAL, &long).is_err());
    assert!(Request::new("alice", SOURCE_MANUAL, &long[1..]).is_ok());
    assert!(Request::new(&"x".repeat(MAX_ACTOR_CHARS + 1), SOURCE_MANUAL, "why").is_err());
}

#[test]
fn the_ledger_is_keyed_by_the_fleet_store() {
    let loom = Path::new("/var/loom");
    let store = |repo: &str| StoreLocation {
        repo: repo.to_string(),
        reference: "main".to_string(),
    };
    assert_eq!(
        ledger_dir(loom, &store("acme/fleet")).unwrap(),
        Path::new("/var/loom/fleet-burst/acme/fleet")
    );
    for bad in ["acme", "../fleet", "acme/..", "acme/.", "/fleet", "acme/"] {
        assert!(ledger_dir(loom, &store(bad)).is_err(), "{bad}");
    }
}

mod spans {
    use super::schedule::{entry, occurrence};
    use super::*;
    use crate::fleet_burst::telemetry::{emit, span, KEYS};
    use crate::observability::ops::capture::capture;
    use crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS;
    use chrono::Weekday;

    /// One of each edge: started, extended, refused, stopped, started,
    /// expired, then a scheduled occurrence refused, started, expired and
    /// skipped.
    fn every_edge() -> Vec<Record> {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = definition(1, 2);
        ledger
            .on(&definition, &request("alice", "start"), None, at(9, 0))
            .unwrap();
        ledger
            .on(&definition, &request("bob", "more"), None, at(9, 30))
            .unwrap();
        ledger
            .on(&definition, &request("bob", "too much"), Some(Duration::hours(2)), at(9, 40))
            .unwrap();
        ledger.off(&request("carol", "enough"), at(9, 50)).unwrap();
        ledger
            .on(&definition, &request("alice", "second"), None, at(11, 0))
            .unwrap();
        ledger.status(at(12, 30)).unwrap();
        // A scheduled occurrence three ways (#17559): refused past the
        // store's maximum (3h over 2h), started, and skipped behind a
        // cooldown once the one before it expired.
        let never = |_: &Gate| Verdict::Run;
        let scheduled = |hour: u32, length, cooldown| Schedule {
            weekly: vec![entry(Weekday::Mon, hour * 60)],
            length,
            cooldown,
            gate: None,
        };
        for (schedule, at) in [
            // Refused: three hours over the two-hour maximum.
            (scheduled(13, Duration::hours(3), Duration::zero()), at(13, 0)),
            // Started, for an hour.
            (scheduled(14, Duration::hours(1), Duration::zero()), at(14, 0)),
            // Skipped: the one before it expired this very minute, inside
            // its cooldown.
            (scheduled(15, Duration::hours(1), Duration::hours(48)), at(15, 0)),
        ] {
            ledger
                .schedule(Duration::hours(2), &occurrence(&schedule, at), &never, at)
                .unwrap()
                .unwrap();
        }
        ledger.history().unwrap()
    }

    #[test]
    fn every_record_is_one_span_with_who_through_what_when_and_why() {
        let records = every_edge();
        let ((), captured) = capture(|| emit(&records));
        assert_eq!(captured.spans.len(), records.len());
        let attr = |i: usize, key: &str| captured.spans[i].attributes.get(key).cloned();
        let text = |i: usize, key: &str| attr(i, key).unwrap_or_default();

        for (span, record) in captured.spans.iter().zip(&records) {
            assert_eq!(span.name.as_str(), "loom.burst");
            assert_eq!(span.parent_span_id, None);
            assert_eq!((span.started_at, span.ended_at), (record.at, record.at));
            assert!(span.validate().is_ok());
            // Nothing the export bound would drop.
            assert_eq!(span.clone().bounded().attributes, span.attributes);
        }
        let events: Vec<String> = (0..records.len())
            .map(|i| text(i, "loom.burst.event"))
            .collect();
        assert_eq!(
            events,
            [
                "started", "extended", "refused", "stopped", "started", "expired", "refused",
                "started", "expired", "skipped",
            ]
        );

        // The start.
        assert_eq!(text(0, "loom.burst.by"), "alice");
        assert_eq!(text(0, "loom.burst.source"), "manual");
        assert_eq!(text(0, "loom.burst.reason"), "start");
        assert_eq!(text(0, "loom.burst.started_at"), "2026-12-21T09:00:00Z");
        assert_eq!(text(0, "loom.burst.until"), "2026-12-21T10:00:00Z");
        assert_eq!(text(0, "loom.burst.requested_s"), "3600");
        // The extension names the deadline it replaced.
        assert_eq!(text(1, "loom.burst.previous_until"), "2026-12-21T10:00:00Z");
        assert_eq!(text(1, "loom.burst.until"), "2026-12-21T10:30:00Z");
        assert_eq!(text(1, "loom.burst.interval"), text(0, "loom.burst.interval"));
        // The refusal names why, and the deadline that stands.
        assert_eq!(text(2, "loom.burst.refusal"), "over_maximum");
        assert_eq!(text(2, "loom.burst.until"), "2026-12-21T10:30:00Z");
        assert_eq!(attr(0, "loom.burst.refusal"), None);
        // The manual stop.
        assert_eq!(
            (text(3, "loom.burst.by"), text(3, "loom.burst.reason")),
            ("carol".into(), "enough".into())
        );
        // The expiry: stamped at the deadline, recorded later.
        assert_eq!(captured.spans[5].started_at, at(12, 0));
        assert_eq!(text(5, "loom.burst.source"), "deadline");
        assert_eq!(text(5, "loom.burst.recorded_at"), "2026-12-21T12:30:00Z");
        assert_ne!(text(5, "loom.burst.interval"), text(0, "loom.burst.interval"));
        // The calendar's records name the occurrence each decides, and the
        // scheduled interval's expiry names it too.
        for i in [6, 7, 8, 9] {
            assert!(text(i, "loom.burst.occurrence").starts_with("2026-12-21T1"), "{i}");
        }
        for i in [6, 7, 9] {
            assert_eq!(text(i, "loom.burst.source"), "schedule");
        }
        assert_eq!(text(8, "loom.burst.event"), "expired");
        assert_eq!(text(6, "loom.burst.occurrence"), "2026-12-21T13:00:00Z");
        assert_eq!(text(6, "loom.burst.refusal"), "over_maximum");
        assert_eq!(attr(6, "loom.burst.interval"), None, "nothing was running");
        assert_eq!(text(7, "loom.burst.occurrence"), "2026-12-21T14:00:00Z");
        assert_eq!(text(7, "loom.burst.until"), "2026-12-21T15:00:00Z");
        assert_eq!(text(7, "loom.burst.reason"), "scheduled: every mon 14:00 UTC");
        // The scheduled interval's expiry carries its occurrence too.
        assert_eq!(text(8, "loom.burst.occurrence"), "2026-12-21T14:00:00Z");
        assert_eq!(text(9, "loom.burst.event"), "skipped");
        assert_eq!(text(9, "loom.burst.skip"), "cooldown");
        assert_eq!(text(9, "loom.burst.occurrence"), "2026-12-21T15:00:00Z");
        for i in 0..10 {
            assert_eq!(
                attr(i, "loom.burst.skip"),
                if i == 9 {
                    Some("cooldown".into())
                } else {
                    None
                },
                "{i}"
            );
        }

        // Each span is its own trace.
        let mut traces: Vec<_> = captured
            .spans
            .iter()
            .map(|s| s.context.trace_id.clone())
            .collect();
        traces.dedup();
        assert_eq!(traces.len(), records.len());
    }

    #[test]
    fn every_attribute_key_is_on_the_export_allowlist() {
        let emitted: std::collections::BTreeSet<String> = every_edge()
            .iter()
            .flat_map(|r| span(r).attributes.into_keys())
            .filter(|k| k.starts_with("loom.burst."))
            .collect();
        for key in KEYS {
            assert!(OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key} is dropped at export");
            assert!(emitted.contains(key), "{key} is listed but never emitted");
        }
        assert_eq!(emitted.len(), KEYS.len(), "an emitted key is missing from KEYS: {emitted:?}");
    }

    #[test]
    fn the_collector_keeps_every_burst_attribute() {
        const CONFIG: &str = include_str!("../../../defaults/observability/collector/config.yaml");
        let keep = CONFIG
            .lines()
            .find(|l| l.contains("keep_keys(attributes, [") && l.contains("\"loom.burst.event\""))
            .expect("the collector's span keep_keys line");
        for key in KEYS {
            assert!(keep.contains(&format!("\"{key}\"")), "the collector drops {key}");
        }
    }

    #[test]
    fn a_long_reason_is_cut_to_the_export_bound_on_a_character_boundary() {
        let dir = TempDir::new().unwrap();
        let reason = "é".repeat(MAX_REASON_CHARS);
        let decision = Ledger::new(dir.path())
            .on(&definition(1, 4), &request("alice", &reason), None, at(9, 0))
            .unwrap();
        assert_eq!(decision.recorded[0].reason, reason, "the history keeps it whole");
        let exported = span(&decision.recorded[0]).bounded();
        let kept = &exported.attributes["loom.burst.reason"];
        assert_eq!(kept.len(), 256);
        assert!(reason.starts_with(kept.as_str()));
    }
}

/// The calendar (#17559) against the ledger, under a controlled clock: the
/// occurrences are Tuesday 2026-12-22 02:00 onward.
mod schedule {
    use super::*;
    use crate::fleet_burst::{due, weigh, Occurrence, Verdict};
    use crate::fleet_store::burst::Gate;
    use crate::tokens_pool::ranking_weekly::{PoolAccount, PoolObservation};
    use chrono::Weekday;

    /// `hh:mm` UTC on Tuesday 2026-12-22.
    pub(super) fn tue(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 22, hour, minute, 0).unwrap()
    }

    /// The same time `days` days later.
    fn plus_days(at: DateTime<Utc>, days: u32) -> DateTime<Utc> {
        at + Duration::days(i64::from(days))
    }

    pub(super) fn entry(weekday: Weekday, minute: u32) -> Weekly {
        Weekly { weekday, minute }
    }

    pub(super) fn schedule(
        length: Duration,
        cooldown: Duration,
        gate: Option<Gate>,
        weekly: &[Weekly],
    ) -> Schedule {
        Schedule {
            weekly: weekly.to_vec(),
            length,
            cooldown,
            gate,
        }
    }

    fn defined(max_hours: i64, schedule: Schedule) -> Definition {
        Definition {
            overlay: json!({}),
            default_length: Duration::hours(1),
            max_length: Duration::hours(max_hours),
            schedule: Some(schedule),
        }
    }

    pub(super) fn occurrence(schedule: &Schedule, at: DateTime<Utc>) -> Occurrence {
        Occurrence {
            weekly: schedule.weekly[0],
            at,
            schedule: schedule.clone(),
        }
    }

    /// The one occurrence `due` lists for a single-entry schedule.
    fn the_one(schedule: &Schedule, now: DateTime<Utc>) -> Occurrence {
        assert_eq!(schedule.weekly.len(), 1);
        due(schedule, now).remove(0)
    }

    /// A gate nothing should ever ask.
    pub(super) fn never(_: &Gate) -> Verdict {
        panic!("the pool was weighed for an occurrence with no gate")
    }

    fn max(definition: &Definition) -> Duration {
        definition.max_length
    }

    /// The decisions about one occurrence: its start, skip or refusal. An
    /// interval's expiry carries the occurrence too, and is not a decision.
    fn about<'a>(records: &'a [Record], occurrence: &str) -> Vec<&'a Record> {
        records
            .iter()
            .filter(|r| r.occurrence.as_deref() == Some(occurrence) && r.event != Event::Expired)
            .collect()
    }

    fn ids(records: &[Record]) -> Vec<Option<String>> {
        records.iter().map(|r| r.occurrence.clone()).collect()
    }

    #[test]
    fn due_lists_each_entries_latest_occurrence_earliest_first() {
        let schedule = schedule(
            Duration::hours(1),
            Duration::zero(),
            None,
            &[entry(Weekday::Tue, 2 * 60), entry(Weekday::Fri, 10 * 60)],
        );
        let list = |now| {
            due(&schedule, now)
                .iter()
                .map(Occurrence::id)
                .collect::<Vec<_>>()
        };
        // A minute before Tuesday's: last week's two, earliest first.
        assert_eq!(list(tue(1, 59)), ["2026-12-15T02:00:00Z", "2026-12-18T10:00:00Z"]);
        // At Tuesday's instant it is due; Friday's is still last week's.
        assert_eq!(list(tue(2, 0)), ["2026-12-18T10:00:00Z", "2026-12-22T02:00:00Z"]);
        // After Friday's, both are this week's.
        assert_eq!(
            list(plus_days(tue(10, 0), 3)),
            ["2026-12-22T02:00:00Z", "2026-12-25T10:00:00Z"]
        );
        let mut next_week = due(&schedule, plus_days(tue(2, 0), 7));
        assert_eq!(next_week.remove(0).id(), "2026-12-25T10:00:00Z", "Friday's, already due");
        let next = next_week.swap_remove(0);
        assert_eq!(
            (next.id().as_str(), next.until()),
            ("2026-12-29T02:00:00Z", plus_days(tue(3, 0), 7))
        );
    }

    #[test]
    fn a_due_occurrence_is_decided_once_by_repeats_by_rivals_and_after_a_restart() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        // The evening before: the entry's latest occurrence is last week's,
        // long past its window. One skip says so, and nothing more.
        let monday = plus_days(tue(23, 59), 0) - Duration::days(1);
        let last_week = the_one(definition.schedule.as_ref().unwrap(), monday);
        assert_eq!(last_week.id(), "2026-12-15T02:00:00Z");
        let missed = ledger
            .schedule(max(&definition), &last_week, &never, monday)
            .unwrap()
            .unwrap();
        assert_eq!(missed.outcome, Outcome::Skipped(Skip::WindowMissed));
        assert!(ledger
            .schedule(max(&definition), &last_week, &never, monday)
            .unwrap()
            .is_none());

        // It falls due at its instant and starts a bounded interval.
        let at = tue(2, 0);
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), at);
        assert_eq!(occurrence.id(), "2026-12-22T02:00:00Z");
        let started = ledger
            .schedule(max(&definition), &occurrence, &never, at)
            .unwrap()
            .unwrap();
        assert_eq!(started.outcome, Outcome::Started);
        let interval = started.status.interval.unwrap();
        assert_eq!((interval.started_at, interval.until), (at, tue(3, 0)));
        assert_eq!((interval.by.as_str(), interval.source.as_str()), ("captain", "schedule"));
        assert_eq!(interval.reason, "scheduled: every tue 02:00 UTC");
        assert_eq!(interval.occurrence.as_deref(), Some("2026-12-22T02:00:00Z"));
        let start = &ledger.history().unwrap()[1];
        assert_eq!(
            (start.event, start.occurrence.as_deref(), start.at, start.requested_seconds),
            (Event::Started, Some("2026-12-22T02:00:00Z"), at, Some(3600))
        );

        // Repeats, eight rivals at once, and a restart: no second decision,
        // no second start.
        assert!(ledger
            .schedule(max(&definition), &occurrence, &never, at)
            .unwrap()
            .is_none());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let rivals: Vec<_> = (0..8)
            .map(|_| {
                let (path, barrier) = (dir.path().to_path_buf(), barrier.clone());
                let occurrence = occurrence.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    Ledger::new(path)
                        .schedule(Duration::hours(4), &occurrence, &never, at)
                        .unwrap()
                })
            })
            .collect();
        for rival in rivals {
            assert!(rival.join().unwrap().is_none());
        }
        let restarted = Ledger::new(dir.path());
        assert!(restarted
            .schedule(max(&definition), &occurrence, &never, tue(2, 30))
            .unwrap()
            .is_none());
        let history = restarted.history().unwrap();
        assert_eq!(events(&restarted), [Event::Skipped, Event::Started]);
        assert_eq!(about(&history, "2026-12-22T02:00:00Z").len(), 1, "one decision in the history");
        assert_eq!(history.iter().filter(|r| r.event == Event::Started).count(), 1, "one interval");
        assert!(restarted.status(tue(2, 30)).unwrap().status.active);
    }

    #[test]
    fn a_late_start_still_ends_at_the_windows_end_and_none_follows_the_window() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        // Reached twenty minutes in: it starts now and ends at 03:00, not
        // at 03:20.
        let late = ledger
            .schedule(
                max(&definition),
                &the_one(definition.schedule.as_ref().unwrap(), tue(2, 20)),
                &never,
                tue(2, 20),
            )
            .unwrap()
            .unwrap();
        let interval = late.status.interval.unwrap();
        assert_eq!((interval.started_at, interval.until), (tue(2, 20), tue(3, 0)));
        // A restart inside the window reads the same start and deadline.
        assert_eq!(
            Ledger::new(dir.path())
                .status(tue(2, 45))
                .unwrap()
                .status
                .interval
                .unwrap()
                .until,
            tue(3, 0)
        );

        // First reached the day after: skipped, never started, once.
        let fresh = TempDir::new().unwrap();
        let missed = Ledger::new(fresh.path());
        let wednesday = plus_days(tue(12, 0), 1);
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), wednesday);
        assert_eq!(occurrence.id(), "2026-12-22T02:00:00Z", "still Tuesday's, not a new one");
        let skipped = missed
            .schedule(max(&definition), &occurrence, &never, wednesday)
            .unwrap()
            .unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped(Skip::WindowMissed));
        assert!(!skipped.status.active);
        assert!(missed
            .schedule(max(&definition), &occurrence, &never, plus_days(wednesday, 1))
            .unwrap()
            .is_none());
        assert_eq!(events(&missed), [Event::Skipped]);

        // And the one that did run, restarted after its window: expired, not
        // started anew.
        let restarted = Ledger::new(dir.path());
        assert!(restarted
            .schedule(max(&definition), &occurrence, &never, wednesday)
            .unwrap()
            .is_none());
        let observed = restarted.status(wednesday).unwrap();
        assert!(!observed.status.active);
        assert_eq!(observed.recorded[0].event, Event::Expired);
        assert_eq!(events(&restarted), [Event::Started, Event::Expired]);
    }

    #[test]
    fn two_entries_and_two_weeks_are_separate_occurrences() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(
                Duration::hours(1),
                Duration::zero(),
                None,
                &[entry(Weekday::Tue, 2 * 60), entry(Weekday::Fri, 10 * 60)],
            ),
        );
        let schedule = definition.schedule.as_ref().unwrap();
        let mut current = tue(2, 0);
        for occurrence in due(schedule, current) {
            let decision = ledger
                .schedule(max(&definition), &occurrence, &never, current)
                .unwrap()
                .unwrap();
            assert_eq!(
                decision.outcome,
                if occurrence.id() == "2026-12-18T10:00:00Z" {
                    Outcome::Skipped(Skip::WindowMissed)
                } else {
                    Outcome::Started
                },
                "{}",
                occurrence.id()
            );
        }
        assert_eq!(
            ids(&ledger.history().unwrap()),
            [
                Some("2026-12-18T10:00:00Z".to_string()),
                Some("2026-12-22T02:00:00Z".to_string())
            ]
        );
        // Friday's is decided on its own, once the Tuesday one is over.
        current = plus_days(tue(10, 0), 3);
        for occurrence in due(schedule, current) {
            if occurrence.id() == "2026-12-22T02:00:00Z" {
                assert!(ledger
                    .schedule(max(&definition), &occurrence, &never, current)
                    .unwrap()
                    .is_none());
            } else {
                assert_eq!(occurrence.id(), "2026-12-25T10:00:00Z");
                let second = ledger
                    .schedule(max(&definition), &occurrence, &never, current)
                    .unwrap()
                    .unwrap();
                assert_eq!(second.outcome, Outcome::Started);
                assert_eq!(
                    second.recorded.iter().map(|r| r.event).collect::<Vec<_>>(),
                    [Event::Expired, Event::Started],
                    "Tuesday's expiry is written down on the way"
                );
            }
        }
        // The week after: Tuesday again, as a new occurrence.
        current = plus_days(tue(2, 0), 7);
        let next_tuesday = due(schedule, current).remove(1);
        assert_eq!(next_tuesday.id(), "2026-12-29T02:00:00Z");
        let third = ledger
            .schedule(max(&definition), &next_tuesday, &never, current)
            .unwrap()
            .unwrap();
        assert_eq!(third.outcome, Outcome::Started);
        let history = ledger.history().unwrap();
        let starts: Vec<&str> = history
            .iter()
            .filter(|r| r.event == Event::Started)
            .filter_map(|r| r.occurrence.as_deref())
            .collect();
        assert_eq!(
            starts,
            [
                "2026-12-22T02:00:00Z",
                "2026-12-25T10:00:00Z",
                "2026-12-29T02:00:00Z"
            ]
        );
        for id in starts {
            assert_eq!(about(&history, id).len(), 1, "{id}");
        }
    }

    #[test]
    fn a_manual_off_ends_a_scheduled_interval_for_good() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), tue(2, 0));
        ledger
            .schedule(max(&definition), &occurrence, &never, tue(2, 0))
            .unwrap()
            .unwrap();
        let stopped = ledger
            .off(&request("bob", "pools are busy"), tue(2, 20))
            .unwrap();
        assert_eq!(stopped.outcome, Outcome::Stopped);

        // Not reopened by a later tick, nor after a restart.
        for clock in [tue(2, 30), tue(2, 50)] {
            let restarted = Ledger::new(dir.path());
            assert!(restarted
                .schedule(max(&definition), &occurrence, &never, clock)
                .unwrap()
                .is_none());
            assert!(!restarted.status(clock).unwrap().status.active);
        }
        assert_eq!(events(&ledger), [Event::Started, Event::Stopped]);

        // A later occurrence remains eligible.
        let next = plus_days(tue(2, 0), 7);
        let later = ledger
            .schedule(
                max(&definition),
                &the_one(definition.schedule.as_ref().unwrap(), next),
                &never,
                next,
            )
            .unwrap()
            .unwrap();
        assert_eq!(later.outcome, Outcome::Started);
        assert_eq!(
            later.status.interval.unwrap().occurrence.as_deref(),
            Some("2026-12-29T02:00:00Z")
        );
    }

    #[test]
    fn a_manual_interval_at_the_occurrence_keeps_its_deadline_and_the_occurrence_is_skipped() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(Duration::hours(2), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        let manual = ledger
            .on(&definition, &request("alice", "quota"), Some(Duration::hours(3)), tue(1, 0))
            .unwrap();
        let manual = manual.status.interval.unwrap();

        // The calendar would have it run 02:00 to 04:00: over the manual
        // interval it is skipped, and the manual deadline stands.
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), tue(2, 0));
        let skipped = ledger
            .schedule(max(&definition), &occurrence, &never, tue(2, 0))
            .unwrap()
            .unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped(Skip::BurstActive));
        let record = &skipped.recorded[0];
        assert_eq!(
            (record.interval.as_deref(), record.until),
            (Some(manual.id.as_str()), Some(tue(4, 0)))
        );
        let standing = skipped.status.interval.unwrap();
        assert_eq!(
            (standing.id, standing.until, standing.extensions.len()),
            (manual.id, tue(4, 0), 0)
        );
        // One decision: later ticks, a restart, and the manual interval's end
        // (04:00, still inside this occurrence's window) change nothing.
        for restarted in [tue(2, 5), tue(3, 59)] {
            assert!(Ledger::new(dir.path())
                .schedule(max(&definition), &occurrence, &never, restarted)
                .unwrap()
                .is_none());
        }
        assert!(ledger
            .schedule(max(&definition), &occurrence, &never, tue(4, 30))
            .unwrap()
            .is_none());
        // The manual interval still expires on its own deadline.
        let observed = ledger.status(tue(4, 30)).unwrap();
        assert!(!observed.status.active);
        assert_eq!(observed.recorded[0].event, Event::Expired);
        assert_eq!(events(&ledger), [Event::Started, Event::Skipped, Event::Expired]);
    }

    #[test]
    fn a_manual_extension_of_a_scheduled_interval_keeps_its_later_deadline() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), tue(2, 0));
        ledger
            .schedule(max(&definition), &occurrence, &never, tue(2, 0))
            .unwrap()
            .unwrap();
        let extended = ledger
            .on(
                &definition,
                &request("bob", "builds still queued"),
                Some(Duration::hours(2)),
                tue(2, 30),
            )
            .unwrap();
        assert_eq!(
            extended.outcome,
            Outcome::Extended {
                previous_until: tue(3, 0)
            }
        );

        // Past the calendar's end the scheduler brings nothing back, in this
        // process or the next.
        for clock in [tue(2, 40), tue(3, 30)] {
            assert!(Ledger::new(dir.path())
                .schedule(max(&definition), &occurrence, &never, clock)
                .unwrap()
                .is_none());
            let status = Ledger::new(dir.path()).status(clock).unwrap().status;
            assert!(status.active);
            assert_eq!(status.interval.unwrap().until, tue(4, 30));
        }
        assert!(!ledger.status(tue(4, 30)).unwrap().status.active);
        assert_eq!(events(&ledger), [Event::Started, Event::Extended, Event::Expired]);
    }

    #[test]
    fn a_length_past_the_maximum_is_refused_at_the_occurrence_and_nothing_changes() {
        let definition = defined(
            2,
            schedule(Duration::hours(5), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), tue(2, 0));
        let refused = ledger
            .schedule(max(&definition), &occurrence, &never, tue(2, 0))
            .unwrap()
            .unwrap();
        assert_eq!(refused.outcome, Outcome::Refused(Refusal::OverMaximum));
        assert!(!refused.status.active);
        let record = &refused.recorded[0];
        assert_eq!(
            (record.event, record.refusal, record.interval.clone()),
            (Event::Refused, Some(Refusal::OverMaximum), None)
        );
        assert_eq!(record.reason, "the scheduled length 5h is longer than the store's maximum 2h");
        assert!(
            ledger
                .schedule(max(&definition), &occurrence, &never, tue(2, 5))
                .unwrap()
                .is_none(),
            "once"
        );

        // Over a running manual burst: the refusal names it, and its
        // deadline stands. Nothing of the calendar's is left behind.
        let over = TempDir::new().unwrap();
        let over = Ledger::new(over.path());
        let active = over
            .on(&definition, &request("alice", "quota"), Some(Duration::hours(1)), tue(1, 30))
            .unwrap()
            .status
            .interval
            .unwrap();
        let refused = over
            .schedule(
                max(&definition),
                &the_one(definition.schedule.as_ref().unwrap(), tue(2, 0)),
                &never,
                tue(2, 0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(refused.recorded.len(), 1);
        assert_eq!(refused.recorded[0].interval.as_deref(), Some(active.id.as_str()));
        assert_eq!(refused.recorded[0].until, Some(active.until));
        let standing = refused.status.interval.unwrap();
        assert_eq!(
            (standing.id, standing.until, standing.extensions.len()),
            (active.id, active.until, 0)
        );
        assert_eq!(events(&over), [Event::Started, Event::Refused]);
    }

    #[test]
    fn a_cooldown_skips_an_occurrence_close_behind_a_burst() {
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::hours(48), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        // A manual burst ends half an hour before the occurrence: skipped.
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        ledger
            .on(&definition, &request("alice", "quota"), None, tue(1, 0))
            .unwrap();
        ledger.off(&request("alice", "enough"), tue(1, 30)).unwrap();
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), tue(2, 0));
        let skipped = ledger
            .schedule(max(&definition), &occurrence, &never, tue(2, 0))
            .unwrap()
            .unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped(Skip::Cooldown));
        assert_eq!(skipped.recorded[0].reason, "a burst ended 30m ago, and the schedule waits 48h");

        // Exactly 48h after a burst ended, the occurrence runs.
        let boundary = TempDir::new().unwrap();
        let ledger = Ledger::new(boundary.path());
        let sunday = plus_days(tue(2, 0), 7) - Duration::hours(48);
        ledger
            .on(&definition, &request("alice", "quota"), None, sunday - Duration::minutes(30))
            .unwrap();
        ledger.off(&request("alice", "enough"), sunday).unwrap();
        let next = plus_days(tue(2, 0), 7);
        let ran = ledger
            .schedule(
                max(&definition),
                &the_one(definition.schedule.as_ref().unwrap(), next),
                &never,
                next,
            )
            .unwrap()
            .unwrap();
        assert_eq!(ran.outcome, Outcome::Started);

        // A second earlier: skipped. Without a cooldown, never.
        let edge = TempDir::new().unwrap();
        let ledger = Ledger::new(edge.path());
        ledger
            .on(&definition, &request("alice", "quota"), None, sunday - Duration::minutes(30))
            .unwrap();
        ledger
            .off(&request("alice", "enough"), sunday + Duration::seconds(1))
            .unwrap();
        let skipped = ledger
            .schedule(
                max(&definition),
                &the_one(definition.schedule.as_ref().unwrap(), next),
                &never,
                next,
            )
            .unwrap()
            .unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped(Skip::Cooldown));
        let none = Definition {
            schedule: Some(schedule(
                Duration::hours(1),
                Duration::zero(),
                None,
                &[entry(Weekday::Tue, 2 * 60)],
            )),
            ..definition.clone()
        };
        let fresh = TempDir::new().unwrap();
        let ledger = Ledger::new(fresh.path());
        ledger
            .on(&definition, &request("alice", "quota"), None, next - Duration::minutes(30))
            .unwrap();
        ledger
            .off(&request("alice", "enough"), next - Duration::seconds(1))
            .unwrap();
        assert_eq!(
            ledger
                .schedule(max(&none), &the_one(none.schedule.as_ref().unwrap(), next), &never, next)
                .unwrap()
                .unwrap()
                .outcome,
            Outcome::Started
        );
    }

    #[test]
    fn competing_manual_and_scheduled_writes_share_one_ledger() {
        let definition = defined(
            4,
            schedule(Duration::hours(1), Duration::zero(), None, &[entry(Weekday::Tue, 2 * 60)]),
        );
        let schedule = definition.schedule.as_ref().unwrap();
        let at = tue(2, 0);

        // Eight manual `on`s and the scheduler's decision, released together.
        let dir = TempDir::new().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(9));
        let mut writers = Vec::new();
        for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            let (path, barrier) = (dir.path().to_path_buf(), barrier.clone());
            let definition = definition.clone();
            writers.push(std::thread::spawn(move || {
                barrier.wait();
                Ledger::new(path)
                    .on(&definition, &request(name, "manual"), None, at)
                    .unwrap();
            }));
        }
        let occurrence = the_one(schedule, at);
        let decided = {
            let (path, barrier, occurrence, max) = (
                dir.path().to_path_buf(),
                barrier.clone(),
                occurrence.clone(),
                definition.max_length,
            );
            std::thread::spawn(move || {
                barrier.wait();
                Ledger::new(path)
                    .schedule(max, &occurrence, &never, at)
                    .unwrap()
                    .is_some()
            })
        };
        for writer in writers {
            writer.join().unwrap();
        }
        assert!(decided.join().unwrap(), "the scheduler decides exactly once");
        let ledger = Ledger::new(dir.path());
        let history = ledger.history().unwrap();
        assert_eq!(about(&history, "2026-12-22T02:00:00Z").len(), 1);
        assert!(history.iter().filter(|r| r.event == Event::Started).count() >= 1);
        assert!(
            history
                .iter()
                .filter(|r| r.event == Event::Started && r.occurrence.is_some())
                .count()
                <= 1
        );
        let seqs: Vec<u64> = history.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "numbering has no gap");
        // Exactly one interval is in force, and its deadline is sound.
        let status = ledger.status(tue(2, 1)).unwrap().status;
        assert!(status.active);
        assert!(status.interval.unwrap().until >= tue(3, 0));

        // An `off` racing the scheduler: either it ends the scheduled
        // interval or it finds nothing, and never two starts.
        let dir = TempDir::new().unwrap();
        let occurrence = the_one(schedule, at);
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let (path, occurrence, max) =
                    (dir.path().to_path_buf(), occurrence.clone(), definition.max_length);
                std::thread::spawn(move || match i % 2 {
                    0 => {
                        Ledger::new(path)
                            .schedule(max, &occurrence, &never, at)
                            .unwrap();
                    }
                    _ => {
                        Ledger::new(path)
                            .off(&request("mallory", "racing"), at)
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let history = Ledger::new(dir.path()).history().unwrap();
        assert_eq!(
            history.iter().filter(|r| r.event == Event::Started).count(),
            1,
            "the scheduler always runs, so exactly one start"
        );
        assert_eq!(about(&history, "2026-12-22T02:00:00Z").len(), 1);
        let seqs: Vec<u64> = history.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    }

    #[test]
    fn every_scheduled_record_carries_its_occurrence_time_source_and_reason() {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::new(dir.path());
        let gated = schedule(
            Duration::hours(1),
            Duration::zero(),
            Some(gate(0.5, false, 60, &[])),
            &[entry(Weekday::Tue, 2 * 60)],
        );
        let definition = defined(4, gated);
        let at = tue(2, 0);
        let occurrence = the_one(definition.schedule.as_ref().unwrap(), at);
        let hot = |_: &Gate| Verdict::Skip(Skip::Utilization, "hot".to_string());
        let skipped = ledger
            .schedule(max(&definition), &occurrence, &hot, at)
            .unwrap()
            .unwrap();
        assert_eq!(skipped.recorded[0].skip, Some(Skip::Utilization));
        // A skip settles its occurrence, so the same calendar with a cool
        // pool starts on a ledger of its own.
        let fresh = TempDir::new().unwrap();
        let cool = |_: &Gate| Verdict::Run;
        let started = Ledger::new(fresh.path())
            .schedule(max(&definition), &occurrence, &cool, at)
            .unwrap()
            .unwrap();
        let mut records = vec![skipped.recorded[0].clone(), started.recorded[0].clone()];
        records.push(
            ledger
                .refuse(&request("alice", "manual"), Refusal::NoDefinition, None, at)
                .unwrap()
                .recorded[0]
                .clone(),
        );
        for (record, event) in [(&records[0], Event::Skipped), (&records[1], Event::Started)] {
            assert_eq!(record.event, event);
            assert_eq!(record.occurrence.as_deref(), Some("2026-12-22T02:00:00Z"));
            assert_eq!(
                (record.at, record.by.as_str(), record.source.as_str()),
                (at, "captain", "schedule")
            );
            assert!(!record.reason.is_empty());
        }
        // A manual refusal carries no occurrence.
        assert_eq!((records[2].event, records[2].occurrence.as_ref()), (Event::Refused, None));
    }

    // ---- The gate, on synthetic observations ----

    fn gate(below: f64, reset_required: bool, max_age_minutes: i64, accounts: &[&str]) -> Gate {
        Gate {
            accounts: accounts.iter().map(|a| a.to_string()).collect(),
            utilization_below: below,
            weekly_reset_required: reset_required,
            max_age: Duration::minutes(max_age_minutes),
        }
    }

    /// One account as a probe saw it: its name, weekly utilisation and 7d reset.
    type Reading<'a> = (&'a str, Option<f64>, Option<DateTime<Utc>>);

    /// The pool as a probe at `at` saw it.
    fn observation(at: DateTime<Utc>, accounts: &[Reading]) -> PoolObservation {
        PoolObservation {
            observed_at: at,
            accounts: accounts
                .iter()
                .map(|(name, utilization, reset)| PoolAccount {
                    name: name.to_string(),
                    weekly_utilization: *utilization,
                    weekly_reset: *reset,
                })
                .collect(),
        }
    }

    fn skip(gate: &Gate, observation: Option<&PoolObservation>, now: DateTime<Utc>) -> Skip {
        match weigh(gate, observation, now) {
            Verdict::Run => panic!("the occurrence runs"),
            Verdict::Skip(skip, why) => {
                assert!(!why.is_empty());
                skip
            }
        }
    }

    fn runs(gate: &Gate, observation: Option<&PoolObservation>, now: DateTime<Utc>) {
        assert_eq!(weigh(gate, observation, now), Verdict::Run);
    }

    #[test]
    fn the_gate_weighs_every_selected_reading_against_the_threshold() {
        let now = tue(2, 0);
        let then = now - Duration::minutes(10);
        let every = gate(0.6, false, 60, &[]);
        // No observation: unknown, never zero.
        assert_eq!(skip(&every, None, now), Skip::NoObservation);
        // Below on every account: it runs. At the threshold, or above it on
        // any one account: it does not, naming the account in name order.
        runs(
            &every,
            Some(&observation(then, &[("a", Some(0.2), None), ("b", Some(0.59), None)])),
            now,
        );
        assert_eq!(
            skip(&every, Some(&observation(then, &[("b", Some(0.6), None)])), now),
            Skip::Utilization
        );
        assert_eq!(
            match weigh(
                &every,
                Some(&observation(then, &[("b", Some(0.2), None), ("a", Some(0.9), None)])),
                now
            ) {
                Verdict::Skip(Skip::Utilization, why) => why,
                other => panic!("{other:?}"),
            },
            "account a's weekly utilisation is 0.90, and the gate runs only below 0.60"
        );
        // A missing reading is unknown, whatever else the pool says.
        assert_eq!(
            skip(
                &every,
                Some(&observation(then, &[("a", Some(0.1), None), ("c", None, None)])),
                now
            ),
            Skip::MissingReading
        );
        // Named accounts are the ones weighed; the rest are not consulted.
        let named = gate(0.6, false, 60, &["b"]);
        runs(
            &named,
            Some(&observation(then, &[("a", Some(0.99), None), ("b", Some(0.1), None)])),
            now,
        );
        let hot = gate(0.6, false, 60, &["a"]);
        assert_eq!(
            skip(
                &hot,
                Some(&observation(then, &[("a", Some(0.7), None), ("b", Some(0.1), None)])),
                now
            ),
            Skip::Utilization
        );
        let absent = gate(0.6, false, 60, &["zed"]);
        assert_eq!(
            skip(&absent, Some(&observation(then, &[("a", Some(0.1), None)])), now),
            Skip::MissingReading
        );
    }

    /// A fresh observation that lists no account is no evidence: a gate that
    /// names none has nothing to weigh, and never passes vacuously.
    #[test]
    fn an_observation_listing_no_account_is_skipped() {
        let now = tue(2, 0);
        let empty = observation(now - Duration::minutes(10), &[]);
        assert_eq!(skip(&gate(0.6, false, 60, &[]), Some(&empty), now), Skip::NoObservation);
        assert_eq!(skip(&gate(0.6, true, 60, &[]), Some(&empty), now), Skip::NoObservation);
        // An account the gate names but the pool omits is still a missing reading.
        assert_eq!(skip(&gate(0.6, false, 60, &["a"]), Some(&empty), now), Skip::MissingReading);
    }

    #[test]
    fn a_seven_day_reset_is_required_only_when_the_gate_says_so() {
        let now = tue(2, 0);
        let then = now - Duration::minutes(10);
        let ahead = Some(now + Duration::days(3));
        let passed = Some(now - Duration::seconds(1));
        let lenient = gate(0.6, false, 60, &[]);
        // Not required: a reading without one, or with one already passed, runs.
        for reset in [None, ahead, passed, Some(now)] {
            runs(&lenient, Some(&observation(then, &[("a", Some(0.2), reset)])), now);
        }
        let strict = gate(0.6, true, 60, &[]);
        runs(&strict, Some(&observation(then, &[("a", Some(0.2), ahead)])), now);
        assert_eq!(
            skip(&strict, Some(&observation(then, &[("a", Some(0.2), None)])), now),
            Skip::WeeklyReset
        );
        assert_eq!(
            skip(&strict, Some(&observation(then, &[("a", Some(0.2), passed)])), now),
            Skip::WeeklyReset
        );
        // The reset must still lie ahead: at this very instant is not ahead.
        assert_eq!(
            skip(&strict, Some(&observation(then, &[("a", Some(0.2), Some(now))])), now),
            Skip::WeeklyReset
        );
        // A missing reading fails first, reset or not.
        assert_eq!(
            skip(&strict, Some(&observation(then, &[("a", None, ahead)])), now),
            Skip::MissingReading
        );
    }

    #[test]
    fn a_stale_observation_is_skipped_before_it_is_weighed() {
        let now = tue(2, 0);
        let bound = gate(0.6, false, 60, &[]);
        let cool = |at| observation(at, &[("a", Some(0.1), None)]);
        let hot = |at| observation(at, &[("a", Some(0.9), None)]);
        runs(&bound, Some(&cool(now - Duration::seconds(3599))), now);
        runs(&bound, Some(&cool(now - Duration::hours(1))), now);
        assert_eq!(
            skip(&bound, Some(&cool(now - Duration::seconds(3601))), now),
            Skip::StaleObservation
        );
        // Stale and hot is stale: the reading is not trusted either way.
        assert_eq!(skip(&bound, Some(&hot(now - Duration::days(1))), now), Skip::StaleObservation);
        // Fresh, from a clock a little ahead: not stale.
        runs(&bound, Some(&cool(now + Duration::minutes(5))), now);
    }

    #[test]
    fn the_same_instant_yields_the_same_occurrence() {
        let schedule = schedule(
            Duration::hours(1),
            Duration::zero(),
            Some(gate(0.6, false, 60, &["a"])),
            &[entry(Weekday::Tue, 2 * 60)],
        );
        let first = the_one(&schedule, tue(2, 0));
        let again = the_one(&schedule, tue(2, 0));
        assert_eq!(first, again);
        assert_eq!(first.schedule, schedule);
    }
}
