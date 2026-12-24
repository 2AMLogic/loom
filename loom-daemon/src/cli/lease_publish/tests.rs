//! Tests for `loom-daemon lease publish` (#17628): the argv contract, the
//! decision (against an in-memory forge) and the real forges' record reads.

use super::*;
use crate::comment_trust::TrustPolicy;
use crate::forge_identity::{FleetLogins, Roster};
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const ISSUE: u64 = 7;
const HOST: &str = "host-abc12345";
const SWEEP: &str = "sweep-run-A";

fn now() -> DateTime<Utc> {
    "2026-12-24T01:00:00Z".parse().unwrap()
}

fn at(seconds_ago: i64) -> DateTime<Utc> {
    now() - chrono::Duration::seconds(seconds_ago)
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

fn resolved(strict: bool) -> Resolved {
    Resolved {
        issue: ISSUE,
        host: HOST.to_string(),
        sweep_id: SWEEP.to_string(),
        ttl_minutes: "15".to_string(),
        ttl_seconds: 900,
        require_ownership: strict,
    }
}

fn request(argv: &[&str]) -> Request {
    Request::parse(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap()
}

fn no_env(_: &str) -> Option<String> {
    None
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// An in-memory forge: each read answers the next listing (the last one
/// repeats); a POST answers `post_id` or the failure, and records its body.
struct FakeForge {
    listings: Vec<Option<Vec<LeaseRecord>>>,
    post_id: Option<u64>,
    post_failure: Option<PostFailure>,
    posted: Vec<String>,
    removed: Vec<u64>,
    reads: usize,
}

impl FakeForge {
    fn new(listings: Vec<Option<Vec<LeaseRecord>>>) -> Self {
        Self {
            listings,
            post_id: Some(9001),
            post_failure: None,
            posted: Vec::new(),
            removed: Vec::new(),
            reads: 0,
        }
    }
}

impl LeaseForge for FakeForge {
    fn read(&mut self) -> Option<Vec<LeaseRecord>> {
        let index = self.reads.min(self.listings.len() - 1);
        self.reads += 1;
        self.listings[index].clone()
    }

    fn post(&mut self, body: &str) -> Result<Option<u64>, PostFailure> {
        if let Some(failure) = &self.post_failure {
            return Err(failure.clone());
        }
        self.posted.push(body.to_string());
        Ok(self.post_id)
    }

    fn remove_own(&mut self, id: u64) {
        self.removed.push(id);
    }
}

/// One publish over a fresh forge: the forge afterwards, the run, and how
/// many pauses the confirmation loop took between its reads.
struct Ran {
    forge: FakeForge,
    run: Run,
    pauses: usize,
}

fn run(listings: Vec<Option<Vec<LeaseRecord>>>, strict: bool) -> Ran {
    run_tuned(listings, strict, |_| {})
}

fn run_tuned(
    listings: Vec<Option<Vec<LeaseRecord>>>,
    strict: bool,
    tune: impl FnOnce(&mut FakeForge),
) -> Ran {
    let mut forge = FakeForge::new(listings);
    tune(&mut forge);
    let pauses = Cell::new(0usize);
    let run = publish(&resolved(strict), &mut forge, now(), || pauses.set(pauses.get() + 1));
    Ran {
        forge,
        run,
        pauses: pauses.get(),
    }
}

fn ok(listings: Vec<Option<Vec<LeaseRecord>>>) -> Ran {
    run(listings, false)
}

fn strict(listings: Vec<Option<Vec<LeaseRecord>>>) -> Ran {
    run(listings, true)
}

fn empty() -> Option<Vec<LeaseRecord>> {
    Some(Vec::new())
}

impl Ran {
    fn notes(&self) -> String {
        self.run.notes.join("\n")
    }
}

fn stop(ran: &Ran) -> Stop {
    ran.run.result.as_ref().unwrap_err().clone()
}

// ---- argv -----------------------------------------------------------------

#[test]
fn the_issue_number_comes_first_and_must_be_numeric() {
    for issue in ["", "abc", "12a", "-7", " 7"] {
        let argv: Vec<String> = if issue.is_empty() {
            Vec::new()
        } else {
            vec![issue.to_string()]
        };
        assert_eq!(
            Request::parse(&argv),
            Err(format!("publish requires a positive integer issue number (got: '{issue}')")),
            "{issue:?}"
        );
    }
    assert_eq!(request(&["6320"]).issue, 6320);
}

#[test]
fn every_flag_is_known_and_an_unknown_one_is_a_usage_error() {
    let r = request(&[
        "6320",
        "--host",
        "worker",
        "--sweep-id",
        "run",
        "--ttl-minutes",
        "0.5",
        "--require-ownership",
    ]);
    assert_eq!(r.issue, 6320);
    assert_eq!(r.host.as_deref(), Some("worker"));
    assert_eq!(r.sweep_id.as_deref(), Some("run"));
    assert_eq!(r.ttl_minutes.as_deref(), Some("0.5"));
    assert!(r.require_ownership);

    for argv in [
        &["6320", "--bogus"][..],
        &["6320", "-x"],
        &["6320", "--host"],
    ] {
        let err =
            Request::parse(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap_err();
        assert!(err.starts_with("publish: "), "{argv:?}: {err}");
    }
    assert_eq!(
        Request::parse(&[
            "6320".to_string(),
            "--host".to_string(),
            "a".into(),
            "--host".into(),
            "b".into()
        ])
        .unwrap()
        .host
        .as_deref(),
        Some("b"),
        "a repeated flag takes its last value, as the script's while loop does"
    );
}

#[test]
fn a_flag_before_the_issue_number_is_a_usage_error_not_an_option() {
    // The script reads `publish --host h 42` as issue `--host`: exit 1.
    assert_eq!(
        Request::parse(&["--host".to_string(), "h".into(), "42".into()]),
        Err("publish requires a positive integer issue number (got: '--host')".to_string())
    );
}

// ---- defaults -------------------------------------------------------------

#[test]
fn defaults_come_from_the_environment_and_fall_back_to_the_script_values() {
    let r =
        resolve(&request(&["7"]), HOST.to_string(), &no_env, || "generated".to_string()).unwrap();
    assert_eq!((r.host.as_str(), r.sweep_id.as_str()), (HOST, "generated"));
    assert_eq!((r.ttl_minutes.as_str(), r.ttl_seconds), ("15", 900));

    let env = env_of(&[
        ("LOOM_SWEEP_RUN_ID", "sweep-run-1"),
        ("LOOM_LEASE_TTL_MINUTES", "2"),
    ]);
    let r = resolve(&request(&["7"]), HOST.to_string(), &env, || "generated".to_string()).unwrap();
    assert_eq!((r.sweep_id.as_str(), r.ttl_seconds), ("sweep-run-1", 120));

    // An explicit flag outranks the environment; an empty --sweep-id is
    // unset, but an empty --ttl-minutes is a typed value and is refused.
    let r = resolve(
        &request(&["7", "--sweep-id", "mine"]),
        HOST.to_string(),
        &env_of(&[("LOOM_LEASE_TTL_MINUTES", "3")]),
        || "generated".to_string(),
    )
    .unwrap();
    assert_eq!((r.sweep_id.as_str(), r.ttl_seconds), ("mine", 180));
    let r = resolve(&request(&["7", "--sweep-id", ""]), HOST.to_string(), &env, || {
        "generated".to_string()
    })
    .unwrap();
    assert_eq!(r.sweep_id, "sweep-run-1");
}

#[test]
fn ttl_accepts_zero_and_fractional_minutes_and_rejects_anything_else() {
    for (typed, seconds) in [("0", 0), ("0.5", 30), ("1", 60), ("0.25", 15), ("15", 900)] {
        let r =
            resolve(&request(&["7", "--ttl-minutes", typed]), HOST.to_string(), &no_env, || {
                "generated".to_string()
            })
            .unwrap();
        assert_eq!(r.ttl_seconds, seconds, "{typed}");
    }
    for typed in ["", "abc", "-1", "1.", ".5", "1.2.3", " 1", "1e3"] {
        let err =
            resolve(&request(&["7", "--ttl-minutes", typed]), HOST.to_string(), &no_env, || {
                "generated".to_string()
            })
            .unwrap_err();
        assert_eq!(
            err,
            format!("publish: --ttl-minutes must be a non-negative number (got: '{typed}')")
        );
    }
    // A garbage LOOM_LEASE_TTL_MINUTES is named the same way.
    let err = resolve(
        &request(&["7"]),
        HOST.to_string(),
        &env_of(&[("LOOM_LEASE_TTL_MINUTES", "soon")]),
        || String::new(),
    )
    .unwrap_err();
    assert!(err.contains("got: 'soon'"), "{err}");
}

#[test]
fn whitespace_or_a_closing_marker_in_the_identity_is_a_usage_error() {
    for (host, sweep) in [
        ("a b", "s"),
        ("a\tb", "s"),
        ("a", "s\n"),
        ("a-->", "s"),
        ("a", "s-->"),
    ] {
        let err = resolve(
            &Request {
                issue: 7,
                host: Some(host.to_string()),
                sweep_id: Some(sweep.to_string()),
                ttl_minutes: None,
                require_ownership: false,
            },
            HOST.to_string(),
            &no_env,
            || String::new(),
        )
        .unwrap_err();
        assert!(
            err.starts_with("publish: --host/--sweep-id must not contain whitespace or '-->'"),
            "{err}"
        );
    }
}

#[test]
fn the_generated_sweep_id_has_the_script_shape() {
    assert_eq!(generated_sweep_id(now(), 4242), "sweep-insession-20261224T010000Z-4242");
}

#[test]
fn the_clock_reads_the_scripts_fixture_override() {
    assert_eq!(
        super::now(&env_of(&[("LOOM_LEASE_PUBLISH_NOW", "1700000000")])),
        DateTime::from_timestamp(1700000000, 0).unwrap()
    );
    let before = Utc::now();
    assert!(super::now(&env_of(&[("LOOM_LEASE_PUBLISH_NOW", "soon")])) >= before);
}

// ---- the decision: ordinary publish --------------------------------------

#[test]
fn an_issue_with_no_records_gets_one_lease_whose_marker_is_the_first_line() {
    let ran = ok(vec![empty()]);
    assert_eq!(
        ran.run.result,
        Ok(Held::Posted {
            comment_id: Some(9001)
        })
    );
    assert_eq!(ran.run.code(), 0);
    assert_eq!(ran.forge.posted.len(), 1);
    assert_eq!(
        ran.forge.posted[0].lines().next(),
        Some(format!("<!-- loom:lease host={HOST} sweep={SWEEP} -->").as_str())
    );
    assert!(
        ran.notes()
            .starts_with("OK: published lease record for issue #7"),
        "{}",
        ran.notes()
    );
}

#[test]
fn an_unreadable_listing_fails_open_for_an_ordinary_caller() {
    let ran = ok(vec![None]);
    assert!(matches!(ran.run.result, Ok(Held::Posted { .. })));
    assert_eq!(ran.forge.posted.len(), 1);
    assert!(ran.notes().contains("WARN: publishing anyway"), "{}", ran.notes());
}

#[test]
fn a_fresh_own_lease_is_reused_without_a_second_post() {
    let ran = ok(vec![Some(vec![lease(500, HOST, SWEEP, 60)])]);
    assert_eq!(ran.run.result, Ok(Held::Already));
    assert_eq!(ran.run.code(), 0);
    assert!(ran.forge.posted.is_empty());
    assert!(ran.notes().contains("not publishing a duplicate"), "{}", ran.notes());
}

#[test]
fn a_fresh_peer_on_another_host_refuses_with_nothing_posted() {
    let ran = ok(vec![Some(vec![lease(500, "peer-host", "sweep-peer", 60)])]);
    assert_eq!(
        stop(&ran),
        Stop::Peer {
            host: "peer-host".to_string(),
            sweep_id: "sweep-peer".to_string(),
            updated_at: at(60),
            same_host: false,
        }
    );
    assert_eq!(ran.run.code(), 4);
    assert!(ran.forge.posted.is_empty());
    assert!(ran.notes().contains("different host"), "{}", ran.notes());
}

#[test]
fn a_fresh_peer_on_this_host_under_another_sweep_refuses_too() {
    let ran = ok(vec![Some(vec![lease(500, HOST, "sweep-other", 60)])]);
    assert!(matches!(
        stop(&ran),
        Stop::Peer {
            same_host: true,
            ..
        }
    ));
    assert_eq!(ran.run.code(), 4);
    assert!(ran.forge.posted.is_empty());
    assert!(ran.notes().contains("different sweep on THIS SAME host"), "{}", ran.notes());
}

#[test]
fn a_live_peer_outranks_this_callers_own_fresh_lease() {
    let ran = ok(vec![Some(vec![
        lease(500, HOST, SWEEP, 10),
        lease(400, "peer-host", "sweep-peer", 600),
    ])]);
    assert_eq!(ran.run.code(), 4, "a peer is never superseded by an idempotent no-op");
    assert!(ran.forge.posted.is_empty());
}

#[test]
fn a_stale_lease_of_either_side_does_not_block_publication() {
    for host in [HOST, "peer-host"] {
        let ran = ok(vec![Some(vec![lease(500, host, "sweep-old", 901)])]);
        assert!(matches!(ran.run.result, Ok(Held::Posted { .. })), "{host}");
        assert_eq!(ran.forge.posted.len(), 1);
    }
    // Exactly the TTL is still fresh, as the script's `<=`.
    let ran = ok(vec![Some(vec![lease(500, "peer-host", "sweep-peer", 900)])]);
    assert_eq!(ran.run.code(), 4);
}

#[test]
fn a_malformed_marker_is_not_a_lease() {
    for body in [
        "<!-- loom:lease host=peer-host -->",
        "<!-- loom:lease host=peer-host sweep=s",
        "<!-- loom:lease host= sweep=s -->",
        "<!-- loom:lease host=peer-host sweep= -->",
        "prose mentioning <!-- loom:lease host=peer-host sweep=s -->",
    ] {
        let ran = ok(vec![Some(vec![record(500, body, 5)])]);
        assert!(matches!(ran.run.result, Ok(Held::Posted { .. })), "{body}");
        assert_eq!(ran.forge.posted.len(), 1, "{body}");
    }
}

#[test]
fn a_yielded_peer_does_not_block_publication() {
    let ran = ok(vec![Some(vec![
        lease(500, "peer-host", "sweep-lost", 30),
        stand_down(600, "peer-host", "sweep-lost", 20),
    ])]);
    assert!(matches!(ran.run.result, Ok(Held::Posted { .. })));
    assert_eq!(ran.forge.posted.len(), 1);
    // A yield for another pair excuses nothing.
    let ran = ok(vec![Some(vec![
        lease(500, "peer-host", "sweep-live", 30),
        stand_down(600, "peer-host", "sweep-other", 20),
    ])]);
    assert_eq!(ran.run.code(), 4);
}

#[test]
fn this_identity_having_yielded_refuses_before_any_scan_or_post() {
    let ran = ok(vec![Some(vec![
        stand_down(600, HOST, SWEEP, 20),
        lease(500, HOST, SWEEP, 30),
    ])]);
    assert_eq!(stop(&ran), Stop::Yielded);
    assert_eq!(ran.run.code(), 4);
    assert!(ran.forge.posted.is_empty());
    assert!(ran.notes().contains("already yielded"), "{}", ran.notes());
}

#[test]
fn both_host_forms_are_read_as_written() {
    // The opaque form (#6322) and a raw hostname (the pre-#6322 record).
    for host in ["worker-4", "host-471642b3"] {
        let ran = ok(vec![Some(vec![lease(500, host, "s", 10)])]);
        assert_eq!(ran.run.code(), 4, "{host}");
        assert!(ran.notes().contains(&format!("host={host} sweep=s")), "{}", ran.notes());
    }
}

#[test]
fn a_failed_post_exits_two_and_says_how_to_proceed() {
    let mut ran = run_tuned(vec![empty()], false, |forge| {
        forge.post_failure = Some(PostFailure::Post("HTTP 502".to_string()));
    });
    assert_eq!(stop(&ran), Stop::Failed(Failure::Post("HTTP 502".to_string())));
    assert_eq!(ran.run.code(), 2);
    assert!(ran
        .notes()
        .contains("ERROR: failed to publish lease comment on issue #7: HTTP 502"));
    assert!(ran.notes().contains("Proceeding without a lease is safe"), "{}", ran.notes());

    ran = run_tuned(vec![empty()], true, |forge| {
        forge.post_failure = Some(PostFailure::Post("HTTP 502".to_string()));
    });
    assert_eq!(ran.run.code(), 2);
    assert!(
        ran.notes()
            .contains("Ownership is indeterminate; Builder admission must stop."),
        "{}",
        ran.notes()
    );
}

#[test]
fn a_refused_write_scope_publishes_nothing() {
    let ran = run_tuned(vec![empty()], false, |forge| {
        forge.post_failure = Some(PostFailure::Scope("not managed".to_string()));
    });
    assert_eq!(stop(&ran), Stop::Failed(Failure::WriteScope("not managed".to_string())));
    assert_eq!(ran.run.code(), 2);
    assert!(
        ran.notes()
            .contains("forge may-write refused the repo (#9548): not managed"),
        "{}",
        ran.notes()
    );
    assert!(ran.forge.posted.is_empty());
}

// ---- the decision: strict publish ----------------------------------------

#[test]
fn an_unreadable_strict_prestate_exits_two_before_any_post() {
    let ran = strict(vec![None]);
    assert_eq!(stop(&ran), Stop::Failed(Failure::UnreadablePrestate));
    assert_eq!(ran.run.code(), 2);
    assert!(ran.forge.posted.is_empty(), "nothing is posted on an unreadable prestate");
    assert!(
        ran.notes()
            .contains("ownership indeterminate; nothing published"),
        "{}",
        ran.notes()
    );
}

#[test]
fn a_strict_post_without_a_comment_id_cannot_be_confirmed() {
    let ran = run_tuned(vec![empty()], true, |forge| forge.post_id = None);
    assert_eq!(stop(&ran), Stop::Failed(Failure::NoCommentId));
    assert_eq!(ran.run.code(), 2);
    assert_eq!(ran.forge.posted.len(), 1, "the POST happened; only ownership is withheld");
    assert_eq!(ran.forge.reads, 1, "there is no id to look for, so no re-read");
    assert!(ran.notes().contains("no readable comment id"), "{}", ran.notes());
}

#[test]
fn strict_publication_is_reported_once_the_claim_is_seen_on_re_read() {
    let lagging = Some(vec![lease(400, "peer-host", "sweep-stale", 5000)]);
    let settled = Some(vec![
        lease(400, "peer-host", "sweep-stale", 5000),
        lease(9001, HOST, SWEEP, 0),
    ]);
    let ran = strict(vec![empty(), lagging, settled]);
    assert_eq!(
        ran.run.result,
        Ok(Held::Posted {
            comment_id: Some(9001)
        })
    );
    assert_eq!(ran.run.code(), 0);
    assert_eq!(ran.forge.reads, 3, "the prestate, then the re-read that showed the claim");
    assert_eq!(ran.pauses, 1, "one bounded pause between the two re-reads");
    assert_eq!(ran.forge.posted.len(), 1);
}

#[test]
fn a_claim_that_never_shows_up_leaves_ownership_indeterminate() {
    let without_mine = Some(vec![lease(400, "peer-host", "sweep-stale", 5000)]);
    let ran = strict(vec![
        empty(),
        without_mine.clone(),
        without_mine.clone(),
        without_mine,
    ]);
    assert_eq!(
        stop(&ran),
        Stop::Failed(Failure::Unconfirmed(
            "no lease carried comment 9001 with host=host-abc12345 sweep=sweep-run-A".to_string()
        ))
    );
    assert_eq!(ran.run.code(), 2);
    assert_eq!(ran.forge.reads, 4, "the prestate and the three bounded re-reads");
    assert_eq!(ran.pauses, 2);
    assert!(ran.notes().contains("within 3 read(s)"), "{}", ran.notes());
}

#[test]
fn a_confirmation_read_that_stays_unreadable_is_indeterminate() {
    let ran = strict(vec![empty(), None, None, None]);
    assert_eq!(
        stop(&ran),
        Stop::Failed(Failure::Unconfirmed("the trusted listing was unreadable".to_string()))
    );
    assert_eq!(ran.run.code(), 2);
}

#[test]
fn another_identity_under_the_returned_id_is_a_contradiction_not_a_lag() {
    let other = Some(vec![lease(9001, "peer-host", "sweep-peer", 0)]);
    let ran = strict(vec![empty(), other.clone(), other]);
    assert_eq!(
        stop(&ran),
        Stop::Failed(Failure::Unconfirmed(
            "comment 9001 carries another identity (host=peer-host sweep=sweep-peer), not the \
             lease this sweep published (host=host-abc12345 sweep=sweep-run-A)"
                .to_string()
        ))
    );
    assert_eq!(ran.run.code(), 2);
    assert_eq!(ran.forge.reads, 2, "it is not waited out");
    assert!(
        ran.forge.removed.is_empty(),
        "a comment under another identity is not ours to remove"
    );
}

#[test]
fn an_earlier_live_peer_wins_and_the_loser_removes_only_its_own_comment() {
    let both = Some(vec![
        lease(8000, "peer-host", "sweep-peer", 300),
        lease(9001, HOST, SWEEP, 0),
    ]);
    let ran = strict(vec![empty(), both]);
    assert_eq!(
        stop(&ran),
        Stop::LostToEarlier {
            host: "peer-host".to_string(),
            sweep_id: "sweep-peer".to_string(),
        }
    );
    assert_eq!(ran.run.code(), 4);
    assert_eq!(ran.forge.removed, [9001], "exactly the comment this call posted");
    assert!(ran.notes().contains(
        "lost the claim order to an earlier live lease (host=peer-host sweep=sweep-peer)"
    ));
}

#[test]
fn a_later_stale_or_yielded_earlier_peer_does_not_take_the_claim() {
    // Posted after ours: that peer is the one that must yield.
    strict(vec![
        empty(),
        Some(vec![
            lease(9500, "peer-host", "sweep-peer", 10),
            lease(9001, HOST, SWEEP, 0),
        ]),
    ])
    .run
    .result
    .unwrap();
    // Earlier, but stale.
    strict(vec![
        empty(),
        Some(vec![
            lease(8000, "peer-host", "sweep-peer", 4000),
            lease(9001, HOST, SWEEP, 0),
        ]),
    ])
    .run
    .result
    .unwrap();
    // Earlier and fresh, but already yielded.
    let ran = strict(vec![
        empty(),
        Some(vec![
            lease(8000, "peer-host", "sweep-peer", 300),
            stand_down(9100, "peer-host", "sweep-peer", 200),
            lease(9001, HOST, SWEEP, 0),
        ]),
    ]);
    ran.run.result.unwrap();
    assert!(ran.forge.removed.is_empty());
    // Earlier, fresh, and ours: not a peer at all.
    strict(vec![
        empty(),
        Some(vec![lease(8000, HOST, SWEEP, 300), lease(9001, HOST, SWEEP, 0)]),
    ])
    .run
    .result
    .unwrap();
}

#[test]
fn a_listing_lacking_our_row_proves_nothing_about_the_order() {
    // The peer is only visible once our own row is: the first re-read (which
    // lacks both) is never the listing the order is decided on.
    let blind = Some(vec![lease(400, "peer-host", "sweep-gone", 5000)]);
    let both = Some(vec![
        lease(8000, "peer-host", "sweep-peer", 300),
        lease(9001, HOST, SWEEP, 0),
    ]);
    let ran = strict(vec![empty(), blind, both]);
    assert_eq!(ran.run.code(), 4);
    assert_eq!(ran.forge.removed, [9001]);
}

#[test]
fn an_ordinary_publish_never_re_reads_or_removes() {
    let ran = ok(vec![
        empty(),
        Some(vec![lease(8000, "peer-host", "sweep-peer", 300)]),
    ]);
    assert_eq!(
        ran.run.result,
        Ok(Held::Posted {
            comment_id: Some(9001)
        })
    );
    assert_eq!(ran.forge.reads, 1);
    assert!(ran.forge.removed.is_empty());
}

// ---- the attempt: exit status and stdout ----------------------------------

#[test]
fn an_attempt_reports_the_contract_status_and_one_identity_line() {
    // The decision's clock is pinned to the fixtures' instant.
    let now_env = env_of(&[("LOOM_LEASE_PUBLISH_NOW", &now().timestamp().to_string())]);
    let mut forge = FakeForge::new(vec![empty()]);
    let posted = attempt(&request(&["7", "--host", "h", "--sweep-id", "s"]), &now_env, &mut forge);
    assert_eq!(posted.code(), 0);
    assert_eq!(posted.stdout().as_deref(), Some("h s"));

    let mut forge = FakeForge::new(vec![Some(vec![lease(1, "peer", "p", 5)])]);
    let refused = attempt(&request(&["7", "--host", "h", "--sweep-id", "s"]), &now_env, &mut forge);
    assert_eq!(refused.code(), 4);
    assert_eq!(refused.stdout(), None, "no identity is printed on a refusal");

    // Without --host the identity is this host's published id.
    let mut forge = FakeForge::new(vec![empty()]);
    let pinned = attempt(&request(&["7", "--sweep-id", "s"]), &now_env, &mut forge);
    assert_eq!(pinned.code(), 0);
    assert_eq!(
        pinned.resolved.as_ref().map(|r| r.host.clone()),
        Some(crate::cli::pr_lease::published_host())
    );
    assert!(pinned
        .stdout()
        .as_deref()
        .is_some_and(|line| line.ends_with(" s")));

    let usage = attempt(
        &request(&["7", "--ttl-minutes", "x"]),
        &now_env,
        &mut FakeForge::new(vec![empty()]),
    );
    assert_eq!(usage.code(), 1);
    assert!(matches!(usage.run.result, Err(Stop::Usage(_))));
    assert_eq!(usage.resolved, None);
    assert!(usage.run.notes.is_empty(), "a usage error prints only its message");
}

// ---- the real forges' reads ----------------------------------------------

fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::create_dir_all(dir.path().join(".loom")).unwrap();
    fs::create_dir_all(dir.path().join("pages")).unwrap();
    dir
}

/// A fake `gh` serving the comment listing page by page from `pages/<n>.json`.
fn paged_gh(dir: &Path) -> PathBuf {
    let path = dir.join("gh");
    fs::write(
        &path,
        r#"#!/usr/bin/env bash
for a in "$@"; do case "$a" in *'comments?per_page='*) page="${a##*page=}" ;; esac; done
printf '%s\n' "$page" >> pages-read
if [ -f "pages/$page.json" ]; then cat "pages/$page.json"; else echo '[]'; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn comment(id: u64, body: &str, who: &str, seconds_ago: i64) -> Value {
    let (login, kind, association) = match who {
        "owner" => ("rjwalters", "User", "OWNER"),
        _ => ("mallory", "User", "NONE"),
    };
    serde_json::json!({
        "id": id,
        "updated_at": (now() - chrono::Duration::seconds(seconds_ago)).to_rfc3339(),
        "body": body,
        "user": {"login": login, "type": kind},
        "author_association": association
    })
}

#[test]
fn the_github_read_keeps_comment_ids_and_drops_untrusted_or_malformed_rows() {
    let dir = checkout();
    fs::write(
        dir.path().join("pages/1.json"),
        serde_json::to_string(&vec![
            comment(11, "<!-- loom:lease host=peer-host sweep=sweep-live -->", "owner", 60),
            comment(12, "<!-- loom:lease host=host-evil sweep=sweep-fake -->", "outsider", 1),
            comment(13, "<!-- loom:lease host=peer-host -->", "owner", 1),
            comment(14, "an ordinary reply", "owner", 1),
            comment(15, "<!-- loom:lease-yield host=peer-host sweep=sweep-live earliest_host=h earliest_sweep=s -->", "owner", 30),
        ])
        .unwrap(),
    )
    .unwrap();
    let gh = paged_gh(dir.path());
    let mut forge = CheckoutForge::new(dir.path(), ISSUE, false, &|key| {
        (key == "LOOM_GH_BIN").then(|| gh.to_string_lossy().into_owned())
    });
    let records = forge.read().expect("the listing is readable");
    // 11 (a peer), 13 (a malformed marker: a record no decision can read)
    // and 15 (a yield); 12 is the outsider's and 14 is prose.
    assert_eq!(records.iter().map(|r| r.id).collect::<Vec<_>>(), [Some(11), Some(13), Some(15)]);
    assert_eq!(
        live_peer(&records, &resolved(false), now(), |_| true).map(|(h, s, _)| (h, s)),
        None,
        "the outsider's fresh 'peer' never refuses anyone"
    );

    // The same thread with the yield removed: the peer counts.
    fs::write(
        dir.path().join("pages/1.json"),
        serde_json::to_string(&vec![
            comment(11, "<!-- loom:lease host=peer-host sweep=sweep-live -->", "owner", 60),
            comment(15, "<!-- loom:lease host=host-evil sweep=sweep-fake -->", "outsider", 1),
        ])
        .unwrap(),
    )
    .unwrap();
    let records = forge.read().unwrap();
    assert_eq!(
        live_peer(&records, &resolved(false), now(), |_| true).map(|(h, s, _)| (h, s)),
        Some(("peer-host".to_string(), "sweep-live".to_string()))
    );
}

#[test]
fn a_failed_github_read_is_unreadable_not_empty() {
    let dir = checkout();
    let gh = dir.path().join("no-such-gh");
    let mut forge = CheckoutForge::new(dir.path(), ISSUE, false, &|key| {
        (key == "LOOM_GH_BIN").then(|| gh.to_string_lossy().into_owned())
    });
    assert!(forge.read().is_none());
}

fn gitea_row(id: u64, login: &str, body: &str, updated_at: &str) -> Value {
    serde_json::json!({
        "id": id,
        "body": body,
        "updated_at": updated_at,
        "user": {"login": login},
        "original_author": ""
    })
}

fn policy_with_self(login: Option<&str>) -> TrustPolicy {
    TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new())
        .with_self_login(login.map(str::to_string))
}

#[test]
fn a_gitea_listing_believes_the_authenticated_self_login_and_nobody_else() {
    let rows = vec![
        gitea_row(
            21,
            "loomtest",
            "<!-- loom:lease host=peer-host sweep=sweep-live -->",
            &at(60).to_rfc3339(),
        ),
        gitea_row(
            22,
            "mallory",
            "<!-- loom:lease host=host-evil sweep=sweep-fake -->",
            &at(1).to_rfc3339(),
        ),
        gitea_row(23, "loomtest", "<!-- loom:lease host=peer-host -->", &at(1).to_rfc3339()),
        gitea_row(24, "loomtest", "an ordinary reply", &at(1).to_rfc3339()),
        gitea_row(25, "loomtest", "<!-- loom:lease host=moved-host sweep=s -->", "not a date"),
    ];
    let mut migrated = gitea_row(
        26,
        "loomtest",
        "<!-- loom:lease host=peer-host sweep=sweep-moved -->",
        &at(1).to_rfc3339(),
    );
    migrated["original_author"] = Value::String("old-owner".into());
    let mut rows = rows;
    rows.push(migrated);

    let records = gitea_records(&rows, &policy_with_self(Some("loomtest")));
    // 21 is the peer's lease and 23 a malformed marker (kept as a record, read
    // by no decision); the outsider's, the prose, the undated and the
    // migrated rows are dropped.
    assert_eq!(records.iter().map(|r| r.id).collect::<Vec<_>>(), [Some(21), Some(23)]);
    assert_eq!(
        live_peer(&records, &resolved(false), now(), |_| true).map(|(h, s, _)| (h, s)),
        Some(("peer-host".to_string(), "sweep-live".to_string()))
    );
    // Without the login nothing on Gitea is attributable: an ordinary
    // publish proceeds on an empty view, which is what the records say.
    assert!(gitea_records(&rows, &policy_with_self(None)).is_empty());
}

#[test]
fn the_comment_id_is_read_from_the_post_answer_only_when_it_carries_one() {
    assert_eq!(comment_id_of(r#"{"id": 5, "body": "x"}"#), Some(5));
    assert_eq!(
        comment_id_of(r#"{"html_url": "https://g/x#issuecomment-9", "node_id": "n"}"#),
        None
    );
    assert_eq!(comment_id_of("not json"), None);
    assert_eq!(comment_id_of(r#"{"id": "5"}"#), None);
}
