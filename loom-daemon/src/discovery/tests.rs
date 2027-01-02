use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use serial_test::serial;

use super::mirror::Fetched;
use super::*;
use crate::forge_mirror::client::{Conditional, MirrorError};
use crate::forge_mirror::OffMirror;
use anyhow::anyhow;

/// The fallback tiers' backstop pace in these tests.
const BACKSTOP: Duration = Duration::from_secs(3600);

/// The fixture's two repos, as a tick's listing targets (#18139).
const BOTH: [&str; 2] = ["acme/widgets", "acme/old"];
/// Both, and the repo the fixture's key cannot read.
const WITH_SECRET: [&str; 3] = ["acme/widgets", "acme/old", "acme/secret"];

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn target(slug: &str) -> Target {
    Target {
        slug: slug.to_string(),
        gh_bin: PathBuf::from("gh"),
        root_dir: PathBuf::from("."),
        off_mirror: None,
    }
}

fn worklist_body() -> Value {
    json!({ "repos": {
        "acme/widgets": {
            "watermark": {
                "known": true, "repo": "acme/widgets", "latest_seq": 9,
                "served_at": "2026-10-16T12:00:00Z",
                "last_event_at": "2026-10-16T11:59:00Z",
                "last_reconciled_at": "2026-10-16T11:58:00Z",
            },
            "items": [
                { "number": 7, "type": "issue", "state": "open", "title": "an issue",
                  "labels": ["loom:issue"], "labels_at": { "loom:issue": "2026-10-16T10:00:00Z" },
                  "assignees": ["bob"], "author": "alice", "author_association": "MEMBER",
                  "created_at": "2026-10-15T00:00:00Z", "updated_at": "2026-10-16T10:00:00Z",
                  "sub_issues_total": 3, "sub_issues_completed": 1,
                  "blocked_by_total": 2, "blocked_by_open": 1 },
                { "number": 8, "type": "pr", "state": "open", "labels": ["loom:review-requested"],
                  "author": "carol", "author_association": "NONE", "body": "Closes #7",
                  "draft": true, "head_ref": "feature/issue-7", "head_sha": "abc123",
                  "head_repo": "acme/widgets", "base_ref": "main",
                  "checks": { "state": "pending", "started_at": "2026-10-16T11:00:00Z" } },
                { "number": 9, "type": "issue", "state": "closed", "labels": [] },
            ],
        },
        "acme/old": {
            "watermark": { "known": true, "repo": "acme/old", "latest_seq": 1,
                           "served_at": "2026-10-16T12:00:00Z",
                           "last_reconciled_at": "2026-10-16T08:00:00Z" },
            "items": [],
        },
    }})
}

/// The fleet chain with a worklist tier, whose direct listings are the
/// gateway tier's.
fn wl() -> Chain {
    Chain::fleet(Mode::Worklist, Tier::Gateway)
}

/// A fallback listing: the fixture's rows for `slug`, recorded under `tier`.
fn listed(slug: &str, tier: Tier) -> RepoSnapshot {
    let mut snap = worklist::decode(worklist_body())
        .unwrap()
        .repos
        .get(&slug.to_ascii_lowercase())
        .cloned()
        .map_or_else(
            || RepoSnapshot {
                slug: slug.to_string(),
                source: Source::Listing,
                tier,
                status: RepoStatus::Ok,
                rows: Vec::new(),
                pulls: Some(Vec::new()),
                extras: BTreeMap::new(),
                watermark: None,
            },
            |r| (*r).clone(),
        );
    snap.source = Source::Listing;
    snap.tier = tier;
    snap.watermark = None;
    snap
}

/// A lister that answers every repo and counts its calls.
fn counting(calls: Arc<AtomicU64>) -> impl Fn(&Target, &AtomicU64, Tier) -> Result<RepoSnapshot> {
    move |t, reads, tier| {
        calls.fetch_add(1, Ordering::SeqCst);
        reads.fetch_add(1, Ordering::Relaxed);
        Ok(listed(&t.slug, tier))
    }
}

fn modified(etag: &str) -> Fetched {
    Fetched {
        outcome: Ok(Conditional::Modified {
            etag: Some(etag.to_string()),
            body: worklist_body(),
        }),
        latency: Duration::from_millis(12),
    }
}

fn failed(status: u16) -> Fetched {
    Fetched {
        outcome: Err(MirrorError::Status(status)),
        latency: Duration::from_millis(3),
    }
}

fn mirror_block() -> Value {
    json!({ "origin": "https://events.example.com", "keyRef": "file:/tmp/loom-test-key" })
}

fn config(discovery: Option<&str>) -> Value {
    let mut block = mirror_block();
    if let Some(d) = discovery {
        block["discovery"] = json!(d);
    }
    json!({ "forge": { "mirror": block } })
}

#[test]
fn without_a_mirror_or_gateway_discovery_uses_gh() {
    for effective in [
        json!({}),
        // The mode alone configures nothing.
        json!({ "forge": { "mirror": { "discovery": "worklist" } } }),
        json!({ "forge": { "mirror": null } }),
    ] {
        let chain = Chain::from_effective(&effective);
        assert_eq!(chain.tiers(), vec![Tier::Gh], "{effective}");
        assert_eq!(chain.backend(), BackendKind::Direct);
        assert!(!chain.is_worklist());
    }
}

#[test]
fn a_mirror_block_selects_the_chain_by_discovery_mode() {
    let chain = |d: Option<&str>| Chain::from_effective(&config(d));
    // Unset, `per_call` (retired, #12307) and anything unrecognised list
    // per repo and never ask the mirror.
    for d in [None, Some("per_call"), Some("garbage")] {
        let c = chain(d);
        assert_eq!(c.mode(), Some(Mode::Direct), "{d:?}");
        assert_eq!(c.backend(), BackendKind::Direct);
    }

    let worklist = chain(Some("worklist"));
    assert_eq!(worklist.tiers(), vec![Tier::Mirror, Tier::Gateway, Tier::Gh]);
    assert_eq!(worklist.backend(), BackendKind::Mirror);

    // Break-glass: a mirror that is wrong, not down.
    let direct = chain(Some(" Direct "));
    assert_eq!(direct.tiers(), vec![Tier::Gateway, Tier::Gh]);
    assert_eq!(direct.backend(), BackendKind::Direct);
}

#[test]
fn the_listing_tier_is_the_gateway_when_one_is_configured() {
    let mut effective = config(Some("worklist"));
    assert_eq!(Chain::from_effective(&effective).listing_tier(), Tier::Gh);
    effective["forge"]["gateway"] = json!({
        "origin": "https://gateway.example.com",
        "keyRefs": { "acme": "file:/tmp/loom-test-gateway-key" },
    });
    assert_eq!(Chain::from_effective(&effective).listing_tier(), Tier::Gateway);

    effective["forge"].as_object_mut().unwrap().remove("mirror");
    let chain = Chain::from_effective(&effective);
    let snap = Discovery::default()
        .begin_tick(chain, now(), &[] as &[String])
        .with_lister(counting(Arc::default()));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    let stats = snap.stats();
    assert_eq!((stats.backend, stats.worklist_outcome), ("direct", None));
}

#[test]
fn the_alias_key_from_the_first_slice_still_means_worklist() {
    let mut effective = config(None);
    effective["autonomous"] = json!({ "workFinder": { "discovery": "mirror" } });
    assert_eq!(Chain::from_effective(&effective).mode(), Some(Mode::Worklist));
    // The new key wins.
    effective["forge"]["mirror"]["discovery"] = json!("direct");
    assert_eq!(Chain::from_effective(&effective).mode(), Some(Mode::Direct));
    // Without a mirror there is nothing to be a worklist of.
    let bare = json!({ "autonomous": { "workFinder": { "discovery": "mirror" } } });
    assert_eq!(Chain::from_effective(&bare).tiers(), vec![Tier::Gh]);
}

#[test]
fn a_worklist_converts_to_rows_pulls_and_extras() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |slugs, etag| {
        assert_eq!(slugs, ["acme/old", "acme/widgets"], "sorted, both named");
        assert_eq!(etag, None, "the first request is unconditional");
        modified("\"w1\"")
    });
    let repo = snap.repo(&target("Acme/Widgets")).unwrap();
    assert_eq!(repo.source, Source::Worklist);
    // The closed item is not a row.
    let numbers: Vec<u32> = repo.rows.iter().map(|r| r.number).collect();
    assert_eq!(numbers, vec![7, 8]);
    let issue = &repo.rows[0];
    assert_eq!(issue.open_sub_issues, Some(2));
    assert_eq!(issue.author_association.as_deref(), Some("MEMBER"));
    assert_eq!(
        issue
            .labels_at
            .as_ref()
            .unwrap()
            .get("loom:issue")
            .map(String::as_str),
        Some("2026-10-16T10:00:00Z")
    );
    assert!(repo.rows[1].is_pull_request);
    let pulls = repo.pulls.as_ref().unwrap();
    assert_eq!(pulls.len(), 1);
    assert!(pulls[0].draft);
    assert_eq!(pulls[0].head_sha.as_deref(), Some("abc123"));
    assert_eq!(pulls[0].head_ref.as_deref(), Some("feature/issue-7"));
    assert_eq!(pulls[0].base_ref.as_deref(), Some("main"));
    assert_eq!(pulls[0].head_repo.as_deref(), Some("acme/widgets"));
    let extras = &repo.extras;
    assert_eq!(extras[&7].assignees, vec!["bob".to_string()]);
    assert_eq!(extras[&7].blocked_by_total, Some(2));
    assert_eq!(extras[&7].blocked_by_open, Some(1));
    assert_eq!(extras[&8].checks.as_ref().unwrap().state, "pending");
    assert!(extras[&7].checks.is_none());
}

#[test]
fn a_tick_makes_one_request_and_reads_no_forge_listing() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    let mut requests = 0;
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |slugs, _| {
        requests += 1;
        assert_eq!(slugs, ["acme/old", "acme/widgets"]);
        modified("\"w1\"")
    });
    snap.repo(&target("acme/widgets")).unwrap();
    snap.repo(&target("acme/old")).unwrap();
    assert_eq!(requests, 1, "one worklist request serves every repo");
    let stats = snap.stats();
    assert_eq!(stats.backend, "mirror");
    assert_eq!(stats.discovery_forge_reads, 0);
    assert_eq!(stats.worklist_latency_ms, Some(12));
    assert_eq!(stats.not_modified, Some(false));
    assert_eq!(stats.repos, 2);
    assert_eq!(stats.items, 2);
}

#[test]
fn an_unchanged_etag_reuses_the_previous_snapshot() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |slugs, etag| {
        assert_eq!(slugs, ["acme/old", "acme/widgets"]);
        assert_eq!(etag, Some("\"w1\""), "the next request is conditional");
        Fetched {
            outcome: Ok(Conditional::NotModified),
            latency: Duration::from_millis(2),
        }
    });
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().rows.len(), 2);
    let stats = snap.stats();
    assert_eq!(stats.not_modified, Some(true));
    assert_eq!(stats.discovery_forge_reads, 0);
}

#[test]
fn a_ready_worklist_serves_every_repo_from_the_mirror_tier() {
    let mut d = Discovery::default();
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""))
        .with_lister(|_, _, _| panic!("a worklist answer lists nothing"));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Mirror);
    snap.repo(&target("acme/old")).unwrap();
    let stats = snap.stats();
    assert_eq!(stats.tier, "mirror");
    assert_eq!(stats.worklist_outcome, Some("ok"));
    assert_eq!(stats.fallback_reason, None);
    assert!(stats.fallback_repos.is_empty());
    assert_eq!((stats.repos, stats.repos_ok), (2, 2));
    assert_eq!(stats.discovery_forge_reads, 0);
}

#[test]
fn a_not_modified_tick_has_the_rows_of_the_tick_before() {
    let mut d = Discovery::default();
    let first = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    let before = first.repo(&target("acme/widgets")).unwrap();
    let second = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
        outcome: Ok(Conditional::NotModified),
        latency: Duration::ZERO,
    });
    let after = second.repo(&target("acme/widgets")).unwrap();
    assert_eq!(second.stats().worklist_outcome, Some("not_modified"));
    assert!(Arc::ptr_eq(&before, &after), "the one cached body, not a copy");
}

#[test]
fn a_failed_worklist_falls_to_the_gateway_for_every_repo_and_the_span_says_so() {
    let mut d = Discovery::default();
    d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    let calls = Arc::new(AtomicU64::new(0));
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
        .with_lister(counting(calls.clone()));
    // The previous body is not served: the failed tick lists instead.
    for slug in ["acme/widgets", "acme/old"] {
        let repo = snap.repo(&target(slug)).unwrap();
        assert_eq!((repo.tier, repo.source), (Tier::Gateway, Source::Listing));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let stats = snap.stats();
    assert_eq!(stats.tier, "gateway");
    assert_eq!(stats.fallback_reason.as_deref(), Some("status"));
    assert_eq!(stats.fallback_repos, vec!["acme/widgets", "acme/old"]);
    assert_eq!(stats.worklist_outcome, Some("error"));
    assert_eq!(stats.worklist_error_class, Some("status"));
    assert_eq!(stats.discovery_forge_reads, 2);
}

#[test]
fn every_worklist_failure_class_is_named() {
    let class = |outcome: Result<Conditional, MirrorError>| {
        let mut d = Discovery::default();
        let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
            outcome: outcome.clone(),
            latency: Duration::ZERO,
        });
        snap.stats().worklist_error_class
    };
    assert_eq!(class(Err(MirrorError::Transport("timeout".into()))), Some("transport"));
    assert_eq!(class(Err(MirrorError::Auth(401))), Some("auth"));
    assert_eq!(class(Err(MirrorError::Status(502))), Some("status"));
    assert_eq!(class(Err(MirrorError::Malformed("x".into()))), Some("malformed"));
    assert_eq!(
        class(Ok(Conditional::NotModified)),
        Some("malformed"),
        "a 304 with nothing cached"
    );
}

#[test]
fn a_malformed_worklist_falls_to_the_gateway() {
    let mut d = Discovery::default();
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
            outcome: Ok(Conditional::Modified {
                etag: None,
                body: json!({ "repos": "nope" }),
            }),
            latency: Duration::ZERO,
        })
        .with_lister(counting(Arc::default()));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    assert_eq!(snap.stats().worklist_error_class, Some("malformed"));
}

#[test]
fn a_status_that_is_not_ok_falls_to_the_gateway_for_that_repo_alone() {
    let mut body = worklist_body();
    body["repos"]["acme/old"]["status"] = json!("backfilling");
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
            outcome: Ok(Conditional::Modified {
                etag: Some("\"w2\"".into()),
                body: body.clone(),
            }),
            latency: Duration::ZERO,
        })
        .with_lister(counting(calls.clone()));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Mirror);
    assert_eq!(snap.repo(&target("acme/old")).unwrap().tier, Tier::Gateway);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "only the repo the mirror could not answer for");
    let stats = snap.stats();
    assert_eq!(stats.tier, "gateway");
    assert_eq!(stats.fallback_reason.as_deref(), Some("repo_status"));
    assert_eq!(stats.fallback_repos, vec!["acme/old"]);
    assert_eq!((stats.repos, stats.repos_ok, stats.repos_backfilling), (2, 1, 1));
    assert_eq!(stats.worklist_outcome, Some("ok"), "the request itself answered");
}

#[test]
fn unknown_and_error_statuses_and_unrecognised_ones_all_fall_back() {
    for (wire, bucket) in [
        ("unknown", "unknown"),
        ("error", "error"),
        ("weird", "error"),
    ] {
        let mut body = worklist_body();
        body["repos"]["acme/old"]["status"] = json!(wire);
        let mut d = Discovery::default();
        let snap = d
            .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
                outcome: Ok(Conditional::Modified {
                    etag: None,
                    body: body.clone(),
                }),
                latency: Duration::ZERO,
            })
            .with_lister(counting(Arc::default()));
        assert_eq!(snap.repo(&target("acme/old")).unwrap().tier, Tier::Gateway, "{wire}");
        let stats = snap.stats();
        let got = (stats.repos_unknown, stats.repos_error);
        assert_eq!(got, if bucket == "unknown" { (1, 0) } else { (0, 1) }, "{wire}");
    }
}

#[test]
fn a_repo_the_key_cannot_read_falls_back_for_that_repo_only() {
    let mut d = Discovery::default();
    let snap = d
        .begin_mirror_tick_with(wl(), now(), WITH_SECRET, |_, _| modified("\"w1\""))
        .with_lister(counting(Arc::default()));
    assert_eq!(snap.repo(&target("acme/secret")).unwrap().tier, Tier::Gateway);
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Mirror);
    assert_eq!(snap.stats().repos_unknown, 1);
}

#[test]
fn two_consecutive_gateway_ticks_list_once_and_the_second_draws_from_memory() {
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    let tick = |d: &mut Discovery| {
        d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
            .with_lister(counting(calls.clone()))
    };
    let first = tick(&mut d);
    let a = first.repo(&target("acme/widgets")).unwrap();
    let second = tick(&mut d);
    let b = second.repo(&target("acme/widgets")).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the backstop pace, not every tick");
    assert!(Arc::ptr_eq(&a, &b));
    let stats = second.stats();
    assert_eq!(stats.tier, "gateway");
    assert!(stats.fallback_repos.is_empty(), "nothing was listed this tick");
    assert_eq!(stats.discovery_forge_reads, 0);
}

#[test]
fn a_repo_that_stays_unknown_is_listed_at_the_backstop_pace() {
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    for _ in 0..3 {
        let snap = d
            .begin_mirror_tick_with(wl(), now(), WITH_SECRET, |_, _| modified("\"w1\""))
            .with_lister(counting(calls.clone()));
        snap.repo(&target("acme/widgets")).unwrap();
        snap.repo(&target("acme/secret")).unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn past_the_backstop_the_repo_is_listed_again() {
    let mut d = Discovery::with_backstop(Duration::ZERO);
    let calls = Arc::new(AtomicU64::new(0));
    for _ in 0..2 {
        let snap = d
            .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
            .with_lister(counting(calls.clone()));
        snap.repo(&target("acme/widgets")).unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn a_failed_listing_is_tier_none_and_is_not_retried_until_the_backstop() {
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    let failing = |calls: Arc<AtomicU64>| {
        move |_: &Target, _: &AtomicU64, _: Tier| -> Result<RepoSnapshot> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(anyhow!("no credential"))
        }
    };
    for _ in 0..2 {
        let snap = d
            .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
            .with_lister(failing(calls.clone()));
        let err = snap.repo(&target("acme/widgets")).unwrap_err();
        assert!(format!("{err:#}").contains("no tier answered"), "{err:#}");
        let stats = snap.stats();
        assert_eq!(stats.tier, "none");
        // Why the repo left the first tier, not why the next one failed.
        assert_eq!(stats.fallback_reason.as_deref(), Some("status"));
        assert!(snap.repos().is_empty(), "no snapshot, so no draw");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_breaker_skip_is_not_paced_but_a_listing_failure_is() {
    use super::fallback::{Fallback, ListFailure, Served};
    let fail = |reason| ListFailure {
        reason,
        detail: String::new(),
    };
    let t0 = std::time::Instant::now();
    let after = t0 + Duration::from_secs(1);
    let mut fb = Fallback::new(Duration::from_secs(60));

    // A breaker skip sent nothing: serves `Failed` now, retried next tick.
    let served = fb.finish("acme/widgets", t0, Err(fail("breaker")));
    assert!(matches!(served, Served::Failed(f) if f.reason == "breaker"));
    assert!(fb.paced("acme/widgets", after).is_none());

    // A listing failure is still paced for the backstop.
    fb.finish("acme/old", t0, Err(fail("listing")));
    assert!(matches!(
        fb.paced("acme/old", after),
        Some(Served::Failed(f)) if f.reason == "listing"
    ));

    // A breaker skip after a good listing leaves the window untouched.
    fb.finish("acme/new", t0, Ok(listed("acme/new", Tier::Gh)));
    let skip = t0 + Duration::from_secs(30);
    fb.finish("acme/new", skip, Err(fail("breaker")));
    assert!(matches!(fb.paced("acme/new", skip), Some(Served::Paced(_))));
    assert!(fb.paced("acme/new", t0 + Duration::from_secs(61)).is_none());
}

#[test]
fn a_reserve_refusal_ends_discovery_draws_from_the_last_listing_and_spares_the_breaker() {
    use crate::gh_invocation::purpose;
    let mut d = Discovery::with_backstop(Duration::ZERO);
    let calls = Arc::new(AtomicU64::new(0));
    // Tick 1 lists both repos.
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
        .with_lister(counting(calls.clone()));
    let last = snap.repo(&target("acme/widgets")).unwrap();
    snap.repo(&target("acme/old")).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Tick 2: the gateway refuses the first listing for its reserve.
    let attempts = Arc::new(AtomicU64::new(0));
    let refusing = {
        let attempts = attempts.clone();
        move |_: &Target, _: &AtomicU64, _: Tier| -> Result<RepoSnapshot> {
            attempts.fetch_add(1, Ordering::SeqCst);
            purpose::end_discovery();
            Err(anyhow!("gh: loom-gateway-reserve: discovery refused (HTTP 429)"))
        }
    };
    let breaker_before =
        format!("{:?}", crate::rate_limit_breaker::global().map(|b| b.is_suppressed(Utc::now())));
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
        .with_lister(refusing);
    let again = snap.repo(&target("acme/widgets")).unwrap();
    assert!(Arc::ptr_eq(&last, &again), "drawn from the last listing");
    assert!(snap.stale_listing("Acme/Widgets"));
    snap.repo(&target("acme/old")).unwrap();
    purpose::reopen_discovery();
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "the refusal ended the tick's discovery");
    let stats = snap.stats();
    assert_eq!(stats.fallback_reason.as_deref(), Some("reserve"));
    assert_eq!(stats.tier, "gateway");
    let breaker_after =
        format!("{:?}", crate::rate_limit_breaker::global().map(|b| b.is_suppressed(Utc::now())));
    assert_eq!(breaker_before, breaker_after, "a reserve refusal leaves the breaker alone");

    // Tick 3 tries the first tier again.
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Mirror);
}

#[test]
fn a_reserve_refusal_with_no_earlier_listing_draws_nothing() {
    use crate::gh_invocation::purpose;
    let mut d = Discovery::default();
    let snap = d
        .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| failed(503))
        .with_lister(|_, _, _| {
            purpose::end_discovery();
            Err(anyhow!("loom-gateway-reserve"))
        });
    assert!(snap.repo(&target("acme/widgets")).is_err());
    purpose::reopen_discovery();
    let stats = snap.stats();
    assert_eq!((stats.tier, stats.fallback_reason.as_deref()), ("none", Some("reserve")));
}

#[test]
fn the_standalone_chain_makes_no_mirror_or_gateway_request() {
    let mut d = Discovery::default();
    let snap = d
        .begin_tick(Chain::standalone(), now(), &[] as &[String])
        .with_lister(|t, reads, tier| {
            reads.fetch_add(1, Ordering::Relaxed);
            Ok(listed(&t.slug, tier))
        });
    let repo = snap.repo(&target("acme/widgets")).unwrap();
    assert_eq!(repo.tier, Tier::Gh);
    let stats = snap.stats();
    assert_eq!((stats.backend, stats.tier), ("direct", "gh"));
    assert_eq!(stats.worklist_outcome, None, "no worklist was asked");
    assert_eq!(stats.discovery_forge_reads, 1);
}

#[test]
fn the_direct_chains_list_every_tick_with_no_pace() {
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    for _ in 0..2 {
        let snap = d
            .begin_tick(Chain::fleet(Mode::Direct, Tier::Gateway), now(), &[] as &[String])
            .with_lister(counting(calls.clone()));
        assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn stale_repos_counts_unrequested_and_unvouched_worklist_entries() {
    let mut body = worklist_body();
    body["repos"]["acme/new"] = json!({ "status": "backfilling" });
    let mut backend = mirror::MirrorBackend::default();
    let worklist = backend.fetch_all_with(|_| Fetched {
        outcome: Ok(Conditional::Modified { etag: None, body }),
        latency: Duration::ZERO,
    });
    assert_eq!(worklist.slugs(), ["acme/new", "acme/old", "acme/widgets"]);

    assert_eq!(worklist.repo("acme/new", now()).unwrap_err(), mirror::Miss::Unvouched);
    // acme/new has no evidence time, and acme/old is past the bound even
    // though nobody requested it. The fresh acme/widgets contributes zero.
    assert_eq!(worklist.stale_repos(now()), 2);
}

#[test]
fn a_stale_repo_is_served_with_its_watermark_recorded() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    // acme/old was last reconciled four hours ago: past the 600 s bound.
    let old = snap.repo(&target("acme/old")).unwrap();
    assert!(old.rows.is_empty());
    let mark = old.watermark.as_ref().unwrap();
    assert_eq!(mark.age_secs(now()), Some(4 * 3600));
    snap.repo(&target("acme/widgets")).unwrap();
    assert!(snap.stale_listing("acme/old"));
    assert!(!snap.stale_listing("acme/widgets"));
    let stats = snap.stats();
    assert_eq!(stats.tier, "mirror", "stale is served, not refused");
    assert_eq!(stats.oldest_watermark_age_secs, Some(4 * 3600));
    assert_eq!(stats.stale_repos, 1);
    assert_eq!(stats.discovery_forge_reads, 0);
}

/// #17963: incomplete worklist rows are resolved before a Builder can be
/// drawn. Exercise the actual worklist decoding, gather and weigh path.
#[test]
#[serial]
fn incomplete_worklist_rows_are_resolved_before_drawing_a_builder() {
    use crate::env_test_support::EnvGuard;
    use crate::gh_invocation::test_support::stub;
    use crate::step_dispatch::{
        gather,
        item_draw::{weigh, WeighContext},
        stage_entry::StageEntryProvider,
    };
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
    use crate::work_finder::step_item::Step;

    const PROFILE: &str = "cloud-profile:fixture";
    const MARKER: &str = "<!-- loom:capability=cloud-profile:fixture -->";
    let member = json!({"number":7,"body":MARKER,"user":{"login":"alice"},"author_association":"MEMBER","comments":0});
    let mut outsider = member.clone();
    outsider["author_association"] = json!("NONE");
    let mut empty = member.clone();
    empty["body"] = Value::Null;
    let incomplete = json!({"number":7,"body":MARKER,"user":{"login":"alice"},"comments":0});
    for (name, listed_body, reply, holds_profile, drawn) in [
        ("bodyless", None, Some(&empty), false, 1),
        ("bodyless-failed", None, None, true, 0),
        ("member", Some(MARKER), Some(&member), false, 0),
        ("member-capable", Some(MARKER), Some(&member), true, 1),
        ("outsider", Some(MARKER), Some(&outsider), false, 1),
        ("unread", Some(MARKER), None, true, 0),
        ("incomplete", Some(MARKER), Some(&incomplete), true, 0),
    ] {
        let reply = reply.map_or_else(|| "exit 1".into(), |value| format!("echo '{value}'"));
        let dir = tempfile::tempdir().unwrap();
        let slug = format!("acme/bodyless-{name}");
        let script =
            format!("case \"$*\" in *repos/{slug}/issues/7*) {reply} ;; *) exit 1 ;; esac");
        let gh = stub(dir.path(), "gh", &script);
        let _env = EnvGuard::set("LOOM_REPO", &slug)
            .and_set("LOOM_GH_BIN", Some(gh.as_os_str()))
            .and_set("LOOM_FORGE_TYPE", Some("github".as_ref()));
        let mut cfg = SweepRegistryConfig::new(dir.path().to_path_buf());
        cfg.gh_bin = Some(gh);
        let registry = SweepRegistry::shared(cfg);
        let mut provider = StageEntryProvider::load(None, 0);
        let mut item = json!({"number": 7, "type": "issue", "state": "open",
            "labels": ["loom:issue"],
            "labels_at": {"loom:issue": "2026-10-16T11:00:00Z"}});
        if let Some(body) = listed_body {
            item["body"] = json!(body);
            item["author"] = json!("alice");
            item["comments"] = json!(0);
        }
        let body = json!({"repos": {slug.as_str(): {
            "status": "ok",
            "watermark": {"known": true, "repo": slug.as_str(), "served_at": now(),
                "last_reconciled_at": "2026-10-16T11:55:00Z"},
            "items": [item]
        }}})
        .to_string();
        let (base, _) = serve(vec![(200, Some("\"w1\""), body)]);
        let mut discovery = Discovery::unseeded(BACKSTOP);
        let active = crate::forge_mirror::Active::for_test(&base, Duration::from_secs(600));
        let worklist = discovery.mirror.fetch_from(&active, [slug.as_str()]);
        let snap = discovery.snapshot(wl(), State::Mirror(worklist), now(), next_order());
        let mut capabilities = crate::capability::HostCapabilities::default();
        if holds_profile {
            capabilities.host.insert(PROFILE.into());
        }
        let gathered = gather::gather(
            dir.path(),
            &registry,
            &snap,
            |_| false,
            &capabilities,
            &mut provider,
            now(),
        )
        .unwrap()
        .unwrap();
        let ctx = WeighContext {
            now: now(),
            build_backoff_engaged: false,
            pool_exhausted_roles: Default::default(),
            parked_roles: Default::default(),
            host_id: String::new(),
            workspace_idx: 0,
            cooldowns: Default::default(),
        };
        let weighing = weigh(&gathered.inputs, &ctx, &Default::default());
        assert_eq!(weighing.pool.len(), drawn, "{name}");
        assert!(weighing.pool.iter().all(|d| d.step == Step::Builder));
        if name == "member-capable" {
            assert_eq!(gathered.inputs[0].item.required_capabilities, [PROFILE]);
        }
    }
}

#[test]
#[serial(loom_config_env)]
fn a_shorter_worklist_bound_holds_builders_while_the_issue_remains_visible() {
    use crate::env_test_support::EnvGuard;
    use crate::gh_invocation::test_support::stub;
    use crate::step_dispatch::{
        driver::{shape_pool, ListingState},
        gather,
        item_draw::{weigh, WeighContext},
        stage_entry::StageEntryProvider,
    };
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
    use crate::work_finder::step_item::Step;

    let dir = tempfile::tempdir().unwrap();
    let slug = "acme/builder-watermark";
    let gh = stub(dir.path(), "gh", "exit 1");
    let _env = EnvGuard::set("LOOM_REPO", slug)
        .and_set("LOOM_GH_BIN", Some(gh.as_os_str()))
        .and_set("LOOM_FORGE_TYPE", Some("github".as_ref()));
    let mut cfg = SweepRegistryConfig::new(dir.path().to_path_buf());
    cfg.gh_bin = Some(gh);
    let registry = SweepRegistry::shared(cfg);
    let mut provider = StageEntryProvider::load(None, 0);
    let body = json!({"repos": {slug: {
        "status": "ok",
        "watermark": {"known": true, "repo": slug, "served_at": now(),
            "last_reconciled_at": "2026-10-16T11:55:00Z"},
        "items": [{"number": 7, "type": "issue", "state": "open", "labels": ["loom:issue"],
            "body": "", "author": "alice", "author_association": "MEMBER",
            "labels_at": {"loom:issue": "2026-10-16T11:00:00Z"}}]
    }}})
    .to_string();
    let (base, _) = serve(vec![(200, Some("\"w1\""), body), (304, None, String::new())]);
    let mut discovery = Discovery::unseeded(BACKSTOP);
    let ctx = WeighContext {
        now: now(),
        build_backoff_engaged: false,
        pool_exhausted_roles: Default::default(),
        parked_roles: Default::default(),
        host_id: String::new(),
        workspace_idx: 0,
        cooldowns: Default::default(),
    };

    for (bound, stale) in [(600, false), (60, true)] {
        let active = crate::forge_mirror::Active::for_test(&base, Duration::from_secs(bound));
        let worklist = discovery.mirror.fetch_from(&active, [slug]);
        assert_eq!(worklist.not_modified, stale);
        let snap = discovery.snapshot(wl(), State::Mirror(worklist), now(), next_order());
        let gathered = gather::gather(
            dir.path(),
            &registry,
            &snap,
            |_| false,
            &Default::default(),
            &mut provider,
            now(),
        )
        .unwrap()
        .unwrap();
        let repo = snap.repo(&target(slug)).unwrap();
        assert_eq!(repo.tier, Tier::Mirror);
        assert_eq!(repo.rows.len(), 1);
        assert_eq!(repo.rows[0].number, 7);
        assert_eq!(gathered.stale_listing, stale);
        assert_eq!(snap.stats().stale_repos, usize::from(stale));

        let mut weighing = weigh(&gathered.inputs, &ctx, &Default::default());
        assert_eq!(weighing.pool.len(), 1);
        assert_eq!(weighing.pool[0].step, Step::Builder);
        let listing = ListingState {
            pulls_complete: gathered.pulls_complete,
            stale_listing: gathered.stale_listing,
            fixes_only: false,
        };
        assert_eq!(shape_pool(&mut weighing, &Default::default(), listing), usize::from(stale));
        assert_eq!(weighing.pool.is_empty(), stale);
    }
}

#[test]
#[serial(loom_config_env)]
fn a_stale_mirror_discovers_doctor_without_vouching_for_unchanged_inputs() {
    check_doctor_mirror_freshness();
}

#[serial]
fn check_doctor_mirror_freshness() {
    use crate::env_test_support::EnvGuard;
    use crate::gh_invocation::test_support::stub;
    use crate::step_dispatch::{gather, stage_entry::StageEntryProvider};
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
    use crate::work_finder::step_item::Step;

    let dir = tempfile::tempdir().unwrap();
    let slug = "acme/doctor-watermark";
    let gh = stub(
        dir.path(),
        "gh",
        r#"case "$*" in
        *"git/ref/heads/main"*) echo '{"object":{"type":"commit","sha":"base"}}' ;;
        *"graphql"*) echo '{"data":{"repository":{"pullRequest":{"reviews":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}' ;;
        *"/comments"*"--include"*) printf 'HTTP/2.0 200 OK\r\n\r\n[]\n' ;;
        *) exit 1 ;;
    esac"#,
    );
    let _env = EnvGuard::set("LOOM_REPO", slug)
        .and_set("LOOM_GH_BIN", Some(gh.as_os_str()))
        .and_set("LOOM_FORGE_TYPE", Some("github".as_ref()));
    let mut cfg = SweepRegistryConfig::new(dir.path().to_path_buf());
    cfg.gh_bin = Some(gh);
    let registry = Arc::new(Mutex::new(SweepRegistry::new(cfg)));
    let mut discovery = Discovery::unseeded(BACKSTOP);
    let mut provider = StageEntryProvider::load(None, 0);
    for (reconciled, fresh) in [("08:00:00", false), ("11:59:00", true)] {
        let snap = discovery.begin_mirror_tick_with(wl(), now(), [slug], |_, _| Fetched {
            outcome: Ok(Conditional::Modified { etag: None, body: json!({"repos": {slug: {
                "watermark": {"known": true, "repo": slug, "served_at": now(),
                    "last_reconciled_at": format!("2026-10-16T{reconciled}Z")},
                "items": [{"number": 9, "type": "pr", "state": "open", "labels": ["loom:changes-requested"],
                    "head_sha": "abcdef0", "base_ref": "main", "head_repo": slug,
                    "comments": 0, "checks": {"state": "success"}}]
            }}}) }),
            latency: Duration::ZERO,
        });
        let g = gather::gather(
            dir.path(),
            &registry,
            &snap,
            |_| false,
            &Default::default(),
            &mut provider,
            now(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(g.inputs.len(), 1);
        let item = &g.inputs[0].item;
        assert_eq!(item.step(), Some(Step::Doctor));
        assert_eq!(g.pulls_complete, fresh, "pulls at {reconciled}");
        assert_eq!(g.heads.contains_key(&9), fresh, "heads at {reconciled}");
        assert_eq!(
            item.inputs
                .as_ref()
                .is_some_and(|f| f.is_complete_for("doctor")),
            fresh,
            "at {reconciled}: {:?}",
            snap.stats().step_inputs
        );
        assert_eq!(snap.stats().stale_repos, usize::from(!fresh));
    }
}

#[test]
fn a_repo_the_mirror_cannot_vouch_for_is_not_served_but_others_are() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit); 6] = [
        ("known false", |w| w["known"] = json!(false)),
        ("known absent", |w| {
            w.as_object_mut().unwrap().remove("known");
        }),
        ("gone", |w| w["gone"] = json!("moved to acme/new")),
        ("another repo", |w| w["repo"] = json!("acme/other")),
        ("no repo named", |w| {
            w.as_object_mut().unwrap().remove("repo");
        }),
        ("never reconciled", |w| {
            w.as_object_mut().unwrap().remove("last_reconciled_at");
        }),
    ];
    for (why, edit) in cases {
        let mut body = worklist_body();
        edit(&mut body["repos"]["acme/old"]["watermark"]);
        let mut d = Discovery::default();
        let calls = Arc::new(AtomicU64::new(0));
        let snap = d
            .begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
                outcome: Ok(Conditional::Modified {
                    etag: Some("\"w3\"".into()),
                    body: body.clone(),
                }),
                latency: Duration::ZERO,
            })
            .with_lister(counting(calls.clone()));
        assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Mirror, "{why}");
        assert_eq!(snap.repo(&target("acme/old")).unwrap().tier, Tier::Gateway, "{why}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{why}: only the unvouched repo falls back");
        assert_eq!(snap.stats().fallback_repos, vec!["acme/old"], "{why}");
    }
}

#[test]
fn an_uppercase_repo_in_the_watermark_is_still_vouched_for() {
    let mut body = worklist_body();
    body["repos"]["acme/old"]["watermark"]["repo"] = json!("ACME/Old");
    let mut d = Discovery::default();
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| Fetched {
        outcome: Ok(Conditional::Modified {
            etag: Some("\"w4\"".into()),
            body: body.clone(),
        }),
        latency: Duration::ZERO,
    });
    assert_eq!(snap.repo(&target("acme/old")).unwrap().tier, Tier::Mirror);
}

#[test]
fn the_repo_is_read_once_per_tick() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    let snap = d.begin_mirror_tick_with(wl(), now(), BOTH, |_, _| modified("\"w1\""));
    let a = snap.repo(&target("acme/widgets")).unwrap();
    let b = snap.repo(&target("ACME/WIDGETS")).unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    assert_eq!(snap.repos().len(), 1);
}

#[test]
fn the_direct_backend_reports_no_worklist_facts_until_it_lists() {
    let mut d = Discovery::with_backstop(BACKSTOP);
    let snap = d.begin_tick(Chain::standalone(), now(), &[] as &[String]);
    let stats = snap.stats();
    assert_eq!(stats.backend, "direct");
    assert_eq!(stats.worklist_latency_ms, None);
    assert_eq!(stats.not_modified, None);
    assert_eq!(stats.discovery_forge_reads, 0);
}

#[test]
fn the_mirror_backend_never_reaches_a_per_repo_listing_path() {
    for file in ["mirror.rs", "worklist.rs"] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/discovery")
            .join(file);
        let text = std::fs::read_to_string(path).unwrap();
        let code: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!code.contains("list_open"), "{file} must not call a per-repo listing");
        assert!(!code.contains("forge_listing::list"), "{file}");
    }
}

// ----------------------------------------------------------- over HTTP

type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// The request head off `stream`, up to its blank line.
fn read_head(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while buf.len() < 16_384 && !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(_) => buf.push(b[0]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// The `repos` query of a request line, decoded and split; `None` when the
/// request named none.
fn repos_of(line: &str) -> Option<Vec<String>> {
    let path = line.split_whitespace().nth(1)?;
    let url = reqwest::Url::parse(&format!("http://mirror{path}")).ok()?;
    let repos = url
        .query_pairs()
        .find(|(k, _)| k == "repos")?
        .1
        .into_owned();
    (!repos.is_empty()).then(|| repos.split(',').map(str::to_string).collect())
}

/// Answers each connection in turn: `(status, etag, body)`. Records the
/// request line and its `If-None-Match`.
fn serve(responses: Vec<(u16, Option<&'static str>, String)>) -> (String, Seen) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let seen_t = seen.clone();
    std::thread::spawn(move || {
        for (i, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { break };
            let head = read_head(&mut stream);
            let mut lines = head.lines();
            let line = lines.next().unwrap_or_default().to_string();
            let inm = lines
                .find(|l| l.to_ascii_lowercase().starts_with("if-none-match:"))
                .map(|l| l[14..].trim().to_string());
            seen_t.lock().unwrap().push((line, inm));
            let (status, etag, body) = responses
                .get(i)
                .or_else(|| responses.last())
                .cloned()
                .unwrap();
            let etag = etag.map_or(String::new(), |e| format!("ETag: {e}\r\n"));
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    (format!("http://{addr}"), seen)
}

#[test]
#[serial]
fn against_a_fake_server_a_tick_is_one_request_and_the_next_is_a_304() {
    let (base, seen) = serve(vec![
        (200, Some("\"w1\""), worklist_body().to_string()),
        (304, None, String::new()),
        (503, None, "{}".to_string()),
    ]);
    crate::forge_mirror::set_active(Some(Arc::new(crate::forge_mirror::Active::for_test(
        &base,
        Duration::from_secs(600),
    ))));
    let mut d = Discovery::with_backstop(BACKSTOP);

    let first = d.begin_tick(wl(), now(), BOTH);
    assert_eq!(first.repo(&target("acme/widgets")).unwrap().rows.len(), 2);
    assert_eq!(first.stats().not_modified, Some(false));

    let second = d.begin_tick(wl(), now(), BOTH);
    assert_eq!(second.repo(&target("acme/widgets")).unwrap().rows.len(), 2);
    assert_eq!(second.stats().not_modified, Some(true));
    assert_eq!(second.stats().discovery_forge_reads, 0);

    // A 5xx falls to the next tier rather than serving the old body.
    let third = d
        .begin_tick(wl(), now(), BOTH)
        .with_lister(counting(Arc::default()));
    assert_eq!(third.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    assert_eq!(third.stats().worklist_outcome, Some("error"));

    crate::forge_mirror::set_active(None);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "one request per tick, nothing else");
    assert!(
        seen.iter().all(|(line, _)| {
            line.starts_with("GET /v1/mirror/worklist?")
                && repos_of(line) == Some(vec!["acme/old".to_string(), "acme/widgets".to_string()])
        }),
        "{seen:?}"
    );
    assert_eq!(seen[0].1, None);
    assert_eq!(seen[1].1.as_deref(), Some("\"w1\""));
}

#[test]
#[serial]
fn a_caller_held_mirror_reads_the_worklist_without_the_global() {
    let (base, seen) = serve(vec![
        (200, Some("\"w1\""), worklist_body().to_string()),
        (304, None, String::new()),
    ]);
    crate::forge_mirror::set_active(None);
    let own = crate::forge_mirror::Active::with_key(
        base,
        "2ge_captain_key_0123456789abcdef".to_string(),
        Duration::from_secs(600),
        Duration::from_secs(30),
    );
    let mut backend = mirror::MirrorBackend::default();

    let first = backend.fetch_all_from(&own);
    assert!(!first.not_modified);
    assert_eq!(first.repo("acme/widgets", now()).unwrap().rows.len(), 2);
    assert_eq!(first.slugs(), ["acme/old", "acme/widgets"], "every repo the key reads");

    let second = backend.fetch_all_from(&own);
    assert!(second.not_modified);
    assert_eq!(second.repo("acme/widgets", now()).unwrap().rows.len(), 2);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|(line, _)| line.starts_with("GET /v1/mirror/worklist HTTP")),
        "{seen:?}"
    );
    assert_eq!(seen[0].1, None);
    assert_eq!(seen[1].1.as_deref(), Some("\"w1\""));
}

#[test]
#[serial]
fn an_inactive_mirror_falls_to_the_next_tier() {
    crate::forge_mirror::set_active(None);
    let mut d = Discovery::default();
    let snap = d
        .begin_tick(wl(), now(), BOTH)
        .with_lister(counting(Arc::default()));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    let stats = snap.stats();
    assert_eq!(stats.worklist_error_class, Some("transport"));
    assert_eq!(stats.worklist_outcome, Some("error"));
    assert_eq!((stats.repos_error, stats.discovery_forge_reads), (1, 1), "the repo read");
}

// ------------------------------------------------------- batching (#18139)

/// The process-global mirror at `base`, switched off again on drop.
pub(crate) struct LiveMirror;

impl LiveMirror {
    pub(crate) fn at(base: &str) -> Self {
        crate::forge_mirror::set_active(Some(Arc::new(crate::forge_mirror::Active::for_test(
            base,
            Duration::from_secs(600),
        ))));
        Self
    }
}

impl Drop for LiveMirror {
    fn drop(&mut self) {
        crate::forge_mirror::set_active(None);
    }
}

/// One request the fake mirror saw.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    /// The request line.
    line: String,
    /// The `repos` query, decoded and split; `None` when none was sent.
    pub(crate) repos: Option<Vec<String>>,
    /// `If-None-Match`, when sent.
    pub(crate) if_none_match: Option<String>,
}

/// `n` distinct repos, `acme/repo-000` on: sorted as they are named.
fn many(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("acme/repo-{i:03}")).collect()
}

/// A worklist body vouching for every slug in `slugs`: each `ok`, reconciled
/// a minute ago, one open issue `number`.
pub(crate) fn vouched(slugs: &[String], number: u64) -> Value {
    let repos: serde_json::Map<String, Value> = slugs
        .iter()
        .map(|slug| {
            (
                slug.to_ascii_lowercase(),
                json!({
                    "status": "ok",
                    "watermark": { "known": true, "repo": slug.to_ascii_lowercase(), "latest_seq": 1,
                                   "served_at": now(), "last_reconciled_at": "2026-10-16T11:59:00Z" },
                    "items": [{ "number": number, "type": "issue", "state": "open",
                                "labels": ["loom:issue"] }],
                }),
            )
        })
        .collect();
    json!({ "repos": repos })
}

/// A mirror that requires `repos` (#18139): `400` for a missing, empty or
/// oversized list, otherwise every named repo vouched, `304` when the
/// request's validator is the list's. `delay` says how long a request for
/// its repos waits before answering. Answers connections concurrently and
/// records every request.
pub(crate) fn strict_mirror(
    delay: impl Fn(&[String]) -> Duration + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Request>>>) {
    strict_mirror_of(delay, |repos| vouched(repos, 7))
}

/// [`strict_mirror`] with the body a `200` for its repos carries.
pub(crate) fn strict_mirror_of(
    delay: impl Fn(&[String]) -> Duration + Send + Sync + 'static,
    body: impl Fn(&[String]) -> Value + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Request>>>) {
    use std::hash::{Hash as _, Hasher as _};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<Request>>> = Arc::default();
    let (seen_t, delay, body) = (seen.clone(), Arc::new(delay), Arc::new(body));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (seen, delay, rows) = (seen_t.clone(), delay.clone(), body.clone());
            std::thread::spawn(move || {
                let head = read_head(&mut stream);
                let line = head.lines().next().unwrap_or_default().to_string();
                let request = Request {
                    line: line.clone(),
                    repos: repos_of(&line),
                    if_none_match: head
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("if-none-match:"))
                        .map(|l| l[14..].trim().to_string()),
                };
                seen.lock().unwrap().push(request.clone());
                let answer = match &request.repos {
                    None => (
                        400,
                        None,
                        r#"{"error":"missing_repos","detail":"repos=owner/name[,owner/name...] is required"}"#
                            .to_string(),
                    ),
                    Some(repos) if repos.is_empty() => {
                        (400, None, r#"{"error":"empty_repos"}"#.to_string())
                    }
                    Some(repos) if repos.len() > mirror::MAX_REPOS_PER_REQUEST => (
                        400,
                        None,
                        r#"{"error":"too_many_repos","detail":"at most 128 repos per request"}"#
                            .to_string(),
                    ),
                    Some(repos) => {
                        std::thread::sleep(delay(repos));
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        repos.join(",").hash(&mut hasher);
                        let etag = format!("\"w{:x}\"", hasher.finish());
                        if request.if_none_match.as_deref() == Some(etag.as_str()) {
                            (304, None, String::new())
                        } else {
                            (200, Some(etag), rows(repos).to_string())
                        }
                    }
                };
                let (status, etag, body) = answer;
                let etag = etag.map_or(String::new(), |e| format!("ETag: {e}\r\n"));
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// A `200` for `slugs`: `etag`, and one open issue `number` a repo.
fn answer(slugs: &[String], etag: &str, number: u64, latency: Duration) -> Fetched {
    Fetched {
        outcome: Ok(Conditional::Modified {
            etag: Some(etag.to_string()),
            body: vouched(slugs, number),
        }),
        latency,
    }
}

fn not_modified(latency: Duration) -> Fetched {
    Fetched {
        outcome: Ok(Conditional::NotModified),
        latency,
    }
}

/// `n` distinct targets in two batches: every target, then the first
/// batch's slugs and the second's.
fn two_batches(n: usize) -> (Vec<String>, Vec<String>, Vec<String>) {
    let all = many(n);
    let (first, last) = all.split_at(mirror::MAX_REPOS_PER_REQUEST);
    (all.clone(), first.to_vec(), last.to_vec())
}

fn strslugs(slugs: &[String]) -> Vec<&str> {
    slugs.iter().map(String::as_str).collect()
}

#[test]
fn the_batches_name_each_distinct_target_once_and_an_empty_tick_asks_nothing() {
    use mirror::Identity;
    assert_eq!(
        mirror::batches(["Acme/Widgets", "acme/widgets", "acme/old"]),
        vec![Identity::Repos(vec![
            "acme/old".into(),
            "acme/widgets".into()
        ])]
    );
    let asks = mirror::batches(many(129));
    assert_eq!(asks.len(), 2);
    let (first, last) = (&asks[0], &asks[1]);
    assert!(matches!(first, Identity::Repos(s) if s.len() == 128));
    assert!(matches!(last, Identity::Repos(s) if strslugs(s) == ["acme/repo-128"]));

    // An empty tick: no request, and every repo falls to the next tier.
    let mut d = Discovery::default();
    let calls = Arc::new(AtomicU64::new(0));
    let snap = d
        .begin_mirror_tick_with(wl(), now(), &[] as &[&str], |_, _| panic!("no target, no request"))
        .with_lister(counting(calls.clone()));
    assert_eq!(snap.repo(&target("acme/widgets")).unwrap().tier, Tier::Gateway);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let stats = snap.stats();
    let got = (stats.worklist_outcome, stats.not_modified, stats.worklist_latency_ms);
    assert_eq!(got, (Some("ok"), Some(false), Some(0)));
}

#[test]
#[serial]
fn against_a_mirror_that_requires_repos_a_small_tick_and_a_129_repo_tick_are_served_whole() {
    let (base, seen) = strict_mirror(|_| Duration::ZERO);
    crate::forge_mirror::set_active(Some(Arc::new(crate::forge_mirror::Active::for_test(
        &base,
        Duration::from_secs(600),
    ))));
    let mut d = Discovery::with_backstop(BACKSTOP);
    let no_listing = |_: &Target, _: &AtomicU64, _: Tier| -> Result<RepoSnapshot> {
        panic!("a vouched worklist lists nothing")
    };

    let small = d.begin_tick(wl(), now(), BOTH).with_lister(no_listing);
    for slug in BOTH {
        assert_eq!(small.repo(&target(slug)).unwrap().tier, Tier::Mirror);
    }
    let stats = small.stats();
    assert_eq!((stats.discovery_forge_reads, stats.worklist_outcome), (0, Some("ok")));

    let all = many(129);
    let big = d.begin_tick(wl(), now(), &all).with_lister(no_listing);
    for slug in &all {
        assert_eq!(big.repo(&target(slug)).unwrap().tier, Tier::Mirror, "{slug}");
    }
    let stats = big.stats();
    assert_eq!(
        (stats.repos, stats.repos_ok, stats.discovery_forge_reads, stats.tier),
        (129, 129, 0, "mirror")
    );

    // The same targets again: both batches revalidate and get `304`s.
    let again = d.begin_tick(wl(), now(), &all).with_lister(no_listing);
    for slug in &[&all[0], &all[127], &all[128]] {
        assert_eq!(again.repo(&target(slug)).unwrap().tier, Tier::Mirror, "{slug}");
    }
    assert_eq!(again.stats().not_modified, Some(true));

    crate::forge_mirror::set_active(None);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 5, "1 batch for the small tick, 2 for each big one: {seen:#?}");
    // A tick's batches go out together, so the mirror sees them in any order.
    let requests = |range: std::ops::Range<usize>| {
        let mut batch = seen[range].to_vec();
        batch.sort_by_key(|r| std::cmp::Reverse(r.repos.as_ref().map_or(0, Vec::len)));
        batch
    };
    let small_seen = requests(0..1);
    assert_eq!(small_seen[0].repos, Some(vec!["acme/old".into(), "acme/widgets".into()]));
    assert!(small_seen[0].if_none_match.is_none());
    let big_seen = requests(1..3);
    let (first, second) = (big_seen[0].repos.clone().unwrap(), big_seen[1].repos.clone().unwrap());
    assert_eq!((first.len(), second.len()), (128, 1));
    assert_eq!(first, many(128));
    assert_eq!(strslugs(&second), ["acme/repo-128"]);
    assert!(
        big_seen.iter().all(|r| r.if_none_match.is_none()),
        "new batches are unconditional"
    );
    let again_seen = requests(3..5);
    assert_eq!(again_seen[0].repos, Some(first));
    assert_eq!(again_seen[1].repos, Some(second));
    let validators = (&again_seen[0].if_none_match, &again_seen[1].if_none_match);
    assert!(validators.0.is_some() && validators.1.is_some(), "{validators:?}");
    assert_ne!(validators.0, validators.1, "each batch sends its own ETag");
    assert!(
        seen.iter()
            .all(|r| r.line.starts_with("GET /v1/mirror/worklist?repos=")),
        "{seen:#?}"
    );
}

#[test]
fn only_an_identical_batch_reuses_its_validator_and_rows() {
    let (all, first, last) = two_batches(129);
    let last_slug = last[0].clone();
    let mut d = Discovery::default();

    // Tick 1: both batches `200`, each with its own ETag and rows.
    let tick = d.begin_mirror_tick_with(wl(), now(), &all, |slugs, etag| {
        assert_eq!(etag, None, "a first request revalidates nothing");
        answer(slugs, &format!("\"e{}\"", slugs.len()), 7, Duration::from_millis(4))
    });
    let before: Vec<_> = all.iter().map(|s| tick.repo(&target(s)).unwrap()).collect();
    assert_eq!(tick.stats().not_modified, Some(false));

    // Tick 2: the first batch `304`s against its ETag; the second answers
    // `200` with a new ETag and new rows.
    let tick = d.begin_mirror_tick_with(wl(), now(), &all, |slugs, etag| {
        if slugs.len() == 128 {
            assert_eq!(etag, Some("\"e128\""));
            not_modified(Duration::from_millis(2))
        } else {
            assert_eq!(etag, Some("\"e1\""));
            answer(slugs, "\"e1b\"", 9, Duration::from_millis(6))
        }
    });
    for (i, slug) in first.iter().enumerate() {
        let repo = tick.repo(&target(slug)).unwrap();
        assert!(Arc::ptr_eq(&before[i], &repo), "{slug}: the first batch's cached body");
    }
    let fresh = tick.repo(&target(&last_slug)).unwrap();
    assert_eq!(fresh.rows[0].number, 9, "the second batch's new rows");
    let stats = tick.stats();
    let got = (stats.worklist_outcome, stats.not_modified, stats.worklist_latency_ms);
    assert_eq!(got, (Some("ok"), Some(false), Some(6)), "the slowest request, once");
    assert_eq!(stats.discovery_forge_reads, 0);

    // Tick 3: one repo of the first batch is swapped out. That batch is a
    // new identity: unconditional, so a `304` for it supplies nothing and
    // its repos fall back. The second batch is unchanged and revalidates.
    let mut changed: Vec<String> = vec!["acme/aaa".into()];
    changed.extend(all[1..].iter().cloned());
    let calls = Arc::new(AtomicU64::new(0));
    let tick = d
        .begin_mirror_tick_with(wl(), now(), &changed, |slugs, etag| {
            if slugs.len() == 128 {
                assert_eq!(slugs[0], "acme/aaa", "the changed batch");
                assert_eq!(etag, None, "a changed batch revalidates nothing");
            } else {
                assert_eq!(etag, Some("\"e1b\""), "the unchanged batch is conditional");
            }
            not_modified(Duration::from_millis(1))
        })
        .with_lister(counting(calls.clone()));
    for slug in &changed[..128] {
        assert_eq!(tick.repo(&target(slug)).unwrap().tier, Tier::Gateway, "{slug}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 128, "only the changed batch's repos listed");
    let kept = tick.repo(&target(&last_slug)).unwrap();
    assert_eq!((kept.tier, kept.rows[0].number), (Tier::Mirror, 9));
    let stats = tick.stats();
    assert_eq!(stats.worklist_outcome, Some("error"));
    assert_eq!(stats.worklist_error_class, Some("malformed"), "a 304 with nothing cached");
    assert_eq!(stats.not_modified, Some(false));
}

#[test]
fn a_failed_batch_falls_back_alone_and_its_cached_body_is_not_served() {
    let (all, first, last) = two_batches(129);
    let last_slug = last[0].clone();
    let mut d = Discovery::default();

    // Tick 1: both batches `200`. In the first, one repo is still loading
    // and one the mirror cannot vouch for.
    let mut body = vouched(&first, 7);
    body["repos"]["acme/repo-010"]["status"] = json!("backfilling");
    body["repos"]["acme/repo-020"]["watermark"]["known"] = json!(false);
    let tick = d.begin_mirror_tick_with(wl(), now(), &all, |slugs, _| Fetched {
        outcome: Ok(Conditional::Modified {
            etag: Some("\"e\"".into()),
            body: match slugs.len() {
                128 => body.clone(),
                _ => vouched(slugs, 7),
            },
        }),
        latency: Duration::ZERO,
    });
    let cached = tick.repo(&target("acme/repo-000")).unwrap();
    let cached_last = tick.repo(&target(&last_slug)).unwrap();

    // Tick 2: the second batch fails; the first revalidates. The failed
    // batch's repo is listed, not served from its cached body; the healthy
    // batch serves, less the two repos its own answer does not vouch for.
    let calls = Arc::new(AtomicU64::new(0));
    let tick = d
        .begin_mirror_tick_with(wl(), now(), &all, |slugs, etag| {
            assert_eq!(etag, Some("\"e\""));
            if slugs.len() == 128 {
                not_modified(Duration::ZERO)
            } else {
                failed(503)
            }
        })
        .with_lister(counting(calls.clone()));
    assert!(Arc::ptr_eq(&cached, &tick.repo(&target("acme/repo-000")).unwrap()));
    assert_eq!(tick.repo(&target("acme/repo-010")).unwrap().tier, Tier::Gateway, "status");
    assert_eq!(tick.repo(&target("acme/repo-020")).unwrap().tier, Tier::Gateway, "unvouched");
    let listed_last = tick.repo(&target(&last_slug)).unwrap();
    assert_eq!((listed_last.tier, listed_last.source), (Tier::Gateway, Source::Listing));
    for slug in &all {
        tick.repo(&target(slug)).unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3, "no other repo is listed");
    let stats = tick.stats();
    assert_eq!(stats.worklist_outcome, Some("error"));
    assert_eq!(stats.worklist_error_class, Some("status"));
    assert_eq!(
        stats.fallback_reason.as_deref(),
        Some("repo_status"),
        "the first miss in gather order"
    );
    let got = (stats.repos_ok, stats.repos_backfilling, stats.repos_unknown, stats.repos_error);
    assert_eq!(got, (126, 1, 1, 1));
    assert!(stats.fallback_repos.contains(&last_slug), "{:?}", stats.fallback_repos);

    // Tick 3: both revalidate. The failed batch's entry survived its
    // failure, so its repo is back from the mirror with the cached rows.
    let tick = d
        .begin_mirror_tick_with(wl(), now(), &all, |_, etag| {
            assert_eq!(etag, Some("\"e\""));
            not_modified(Duration::ZERO)
        })
        .with_lister(counting(calls.clone()));
    assert!(Arc::ptr_eq(&cached_last, &tick.repo(&target(&last_slug)).unwrap()));
    assert_eq!(calls.load(Ordering::SeqCst), 3, "nothing listed this tick");
    assert_eq!(tick.stats().not_modified, Some(true));
}

#[test]
#[serial]
fn slow_batches_share_one_deadline_and_their_repos_fall_back() {
    let (base, seen) = strict_mirror(|repos| {
        if repos.len() > 1 {
            Duration::from_secs(12)
        } else {
            Duration::ZERO
        }
    });
    let active = crate::forge_mirror::Active::for_test(&base, Duration::from_secs(600));
    // Two slow batches of 128 and a prompt one of 1: one after the other, the
    // slow two alone would wait two budgets.
    let all = many(257);
    let budget = Duration::from_secs(2);
    let mut backend = mirror::MirrorBackend::default();

    let started = Instant::now();
    let worklist = backend.fetch_from_within(&active, &all, budget);
    let waited = started.elapsed();
    assert!(
        waited < budget * 2 - Duration::from_millis(200),
        "one budget for every batch, not one each: {waited:?}"
    );
    assert_eq!(worklist.outcome(), "error");
    assert_eq!(worklist.error_class(), Some("transport"));
    assert!((1_900..3_800).contains(&worklist.latency_ms), "{}", worklist.latency_ms);
    assert_eq!(seen.lock().unwrap().len(), 3, "every batch went out together");

    // The slow batches' repos take fallback; the batch that answered in time
    // still serves.
    let d = Discovery::unseeded(BACKSTOP);
    let calls = Arc::new(AtomicU64::new(0));
    let snap = d
        .snapshot(wl(), State::Mirror(worklist), now(), next_order())
        .with_lister(counting(calls.clone()));
    for slug in &[&all[0], &all[127], &all[128], &all[255]] {
        assert_eq!(snap.repo(&target(slug)).unwrap().tier, Tier::Gateway, "{slug}");
    }
    assert_eq!(snap.repo(&target(&all[256])).unwrap().tier, Tier::Mirror);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let stats = snap.stats();
    assert_eq!(stats.tier, "gateway");
    assert_eq!(stats.fallback_reason.as_deref(), Some("transport"));
}

#[test]
fn the_worklist_span_combines_latency_outcome_and_error_class_across_batches() {
    use crate::observability::ops::dispatch_facts::discovery_attributes;
    let (all, _, _) = two_batches(129);
    let mut d = Discovery::default();
    let attributes = |snap: &TickSnapshot| -> BTreeMap<String, String> {
        discovery_attributes(&snap.stats())
            .into_iter()
            .filter(|(k, _)| k.starts_with("loom.discovery."))
            .collect()
    };
    let read_all = |snap: &TickSnapshot| {
        for slug in &all {
            let _ = snap.repo(&target(slug));
        }
    };
    d.begin_mirror_tick_with(wl(), now(), &all, |slugs, _| {
        answer(slugs, "\"e\"", 7, Duration::from_millis(40))
    });

    // All `304`: the outcome is `not_modified`, no error class, and the
    // latency is the slowest request.
    let tick = d.begin_mirror_tick_with(wl(), now(), &all, |slugs, _| {
        not_modified(if slugs.len() == 128 {
            Duration::from_millis(3)
        } else {
            Duration::from_millis(5)
        })
    });
    read_all(&tick);
    let attrs = attributes(&tick);
    assert_eq!(attrs["loom.discovery.worklist.outcome"], "not_modified");
    assert!(!attrs.contains_key("loom.discovery.worklist.error_class"));
    assert_eq!(attrs["loom.discovery.worklist.latency_ms"], "5");
    assert_eq!(attrs["loom.discovery.tier"], "mirror");
    assert!(!attrs.contains_key("loom.discovery.fallback_reason"), "{attrs:?}");
    assert_eq!(
        (
            attrs["loom.discovery.repos.requested"].as_str(),
            attrs["loom.discovery.repos.ok"].as_str()
        ),
        ("129", "129")
    );

    // Mixed `200`/`304`: `ok`.
    let tick = d.begin_mirror_tick_with(wl(), now(), &all, |slugs, _| {
        if slugs.len() == 128 {
            not_modified(Duration::from_millis(3))
        } else {
            answer(slugs, "\"e2\"", 8, Duration::from_millis(7))
        }
    });
    read_all(&tick);
    let attrs = attributes(&tick);
    assert_eq!(attrs["loom.discovery.worklist.outcome"], "ok");
    assert!(!attrs.contains_key("loom.discovery.worklist.error_class"));
    assert_eq!(attrs["loom.discovery.worklist.latency_ms"], "7");
    assert_eq!(attrs["loom.discovery.tier"], "mirror");

    // Partial failure: `error` with the failed request's class, the tier
    // the fallback reached, and only the failed batch's repos as `error`.
    let tick = d
        .begin_mirror_tick_with(wl(), now(), &all, |slugs, _| {
            if slugs.len() == 128 {
                failed(503)
            } else {
                not_modified(Duration::from_millis(5))
            }
        })
        .with_lister(counting(Arc::default()));
    read_all(&tick);
    let attrs = attributes(&tick);
    assert_eq!(attrs["loom.discovery.worklist.outcome"], "error");
    assert_eq!(attrs["loom.discovery.worklist.error_class"], "status");
    assert_eq!(attrs["loom.discovery.worklist.latency_ms"], "5");
    assert_eq!(attrs["loom.discovery.tier"], "gateway", "the most degraded tier used");
    assert_eq!(attrs["loom.discovery.fallback_reason"], "status");
    let got = (
        attrs["loom.discovery.repos.requested"].as_str(),
        attrs["loom.discovery.repos.ok"].as_str(),
        attrs["loom.discovery.repos.error"].as_str(),
        attrs["loom.discovery.forge_reads"].as_str(),
    );
    assert_eq!(got, ("129", "1", "128", "128"));
    assert_eq!(attrs["loom.discovery.fallback_repos"].split(',').count(), 128);
}

/// The snapshot answers `ReadKind::Discovery` only (ADR-0021 invariant 3):
/// no claim, label-transition or merge module names it, so no such decision
/// can read it. The listing readers that moved onto it (#12307) are named
/// here; each keeps its write-gating checks (`scan_issue`, `mergeable_of`, PR
/// state) live.
#[test]
fn only_the_step_tick_and_its_reporting_name_the_snapshot() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut users = std::collections::BTreeSet::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.starts_with("discovery/") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let names = text.lines().any(|l| {
                let l = l.trim_start();
                !l.starts_with("//")
                    && (l.contains("crate::discovery") || l.contains("TickSnapshot"))
            });
            if names {
                users.insert(rel);
            }
        }
    }
    let expected: std::collections::BTreeSet<String> = [
        // The listing readers (#12307).
        "claim_reconciliation/open_pr_listing.rs",
        "claim_reconciliation/open_pr_listing_tests.rs",
        // Seeds the mirror snapshot for the listing-transport test; no claim,
        // label-transition or merge read (invariant 3).
        "claim_reconciliation/rest_only_tests.rs",
        "observability/queue_blocked.rs",
        "observability/queue_blocked_tests.rs",
        // The eta.stage_entry producer diffs the published snapshot; no forge call.
        "observability/stage_entry_fact.rs",
        "observability/stage_entry_fact_tests.rs",
        "quarantine_reconciliation/listing.rs",
        // Serves the retry a loopback mirror to count its requests; the pass
        // itself (`deferred.rs`) names no snapshot.
        "quarantine_reconciliation/deferred_tests.rs",
        // The gather concurrency is the Direct backend's alone.
        "step_dispatch/gather_budget.rs",
        "observability/ops/dispatch_facts.rs",
        // The hold-age gauges read the published snapshot's labels only; no
        // claim, label-transition or merge read (invariant 3).
        "observability/ops/hold_age.rs",
        "observability/ops/hold_age_tests.rs",
        "step_dispatch/driver.rs",
        // The fleet-capacity fixture constructs synthetic discovery state and
        // uses the standalone chain with fixture Forge responses.
        "step_dispatch/driver_tests.rs",
        "step_dispatch/gather.rs",
        // Seeds `ItemExtras`/`Checks` fixtures for the Judge CI hold (#12317);
        // no claim, label-transition or merge read (invariant 3).
        "step_dispatch/gather_tests.rs",
        // Whole-tick Gitea fixture seeds discovery; no live snapshot read.
        "step_dispatch/tick_tests.rs",
        "work_finder.rs",
        "work_finder/tick_report.rs",
        // The captain's fleet queue reads the worklist/change stream only; it
        // makes no claim, label-transition or merge read (invariant 3).
        "fleet_dispatch/queue.rs",
        "fleet_dispatch/queue_tests.rs",
        "fleet_dispatch/server.rs",
        // Server refusal regressions seed discovery fixtures; no live snapshot read.
        "fleet_dispatch/server_tests.rs",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    assert_eq!(
        users, expected,
        "a new snapshot reader needs review against ADR-0021 invariant 3"
    );
}

/// #18139: a repo the mirror cannot hold is listed on its own forge, even
/// when a `github.com` repo of the same name is in the tick, and neither is
/// served the other's rows, in whichever order they are read.
#[test]
fn a_repo_on_another_forge_is_never_served_the_same_named_github_repo() {
    let github = target("acme/widgets");
    let foreign = Target {
        off_mirror: Some(OffMirror::Host("git.enterprise.example".into())),
        ..target("Acme/Widgets")
    };
    assert_eq!(foreign.key(), "git.enterprise.example/acme/widgets");
    assert_eq!((foreign.mirror_slug(), github.mirror_slug()), (None, Some("acme/widgets")));

    for order in [[&github, &foreign], [&foreign, &github]] {
        let mut d = Discovery::unseeded(BACKSTOP);
        let calls = Arc::new(AtomicU64::new(0));
        let named = order.iter().filter_map(|t| t.mirror_slug());
        let snap = d
            .begin_mirror_tick_with(wl(), now(), named, |slugs, _| {
                assert_eq!(slugs, ["acme/widgets"]);
                modified("\"w1\"")
            })
            .with_lister(counting(calls.clone()));
        for t in order {
            let tier = if t.off_mirror.is_some() {
                Tier::Gateway
            } else {
                Tier::Mirror
            };
            assert_eq!(snap.repo(t).unwrap().tier, tier, "{}", t.key());
            // Again, from the tick's own cache.
            assert_eq!(snap.repo(t).unwrap().tier, tier, "{}", t.key());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only the foreign repo is listed");
        let stats = snap.stats();
        assert_eq!((stats.repos, stats.repos_ok, stats.repos_unknown), (2, 1, 1));
        assert_eq!(stats.fallback_repos, [foreign.key()]);
        // Readers of the tick know repos by bare slug: only GitHub's is theirs.
        let read: Vec<Tier> = snap.repos().iter().map(|r| r.tier).collect();
        assert_eq!(read, [Tier::Mirror]);
    }
}

const ENTERPRISE: &str = "git.enterprise.example";

fn on_enterprise() -> Option<OffMirror> {
    Some(OffMirror::Host(ENTERPRISE.into()))
}

fn placed(root: &published::test_support::MirrorRoot, slug: &str) -> Target {
    Target {
        slug: slug.into(),
        gh_bin: root.gh.clone(),
        root_dir: root.path().to_path_buf(),
        off_mirror: None,
    }
    .checked_for_mirror()
}

/// #18139: a repo is the mirror's only when its forge, `GH_HOST` and the
/// remote it was named from all place it on `github.com`.
#[test]
#[serial]
fn a_repo_on_another_host_is_off_the_mirror() {
    use super::published::test_support::MirrorRoot;
    use crate::env_test_support::EnvGuard;

    let _env = EnvGuard::clear(&["GH_HOST", "LOOM_REPO", "LOOM_FORGE_TYPE"]);
    let root = MirrorRoot::new("acme/one");
    let off = |slug: &str| placed(&root, slug).off_mirror;
    assert_eq!(off("acme/one"), None);
    assert!(off("acme/one,acme/two").is_some(), "not a slug");
    assert_eq!(off("acme/elsewhere"), None, "a new name of a repo on the only host");
    {
        let _gh_host = EnvGuard::set("GH_HOST", ENTERPRISE);
        assert_eq!(off("acme/one"), on_enterprise());
        let _repo = EnvGuard::set("LOOM_REPO", "acme/one");
        assert_eq!(off("acme/one"), on_enterprise());
    }
    {
        let _gitea = EnvGuard::set("LOOM_FORGE_TYPE", "gitea");
        assert_eq!(off("acme/one"), Some(OffMirror::Unverified("gitea".into())));
    }
}

/// #18139: the host is that of the remote `gh` names the repo from, which is
/// not always `origin`, and the fallback listing goes to that host.
#[test]
#[serial]
fn a_repo_is_placed_by_the_remote_gh_chose() {
    use super::published::test_support::MirrorRoot;
    use crate::env_test_support::EnvGuard;

    let _env = EnvGuard::clear(&["GH_HOST", "LOOM_REPO", "LOOM_FORGE_TYPE"]);
    let ent = |slug: &str| format!("https://{ENTERPRISE}/{slug}");
    let pin = ["config", "remote.upstream.gh-resolved", "base"];

    // A `github.com` origin, and an enterprise upstream pinned as the default.
    let github_origin = MirrorRoot::new("acme/fork");
    github_origin.git(&["remote", "add", "upstream", &ent("acme/app")]);
    github_origin.git(&pin);
    // The same with equal slugs, where only the pin tells them apart.
    let same_slug = MirrorRoot::new("acme/app");
    same_slug.git(&["remote", "add", "upstream", &ent("acme/app")]);
    same_slug.git(&pin);
    // No origin.
    let no_origin = MirrorRoot::new("acme/fork");
    no_origin.git(&["remote", "remove", "origin"]);
    no_origin.git(&["remote", "add", "upstream", &ent("acme/app")]);
    // An enterprise origin naming another fork.
    let enterprise_origin = MirrorRoot::new("acme/fork");
    enterprise_origin.git(&["remote", "set-url", "origin", &ent("me/app")]);
    enterprise_origin.git(&["remote", "add", "upstream", &ent("acme/app")]);
    enterprise_origin.git(&pin);
    // A URL that only looks like `github.com`.
    let rewritten = MirrorRoot::new("acme/app");
    let instead = format!("url.https://{ENTERPRISE}/.insteadOf");
    rewritten.git(&["config", &instead, "https://github.com/"]);

    for (name, root) in [
        ("github origin", &github_origin),
        ("same slug", &same_slug),
        ("no origin", &no_origin),
        ("enterprise origin", &enterprise_origin),
        ("rewritten", &rewritten),
    ] {
        let target = placed(root, "acme/app");
        assert_eq!(target.off_mirror, on_enterprise(), "{name}");
        assert_eq!(crate::forge_mirror::resolve_repo(root.path()), None, "{name}");
        assert!(direct::read_repo(&target, &AtomicU64::new(0), Tier::Gateway).is_err());
        let calls = root.gh_calls();
        assert!(!calls.is_empty(), "{name}");
        for call in calls.lines() {
            assert!(
                call.contains(&format!("--hostname {ENTERPRISE}"))
                    && call.contains("repos/acme/app/"),
                "{name}: {call}"
            );
        }
    }

    // A rewrite to another `github.com` repo: the repo is the one git fetches,
    // pinned or not.
    let moved = MirrorRoot::new("before/app");
    moved.git(&[
        "config",
        "url.https://github.com/after/.insteadOf",
        "https://github.com/before/",
    ]);
    for pinned in [false, true] {
        if pinned {
            moved.git(&["config", "remote.origin.gh-resolved", "base"]);
        }
        let named = crate::forge_mirror::resolve_repo(moved.path());
        assert_eq!(named.as_deref(), Some("after/app"), "pinned: {pinned}");
        assert_eq!(placed(&moved, "after/app").off_mirror, None, "pinned: {pinned}");
    }
    // An explicit pin names the repo itself.
    moved.git(&["config", "remote.origin.gh-resolved", "acme/app"]);
    let named = crate::forge_mirror::resolve_repo(moved.path());
    assert_eq!(named.as_deref(), Some("acme/app"));

    // A `github.com` upstream is the mirror's, and is what every reader names.
    let fork = MirrorRoot::new("me/app");
    fork.git(&["remote", "add", "upstream", "https://github.com/Acme/App"]);
    assert_eq!(placed(&fork, "Acme/App").off_mirror, None);
    assert_eq!(crate::forge_mirror::resolve_repo(fork.path()).as_deref(), Some("acme/app"));

    // Unpinned remotes naming one slug on two hosts: gh's choice is unknown.
    let torn = MirrorRoot::new("acme/app");
    torn.git(&["remote", "add", "mirror", &ent("acme/app")]);
    assert_eq!(placed(&torn, "acme/app").off_mirror, Some(OffMirror::Ambiguous));
}

/// #18139: after a rename `gh` names a repo no remote is called, or one an
/// unrelated remote is called. With no record of the rename, the repo is on
/// the pinned or only host, and is not read at all when that is unknown.
#[test]
#[serial]
fn a_new_name_from_gh_does_not_move_a_repo_to_another_host() {
    use super::published::test_support::MirrorRoot;
    use crate::env_test_support::EnvGuard;

    let _env = EnvGuard::clear(&["GH_HOST", "LOOM_REPO", "LOOM_FORGE_TYPE"]);
    let previous = format!("https://{ENTERPRISE}/previous/app");
    for origin in ["acme/app", "fork-owner/app"] {
        let root = MirrorRoot::new(origin);
        root.git(&["remote", "add", "upstream", &previous]);
        if origin != "acme/app" {
            let unpinned = placed(&root, "acme/app");
            assert_eq!(unpinned.off_mirror, Some(OffMirror::Ambiguous));
            assert!(direct::read_repo(&unpinned, &AtomicU64::new(0), Tier::Gateway).is_err());
            assert_eq!(root.gh_calls(), "", "its slug alone could name another repo");
        }

        root.git(&["config", "remote.upstream.gh-resolved", "base"]);
        assert_eq!(placed(&root, "acme/app").off_mirror, on_enterprise(), "{origin}");
    }
    let only = MirrorRoot::new("previous/app");
    only.git(&["remote", "set-url", "origin", &previous]);
    assert_eq!(placed(&only, "acme/app").off_mirror, on_enterprise());
}

/// #18139: a verified rename is one host's. With two hosts holding the slug,
/// the pinned remote's record is the one used, and none when neither is pinned.
#[test]
#[serial]
fn a_rename_is_used_only_on_the_host_it_was_verified_on() {
    use super::published::test_support::{reset_on_demand, MirrorRoot};
    use crate::env_test_support::EnvGuard;
    use crate::forge_repo_facts::test_support::{Env, Forge};
    use crate::forge_repo_facts::{
        canonical_with, host_of, remembered_slug, GhRepoEnv, Lookup as Facts,
    };

    let _vars = EnvGuard::clear(&["GH_HOST", "LOOM_REPO", "LOOM_FORGE_TYPE"]);
    let (base, seen) = strict_mirror(|_| Duration::ZERO);
    let _mirror = LiveMirror::at(&base);
    reset_on_demand();
    let env = Env::new(&[]);
    let forge = Forge::new(env.tmp.path(), "enterprise-private/transferred");
    let ent = format!("https://{ENTERPRISE}/acme/app");
    let hub = "https://github.com/acme/app";
    let verify = |name: &str, remotes: &[(&str, &str)], canonical: &str| {
        std::fs::write(forge.dir.join("canonical"), canonical).unwrap();
        let root = env.repo(name, remotes);
        if remotes.len() > 1 {
            env.git(&root, &["config", "remote.upstream.gh-resolved", "base"]);
        }
        let fact = canonical_with(&forge.gh, &root, GhRepoEnv::Ignore);
        assert!(matches!(&fact, Facts::Fact(f) if f.full_name() == canonical), "{fact:?}");
    };
    let pinned = |origin: &str, upstream: &str| {
        let root = MirrorRoot::new("acme/app");
        root.git(&["remote", "set-url", "origin", origin]);
        root.git(&["remote", "add", "upstream", upstream]);
        root.git(&["config", "remote.upstream.gh-resolved", "base"]);
        root
    };
    verify("ent", &[("origin", &ent)], "enterprise-private/transferred");

    // An enterprise origin, and the `github.com` repo of its name pinned.
    let to_hub = pinned(&ent, hub);
    assert_eq!(crate::forge_mirror::resolve_repo(to_hub.path()).as_deref(), Some("acme/app"));
    let primed = published::prime(&[to_hub.path().to_path_buf()]);
    assert_eq!(primed.repo(&to_hub.gh, to_hub.path()).unwrap().slug, "acme/app");
    let named: Vec<_> = seen.lock().unwrap().drain(..).map(|r| r.repos).collect();
    assert_eq!(named, [Some(vec!["acme/app".to_string()])], "the enterprise name was disclosed");

    // The other way round, with a rename known on each host.
    verify("hub", &[("origin", hub)], "acme/renamed");
    let to_ent = pinned(hub, &ent);
    let slug = remembered_slug(to_ent.path()).unwrap();
    assert_eq!(slug, "enterprise-private/transferred");
    assert_eq!(
        host_of(to_ent.path(), &slug),
        Some(crate::forge_repo_facts::Host::Api(ENTERPRISE.into()))
    );
    assert_eq!(crate::forge_mirror::resolve_repo(to_ent.path()), None);
    let resolved = crate::forge_mirror::resolve_repo(to_hub.path());
    assert_eq!(resolved.as_deref(), Some("acme/renamed"));

    // No pin: the host is unknown, so neither record is used.
    let torn = MirrorRoot::new("acme/app");
    torn.git(&["remote", "add", "mirror", &ent]);
    assert_eq!(remembered_slug(torn.path()).as_deref(), Some("acme/app"));

    // The record itself is verified on the pinned remote's host.
    let log = forge.dir.join("log");
    std::fs::remove_file(&log).unwrap();
    let other = ent.replace("acme/app", "acme/other");
    let remotes = [
        ("origin", "https://github.com/acme/other"),
        ("upstream", other.as_str()),
    ];
    verify("both", &remotes, "acme/other");
    let log = std::fs::read_to_string(log).unwrap();
    let asked: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("repos/acme/other"))
        .collect();
    assert!(!asked.is_empty(), "{log}");
    let there = format!("--hostname {ENTERPRISE}");
    assert!(asked.iter().all(|l| l.contains(&there)), "{log}");
    reset_on_demand();
    published::test_support::set(Vec::new());
}

fn mirror_as(base: &str, key: &str) -> crate::forge_mirror::Active {
    crate::forge_mirror::Active::with_key(
        base.to_string(),
        key.to_string(),
        Duration::from_secs(600),
        Duration::from_secs(30),
    )
}

/// #18139: an ETag goes back only to the mirror and key that gave it. The two
/// servers give one batch the same ETag, so a carried one would get a `304`.
#[test]
fn a_validator_is_not_sent_to_another_mirror_or_under_another_key() {
    let (first, seen_first) = strict_mirror(|_| Duration::ZERO);
    let (second, seen_second) = strict_mirror(|_| Duration::ZERO);
    let mut backend = mirror::MirrorBackend::default();
    let mut not_modified =
        |base: &str, key: &str| backend.fetch_from(&mirror_as(base, key), BOTH).not_modified;

    assert!(!not_modified(&first, "key-a"));
    assert!(not_modified(&first, "key-a"), "the same mirror and key revalidate");
    assert!(!not_modified(&second, "key-a"), "another mirror");
    assert!(!not_modified(&second, "key-b"), "another key");
    assert!(not_modified(&second, "key-b"));
    assert!(!not_modified(&first, "key-b"), "back again, with nothing kept");

    let sent = |seen: &Arc<Mutex<Vec<Request>>>| -> Vec<bool> {
        let seen = seen.lock().unwrap();
        seen.iter().map(|r| r.if_none_match.is_some()).collect()
    };
    assert_eq!(sent(&seen_first), [false, true, false]);
    assert_eq!(sent(&seen_second), [false, false, true]);
}

/// #18139: a `304` naming another ETag than the one sent confirms nothing, so
/// its batch fails. `W/` alone is no difference.
#[test]
fn a_304_that_names_another_etag_is_a_failed_request() {
    let (base, _) = serve(vec![
        (200, Some("\"revision1\""), worklist_body().to_string()),
        (304, Some("W/\"revision1\""), String::new()),
        (304, Some("\"revision2\""), String::new()),
    ]);
    let active = mirror_as(&base, "key");
    let mut backend = mirror::MirrorBackend::default();
    let mut read = || {
        let tick = backend.fetch_from(&active, BOTH);
        (tick.outcome(), tick.error_class(), tick.repo("acme/widgets", now()).is_ok())
    };
    assert_eq!(read(), ("ok", None, true));
    assert_eq!(read(), ("not_modified", None, true));
    assert_eq!(read(), ("error", Some("malformed"), false));
}

/// #18139: an `ETag` that is not one entity tag is never sent back. `*` and a
/// list would match a body the worker does not hold, so the `200` is used
/// once, the next read is unconditional, and a `304` to it is a failure.
#[test]
fn an_invalid_etag_is_not_a_validator() {
    for invalid in [
        "*",
        "\"a\", \"b\"",
        "revision1",
        "w/\"a\"",
        "\"a",
        "\"a b\"",
        "\"",
    ] {
        let (base, seen) = serve(vec![
            (200, Some(invalid), worklist_body().to_string()),
            (304, None, String::new()),
            (200, Some("\"*\""), worklist_body().to_string()),
            (304, None, String::new()),
        ]);
        let active = mirror_as(&base, "key");
        let mut backend = mirror::MirrorBackend::default();
        let outcomes = [(); 4].map(|()| backend.fetch_from(&active, BOTH).outcome());
        assert_eq!(outcomes, ["ok", "error", "ok", "not_modified"], "{invalid}");
        let sent: Vec<_> = seen.lock().unwrap().iter().map(|r| r.1.clone()).collect();
        assert_eq!(sent, [None, None, None, Some("\"*\"".to_string())], "{invalid}");
    }
}
