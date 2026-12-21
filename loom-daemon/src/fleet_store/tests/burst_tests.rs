//! The burst definition (#17557): read from a compiled `fleet.json`, absent
//! when the store defines none, and refused when malformed without taking
//! the document's other readers down with it.

use chrono::Duration;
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
        })
    );
}

#[test]
fn lengths_may_be_fractions_of_an_hour_and_other_keys_are_left_alone() {
    let doc = with_burst(json!({
        "overlay": {},
        "default_hours": 0.5,
        "max_hours": 1.25,
        "schedule": {"weekly": "sat 02:00"}
    }));
    let definition = from_compiled(&doc).unwrap().unwrap();
    assert_eq!(definition.default_length, Duration::minutes(30));
    assert_eq!(definition.max_length, Duration::minutes(75));
    // The default may equal the maximum.
    let doc = with_burst(json!({"overlay": {}, "default_hours": 2, "max_hours": 2}));
    assert!(from_compiled(&doc).unwrap().is_some());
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
