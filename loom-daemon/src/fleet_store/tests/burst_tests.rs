//! The burst definition (#17557): read from a compiled `fleet.json`, absent
//! when the store defines none, and refused when malformed without taking
//! the document's other readers down with it.

use chrono::{DateTime, Duration, TimeZone as _, Utc, Weekday};
use serde_json::{json, Value};

use super::*;
use crate::fleet_store::compiled;
use crate::fleet_store::test_support::sample_compiled;

/// The sample compiled store with `burst` set to `block`.
fn with_burst(block: Value) -> compiled::Compiled {
    let mut doc = sample_compiled();
    doc[KEY] = block;
    compiled::parse(&doc.to_string()).expect("a malformed burst never fails the document")
}

fn overlay() -> Value {
    json!({"autonomous": {"modelFallback": {"enabled": true}}})
}

#[test]
fn a_compiled_store_supplies_the_overlay_default_and_maximum() {
    let doc = with_burst(json!({"overlay": overlay(), "default_hours": 1, "max_hours": 4}));
    assert_eq!(
        from_compiled(&doc).unwrap(),
        Some(Definition {
            overlay: overlay(),
            default_length: Duration::hours(1),
            max_length: Duration::hours(4),
            schedule: None,
        })
    );
}

#[test]
fn lengths_may_be_fractions_of_an_hour_and_other_keys_are_left_alone() {
    let doc = with_burst(json!({
        "overlay": {},
        "default_hours": 0.5,
        "max_hours": 1.25,
        "colour": "blue"
    }));
    let definition = from_compiled(&doc).unwrap().unwrap();
    assert_eq!(definition.default_length, Duration::minutes(30));
    assert_eq!(definition.max_length, Duration::minutes(75));
    assert_eq!(definition.schedule, None, "a store without a schedule is manual-only");
    // The default may equal the maximum.
    let doc = with_burst(json!({"overlay": {}, "default_hours": 2, "max_hours": 2}));
    assert!(from_compiled(&doc).unwrap().is_some());
}

/// `sat 02:00`, and the schedule carrying it, read from a compiled store.
fn weekly(block: Value) -> Schedule {
    let doc =
        with_burst(json!({"overlay": {}, "default_hours": 1, "max_hours": 4, "schedule": block}));
    from_compiled(&doc).unwrap().unwrap().schedule.unwrap()
}

#[test]
fn a_schedule_reads_its_calendar_lengths_and_gate() {
    // One entry as a string: its length is the block's default.
    assert_eq!(
        weekly(json!({"weekly": "sat 02:00"})),
        Schedule {
            weekly: vec![Weekly {
                weekday: Weekday::Sat,
                minute: 120
            }],
            length: Duration::hours(1),
            cooldown: Duration::zero(),
            gate: None,
        }
    );
    // A list, a length of its own, a cooldown and a gate with every key.
    let schedule = weekly(json!({
        "weekly": ["tue 14:00", "sat 09:30"],
        "hours": 1.5,
        "cooldown_hours": 48,
        "gate": {
            "utilization_below": 0.6,
            "accounts": ["zeta", "alpha"],
            "weekly_reset_required": true,
            "max_age_minutes": 90
        }
    }));
    assert_eq!(
        schedule,
        Schedule {
            weekly: vec![
                Weekly {
                    weekday: Weekday::Tue,
                    minute: 14 * 60
                },
                Weekly {
                    weekday: Weekday::Sat,
                    minute: 9 * 60 + 30
                },
            ],
            length: Duration::minutes(90),
            cooldown: Duration::hours(48),
            gate: Some(Gate {
                accounts: vec!["zeta".to_string(), "alpha".to_string()],
                utilization_below: 0.6,
                weekly_reset_required: true,
                max_age: Duration::minutes(90),
            }),
        }
    );
    // The gate's defaults.
    let gate = weekly(json!({"weekly": "sun 23:59", "gate": {"utilization_below": 1}}))
        .gate
        .unwrap();
    assert_eq!(
        gate,
        Gate {
            accounts: Vec::new(),
            utilization_below: 1.0,
            weekly_reset_required: false,
            max_age: DEFAULT_MAX_AGE,
        }
    );
    // A length past the maximum reads: the captain refuses each occurrence.
    let long = weekly(json!({"weekly": "mon 00:00", "hours": 9}));
    assert_eq!(long.length, Duration::hours(9));
}

#[test]
fn weekly_entries_read_by_short_or_full_name_in_utc_only() {
    let entry = |text: &str| {
        let schedule = weekly(json!({"weekly": text}));
        let Weekly { weekday, minute } = schedule.weekly[0];
        (weekday, minute)
    };
    for (text, expected) in [
        ("mon 00:00", (Weekday::Mon, 0)),
        ("  TUE  14:05  ", (Weekday::Tue, 14 * 60 + 5)),
        ("Wednesday 23:59", (Weekday::Wed, 23 * 60 + 59)),
        ("thu 09:00Z", (Weekday::Thu, 9 * 60)),
        ("fri 09:00 UTC", (Weekday::Fri, 9 * 60)),
        ("Sat 09:00 utc", (Weekday::Sat, 9 * 60)),
    ] {
        assert_eq!(entry(text), expected, "{text}");
    }
    // A list of both shapes reads in the order given, and describes itself.
    let schedule = weekly(json!({"weekly": ["Sunday 01:02", "mon 03:04"]}));
    assert_eq!(schedule.weekly[0].minute, 62);
    assert_eq!(schedule.weekly[1].describe(), "mon 03:04");
}

#[test]
fn a_malformed_schedule_or_gate_is_refused() {
    let ok = json!({"overlay": {}, "default_hours": 1, "max_hours": 4});
    let with = |schedule: Value| {
        let mut block = ok.clone();
        block["schedule"] = schedule;
        with_burst(block)
    };
    let gate = |value: Value| json!({"weekly": "sat 02:00", "gate": value});
    for (schedule, names) in [
        (json!(true), "`burst.schedule` must be an object"),
        (json!("sat"), "`burst.schedule` must be an object"),
        (json!({}), "`burst.schedule.weekly` is missing"),
        (json!({"weekly": []}), "must be an entry or a non-empty list"),
        (json!({"weekly": 7}), "must be an entry or a non-empty list"),
        (
            json!({"weekly": ["sat 02:00", 7]}),
            "entries are `<day> <HH:MM>` in UTC, got \"7\"",
        ),
        (json!({"weekly": "saturday"}), "entries are `<day> <HH:MM>` in UTC"),
        (json!({"weekly": "sat"}), "entries are `<day> <HH:MM>` in UTC"),
        (json!({"weekly": "ven 02:00"}), "names no day of the week: \"ven\""),
        (json!({"weekly": "sat 2:00"}), "entries are `<day> <HH:MM>` in UTC"),
        (json!({"weekly": "sat 24:00"}), "names no time of day"),
        (json!({"weekly": "sat 21:60"}), "names no time of day"),
        (json!({"weekly": "sat 02:0x"}), "names no time of day"),
        (json!({"weekly": "sat 02:00 GMT"}), "is UTC only: \"GMT\""),
        (
            json!({"weekly": ["sat", "sun 01:00"]}),
            "entries are `<day> <HH:MM>` in UTC, got \"sat\"",
        ),
        (json!({"weekly": ["sat 02:00", "sat 02:00"]}), "lists sat 02:00 twice"),
        (json!({"weekly": ["sat 02:00", "Sat 02:00Z"]}), "lists sat 02:00 twice"),
        (
            json!({"weekly": "sat 02:00", "hour": 2}),
            "`burst.schedule.hour` is not a key this reader knows",
        ),
        (
            json!({"weekly": "sat 02:00", "hours": 0}),
            "`burst.schedule.hours` must be a number of hours above zero",
        ),
        (
            json!({"weekly": "sat 02:00", "hours": "2"}),
            "`burst.schedule.hours` must be a number of hours above zero",
        ),
        (
            json!({"weekly": "sat 02:00", "cooldown_hours": -1}),
            "must be a number of hours, zero or more",
        ),
        (
            json!({"weekly": "sat 02:00", "cooldown_hours": 0.00001}),
            "must be a number of hours, zero or more",
        ),
        (
            json!({"weekly": "sat 02:00", "cooldown_hours": true}),
            "must be a number of hours, zero or more",
        ),
        (
            json!({"weekly": "sat 02:00", "gate": "below half"}),
            "`burst.schedule.gate` must be an object",
        ),
        (gate(json!({})), "`burst.schedule.gate.utilization_below` is missing"),
        (
            gate(json!({"utilization_below": 60})),
            "must be a fraction between 0 and 1, got 60",
        ),
        (gate(json!({"utilization_below": -0.1})), "must be a fraction between 0 and 1"),
        (gate(json!({"utilization_below": "0.6"})), "must be a fraction between 0 and 1"),
        (
            gate(json!({"utilization_below": 0.6, "accounts": []})),
            "must be a non-empty list of account names",
        ),
        (
            gate(json!({"utilization_below": 0.6, "accounts": "a"})),
            "must be a non-empty list of account names",
        ),
        (
            gate(json!({"utilization_below": 0.6, "accounts": ["a", " "]})),
            "must list account names",
        ),
        (
            gate(json!({"utilization_below": 0.6, "accounts": ["a", "a"]})),
            "lists \"a\" twice",
        ),
        (
            gate(json!({"utilization_below": 0.6, "weekly_reset_required": "yes"})),
            "must be true or false",
        ),
        (
            gate(json!({"utilization_below": 0.6, "max_age_minutes": 0})),
            "must be a number of minutes above zero",
        ),
        (
            gate(json!({"utilization_below": 0.6, "max_age_minutes": -5})),
            "must be a number of minutes above zero",
        ),
        (
            gate(json!({"utilization_below": 0.6, "cooldown": 1})),
            "`burst.schedule.gate.cooldown` is not a key this reader knows",
        ),
    ] {
        let doc = with(schedule.clone());
        let error = from_compiled(&doc)
            .expect_err(&schedule.to_string())
            .to_string();
        assert!(error.contains(names), "{schedule}: {error}");
        // The document's other sections are still readable.
        assert_eq!(doc.repo_config("app"), None);
        assert!(doc.state().is_object());
    }
    // A cooldown of zero is no cooldown.
    let none = weekly(json!({"weekly": "sat 02:00", "cooldown_hours": 0}));
    assert_eq!(none.cooldown, Duration::zero());
}

#[test]
fn a_null_schedule_or_gate_reads_as_none() {
    // An empty mapping in the store's source compiles to null: no schedule,
    // never a definition that refuses the manual verbs with it.
    let doc =
        with_burst(json!({"overlay": {}, "default_hours": 1, "max_hours": 4, "schedule": null}));
    assert_eq!(from_compiled(&doc).unwrap().unwrap().schedule, None);
    let schedule = weekly(json!({"weekly": "sat 02:00", "gate": null}));
    assert_eq!(schedule.gate, None);
}

#[test]
fn an_entry_falls_due_at_its_instant_and_last_week_before_it() {
    // Saturday 2026-12-19.
    let saturday =
        |hour: u32, minute: u32| Utc.with_ymd_and_hms(2026, 12, 19, hour, minute, 0).unwrap();
    let entry = Weekly {
        weekday: Weekday::Sat,
        minute: 2 * 60,
    };
    assert_eq!(
        entry.latest_at_or_before(saturday(1, 59)),
        saturday(2, 0) - Duration::days(7),
        "a minute early is last week's"
    );
    assert_eq!(
        entry.latest_at_or_before(saturday(2, 0)),
        saturday(2, 0),
        "at the instant it is due"
    );
    assert_eq!(entry.latest_at_or_before(saturday(23, 30)), saturday(2, 0));
    // Six days later it is still that occurrence; on the seventh it is the next.
    let friday = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
    assert_eq!(entry.latest_at_or_before(friday), saturday(2, 0));
    assert_eq!(
        entry.latest_at_or_before(friday + Duration::hours(14)),
        saturday(2, 0) + Duration::days(7)
    );
    // Across a year boundary, for an entry late in the day.
    let new_year = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
    let thursday = Weekly {
        weekday: Weekday::Thu,
        minute: 23 * 60 + 59,
    };
    assert_eq!(
        thursday.latest_at_or_before(new_year),
        Utc.with_ymd_and_hms(2026, 12, 31, 23, 59, 0).unwrap()
    );
    assert_eq!(entry.describe(), "sat 02:00");
    let _: DateTime<Utc> = entry.latest_at_or_before(friday);
}

#[test]
fn a_store_without_the_block_defines_no_burst() {
    let doc = compiled::parse(&sample_compiled().to_string()).unwrap();
    assert_eq!(doc.burst(), None);
    assert_eq!(from_compiled(&doc).unwrap(), None);
}

#[test]
fn a_malformed_block_is_refused_never_read_as_absent() {
    let ok = json!({"overlay": {}, "default_hours": 1, "max_hours": 4});
    let without = |key: &str| {
        let mut block = ok.clone();
        block.as_object_mut().unwrap().remove(key);
        block
    };
    let with = |key: &str, value: Value| {
        let mut block = ok.clone();
        block[key] = value;
        block
    };
    for (block, names) in [
        (json!(null), "`burst` must be an object"),
        (json!(true), "`burst` must be an object"),
        (json!([]), "`burst` must be an object"),
        (without("overlay"), "`burst.overlay` is missing"),
        (with("overlay", json!("strong")), "`burst.overlay` must be an object"),
        (with("overlay", json!(null)), "`burst.overlay` must be an object"),
        (without("default_hours"), "`burst.default_hours` is missing"),
        (without("max_hours"), "`burst.max_hours` is missing"),
        (with("default_hours", json!("1")), "`burst.default_hours` must be a number"),
        (with("default_hours", json!(0)), "`burst.default_hours` must be a number"),
        (with("default_hours", json!(-1)), "`burst.default_hours` must be a number"),
        (with("max_hours", json!(null)), "`burst.max_hours` must be a number"),
        (with("max_hours", json!(0.0001)), "`burst.max_hours` must be a number"),
        (with("max_hours", json!(1e300)), "`burst.max_hours` must be a number"),
        (with("default_hours", json!(5)), "`burst.default_hours` is longer than"),
    ] {
        let doc = with_burst(block.clone());
        let error = from_compiled(&doc)
            .expect_err(&block.to_string())
            .to_string();
        assert!(error.contains(names), "{block}: {error}");
        // The document's other sections are still readable.
        assert_eq!(doc.repo_config("app"), None);
        assert!(doc.state().is_object());
    }
}

#[test]
fn hours_are_read_to_the_whole_second_within_bounds() {
    assert_eq!(hours(1.0), Some(Duration::hours(1)));
    assert_eq!(hours(0.25), Some(Duration::minutes(15)));
    assert_eq!(hours(1.0 / 3600.0), Some(Duration::seconds(1)));
    for bad in [
        0.0,
        -1.0,
        0.0001,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e12,
    ] {
        assert_eq!(hours(bad), None, "{bad}");
    }
}

#[test]
fn burst_overlay_admits_only_bounded_capacity_and_model_settings() {
    let allowed = json!({
        "autonomous": {
            "model": "fable",
            "roleRunner": {
                "maxConcurrent": 16, "intervalSecs": 86400, "roleIntervalSecs": {"architect": 60},
                "roleMaxConcurrent": {"judge": 1}, "roleModels": {"guide": "sonnet"},
                "roleEfforts": {"judge@codex": "xhigh"}, "effort": "medium"
            },
            "workFinder": {"maxConcurrent": 1},
            "modelFallback": {"enabled": true, "chain": ["fable", "opus"]}
        },
        "runtimes": {"roleDraw": {
            "doctor": [{"attempt": 32, "draw": {"opencode:zai-flash": 1000}}],
            "judge": {"1": {"codex": 0, "claude/opus": 100}}
        }}
    });
    let read = |overlay| {
        from_compiled(&with_burst(json!({
            "overlay": overlay, "default_hours": 1, "max_hours": 24
        })))
    };
    assert_eq!(read(allowed.clone()).unwrap().unwrap().overlay, allowed);

    for denied in [
        json!({"fleet": {"captain": "other"}}),
        json!({"fleetDispatch": {"enabled": false}}),
        json!({"runtimes": {"excludeProviders": []}}),
        json!({"autonomous": null}),
        json!({"autonomous": {"roleRunner": {"enabled": true}}}),
        json!({"autonomous": {"roleRunner": {"intervalSecs": 59}}}),
        json!({"autonomous": {"roleRunner": {"roleIntervalSecs": {"hermit": 86401}}}}),
        json!({"autonomous": {"roleRunner": {"roleIntervalSecs": {"typo": 60}}}}),
        json!({"autonomous": {"roleRunner": {"roleMaxConcurrent": {"judge": 0}}}}),
        json!({"autonomous": {"workFinder": {"maxConcurrent": 17}}}),
        json!({"autonomous": {"modelFallback": {"chain": [42]}}}),
        json!({"autonomous": {"roleRunner": {"roleEfforts": {"judge": "unlimited"}}}}),
        json!({"runtimes": {"roleDraw": {"judge": {"33": {"codex": 1}}}}}),
        json!({"runtimes": {"roleDraw": {"judge": [{"attempt": 1, "draw": {}, "extra": true}]}}}),
        json!({"runtimes": {"roleDraw": {"judge": {"1": {"codex": 1001}}}}}),
    ] {
        assert!(read(denied.clone()).is_err(), "store accepted {denied}");
    }

    let too_long = with_burst(json!({"overlay": {}, "default_hours": 1, "max_hours": 24.1}));
    assert!(from_compiled(&too_long)
        .unwrap_err()
        .to_string()
        .contains("24-hour"));
}
