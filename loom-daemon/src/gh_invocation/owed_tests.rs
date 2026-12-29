//! The held-comment queue's own rules (#18046): order, one entry per write,
//! and which answers keep a write queued.

use super::*;
use serial_test::serial;
use std::sync::Arc;

/// A queued write that records its `name` each time it is tried and answers
/// with the next of `answers`.
fn write(
    tried: &Arc<Mutex<Vec<&'static str>>>,
    name: &'static str,
    mut answers: Vec<Attempt>,
) -> impl FnMut() -> Attempt + Send + 'static {
    let tried = Arc::clone(tried);
    answers.reverse();
    move || {
        tried.lock().unwrap().push(name);
        answers.pop().unwrap_or(Attempt::Posted)
    }
}

fn later() -> Instant {
    Instant::now() + Duration::from_secs(3600)
}

#[test]
#[serial(owed_writes)]
fn the_queue_stops_at_the_first_held_write_and_keeps_its_order() {
    clear_for_test();
    let tried = Arc::new(Mutex::new(Vec::new()));
    let held = Attempt::Held { wait: RETRY };
    owe("a".into(), Duration::ZERO, write(&tried, "a", vec![held]));
    owe("b".into(), Duration::ZERO, write(&tried, "b", vec![]));
    let now = Instant::now();
    assert_eq!(flush_at(now), 0);
    assert_eq!(*tried.lock().unwrap(), ["a"], "nothing behind a held write is tried");
    assert_eq!(flush_at(now), 0, "not due again before its wait");
    assert_eq!(tried.lock().unwrap().len(), 1);
    assert_eq!(flush_at(later()), 2);
    assert_eq!(*tried.lock().unwrap(), ["a", "a", "b"]);
    assert_eq!(pending(), 0);
}

#[test]
#[serial(owed_writes)]
fn one_write_is_owed_once_and_a_landed_one_not_at_all() {
    clear_for_test();
    let tried = Arc::new(Mutex::new(Vec::new()));
    owe("a".into(), Duration::ZERO, write(&tried, "first", vec![]));
    owe("a".into(), Duration::ZERO, write(&tried, "second", vec![]));
    assert_eq!(pending(), 1);
    owe("b".into(), Duration::ZERO, write(&tried, "b", vec![]));
    paid("b");
    assert_eq!(flush_at(later()), 1);
    assert_eq!(*tried.lock().unwrap(), ["second"]);
}

#[test]
#[serial(owed_writes)]
fn an_unrelated_failure_is_not_retried_and_the_queue_is_bounded() {
    clear_for_test();
    let tried = Arc::new(Mutex::new(Vec::new()));
    let failed = Attempt::Failed("HTTP 404".into());
    owe("a".into(), Duration::ZERO, write(&tried, "a", vec![failed]));
    assert_eq!(flush_at(later()), 0);
    assert_eq!(pending(), 0);
    for i in 0..=CAPACITY {
        owe(i.to_string(), Duration::ZERO, || Attempt::Posted);
    }
    assert_eq!(pending(), CAPACITY);
    clear_for_test();
}

/// A `forge_comment` post GitHub refuses is queued; the caller still learns
/// that it did not land.
#[test]
#[serial(owed_writes)]
fn a_blocked_post_is_queued_and_its_answer_returned() {
    use std::os::unix::fs::PermissionsExt;
    clear_for_test();
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\necho 'temporarily blocked from content creation (HTTP 403)' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let answer = post_comment(&gh, dir.path(), "acme/app", 7, false, "closed because");
    assert!(answer.unwrap_err().contains("content creation"));
    assert_eq!(pending(), 1);
    clear_for_test();
}

#[test]
fn only_a_deferral_or_the_content_block_holds_a_write() {
    let held = |wait| Attempt::Held { wait };
    for (error, expected) in [
        ("write_deferred: the captain said to wait", held(RETRY)),
        (
            "GraphQL: was submitted too quickly (addComment)",
            held(write_hold::DEFAULT_HOLD),
        ),
        (
            "temporarily blocked from content creation (HTTP 403; retry-after: 120)",
            held(Duration::from_secs(120)),
        ),
        ("HTTP 404: Not Found", Attempt::Failed("HTTP 404: Not Found".into())),
        ("API rate limit exceeded", Attempt::Failed("API rate limit exceeded".into())),
    ] {
        assert_eq!(attempt_of_post(Err(error.to_string())), expected, "{error}");
    }
    assert_eq!(attempt_of_post(Ok(())), Attempt::Posted);
}
