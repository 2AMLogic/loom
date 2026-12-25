//! Tests for `loom-daemon lease fence` (#17630): the argv contract, the two
//! legs' decisions (against canned probes and records), the heartbeat reader
//! and the real trusted read.

use super::super::lease_co_occupancy::LeaseRow;
use super::*;
use crate::forge_check_branch::{EX_BRANCH_ABSENT, EX_CLOSED_PR_HEAD, EX_PROBE_FAILED};

const ISSUE: u64 = 6309;
const HOST: &str = "host-471642b3";
const SWEEP: &str = "sweep-a";

/// 2026-08-15T15:52:00Z, the shell suite's own fixed "now".
const NOW: i64 = 1_786_809_120;

fn at(seconds_ago: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(NOW - seconds_ago, 0).unwrap()
}

fn record(id: u64, body: &str, seconds_ago: i64) -> LeaseRecord {
    LeaseRecord {
        id: Some(id),
        row: LeaseRow {
            updated_at: at(seconds_ago),
            body: body.to_string(),
        },
    }
}

fn lease(id: u64, host: &str, sweep: &str, seconds_ago: i64) -> LeaseRecord {
    record(
        id,
        &format!("<!-- loom:lease host={host} sweep={sweep} -->\nprose"),
        seconds_ago,
    )
}

/// A yield record carrying the tie-break winner's identity (#6485): fields no
/// reader may mistake for the yielder's own.
fn stand_down(id: u64, host: &str, sweep: &str, seconds_ago: i64) -> LeaseRecord {
    record(
        id,
        &format!(
            "<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=host-11111111 \
             earliest_sweep=sweep-early -->\nprose"
        ),
        seconds_ago,
    )
}

fn request(argv: &[&str]) -> Request {
    Request::parse(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap()
}

fn resolved(argv: &[&str]) -> Resolved {
    resolve(&request(argv), HOST.to_string(), &|_| None).unwrap()
}

fn no_heartbeat(_: u64, _: &str, _: &str, _: i64) -> Option<Heartbeat> {
    None
}

fn decide(r: &Resolved, records: Option<&[LeaseRecord]>) -> Run {
    struct Never;
    impl BranchProbe for Never {
        fn own_upstream(&mut self, _: &str) -> bool {
            false
        }
        fn check(&mut self, _: u64, _: &str) -> BranchVerdict {
            BranchVerdict {
                code: EX_BRANCH_ABSENT,
                stdout: String::new(),
                stderr: "absent".into(),
            }
        }
    }
    fence(r, &mut Never, records, NOW, None, no_heartbeat)
}

fn joined(run: &Run) -> String {
    run.notes.join("\n")
}

// ---- the argv contract ------------------------------------------------------

#[test]
fn the_script_argv_is_parsed_with_its_defaults() {
    let r = request(&["6309"]);
    assert_eq!(r.issue, 6309);
    assert_eq!(
        (r.branch.clone(), r.host.clone(), r.sweep_id.clone(), r.ttl_minutes.clone()),
        (None, None, None, None)
    );
    let r = request(&[
        "6309",
        "--branch",
        "feature/x",
        "--host",
        "worker-4",
        "--sweep-id",
        "",
        "--ttl-minutes",
        "0.5",
    ]);
    assert_eq!(r.branch.as_deref(), Some("feature/x"));
    assert_eq!(r.host.as_deref(), Some("worker-4"));
    assert_eq!(r.ttl_minutes.as_deref(), Some("0.5"));
    let full = resolve(&r, "host-ignored".to_string(), &|_| None).unwrap();
    assert_eq!(full.host, "worker-4", "an explicit --host is used verbatim");
    assert_eq!(
        full.sweep_id, "",
        "an EMPTY --sweep-id is omitted, never 'match nothing' (#15043)"
    );
    assert_eq!(full.ttl_seconds, 30, "a decimal TTL is accepted, truncated to seconds as awk");
}

#[test]
fn usage_errors_carry_the_script_messages_in_its_order() {
    for (argv, message) in [
        (vec![], "check requires a positive integer issue number (got: '')"),
        (vec!["abc"], "check requires a positive integer issue number (got: 'abc')"),
        (vec!["63a9"], "check requires a positive integer issue number (got: '63a9')"),
        (vec!["6309", "--bogus", "x"], "check: unknown flag '--bogus'"),
        (vec!["6309", "--host"], "check: --host requires a value"),
        // The issue number is judged before any flag; the TTL after the flags.
        (
            vec!["abc", "--bogus"],
            "check requires a positive integer issue number (got: 'abc')",
        ),
        (vec!["6309", "--ttl-minutes", "abc", "--bogus"], "check: unknown flag '--bogus'"),
    ] {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        assert_eq!(Request::parse(&argv).unwrap_err(), message, "{argv:?}");
    }
    let ttl = request(&["6309", "--ttl-minutes", "abc"]);
    assert_eq!(
        resolve(&ttl, HOST.into(), &|_| None).unwrap_err(),
        "check: --ttl-minutes must be a non-negative number (got: 'abc')"
    );
    // An explicit empty TTL is a typed value and is refused; an empty sweep id
    // is omitted.
    assert_eq!(
        request(&["6309", "--ttl-minutes", ""]).usage_error(&|_| None),
        Some("check: --ttl-minutes must be a non-negative number (got: '')".into())
    );
    assert_eq!(request(&["6309"]).usage_error(&|_| None), None);
}

#[test]
fn the_ttl_comes_from_the_flag_then_the_environment_then_the_default() {
    let env = env_of(&[("LOOM_LEASE_TTL_MINUTES", "20")]);
    assert_eq!(
        resolve(&request(&["6309"]), HOST.into(), &env)
            .unwrap()
            .ttl_minutes,
        "20"
    );
    assert_eq!(
        resolve(&request(&["6309", "--ttl-minutes", "7"]), HOST.into(), &env)
            .unwrap()
            .ttl_minutes,
        "7"
    );
    let blank = env_of(&[("LOOM_LEASE_TTL_MINUTES", "")]);
    assert_eq!(
        resolve(&request(&["6309"]), HOST.into(), &blank)
            .unwrap()
            .ttl_minutes,
        "15"
    );
    assert_eq!(
        resolve(&request(&["6309"]), HOST.into(), &|_| None)
            .unwrap()
            .ttl_seconds,
        900
    );
    for bad in ["-1", "1e3", ".5", "5.", " 5", "0x10"] {
        assert!(
            request(&["6309", "--ttl-minutes", bad])
                .usage_error(&|_| None)
                .is_some(),
            "{bad}"
        );
    }
    assert_eq!(
        resolve(&request(&["6309", "--ttl-minutes", "0"]), HOST.into(), &|_| None)
            .unwrap()
            .ttl_seconds,
        0
    );
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

#[test]
fn the_default_branch_and_clock_are_the_script_s() {
    assert_eq!(resolved(&["6309"]).branch, "feature/issue-6309");
    assert_eq!(resolved(&["6309", "--branch", "feature/custom"]).branch, "feature/custom");
    assert_eq!(now(&env_of(&[("LOOM_LEASE_FENCE_NOW", "1234")])), 1234);
    assert_eq!(
        now(&env_of(&[("LOOM_LEASE_FENCE_NOW", "not-a-number")])),
        Utc::now().timestamp()
    );
}

// ---- the lease leg ----------------------------------------------------------

#[test]
fn a_fresh_own_lease_passes() {
    let run = decide(&resolved(&["6309"]), Some(&[lease(1, HOST, SWEEP, 120)]));
    assert_eq!(run.lease, Lease::Pass);
    assert_eq!(run.code(), 0);
    assert!(joined(&run).contains("lease fence OK"), "{}", joined(&run));
    assert!(
        joined(&run).contains(&format!("host matches this sweep (host={HOST})")),
        "{}",
        joined(&run)
    );
}

#[test]
fn an_expired_own_lease_aborts_expired() {
    let run = decide(&resolved(&["6309"]), Some(&[lease(1, HOST, SWEEP, 16 * 60)]));
    assert_eq!(run.lease, Lease::Expired);
    assert_eq!(run.code(), EX_EXPIRED);
    let text = joined(&run);
    assert!(text.contains("ABORT: EXPIRED"), "{text}");
    assert!(text.contains("age 16.00 min > ttl 15 min"), "{text}");
}

#[test]
fn the_ttl_boundary_is_still_fresh() {
    let records = [lease(1, HOST, SWEEP, 900)];
    assert_eq!(decide(&resolved(&["6309"]), Some(&records)).lease, Lease::Pass);
    let records = [lease(1, HOST, SWEEP, 901)];
    assert_eq!(decide(&resolved(&["6309"]), Some(&records)).lease, Lease::Expired);
}

#[test]
fn a_fresh_peer_supersedes_and_an_expired_one_does_not() {
    let fresh = decide(&resolved(&["6309"]), Some(&[lease(1, "other-host", "sweep-b", 60)]));
    assert_eq!(fresh.lease, Lease::Superseded);
    assert_eq!(fresh.code(), EX_SUPERSEDED);
    let text = joined(&fresh);
    assert!(
        text.contains("ABORT: SUPERSEDED") && text.contains("other-host") && text.contains(HOST),
        "{text}"
    );

    // #6783: an abandoned peer lease is no live evidence of a peer's claim.
    let stale = decide(&resolved(&["6309"]), Some(&[lease(1, "dead-host", "sweep-dead", 30 * 60)]));
    assert_eq!(stale.lease, Lease::Pass, "{}", joined(&stale));
    let text = joined(&stale);
    assert!(
        text.contains("EXPIRED") && text.contains("DIFFERENT host") && text.contains("dead-host"),
        "{text}"
    );
}

#[test]
fn no_lease_a_malformed_marker_and_an_unreadable_listing_pass() {
    let none = decide(&resolved(&["6309"]), Some(&[]));
    assert_eq!(none.lease, Lease::Pass);
    assert!(joined(&none).contains("no lease comment found"), "{}", joined(&none));

    let malformed = decide(
        &resolved(&["6309"]),
        Some(&[record(
            1,
            "<!-- loom:lease host=studio-host missing-sweep-field -->\nprose",
            60,
        )]),
    );
    assert_eq!(malformed.lease, Lease::Pass);
    assert!(joined(&malformed).contains("malformed marker"), "{}", joined(&malformed));

    // A marker from before the marker grammar, and one whose `updated_at` the
    // shared reader could not read: both unparseable, both a PASS.
    for body in [
        "<!-- loom:lease host=only-host -->",
        "<!-- loom:lease sweep=only-sweep -->",
        "<!-- loom:lease host= -->",
    ] {
        let run = decide(&resolved(&["6309"]), Some(&[record(1, body, 60)]));
        assert_eq!(run.lease, Lease::Pass, "{body}");
    }

    let unreadable = decide(&resolved(&["6309"]), None);
    assert_eq!(unreadable.lease, Lease::Pass);
    assert!(
        joined(&unreadable).contains("could not fetch comments"),
        "{}",
        joined(&unreadable)
    );

    let (lease, notes) =
        check_lease(&resolved(&["6309"]), None, NOW, Some("mode is unset"), no_heartbeat);
    assert_eq!(lease, Lease::Pass);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("could not be read (mode is unset)"), "{}", notes[0]);
    assert!(notes[0].contains("failing open"), "{}", notes[0]);
}

#[test]
fn the_freshest_lease_decides_not_the_first_or_last_in_order() {
    let records = [
        lease(1, "old-host", "sweep-old", 60 * 60),
        lease(2, HOST, "sweep-new", 90),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Pass);
    assert!(
        joined(&run).contains("sweep-new") && !joined(&run).contains("sweep-old"),
        "{}",
        joined(&run)
    );

    let records = [
        lease(1, HOST, "sweep-new", 90),
        lease(2, "old-host", "sweep-old", 60 * 60),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Pass);
    assert!(joined(&run).contains("sweep-new"), "{}", joined(&run));

    // Equal stamps: the later row of the listing is the freshest, as jq's
    // stable sort picked it.
    let records = [
        lease(1, HOST, "sweep-first", 90),
        lease(2, "peer-host", "sweep-second", 90),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Superseded);
    assert!(joined(&run).contains("sweep-second"), "{}", joined(&run));
}

#[test]
fn a_yielded_lease_is_excluded_from_freshest() {
    // (o) the freshest lease yielded: the next-freshest, non-yielded one decides.
    let records = [
        lease(1, HOST, SWEEP, 16 * 60),
        lease(2, "loser-host", "sweep-loser", 60),
        stand_down(3, "loser-host", "sweep-loser", 30),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Expired, "{}", joined(&run));
    assert!(joined(&run).contains(&format!("host={HOST} sweep={SWEEP}")), "{}", joined(&run));

    // (p) every lease yielded: nothing to fence against.
    let records = [
        lease(1, "loser-host", "sweep-loser", 60),
        stand_down(2, "loser-host", "sweep-loser", 30),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Pass);
    assert!(joined(&run).contains("every lease comment"), "{}", joined(&run));

    // (q) a yield for ANOTHER sweep on the same host drops nothing.
    let records = [
        lease(1, HOST, SWEEP, 60),
        stand_down(2, HOST, "sweep-older-claim", 30),
    ];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Pass);
    assert!(joined(&run).contains("lease fence OK"), "{}", joined(&run));

    // A malformed yield excludes nothing.
    let records = [
        lease(1, HOST, SWEEP, 60),
        record(2, "<!-- loom:lease-yield host=1 -->", 30),
    ];
    assert_eq!(decide(&resolved(&["6309"]), Some(&records)).lease, Lease::Pass);
}

#[test]
fn a_sweep_id_narrows_ownership_to_the_pair() {
    let argv = ["6309", "--sweep-id", SWEEP];
    let fresh_own = decide(&resolved(&argv), Some(&[lease(1, HOST, SWEEP, 60)]));
    assert_eq!(fresh_own.lease, Lease::Pass);
    assert!(
        joined(&fresh_own).contains("host and sweep both match"),
        "{}",
        joined(&fresh_own)
    );

    let expired_own = decide(&resolved(&argv), Some(&[lease(1, HOST, SWEEP, 16 * 60)]));
    assert_eq!(expired_own.lease, Lease::Expired);

    // An abandoned same-host peer (#15043): a PASS, where host-only matching
    // read it as own and aborted forever.
    let expired_peer = decide(&resolved(&argv), Some(&[lease(1, HOST, "sweep-peer", 16 * 60)]));
    assert_eq!(expired_peer.lease, Lease::Pass, "{}", joined(&expired_peer));
    assert!(
        joined(&expired_peer).contains("DIFFERENT dispatch on this SAME host"),
        "{}",
        joined(&expired_peer)
    );

    // A live same-host peer: a SUPERSEDED, where host-only matching read the
    // co-tenant's lease as this sweep's own.
    let fresh_peer = decide(&resolved(&argv), Some(&[lease(1, HOST, "sweep-peer", 60)]));
    assert_eq!(fresh_peer.lease, Lease::Superseded);
    assert!(
        joined(&fresh_peer).contains("SAME host as this sweep")
            && joined(&fresh_peer).contains("#15043"),
        "{}",
        joined(&fresh_peer)
    );

    // Without the flag the same records keep the host-only answers.
    assert_eq!(
        decide(&resolved(&["6309"]), Some(&[lease(1, HOST, "sweep-peer", 16 * 60)])).lease,
        Lease::Expired
    );
    assert_eq!(
        decide(&resolved(&["6309"]), Some(&[lease(1, HOST, "sweep-peer", 60)])).lease,
        Lease::Pass
    );
}

#[test]
fn a_lease_naming_a_raw_hostname_is_not_the_opaque_default() {
    // #6322: the published id is opaque, so a lease carrying the raw name is
    // another's as far as the default --host is concerned.
    let records = [lease(1, "studio-host", SWEEP, 60)];
    let run = decide(&resolved(&["6309"]), Some(&records));
    assert_eq!(run.lease, Lease::Superseded);
    // ...and is this sweep's own when the caller passes that --host, or the
    // publisher opted into raw names.
    assert_eq!(
        decide(&resolved(&["6309", "--host", "studio-host"]), Some(&records)).lease,
        Lease::Pass
    );
    assert_eq!(
        decide(
            &resolved(&["6309", "--host", "host-00000000"]),
            Some(&[lease(1, "host-00000000", SWEEP, 60)])
        )
        .lease,
        Lease::Pass
    );
}

#[test]
fn a_live_renewer_that_could_not_renew_passes_an_expired_own_lease_with_a_warning() {
    let r = resolved(&["6309"]);
    let records = [lease(1, HOST, SWEEP, 16 * 60)];
    let mut asked = Vec::new();
    let mut heartbeat = |issue: u64, host: &str, sweep: &str, now: i64| {
        asked.push((issue, host.to_string(), sweep.to_string(), now));
        Some(Heartbeat {
            cycle_at: NOW - 10,
            interval: 300,
            detail: "renew-once-exit-1".into(),
        })
    };
    let (lease, notes) = check_lease(&r, Some(&records), NOW, None, &mut heartbeat);
    assert_eq!(lease, Lease::OutagePass);
    assert_eq!(lease.code(), 0);
    assert_eq!(
        asked,
        [(ISSUE, HOST.to_string(), SWEEP.to_string(), NOW)],
        "asked once, for the lease's own (host, sweep)"
    );
    let text = notes.join("\n");
    for fragment in [
        "WARN: lease fence for issue #6309 is PASSING an EXPIRED own lease",
        "interval 300s",
        "renew-once-exit-1",
        "#16969",
        "2026-08-15T15:51:50Z",
    ] {
        assert!(text.contains(fragment), "{fragment}: {text}");
    }
    // The branch leg still decides the exit.
    let run = Run {
        notes,
        branch: Branch::Collision {
            rc: 0,
            out: String::new(),
        },
        lease,
    };
    assert_eq!(run.code(), EX_COLLISION);

    // An empty detail token reads as the script's default.
    let (lease, notes) = check_lease(&r, Some(&records), NOW, None, |_, _, _, _| {
        Some(Heartbeat {
            cycle_at: i64::MAX,
            interval: 300,
            detail: String::new(),
        })
    });
    assert_eq!(lease, Lease::OutagePass);
    assert!(notes[0].contains("did not renew it (renewal failed)"), "{}", notes[0]);
    assert!(
        notes[0].contains("ran at epoch 9223372036854775807 (interval 300s)"),
        "{}",
        notes[0]
    );
}

#[test]
fn a_heartbeat_is_consulted_only_for_an_expired_own_lease() {
    let r = resolved(&["6309"]);
    for records in [
        vec![lease(1, HOST, SWEEP, 60)],
        vec![lease(1, "other-host", SWEEP, 16 * 60)],
        vec![lease(1, HOST, "sweep-peer", 16 * 60)],
    ] {
        if records[0].row.body.contains("sweep-peer") {
            let r = resolved(&["6309", "--sweep-id", SWEEP]);
            let (lease, _) = check_lease(&r, Some(&records), NOW, None, |_, _, _, _| {
                panic!("a peer's lease never consults a heartbeat")
            });
            assert_eq!(lease, Lease::Pass);
            continue;
        }
        let (lease, _) = check_lease(&r, Some(&records), NOW, None, |_, _, _, _| {
            panic!("only an expired own lease asks")
        });
        assert_eq!(lease.code(), 0);
    }
    // An expired own lease whose heartbeat is absent keeps the abort.
    let records = [lease(1, HOST, SWEEP, 16 * 60)];
    let (lease, _) = check_lease(&r, Some(&records), NOW, None, |_, _, _, _| None);
    assert_eq!(lease, Lease::Expired);
}

// ---- the heartbeat reader ---------------------------------------------------

fn heartbeat_text(cycle_at: i64, interval: &str, renewal: &str, detail: &str) -> String {
    format!("issue={ISSUE}\nhost={HOST}\nsweep={SWEEP}\ncycle_at={cycle_at}\ninterval={interval}\nrenewal={renewal}\ndetail={detail}\n")
}

#[test]
fn the_heartbeat_is_read_at_the_renewer_s_path_and_in_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeats = dir.path().join("renew-state/heartbeat");
    // The path `sweep-lease-renew.sh`'s `lease_heartbeat_path` builds.
    let digest = Sha256::digest(format!("{HOST}|{SWEEP}").as_bytes());
    let path = heartbeats.join(format!("issue-{ISSUE}-{}.heartbeat", &hex::encode(digest)[..16]));
    std::fs::create_dir_all(&heartbeats).unwrap();
    assert_eq!(path, heartbeat_path(&heartbeats, ISSUE, HOST, SWEEP));

    std::fs::write(&path, heartbeat_text(NOW - 599, "300", "failed", "state-unverified")).unwrap();
    assert_eq!(
        outage_heartbeat(&heartbeats, ISSUE, HOST, SWEEP, NOW),
        Some(Heartbeat {
            cycle_at: NOW - 599,
            interval: 300,
            detail: "state-unverified".into()
        }),
        "two intervals back is still live"
    );

    // A future cycle (clock skew) and one just past the window are not.
    std::fs::write(&path, heartbeat_text(NOW + 1, "300", "failed", "")).unwrap();
    assert_eq!(outage_heartbeat(&heartbeats, ISSUE, HOST, SWEEP, NOW), None);
    std::fs::write(&path, heartbeat_text(NOW - 601, "300", "failed", "")).unwrap();
    assert_eq!(outage_heartbeat(&heartbeats, ISSUE, HOST, SWEEP, NOW), None);

    // A cycle that renewed, a zero interval, a non-numeric field and an
    // unreadable file keep the EXPIRED abort.
    for text in [
        heartbeat_text(NOW - 1, "300", "ok", ""),
        heartbeat_text(NOW - 1, "300", "ok", "no-lease"),
        heartbeat_text(NOW - 1, "0", "failed", ""),
        heartbeat_text(NOW - 1, "300", "failed", "").replace("cycle_at=", "cycle_at=x"),
        heartbeat_text(NOW - 1, "", "failed", ""),
        "not a heartbeat".to_string(),
    ] {
        std::fs::write(&path, &text).unwrap();
        assert_eq!(outage_heartbeat(&heartbeats, ISSUE, HOST, SWEEP, NOW), None, "{text}");
    }
    std::fs::remove_file(&path).unwrap();
    assert_eq!(outage_heartbeat(&heartbeats, ISSUE, HOST, SWEEP, NOW), None);
    // Another (host, sweep) of the same issue is another file.
    assert_ne!(heartbeat_path(&heartbeats, ISSUE, HOST, "sweep-b"), path);
    assert_ne!(heartbeat_path(&heartbeats, ISSUE + 1, HOST, SWEEP), path);
}

#[test]
fn the_heartbeat_directory_follows_the_renewer_s_variable_and_home() {
    let env = env_of(&[("LOOM_LEASE_RENEW_STATE_DIR", "/var/lib/renew")]);
    assert_eq!(heartbeat_dir(&env), PathBuf::from("/var/lib/renew/heartbeat"));
    let env = env_of(&[("LOOM_LEASE_RENEW_STATE_DIR", ""), ("HOME", "/home/w")]);
    assert_eq!(heartbeat_dir(&env), PathBuf::from("/home/w/.loom/lease-renew/heartbeat"));
    assert_eq!(heartbeat_dir(&|_| None), PathBuf::from("/tmp/.loom/lease-renew/heartbeat"));
}

// ---- the branch leg ---------------------------------------------------------

#[derive(Default)]
struct FakeProbe {
    own_upstream: bool,
    upstream_asked: usize,
    checks: usize,
    verdict: Option<BranchVerdict>,
}

impl BranchProbe for FakeProbe {
    fn own_upstream(&mut self, branch: &str) -> bool {
        self.upstream_asked += 1;
        assert_eq!(branch, "feature/issue-6309");
        self.own_upstream
    }
    fn check(&mut self, issue: u64, branch: &str) -> BranchVerdict {
        self.checks += 1;
        assert_eq!((issue, branch), (ISSUE, "feature/issue-6309"));
        self.verdict.clone().unwrap()
    }
}

fn verdict(code: i32, stdout: &str, stderr: &str) -> BranchVerdict {
    BranchVerdict {
        code,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

#[test]
fn the_branch_answers_map_to_the_script_s_codes() {
    let mut probe = FakeProbe {
        own_upstream: true,
        verdict: Some(verdict(0, "", "exists")),
        ..Default::default()
    };
    // This worktree's own push: never probed, and a collision is not one.
    let branch = check_branch(&mut probe, ISSUE, "feature/issue-6309");
    assert_eq!(branch, Branch::Clear);
    assert_eq!(probe.checks, 0);

    for (v, expected) in [
        (verdict(EX_BRANCH_ABSENT, "", "safe to push"), Branch::Clear),
        // A failed probe fails closed: also a collision.
        (
            verdict(EX_PROBE_FAILED, "", "ls-remote failed"),
            Branch::Collision {
                rc: 5,
                out: "ls-remote failed".into(),
            },
        ),
        // What the probe said: its stdout, then its stderr.
        (
            verdict(0, "deadbeef", "BRANCH_COLLISION: exists"),
            Branch::Collision {
                rc: 0,
                out: "deadbeef\nBRANCH_COLLISION: exists".into(),
            },
        ),
        (
            verdict(3, "", "odd"),
            Branch::Collision {
                rc: 3,
                out: "odd".into(),
            },
        ),
        (
            verdict(0, "deadbeef", ""),
            Branch::Collision {
                rc: 0,
                out: "deadbeef".into(),
            },
        ),
    ] {
        let mut probe = FakeProbe {
            verdict: Some(v.clone()),
            ..Default::default()
        };
        assert_eq!(check_branch(&mut probe, ISSUE, "feature/issue-6309"), expected, "{v:?}");
        assert_eq!(probe.upstream_asked, 1);
    }

    // A dead PR's preserved head: the daemon's diagnostic relayed.
    let mut probe = FakeProbe {
        verdict: Some(verdict(EX_CLOSED_PR_HEAD, "9447", "CLOSED_PR_HEAD: remote branch ...")),
        ..Default::default()
    };
    assert_eq!(
        check_branch(&mut probe, ISSUE, "feature/issue-6309"),
        Branch::Preserved("9447\nCLOSED_PR_HEAD: remote branch ...".into())
    );

    // A refused --branch name is not a collision and not an all-clear.
    let mut probe = FakeProbe {
        verdict: Some(verdict(2, "", "loom-daemon forge check-branch: --branch starts with '-'")),
        ..Default::default()
    };
    assert_eq!(
        check_branch(&mut probe, ISSUE, "feature/issue-6309"),
        Branch::Unavailable {
            rc: 2,
            out: "loom-daemon forge check-branch: --branch starts with '-'".into()
        }
    );
}

#[test]
fn the_branch_diagnostics_are_the_script_s() {
    let collision = Branch::Collision {
        rc: 0,
        out: "tip deadbeef".into(),
    };
    let note = collision.note("feature/issue-6309").unwrap();
    for fragment in [
        "ABORT: BRANCH_COLLISION",
        "feature/issue-6309",
        "exit 0: tip deadbeef",
        "#9447",
        "NEVER create a suffix branch",
        "adopt-first",
    ] {
        assert!(note.contains(fragment), "{fragment}: {note}");
    }
    let unavailable = Branch::Unavailable {
        rc: 2,
        out: "refused".into(),
    };
    let note = unavailable.note("feature/issue-6309").unwrap();
    for fragment in [
        "ABORT: BRANCH_PROBE_UNAVAILABLE",
        "exited 2",
        "NOT a branch collision and NOT an all-clear",
        "#10027",
    ] {
        assert!(note.contains(fragment), "{fragment}: {note}");
    }
    assert_eq!(
        Branch::Preserved("CLOSED_PR_HEAD: ...".into())
            .note("b")
            .as_deref(),
        Some("BRANCH OK: CLOSED_PR_HEAD: ...")
    );
    assert_eq!(Branch::Clear.note("b"), None);
}

// ---- the exit ---------------------------------------------------------------

#[test]
fn the_exit_is_five_then_three_or_four_then_six_then_zero() {
    for (branch, lease, code) in [
        (Branch::Clear, Lease::Pass, 0),
        (Branch::Clear, Lease::OutagePass, 0),
        (Branch::Preserved(String::new()), Lease::Pass, 0),
        (Branch::Clear, Lease::Expired, EX_EXPIRED),
        (Branch::Clear, Lease::Superseded, EX_SUPERSEDED),
        (Branch::Clear, Lease::Pass, 0),
        (
            Branch::Unavailable {
                rc: 2,
                out: String::new(),
            },
            Lease::Pass,
            EX_PROBE_UNAVAILABLE,
        ),
        // A collision outranks a lease abort; an unavailable probe does not.
        (
            Branch::Collision {
                rc: 0,
                out: String::new(),
            },
            Lease::Superseded,
            EX_COLLISION,
        ),
        (
            Branch::Collision {
                rc: 0,
                out: String::new(),
            },
            Lease::Expired,
            EX_COLLISION,
        ),
        (
            Branch::Collision {
                rc: 5,
                out: String::new(),
            },
            Lease::Pass,
            EX_COLLISION,
        ),
        (
            Branch::Unavailable {
                rc: 2,
                out: String::new(),
            },
            Lease::Superseded,
            EX_SUPERSEDED,
        ),
        (
            Branch::Unavailable {
                rc: 2,
                out: String::new(),
            },
            Lease::Expired,
            EX_EXPIRED,
        ),
    ] {
        let run = Run {
            notes: Vec::new(),
            branch,
            lease,
        };
        assert_eq!(run.code(), code, "{run:?}");
    }
}

#[test]
fn both_legs_run_and_the_verdict_line_reports_both() {
    let mut probe = FakeProbe {
        verdict: Some(verdict(0, "deadbeef", "BRANCH_COLLISION: exists")),
        ..Default::default()
    };
    let records = [lease(1, "other-host", "sweep-b", 60)];
    let run = fence(&resolved(&["6309"]), &mut probe, Some(&records), NOW, None, no_heartbeat);
    assert_eq!(probe.checks, 1, "the branch probe ran");
    assert_eq!(run.lease, Lease::Superseded, "the lease legs ran too (#10027)");
    assert_eq!(run.code(), EX_COLLISION);
    assert_eq!(
        run.verdict_line(&resolved(&["6309"])),
        "VERDICT: issue #6309 branch-exit=5 (feature/issue-6309) lease-exit=4"
    );
    assert!(
        run.notes[0].starts_with("ABORT: BRANCH_COLLISION"),
        "the branch diagnostic comes first: {:?}",
        run.notes
    );
    assert!(run.notes[1].starts_with("ABORT: SUPERSEDED"), "{:?}", run.notes);

    // An unavailable probe plus a superseding lease reports 6 and 4, exits 4.
    let mut probe = FakeProbe {
        verdict: Some(verdict(2, "", "refused")),
        ..Default::default()
    };
    let run = fence(&resolved(&["6309"]), &mut probe, Some(&records), NOW, None, no_heartbeat);
    assert_eq!(run.code(), EX_SUPERSEDED);
    assert!(run
        .verdict_line(&resolved(&["6309"]))
        .ends_with("branch-exit=6 (feature/issue-6309) lease-exit=4"));

    // A clear branch is silent before the lease's own line.
    let mut probe = FakeProbe {
        verdict: Some(verdict(EX_BRANCH_ABSENT, "", "absent")),
        ..Default::default()
    };
    let run = fence(
        &resolved(&["6309"]),
        &mut probe,
        Some(&[lease(1, HOST, SWEEP, 60)]),
        NOW,
        None,
        no_heartbeat,
    );
    assert_eq!(run.notes.len(), 1);
    assert!(run.notes[0].starts_with("PASS: lease fence OK"));
}

// ---- the real trusted read --------------------------------------------------

fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::create_dir_all(dir.path().join("pages")).unwrap();
    dir
}

/// A fake `gh` serving the comment listing page by page from `pages/<n>.json`.
fn paged_gh(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("gh");
    std::fs::write(
        &path,
        r#"#!/usr/bin/env bash
for a in "$@"; do case "$a" in *'comments?per_page='*) page="${a##*page=}" ;; esac; done
if [ -f "pages/$page.json" ]; then cat "pages/$page.json"; else echo '[]'; fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn comment(id: u64, body: &str, who: &str, seconds_ago: i64) -> serde_json::Value {
    let (login, kind, association) = match who {
        "owner" => ("rjwalters", "User", "OWNER"),
        "fleet" => ("loom-fleet-dispatch[bot]", "Bot", "CONTRIBUTOR"),
        _ => ("mallory", "User", "NONE"),
    };
    serde_json::json!({
        "id": id,
        "updated_at": at(seconds_ago).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "body": body,
        "user": {"login": login, "type": kind},
        "author_association": association
    })
}

#[test]
fn a_well_formed_marker_from_an_untrusted_author_is_ignored() {
    let dir = checkout();
    std::fs::write(
        dir.path().join("pages/1.json"),
        serde_json::to_string(&vec![
            comment(11, "<!-- loom:lease host=host-evil sweep=sweep-fake -->\nprose", "outsider", 1),
            comment(12, "<!-- loom:lease-yield host=host-abc12345 sweep=sweep-a earliest_host=h earliest_sweep=s -->", "outsider", 1),
            comment(13, "<!-- loom:lease host=host-abc12345 sweep=sweep-a -->\nprose", "owner", 60),
        ])
        .unwrap(),
    )
    .unwrap();
    let gh = paged_gh(dir.path());
    let policy = TrustPolicy::for_root(dir.path());
    let records = read_records(&gh, dir.path(), ISSUE, READ_TIMEOUT, &policy).expect("readable");
    let ids: Vec<Option<u64>> = records.iter().map(|r| r.id).collect();
    assert_eq!(ids, [Some(13)], "the outsider's lease and yield are prose (#9548)");
    let r =
        resolve(&request(&["6309", "--host", "host-abc12345"]), String::new(), &|_| None).unwrap();
    assert_eq!(decide(&r, Some(&records)).lease, Lease::Pass);

    // The same thread, every author trusted: the outsider's fresh "peer" would
    // have superseded this sweep, and the fake yield would have excused it.
    std::fs::write(
        dir.path().join("pages/1.json"),
        serde_json::to_string(&vec![
            comment(11, "<!-- loom:lease host=host-evil sweep=sweep-fake -->\nprose", "fleet", 1),
            comment(12, "<!-- loom:lease-yield host=host-abc12345 sweep=sweep-a earliest_host=h earliest_sweep=s -->", "fleet", 1),
            comment(13, "<!-- loom:lease host=host-abc12345 sweep=sweep-a -->\nprose", "owner", 60),
        ])
        .unwrap(),
    )
    .unwrap();
    let records = read_records(&gh, dir.path(), ISSUE, READ_TIMEOUT, &policy).unwrap();
    assert_eq!(records.len(), 3);
    let run = decide(&r, Some(&records));
    assert_eq!(run.lease, Lease::Superseded);
    assert!(joined(&run).contains("host=host-evil"), "{}", joined(&run));

    // An unreadable listing (no `gh` at all) is `None`, never "no marker".
    let missing = dir.path().join("no-such-gh");
    assert!(read_records(&missing, dir.path(), ISSUE, READ_TIMEOUT, &policy).is_none());
}

#[test]
fn the_published_host_is_the_opaque_id_unless_raw_names_are_opted_into() {
    use super::super::pr_lease::published_host_from_raw;
    assert_eq!(
        published_host_from_raw("studio-host"),
        "host-471642b3",
        "the shell suite's own pinned id (#6322)"
    );
    std::env::set_var("LOOM_LEASE_PUBLISH_HOSTNAME", "1");
    let raw = published_host_from_raw("studio-host");
    std::env::remove_var("LOOM_LEASE_PUBLISH_HOSTNAME");
    assert_eq!(raw, "studio-host");
}
