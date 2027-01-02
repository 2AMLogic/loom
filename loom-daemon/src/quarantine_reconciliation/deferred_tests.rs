//! Tests for the deferred startup quarantine pass.

use super::*;
use std::cell::RefCell;

fn roots(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

/// The acceptance case: a pass the breaker skipped runs exactly once,
/// after the breaker clears, and makes no pass call while it cools.
#[test]
fn a_skipped_pass_runs_once_after_the_breaker_clears() {
    let events = RefCell::new(Vec::<String>::new());
    let cooling = RefCell::new(3u32);
    let result = run_once_after_breaker(
        &roots(&["/w/a", "/w/b"]),
        || {
            let mut left = cooling.borrow_mut();
            (*left > 0).then(|| {
                *left -= 1;
                Duration::from_secs(600)
            })
        },
        |d| events.borrow_mut().push(format!("sleep {}", d.as_secs())),
        |root| {
            events.borrow_mut().push(format!("pass {}", root.display()));
            Some((2, 1))
        },
    );
    assert_eq!(
        *events.borrow(),
        ["sleep 60", "sleep 60", "sleep 60", "pass /w/a", "pass /w/b"],
        "no pass while cooling (each wait clamped to MAX_POLL), then one per root"
    );
    assert_eq!(
        result,
        Sweep {
            checked: 4,
            released: 2,
            skipped: Vec::new()
        }
    );
}

/// A cleared breaker runs the pass at once; a root a fresh trip skips is
/// reported, never retried.
#[test]
fn a_root_skipped_again_is_not_retried() {
    let calls = RefCell::new(0u32);
    let result = run_once_after_breaker(
        &roots(&["/w/a", "/w/b"]),
        || None,
        |_| panic!("no wait when the breaker is clear"),
        |root| {
            *calls.borrow_mut() += 1;
            (root != Path::new("/w/b")).then_some((1, 0))
        },
    );
    assert_eq!(*calls.borrow(), 2, "one call per root, no second round");
    assert_eq!(result.skipped, roots(&["/w/b"]));
    assert_eq!(result.checked, 1);
}

/// A short remaining cooldown is still waited for at least MIN_POLL.
#[test]
fn waits_are_clamped_to_the_poll_bounds() {
    let waits = RefCell::new(vec![Duration::ZERO, Duration::from_secs(5)]);
    let slept = RefCell::new(Vec::new());
    run_once_after_breaker(
        &[],
        || waits.borrow_mut().pop(),
        |d| slept.borrow_mut().push(d),
        |_| Some((0, 0)),
    );
    assert_eq!(*slept.borrow(), [Duration::from_secs(5), MIN_POLL]);
}

/// The startup sweep keeps exactly the roots the pass skipped.
#[test]
fn sweep_collects_the_skipped_roots() {
    let all = roots(&["/w/a", "/w/b", "/w/c"]);
    let out = sweep(&all, |root| (root != Path::new("/w/b")).then_some((3, 1)));
    assert_eq!(out.skipped, roots(&["/w/b"]));
    assert_eq!((out.checked, out.released), (6, 2));
}

/// #18139: the retry asks the mirror for all its roots in one request, and
/// only once the breaker is clear.
#[test]
#[serial_test::serial]
fn the_retry_names_every_root_in_one_request_after_the_breaker() {
    use crate::discovery::published::test_support::{reset_on_demand, set, MirrorRoot};
    use crate::discovery::tests::{strict_mirror, LiveMirror};
    use crate::write_scope_test_support::WritableRoot;

    let (base, seen) = strict_mirror(|_| Duration::ZERO);
    let _mirror = LiveMirror::at(&base);
    reset_on_demand();
    set(Vec::new());
    let fixtures = ["acme/a", "acme/b", "acme/c"].map(MirrorRoot::new);
    let writable = fixtures
        .each_ref()
        .map(|f| WritableRoot::register_with_gh(f.path(), &f.gh));
    let all: Vec<PathBuf> = fixtures.iter().map(|f| f.path().to_path_buf()).collect();

    let waited = std::cell::Cell::new(false);
    let out = retry(
        &writable[0].gh,
        &all,
        || (!waited.replace(true)).then_some(MIN_POLL),
        |_| assert!(seen.lock().unwrap().is_empty(), "asked while the breaker cools"),
    );

    assert!(out.skipped.is_empty(), "{out:?}");
    let mut named: Vec<String> = writable.iter().map(|w| w.repo.clone()).collect();
    named.sort();
    let asked: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.repos.clone())
        .collect();
    assert_eq!(asked, [Some(named)]);
    reset_on_demand();
    set(Vec::new());
}

/// Scheduling is a no-op for an empty set and at most once per process.
#[test]
fn nothing_to_retry_schedules_nothing() {
    assert!(!schedule(PathBuf::from("gh"), Vec::new()));
}
