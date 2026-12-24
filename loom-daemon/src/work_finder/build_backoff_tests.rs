//! Unit tests for the build back-off state machine, its debt ledger and its
//! config (#9410). None touches the global ledger or the network.

use super::*;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn cfg() -> BuildBackoffConfig {
    BuildBackoffConfig::default()
}

fn reading(total: usize) -> Option<DebtReading> {
    Some(DebtReading {
        review: total,
        changes: 0,
        merge: 0,
    })
}

/// A state machine already in `engaged`.
fn engaged() -> BuildBackoff {
    let mut b = BuildBackoff::default();
    assert!(b.observe(reading(1000), &cfg()).is_some());
    assert!(b.held());
    b
}

// -- AC1: hysteresis ----------------------------------------------------------

#[test]
fn engages_strictly_above_high() {
    let mut b = BuildBackoff::default();
    assert_eq!(b.observe(reading(40), &cfg()), None, "debt == high does not engage");
    assert!(!b.held());
    let edge = b.observe(reading(41), &cfg());
    assert!(matches!(edge, Some(Edge::Engaged(d)) if d.total() == 41), "{edge:?}");
    assert!(b.held());
}

#[test]
fn engaged_holds_down_to_low_and_releases_below_it() {
    let mut b = engaged();
    for debt in [40, 25, 30, 41, 25] {
        assert_eq!(b.observe(reading(debt), &cfg()), None, "{debt} holds while engaged");
        assert!(b.held(), "{debt}");
    }
    let edge = b.observe(reading(24), &cfg());
    assert!(
        matches!(edge, Some(Edge::Released(ReleaseReason::BelowLow, Some(d))) if d.total() == 24),
        "{edge:?}"
    );
    assert!(!b.held());
}

#[test]
fn released_stays_released_inside_the_band() {
    let mut b = BuildBackoff::default();
    for debt in [30, 25, 40, 0] {
        assert_eq!(b.observe(reading(debt), &cfg()), None, "{debt} stays released");
        assert!(!b.held());
    }
    // And after a release, too.
    let mut b = engaged();
    assert!(b.observe(reading(24), &cfg()).is_some());
    assert_eq!(b.observe(reading(30), &cfg()), None);
    assert!(!b.held());
}

// -- AC2: fail open -----------------------------------------------------------

#[test]
fn an_unobserved_ledger_never_engages_and_releases_an_engaged_backoff() {
    let mut b = BuildBackoff::default();
    assert_eq!(b.observe(None, &cfg()), None);
    assert!(!b.held());

    let mut b = engaged();
    assert_eq!(b.observe(None, &cfg()), Some(Edge::Released(ReleaseReason::Unobserved, None)));
    assert!(!b.held());
}

// -- the ledger: missing and stale debt ---------------------------------------

#[test]
fn a_reading_is_fresh_for_debt_stale_and_unobserved_after_it() {
    let ledger = DebtLedger::default();
    let root = PathBuf::from("/tmp/loom-17748-stale");
    let t0 = Instant::now();
    let reading = DebtReading {
        review: 7,
        changes: 2,
        merge: 3,
    };
    ledger.record_at(&root, reading, t0);
    assert_eq!(
        ledger.repo_debt_at(&root, t0 + DEBT_STALE),
        Some(reading),
        "exactly DEBT_STALE old is fresh"
    );
    let later = t0 + DEBT_STALE + Duration::from_secs(1);
    assert_eq!(ledger.repo_debt_at(&root, later), None, "one second more: unobserved");
    assert_eq!(ledger.host_debt_at(later), None, "and so is a host of stale repos");
    // A newer reading replaces the root's entry rather than adding to it.
    ledger.record_at(&root, DebtReading::default(), later);
    assert_eq!(
        ledger.repo_debt_at(&root, later),
        Some(DebtReading::default()),
        "an observed empty repo reads zero, not unobserved"
    );
    assert_eq!(ledger.host_debt_at(later), Some(DebtReading::default()));
}

#[test]
fn a_repo_never_listed_is_unobserved_and_leaves_the_host_total_alone() {
    let ledger = DebtLedger::default();
    let now = Instant::now();
    assert_eq!(ledger.repo_debt_at(Path::new("/never-listed"), now), None);
    assert_eq!(ledger.host_debt_at(now), None, "no repo observed: no host total");

    let fresh = PathBuf::from("/tmp/loom-17748-fresh");
    ledger.record_at(
        &fresh,
        DebtReading {
            review: 3,
            changes: 4,
            merge: 5,
        },
        now,
    );
    assert_eq!(
        ledger.host_debt_at(now),
        Some(DebtReading {
            review: 3,
            changes: 4,
            merge: 5
        }),
        "a missing repo adds nothing, which can only err toward not engaging"
    );
}

#[test]
fn a_root_that_leaves_the_registry_stops_counting_toward_the_host() {
    let ledger = DebtLedger::default();
    let now = Instant::now();
    let [a, b] = [
        PathBuf::from("/tmp/loom-17748-a"),
        PathBuf::from("/tmp/loom-17748-b"),
    ];
    for root in [&a, &b] {
        ledger.record_at(
            root,
            DebtReading {
                merge: 5,
                ..DebtReading::default()
            },
            now,
        );
    }
    assert_eq!(ledger.host_debt_at(now).map(|d| d.merge), Some(10));
    ledger.retain_roots(std::slice::from_ref(&b));
    assert_eq!(ledger.host_debt_at(now).map(|d| d.merge), Some(5));
    assert_eq!(ledger.repo_debt_at(&a, now), None);
}

// -- AC3: axes ----------------------------------------------------------------

#[test]
fn debt_sums_review_changes_and_merge() {
    let ledger = DebtLedger::default();
    let root = PathBuf::from("/tmp/loom-9410-axes");
    ledger.record(
        &root,
        DebtReading {
            review: 20,
            changes: 10,
            merge: 15,
        },
    );
    let d = ledger.host_debt_at(Instant::now()).unwrap();
    assert_eq!((d.total(), d.review, d.changes, d.merge), (45, 20, 10, 15));
    assert_eq!(d.split(), "review=20 changes=10 merge=15");
    let mut b = BuildBackoff::default();
    assert!(matches!(b.observe(Some(d), &cfg()), Some(Edge::Engaged(_))), "45 > 40");
}

/// #17748: review and changes debt alone — no merge debt, and no role-runner
/// tick anywhere — reach the back-off through the ledger the step tick fills.
#[test]
fn review_and_changes_debt_reach_the_back_off_through_the_ledger() {
    let ledger = DebtLedger::default();
    let root = PathBuf::from("/tmp/loom-17748-review-changes");
    ledger.record(
        &root,
        DebtReading {
            review: 28,
            changes: 20,
            merge: 0,
        },
    );
    let mut b = BuildBackoff::default();
    let edge = b.observe(ledger.repo_debt_at(&root, Instant::now()), &cfg());
    assert!(
        matches!(edge, Some(Edge::Engaged(d)) if d.total() == 48),
        "48 > high=40 with merge=0: {edge:?}"
    );
    assert!(b.held());
}

/// #17748: nothing in the role runner feeds the ledger any more; the step
/// tick's gather is the one writer.
#[test]
fn only_the_step_gather_records_debt() {
    let gather = include_str!("../step_dispatch/gather.rs");
    assert!(gather.contains("build_backoff::record_debt("), "the gather records the debt");
    for (name, src) in [
        ("role_runner.rs", include_str!("../role_runner.rs")),
        ("concurrent_dispatch.rs", include_str!("../role_runner/concurrent_dispatch.rs")),
    ] {
        assert!(
            !src.contains("record_debt") && !src.contains("build_backoff::ledger"),
            "{name} must not touch the build back-off's ledger"
        );
    }
}

// -- AC6: config --------------------------------------------------------------

#[test]
fn config_defaults_and_a_valid_custom_pair() {
    let d = BuildBackoffConfig::parse(&Value::Null);
    assert_eq!(
        d.config,
        BuildBackoffConfig {
            enabled: true,
            high: 40,
            low: 25,
            host: None,
        }
    );
    assert_eq!(d.rejected_pair, None);
    assert_eq!(BuildBackoffConfig::parse(&json!({})).config, d.config);

    let p = BuildBackoffConfig::parse(&json!({"enabled": true, "high": 10, "low": 3}));
    assert_eq!(
        p.config,
        BuildBackoffConfig {
            enabled: true,
            high: 10,
            low: 3,
            host: None,
        }
    );
    assert_eq!(p.rejected_pair, None);
}

#[test]
fn low_at_or_above_high_rejects_the_pair() {
    for (high, low) in [(30, 30), (20, 35)] {
        let p = BuildBackoffConfig::parse(&json!({"high": high, "low": low}));
        assert_eq!((p.config.high, p.config.low), (40, 25), "{high}/{low}");
        assert_eq!(p.rejected_pair, Some((high, low)));
    }
    // A per-key fallback can create the conflict too: high invalid -> 40.
    let p = BuildBackoffConfig::parse(&json!({"high": -1, "low": 50}));
    assert_eq!((p.config.high, p.config.low), (40, 25));
    assert_eq!(p.rejected_pair, Some((40, 50)));
    // `enabled` survives a rejected pair.
    let p = BuildBackoffConfig::parse(&json!({"enabled": false, "high": 5, "low": 9}));
    assert!(!p.config.enabled);
}

#[test]
fn invalid_values_fall_back_per_key() {
    for bad in [json!(0), json!(-5), json!(12.5), json!("30"), json!(null)] {
        let p = BuildBackoffConfig::parse(&json!({"high": bad.clone(), "low": 5}));
        assert_eq!((p.config.high, p.config.low), (40, 5), "high={bad}");
        let p = BuildBackoffConfig::parse(&json!({"high": 60, "low": bad.clone()}));
        assert_eq!((p.config.high, p.config.low), (60, 25), "low={bad}");
    }
    let p = BuildBackoffConfig::parse(&json!({"enabled": "no"}));
    assert!(p.config.enabled, "non-bool enabled -> default");
}

#[test]
fn disabled_never_engages_and_releases_if_engaged() {
    let off = BuildBackoffConfig {
        enabled: false,
        ..cfg()
    };
    let mut b = BuildBackoff::default();
    assert_eq!(b.observe(reading(1000), &off), None);
    assert!(!b.held());

    let mut b = engaged();
    let edge = b.observe(reading(1000), &off);
    assert!(matches!(edge, Some(Edge::Released(ReleaseReason::Disabled, _))), "{edge:?}");
    assert!(!b.held());
}

#[test]
fn config_is_read_from_the_effective_config() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(
        tmp.path().join(".loom").join("config.json"),
        r#"{"autonomous":{"workFinder":{"buildBackoff":{"high":12,"low":4}}}}"#,
    )
    .unwrap();
    let p = BuildBackoffConfig::read(tmp.path());
    assert_eq!((p.config.high, p.config.low), (12, 4));
}

#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn step_warns_once_per_distinct_bad_pair_and_reads_the_given_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    let write =
        |cfg: &str| std::fs::write(tmp.path().join(".loom").join("config.json"), cfg).unwrap();
    write(r#"{"autonomous":{"workFinder":{"buildBackoff":{"high":5,"low":9}}}}"#);
    let ledger = DebtLedger::default();
    let roots = [tmp.path().to_path_buf()];
    let mut b = BuildBackoffs::default();
    assert!(!b.step(tmp.path(), &roots, &ledger).any(), "empty ledger: fail open");
    assert_eq!(b.warned, Some((5, 9)));
    assert_eq!(ledger.reads(), 1, "one root, no host ceiling: one read");

    // Defaults apply after the rejection: 41 engages.
    ledger.record(
        tmp.path(),
        DebtReading {
            merge: 41,
            ..DebtReading::default()
        },
    );
    assert!(b.step(tmp.path(), &roots, &ledger).any());

    write(r#"{"autonomous":{"workFinder":{"buildBackoff":{"enabled":false}}}}"#);
    assert!(!b.step(tmp.path(), &roots, &ledger).any(), "disabled releases");
    assert_eq!(b.warned, None, "a fixed config re-arms the warning");
    assert_eq!(ledger.reads(), 2, "disabled does not read the ledger");
}

// -- AC7: one INFO line per edge ----------------------------------------------

#[test]
fn edge_lines_name_the_debt_split_and_both_thresholds() {
    let d = DebtReading {
        review: 28,
        changes: 0,
        merge: 59,
    };
    let root = PathBuf::from("/srv/repo-a");
    let c = cfg();
    let scope = Scope::Repo(&root, &c);
    let line = Edge::Engaged(d).log_line(&scope);
    for part in [
        "repo /srv/repo-a",
        "ENGAGED",
        "debt 87",
        "review=28 changes=0 merge=59",
        "high=40",
        "low=25",
    ] {
        assert!(line.contains(part), "{part} in {line}");
    }
    let line = Edge::Released(
        ReleaseReason::BelowLow,
        Some(DebtReading {
            review: 0,
            changes: 0,
            merge: 20,
        }),
    )
    .log_line(&scope);
    for part in [
        "repo /srv/repo-a",
        "RELEASED",
        "debt 20",
        "review=0 changes=0 merge=20",
        "low=25",
        "high=40",
    ] {
        assert!(line.contains(part), "{part} in {line}");
    }
    let line = Edge::Released(ReleaseReason::Unobserved, None).log_line(&scope);
    assert!(line.contains("debt unobserved — failing open"), "{line}");
}

#[test]
fn only_transitions_return_an_edge() {
    // A long run of ticks: exactly two edges (engage, release).
    let mut b = BuildBackoff::default();
    let edges = [10, 41, 50, 45, 30, 25, 24, 10, 40]
        .into_iter()
        .filter_map(|debt| b.observe(reading(debt), &cfg()))
        .count();
    assert_eq!(edges, 2);
}

// -- AC8: no forge call -------------------------------------------------------

#[test]
fn the_module_makes_no_forge_call() {
    let src = include_str!("build_backoff.rs");
    for needle in ["forge_listing", "gh_bin", "Command::new"] {
        assert!(!src.contains(needle), "build_backoff.rs must not reference {needle}");
    }
}

// -- #10624: per-repo WIP limit and the optional host ceiling ------------------

/// A primary workspace whose `buildBackoff` block is `block`.
fn primary(block: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(
        tmp.path().join(".loom").join("config.json"),
        format!(r#"{{"autonomous":{{"workFinder":{{"buildBackoff":{block}}}}}}}"#),
    )
    .unwrap();
    tmp
}

fn repos(n: usize) -> Vec<PathBuf> {
    (0..n)
        .map(|i| PathBuf::from(format!("/tmp/loom-10624-repo-{i}")))
        .collect()
}

/// Record `debt` as `root`'s whole (changes-axis) debt, observed now.
fn debt(ledger: &DebtLedger, root: &Path, debt: usize) {
    ledger.record(
        root,
        DebtReading {
            changes: debt,
            ..DebtReading::default()
        },
    );
}

#[test]
fn repo_debt_reads_only_that_roots_fresh_entries() {
    let ledger = DebtLedger::default();
    let [a, b] = [
        PathBuf::from("/tmp/loom-10624-a"),
        PathBuf::from("/tmp/loom-10624-b"),
    ];
    let t0 = Instant::now();
    ledger.record_at(
        &a,
        DebtReading {
            review: 30,
            changes: 20,
            ..DebtReading::default()
        },
        t0,
    );
    ledger.record_at(
        &b,
        DebtReading {
            merge: 5,
            ..DebtReading::default()
        },
        t0,
    );
    assert_eq!(ledger.repo_debt_at(&a, t0).unwrap().total(), 50);
    assert_eq!(ledger.repo_debt_at(&b, t0).unwrap().total(), 5);
    assert_eq!(ledger.host_debt_at(t0).unwrap().total(), 55);
    // Unknown and stale roots are unobserved: fail open per repo.
    assert_eq!(ledger.repo_debt_at(Path::new("/nope"), t0), None);
    let later = t0 + DEBT_STALE + Duration::from_secs(1);
    assert_eq!(ledger.repo_debt_at(&a, later), None);
}

#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn a_high_debt_repo_does_not_hold_a_zero_debt_repo() {
    let cfg = primary("{}");
    let ledger = DebtLedger::default();
    let roots = repos(3);
    debt(&ledger, &roots[0], 60);
    debt(&ledger, &roots[1], 0);
    // roots[2] never observed: unobserved, fails open.
    let mut b = BuildBackoffs::default();
    let holds = b.step(cfg.path(), &roots, &ledger);
    assert_eq!(holds.per_workspace, vec![true, false, false]);
    assert_eq!((holds.repos_engaged, holds.host), (1, false));
    assert_eq!(holds.to_string(), "1/3 repos");
    assert!(b.repo_held(&roots[0]) && !b.repo_held(&roots[1]));
}

#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn hysteresis_is_per_repo() {
    let cfg = primary("{}");
    let ledger = DebtLedger::default();
    let roots = repos(2);
    let mut b = BuildBackoffs::default();
    let mut tick = |a: usize, c: usize| {
        debt(&ledger, &roots[0], a);
        debt(&ledger, &roots[1], c);
        b.step(cfg.path(), &roots, &ledger).per_workspace
    };
    assert_eq!(tick(41, 30), vec![true, false], "A engages, B inside the band stays released");
    assert_eq!(tick(30, 41), vec![true, true], "A holds inside the band, B engages");
    assert_eq!(tick(24, 30), vec![false, true], "A releases below low, B holds");
    assert_eq!(tick(40, 24), vec![false, false]);
}

/// Missing and stale debt fail open per repo: a repo whose listing stopped
/// never engages, and one that was engaged releases as unobserved.
#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn a_missing_or_stale_reading_never_holds_its_repo_and_releases_it() {
    let cfg = primary("{}");
    let ledger = DebtLedger::default();
    let roots = repos(2);
    let mut b = BuildBackoffs::default();
    // Missing: nothing recorded for either repo.
    assert_eq!(b.step(cfg.path(), &roots, &ledger).per_workspace, vec![false, false]);
    debt(&ledger, &roots[0], 60);
    assert_eq!(b.step(cfg.path(), &roots, &ledger).per_workspace, vec![true, false]);
    // Stale: the engaged repo's reading ages out while the other stays fresh.
    ledger.record_at(
        &roots[0],
        DebtReading {
            changes: 60,
            ..DebtReading::default()
        },
        Instant::now() - DEBT_STALE - Duration::from_secs(1),
    );
    debt(&ledger, &roots[1], 1);
    assert_eq!(
        b.step(cfg.path(), &roots, &ledger).per_workspace,
        vec![false, false],
        "the stale repo releases (fail open); the fresh low one stays released"
    );
}

#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn the_host_ceiling_engages_on_the_host_total_and_releases_below_host_low() {
    let cfg = primary(r#"{"hostHigh":100,"hostLow":60}"#);
    let ledger = DebtLedger::default();
    let roots = repos(2);
    let mut b = BuildBackoffs::default();
    let mut tick = |a: usize, c: usize| {
        debt(&ledger, &roots[0], a);
        debt(&ledger, &roots[1], c);
        b.step(cfg.path(), &roots, &ledger)
    };
    // Each repo is under its own `high`; the total is what the ceiling reads.
    let holds = tick(60, 40);
    assert_eq!(holds.per_workspace, vec![true, false], "the repo limit holds A alone");
    assert_eq!((holds.repos_engaged, holds.host), (1, false), "100 is not > hostHigh");
    let holds = tick(60, 41);
    assert_eq!((holds.repos_engaged, holds.host), (2, true), "101 > hostHigh");
    assert_eq!(holds.per_workspace, vec![true, true], "the ceiling holds every repo");
    assert_eq!(holds.to_string(), "2/2 repos + host ceiling");
    let holds = tick(20, 40);
    assert_eq!(
        (holds.repos_engaged, holds.host),
        (1, true),
        "60 is not < hostLow: the ceiling holds inside its band; A released below \
         low, B holds at 40"
    );
    assert_eq!(holds.per_workspace, vec![true, true]);
    let holds = tick(20, 24);
    assert_eq!((holds.repos_engaged, holds.host), (0, false), "44 < hostLow");
    assert_eq!(holds.per_workspace, vec![false, false]);
}

/// The ceiling fails open on missing or stale debt: a host with no fresh
/// reading never engages, and a stale repo drops out of the total.
#[test]
#[serial_test::serial] // reads the effective config (process-global state)
fn the_host_ceiling_fails_open_on_missing_and_stale_debt() {
    let cfg = primary(r#"{"hostHigh":50,"hostLow":30}"#);
    let ledger = DebtLedger::default();
    let roots = repos(2);
    let mut b = BuildBackoffs::default();
    let holds = b.step(cfg.path(), &roots, &ledger);
    assert!((!holds.host && !holds.any()), "nothing observed: no hold");

    debt(&ledger, &roots[0], 40);
    debt(&ledger, &roots[1], 20);
    let holds = b.step(cfg.path(), &roots, &ledger);
    assert!(holds.host, "60 > hostHigh engages the ceiling");

    // No reading at all, as after every listing aged out: the ceiling
    // releases as unobserved, and so does every repo in the host.
    let holds = b.step(cfg.path(), &roots, &DebtLedger::default());
    assert!(!holds.host, "a host with no fresh reading fails open");
    assert!(!holds.any(), "and so does every repo in it");

    // One stale repo leaves the total under-counted: err toward not engaging.
    let now = Instant::now();
    let partly = DebtLedger::default();
    partly.record_at(
        &roots[0],
        DebtReading {
            changes: 40,
            ..DebtReading::default()
        },
        now,
    );
    partly.record_at(
        &roots[1],
        DebtReading {
            changes: 20,
            ..DebtReading::default()
        },
        now - DEBT_STALE - Duration::from_secs(1),
    );
    let mut cold = BuildBackoffs::default();
    let holds = cold.step(cfg.path(), &roots, &partly);
    assert!(!holds.host, "40 alone is not > hostHigh");
    assert_eq!(holds.repos_engaged, 0, "40 is not > the repo's high either");
    assert_eq!(holds.per_workspace, vec![false, false]);
}
