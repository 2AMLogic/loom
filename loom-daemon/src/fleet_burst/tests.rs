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
        "{\"seq\":2,\"event\":\"skipped\",\"at\":\"2026-12-21T09:05:00Z\",\"by\":\"captain\",\
         \"source\":\"schedule\",\"reason\":\"gate\",\"occurrence\":\"w51\"}\n",
    );
    std::fs::write(ledger.history_path(), &text).unwrap();

    assert_eq!(events(&ledger), vec![Event::Started, Event::Unknown]);
    assert!(ledger.status(at(9, 30)).unwrap().status.active);
    let stopped = ledger.off(&request("bob", "done"), at(9, 40)).unwrap();
    assert_eq!(stopped.recorded[0].seq, 3, "numbering continues past it");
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
    use super::*;
    use crate::fleet_burst::telemetry::{emit, span, KEYS};
    use crate::observability::ops::capture::capture;
    use crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS;

    /// One of each edge: started, extended, refused, stopped, started, expired.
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
        assert_eq!(events, ["started", "extended", "refused", "stopped", "started", "expired"]);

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
