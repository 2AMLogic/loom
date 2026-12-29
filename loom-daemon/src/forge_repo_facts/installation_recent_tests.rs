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
    let env = Env::new(&[]);
    let store_dir = env.tmp.path().join("store");
    crate::forge_etag_store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let (fake, cred) = verified(&env);
    let path = std::fs::read_dir(&store_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("instsnap-"))
        .unwrap();
    let mut winner: Snapshot =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    winner.verified_at = state::now();
    let winner = serde_json::to_string(&winner).unwrap();
    fake.set("winner", &winner);
    fake.set("store", &path.to_string_lossy());
    forget(&cred);
    fake.set("mode", "raced");
    let got = lookup_or_recent(&fake.gh, &cred, "acme/r1");
    let stored = std::fs::read_to_string(&path).unwrap();
    crate::forge_etag_store::set_test_daemon_store_dir(None);
    assert_eq!(got, (listed("acme/r1", 1, false), false));
    assert_eq!(stored, winner);
}
