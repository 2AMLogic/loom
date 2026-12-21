//! The crew side of a burst (#17558) under a controlled clock: what a
//! captain's answer does to the overlay in force, what ends it, and who sees
//! it change.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone as _, Utc};
use serde_json::json;
use tempfile::TempDir;

use super::*;

/// `09:00` UTC on the test day.
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap()
}

fn state(id: &str, until: DateTime<Utc>) -> BurstState {
    BurstState {
        interval: id.to_string(),
        until,
        overlay: json!({"autonomous": {"modelFallback": {"enabled": true}}}),
    }
}

/// A scoped workspace with the burst clock pinned to `start()`.
fn workspace() -> (TempDir, TestScope, ClockPin) {
    let root = TempDir::new().unwrap();
    let scope = TestScope::new(root.path());
    let pin = pin_now(start());
    (root, scope, pin)
}

#[test]
fn an_answer_puts_the_overlay_in_force_and_one_without_it_ends_it() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    let before = generation();
    assert_eq!(current_for(root), None, "a restarted daemon begins with none");
    assert!(!apply(root, None), "nothing was in force to end");

    let burst = state("20261221T090000Z-1", start() + ChronoDuration::hours(1));
    assert!(apply(root, Some(burst.clone())));
    assert_eq!(current_for(root).as_deref(), Some(&burst));
    assert!(generation() > before, "the config cache keys on the change");
    let at_force = generation();

    // The same answer again confirms and changes nothing.
    assert!(!apply(root, Some(burst.clone())));
    assert_eq!(generation(), at_force);

    // No burst running, or a captain from before #17558: both say `None`.
    assert!(apply(root, None));
    assert_eq!(current_for(root), None);
    assert!(generation() > at_force);
    assert!(!apply(root, None));
}

/// The overlay applies to one workspace in a test: a daemon resolving another
/// root at the same time sees none of it.
#[test]
fn the_overlay_in_force_applies_to_the_workspace_it_is_scoped_to() {
    let (root, _scope, _pin) = workspace();
    let other = TempDir::new().unwrap();
    apply(root.path(), Some(state("i-1", start() + ChronoDuration::hours(1))));
    assert!(current_for(root.path()).is_some());
    assert_eq!(current_for(other.path()), None);
}

#[test]
fn an_overlay_whose_deadline_passed_or_that_is_not_an_object_is_none() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    // The worker's clock is already past the deadline the captain named.
    assert!(!apply(root, Some(state("i-1", start()))));
    assert!(!apply(root, Some(state("i-1", start() - ChronoDuration::seconds(1)))));
    assert_eq!(current_for(root), None);

    // An overlay that is not an object would replace the whole tree under a
    // deep merge: it is refused, never applied.
    let scalar = BurstState {
        interval: "i-2".into(),
        until: start() + ChronoDuration::hours(1),
        overlay: json!("strong"),
    };
    assert!(!apply(root, Some(scalar)));
    assert_eq!(current_for(root), None);
}

#[test]
fn a_failed_contact_sets_the_overlay_aside_until_an_answer_confirms_one() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    assert!(!contact_failed(root), "nothing was in force");

    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    assert!(contact_failed(root));
    assert_eq!(current_for(root), None, "a missed answer never keeps it active");
    assert!(!contact_failed(root));

    // The next answer that carries the burst puts it back.
    assert!(apply(root, Some(state("i-1", start() + ChronoDuration::hours(1)))));
    assert!(current_for(root).is_some());
}

/// The acceptance the issue names: at the worker's own `now >= until` new
/// work uses the baseline even with a warm cache and no further reply — the
/// read itself lapses the overlay, whatever became of the captain.
#[test]
fn the_overlay_lapses_on_read_at_its_deadline_with_no_further_reply() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let armed = generation();

    set_now(start() + ChronoDuration::hours(1) - ChronoDuration::seconds(1));
    assert!(current_for(root).is_some(), "the last second is still the burst");

    set_now(start() + ChronoDuration::hours(1));
    assert_eq!(current_for(root), None, "at exactly `until` it is over");
    assert!(generation() > armed, "the config cache must not keep serving it");
    assert_eq!(current_for(root), None, "and it stays over");
}

#[tokio::test]
async fn subscribers_see_every_change() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    let mut changes = subscribe();
    assert!(!apply(root, None), "nothing changed, nothing to publish");
    assert!(!changes.has_changed().unwrap(), "no change since subscribing");

    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    assert!(changes.has_changed().unwrap());
    assert!(changes.changed().await.is_ok());
    assert!(!changes.has_changed().unwrap(), "seen");

    assert!(contact_failed(root));
    assert!(changes.changed().await.is_ok());
}

/// A deadline is kept by a timer too, not only by the next read: the
/// cadence of a role loop that is asleep returns at `until`.
#[tokio::test(start_paused = true)]
async fn the_deadline_ends_the_overlay_on_the_instant_with_no_further_reply() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let armed = generation();

    tokio::time::sleep(Duration::from_secs(3599)).await;
    assert!(current_for(root).is_some(), "the last second is still the burst");
    assert_eq!(generation(), armed);

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(current_for(root), None, "the timer lapsed it at `until`");
    assert!(generation() > armed);
}

/// An extension moves the deadline: the timer armed for the old one finds a
/// later one in force and leaves it alone.
#[tokio::test(start_paused = true)]
async fn an_extended_deadline_outlives_the_timer_armed_for_the_old_one() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let extended = state("i-1", start() + ChronoDuration::minutes(90));
    assert!(apply(root, Some(extended.clone())), "a later deadline is a change");
    assert_eq!(current_for(root).as_deref(), Some(&extended));

    tokio::time::sleep(Duration::from_secs(3601)).await;
    assert!(current_for(root).is_some(), "the old deadline lapsed nothing");

    tokio::time::sleep(Duration::from_secs(1801)).await;
    assert_eq!(current_for(root), None, "the extended one did");
}
