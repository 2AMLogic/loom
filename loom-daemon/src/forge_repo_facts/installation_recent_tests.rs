//! #18042: a transient failure lets a recently verified listing stand in for
//! the write-scope probe; a refusal, a rate limit or age does not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::{Duration, Instant};

use super::tests::{listed, page, writer, Listing};
use super::*;
use crate::forge_repo_facts::state;
use crate::forge_repo_facts::test_support::Env;
use crate::gh_invocation::read_deadline;

/// A three-page listing, one repo per page.
fn three_pages(env: &Env) -> Listing {
    let fake = Listing::new(env.tmp.path());
    for n in 1..=3_u64 {
        fake.set(&format!("page{n}"), &page(201, &[(n, &format!("acme/r{n}"), false)]));
    }
    fake
}

/// [`three_pages`], read whole 100 seconds ago.
fn verified(env: &Env) -> (Listing, Credential) {
    let fake = three_pages(env);
    let cred = writer(env);
    assert_eq!(lookup(&fake.gh, &cred, "acme/r3"), listed("acme/r3", 3, false));
    state::advance_test_clock(100);
    (fake, cred)
}

/// The answer and whether it is from an old listing.
fn lookup_or_recent(gh: &std::path::Path, cred: &Credential, repo: &str) -> (Answer, bool) {
    let found = super::lookup_or_recent(gh, cred, repo);
    (found.answer, found.old)
}

fn old(n: u64) -> (Answer, bool) {
    (listed(&format!("acme/r{n}"), n, false), true)
}

const NOTHING: (Answer, bool) = (Answer::Unavailable, false);

fn page3_reads(fake: &Listing) -> usize {
    fake.calls()
        .iter()
        .filter(|c| c.contains("&page=3"))
        .count()
}

#[test]
fn every_transient_failure_leaves_listed_repos_answered_after_a_forget() {
    for mode in ["failpage3", "fail", "offline"] {
        let env = Env::new(&[]);
        let (fake, cred) = verified(&env);
        forget(&cred);
        fake.set("mode", mode);
        for n in 1..=3 {
            let got = lookup_or_recent(&fake.gh, &cred, &format!("acme/r{n}"));
            assert_eq!(got, old(n), "{mode}");
        }
        // Never "not listed": the miss a re-mint clears stays cleared.
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/new"), NOTHING, "{mode}");
        // Neither visibility nor the attended check sees the old listing.
        assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), Answer::Unavailable, "{mode}");
        assert_eq!(
            lookup_repo_with(&fake.gh, std::slice::from_ref(&cred), "acme/r1"),
            Answer::Unavailable,
            "{mode}"
        );
        assert_eq!(lookup_current(&fake.gh, &cred, "acme/r1"), Answer::Unavailable, "{mode}");
    }
}

#[test]
fn the_old_listing_stands_in_only_within_its_bound() {
    // A short TTL, so an expired (not forgotten) listing is covered too.
    let env = Env::new(&[("LOOM_INSTALLATION_SNAPSHOT_TTL_SECS", "30")]);
    let (fake, cred) = verified(&env);
    fake.set("mode", "failpage3");
    assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), old(1));
    state::advance_test_clock(SNAPSHOT_RECENT_MAX_SECS - 110);
    assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), old(1), "just inside");
    state::advance_test_clock(20);
    assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING, "past the bound");
}

#[test]
fn a_refusal_makes_the_listing_unavailable_at_once() {
    for mode in ["unauthorized", "forbidden", "suspended"] {
        let env = Env::new(&[]);
        let (fake, cred) = verified(&env);
        fake.set("mode", mode);
        // Refused on a live read while the listing is still fresh.
        assert_eq!(lookup_current(&fake.gh, &cred, "acme/r1"), Answer::Unavailable);
        assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), Answer::Unavailable, "{mode}");
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING, "{mode}");
        // A later transient failure does not bring it back.
        state::advance_test_clock(SNAPSHOT_FAILURE_BACKOFF_SECS + 1);
        fake.set("mode", "fail");
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING, "{mode}");
        forget(&cred);
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING, "{mode}");
        // A successful read does.
        state::advance_test_clock(SNAPSHOT_FAILURE_BACKOFF_SECS + 1);
        fake.set("mode", "ok");
        assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), listed("acme/r1", 1, false));
    }
}

/// A local login prompt and an HTTP refusal both leave the kept listing
/// unavailable when the credential is checked again after a re-mint.
#[test]
fn an_unauthenticated_or_refused_refetch_after_a_forget_has_no_stand_in() {
    for mode in ["logged_out", "unauthorized", "forbidden", "suspended"] {
        let env = Env::new(&[]);
        let (fake, cred) = verified(&env);
        forget(&cred);
        fake.set("mode", mode);
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING, "{mode}");
    }
}

#[test]
fn a_rate_limit_has_no_stand_in() {
    use crate::rate_limit_breaker::{RateLimitBreakerConfig, SharedRateLimitBreaker};
    let env = Env::new(&[]);
    let (fake, cred) = verified(&env);
    forget(&cred);
    fake.set("mode", "limited");
    fake.set("reset", &(chrono::Utc::now().timestamp() + 1800).to_string());
    let breaker = std::sync::Arc::new(SharedRateLimitBreaker::new(RateLimitBreakerConfig {
        enabled: true,
        ..RateLimitBreakerConfig::default()
    }));
    crate::rate_limit_breaker::with_test_global(breaker, || {
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING);
    });
    // Nor while that failure backs off.
    assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), NOTHING);
}

#[test]
fn a_read_shed_at_the_tick_deadline_sets_no_backoff() {
    let env = Env::new(&[]);
    let (fake, cred) = verified(&env);
    forget(&cred);
    {
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let _tick = read_deadline::enter(past);
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), old(1));
        assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), Answer::Unavailable);
    }
    assert_eq!(fake.listing_calls(), 3, "nothing was sent: {:?}", fake.calls());
    // The next tick reads at once.
    assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), listed("acme/r1", 1, false));
}

#[test]
fn a_read_cut_at_the_tick_deadline_sets_no_backoff_and_is_not_retried() {
    let env = Env::new(&[]);
    let (fake, cred) = verified(&env);
    forget(&cred);
    fake.set("mode", "hangpage3");
    {
        let _tick = read_deadline::enter(Instant::now() + Duration::from_secs(3));
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), old(1));
    }
    assert_eq!(page3_reads(&fake), 2, "warm-up, then one cut read: {:?}", fake.calls());
    fake.set("mode", "ok");
    assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), listed("acme/r1", 1, false));
}

#[test]
fn a_timed_out_page_is_retried_once() {
    let env = Env::new(&[("TEST_SNAPSHOT_FETCH_TIMEOUT_MS", "3000")]);
    let fake = three_pages(&env);
    let cred = writer(&env);
    fake.set("mode", "hangpage3once");
    assert_eq!(lookup(&fake.gh, &cred, "acme/r3"), listed("acme/r3", 3, false));
    assert_eq!(page3_reads(&fake), 2, "{:?}", fake.calls());
    // A page that stays slow is given up after the second read, and the
    // listing verified before stands in.
    forget(&cred);
    fake.set("mode", "hangpage3");
    assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r3"), old(3));
    assert_eq!(page3_reads(&fake), 4, "{:?}", fake.calls());
}

/// A refusal another process recorded on the shared store is not overwritten
/// by this process's older copy of the same listing.
#[test]
fn a_refusal_recorded_by_another_process_is_honoured() {
    // A short TTL, so this process reads again rather than serving memory.
    let env = Env::new(&[("LOOM_INSTALLATION_SNAPSHOT_TTL_SECS", "30")]);
    let store_dir = env.tmp.path().join("store");
    crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let (fake, cred) = verified(&env);
    let path = snapshot_path(&cred.key()).unwrap();
    let mut refused: Snapshot =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    refused.refused = true;
    std::fs::write(&path, serde_json::to_string(&refused).unwrap()).unwrap();
    fake.set("mode", "fail");
    let got = lookup_or_recent(&fake.gh, &cred, "acme/r1");
    crate::forge_etag_store::set_test_daemon_store_dir(None);
    assert_eq!(got, NOTHING);
}

/// A read that fails after another process succeeded must not write its older
/// snapshot, or a backoff, over that success.
#[test]
fn a_failing_read_does_not_overwrite_a_concurrent_success() {
    let env = Env::new(&[("LOOM_INSTALLATION_SNAPSHOT_TTL_SECS", "30")]);
    let store_dir = env.tmp.path().join("store");
    crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let (fake, cred) = verified(&env);
    let path = snapshot_path(&cred.key()).unwrap();
    let mut winner: Snapshot =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    winner.verified_at = state::now();
    let winner = serde_json::to_string(&winner).unwrap();
    fake.set("winner", &winner);
    fake.set("store", &path.to_string_lossy());
    fake.set("mode", "raced");
    let got = lookup_or_recent(&fake.gh, &cred, "acme/r1");
    let stored = std::fs::read_to_string(&path).unwrap();
    crate::forge_etag_store::set_test_daemon_store_dir(None);
    assert_eq!(got, (listed("acme/r1", 1, false), false));
    assert_eq!(stored, winner);
}

/// A known installation whose listing is unavailable says so, which spares the
/// probe one per-repo read per workspace.
#[test]
fn an_unavailable_known_installation_is_reported_as_one() {
    let env = Env::new(&[]);
    let (fake, cred) = verified(&env);
    state::advance_test_clock(SNAPSHOT_RECENT_MAX_SECS);
    forget(&cred);
    fake.set("mode", "fail");
    for n in 1..=3 {
        let found = super::lookup_or_recent(&fake.gh, &cred, &format!("acme/r{n}"));
        assert_eq!((found.answer, found.installation), (Answer::Unavailable, true));
    }
    assert_eq!(fake.listing_calls(), 4, "warm-up, then one failed page: {:?}", fake.calls());
}

#[test]
fn a_refusal_or_rate_limit_said_only_on_stderr_has_no_stand_in() {
    use super::failure::Cause;
    for (stderr, want) in [
        ("gh: Bad credentials (HTTP 401)", Cause::Refused),
        ("gh: Resource not accessible by integration (HTTP 403)", Cause::Refused),
        ("gh: HTTP 403: Forbidden", Cause::Refused),
        ("gh: API rate limit exceeded for installation ID 1 (HTTP 403)", Cause::Other),
        ("To get started with GitHub CLI, please run: gh auth login", Cause::Refused),
        ("failed to read configuration: permission denied", Cause::Refused),
        ("gh: Server Error (HTTP 502)", Cause::Transient),
        ("error connecting to api.github.com", Cause::Transient),
        (
            "Get \"https://api.github.com\": dial tcp: lookup api.github.com: no such host",
            Cause::Transient,
        ),
        ("", Cause::Other),
    ] {
        assert_eq!(Cause::of(None, stderr, Some(1)), want, "{stderr}");
    }
}

#[test]
fn only_transport_failures_allow_fallback_when_gh_has_no_http_output() {
    for (stderr, exit_code, want) in [
        ("gh: HTTP 403: Forbidden", "1", NOTHING),
        (
            "gh: To use GitHub CLI in a GitHub Actions workflow, set GH_TOKEN.",
            "4",
            NOTHING,
        ),
        ("failed to read configuration: permission denied", "1", NOTHING),
        ("error connecting to api.github.com", "1", old(1)),
    ] {
        let env = Env::new(&[]);
        let (fake, cred) = verified(&env);
        forget(&cred);
        fake.set("mode", "stderr");
        fake.set("stderr", stderr);
        fake.set("exit-code", exit_code);
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), want, "{stderr}");
        assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), want, "during backoff");
    }
}

/// Callers overlapping a failing refresh share its one read and its outcome.
#[test]
fn overlapping_callers_read_the_listing_once() {
    let env = Env::new(&[]);
    let store_dir = env.tmp.path().join("store");
    crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let (fake, cred) = verified(&env);
    forget(&cred);
    fake.set("mode", "failpage3");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                // Another process: its own memory, the same store.
                state::set_test_enabled(true);
                state::set_test_env(Some(&[]));
                crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
                state::advance_test_clock(100);
                start.wait();
                assert_eq!(lookup_or_recent(&fake.gh, &cred, "acme/r1"), old(1));
            });
        }
    });
    crate::forge_etag_store::set_test_daemon_store_dir(None);
    assert_eq!(page3_reads(&fake), 2, "warm-up, then one: {:?}", fake.calls());
}

/// Hold the old response across an invalidation in a different caller. Even
/// with no remaining time to wait for the old read, the next lookup must
/// query the new binding.
#[test]
fn a_refresh_cannot_publish_after_a_remint() {
    for warm in [false, true] {
        let env = Env::new(&[]);
        let store_dir = env.tmp.path().join("store");
        crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
        let fake = Listing::new(env.tmp.path());
        let cred = writer(&env);
        fake.set("page1", &page(1, &[(1, "acme/r1", false)]));
        if warm {
            assert_eq!(lookup(&fake.gh, &cred, "acme/r1"), listed("acme/r1", 1, false));
        }
        let legacy = snapshot_path(&cred.key()).unwrap();
        fake.set("mode", "pausepage1");
        std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                state::set_test_enabled(true);
                state::set_test_env(Some(&[]));
                crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
                lookup_current(&fake.gh, &cred, "acme/r2")
            });
            let wait_until = Instant::now() + Duration::from_secs(10);
            while !fake.dir.join("paused").exists() && Instant::now() < wait_until {
                std::thread::sleep(Duration::from_millis(10));
            }
            let started = fake.dir.join("paused").exists();
            fake.set("page1", &page(2, &[(1, "acme/r1", false), (2, "acme/r2", true)]));
            {
                let _tick = read_deadline::enter(Instant::now());
                forget(&cred);
            }
            fake.set("mode", "ok");
            fake.set("release", "");
            assert!(started, "the original refresh never read page one");
            assert_eq!(old.join().unwrap(), Answer::Unavailable, "warm = {warm}");
        });
        assert!(!legacy.exists(), "the old refresh must not publish a fresh record");
        assert_eq!(lookup(&fake.gh, &cred, "acme/r2"), listed("acme/r2", 2, true));
        crate::forge_etag_store::set_test_daemon_store_dir(None);
    }
}

/// A refusal or `forget` reaches a process whose memory is still fresh at the
/// default TTL, and leaves nothing a pre-#18042 binary would serve.
#[test]
fn an_invalidated_listing_is_not_served_from_warm_memory_or_the_legacy_file() {
    let env = Env::new(&[]);
    crate::forge_etag_store::set_test_daemon_store_dir(Some(env.tmp.path().join("store")));
    let (fake, cred) = verified(&env);
    let key = cred.key();
    let path = snapshot_path(&key).unwrap();
    let warm = state::with(|s| s.snapshots.get(&key).cloned()).unwrap();
    fake.set("mode", "unauthorized");
    assert_eq!(lookup_current(&fake.gh, &cred, "acme/r1"), Answer::Unavailable);
    let legacy_after_refusal = path.exists();
    // The peer's memory still holds the listing from before the refusal.
    state::with(|s| s.snapshots.insert(key.clone(), warm));
    let got = lookup(&fake.gh, &cred, "acme/r1");
    forget(&cred);
    let legacy_after_forget = path.exists();
    crate::forge_etag_store::set_test_daemon_store_dir(None);
    assert_eq!(got, Answer::Unavailable);
    assert!(!legacy_after_refusal && !legacy_after_forget);
}
