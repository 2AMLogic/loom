//! #18047: an ordinary Judge pass that ended without a verdict is counted by
//! the per-head bound from the captain's ledger, independently of its
//! released lease comment. Driven through the real captain
//! ([`crate::fleet_dispatch::server::Server`]) over HTTP.

use super::no_change_hold::hold_comments;
use super::*;
use crate::fleet_dispatch::identity::StaticIdentity;
use crate::fleet_dispatch::no_verdict::Ledger;
use crate::fleet_dispatch::no_verdict_client::{read, set_test_captain};
use crate::fleet_dispatch::proto::NO_VERDICT_PATH;
use crate::fleet_dispatch::server::{Server, SystemClock};
use crate::fleet_dispatch::table::Policy;
use crate::fleet_dispatch::test_server::TestServer;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const OTHER: &str = "2222222222222222222222222222222222222222";
const REPO: &str = "acme/widgets";

/// A captain process over the ledger at `file`: a fresh epoch and an empty
/// assignment table every time.
fn captain(file: &Path) -> TestServer {
    let server = Server::new(
        StaticIdentity(HashMap::new()),
        Arc::new(SystemClock::start()),
        crate::fleet_dispatch::roster::Roster::new(BTreeMap::new()),
        Policy::default(),
        crate::fleet_dispatch::new_epoch(),
    )
    .with_no_verdicts(Ledger::open(file).unwrap());
    TestServer::start(move |path, body| {
        let host = body["host_id"].as_str().unwrap_or_default();
        let (reply, _) = server.handle(host, path, body.to_string().as_bytes());
        (reply.status, serde_json::from_str(&reply.body).unwrap())
    })
}

/// This thread's worker, calling `url` until dropped.
struct Worker;

impl Worker {
    fn of(url: &str) -> Self {
        set_test_captain(Some((url.to_string(), "worker-a".to_string())));
        Self
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        set_test_captain(None);
    }
}

/// A PR thread of its own: a fake forge whose PR waits for review at `head`.
fn forge(head: &str, labels: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    fs::write(
        dir.path().join("pull"),
        format!(r#"{{"state":"open","head":"{head}","labels":[{labels}]}}"#),
    )
    .unwrap();
    dir
}

const WAITING: &str = r#""loom:review-requested","loom:reviewing""#;

fn judge(n: u64) -> Identity {
    on(&format!("host-{n}"), &format!("step-judge-77-{n}"))
}

/// The sweeps the captain has at `head`.
fn kept(head: &str) -> Vec<String> {
    read(Path::new("/"), REPO, 77, head)
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|p| p.sweep)
        .collect()
}

fn operator_labelled(dir: &Path) -> bool {
    fs::read_to_string(dir.join("labels"))
        .unwrap_or_default()
        .contains("labels[]=loom:operator")
}

/// Release judge `n`'s pass on a forge that shows no other lease row.
fn release_alone(n: u64, head: &str) -> TempDir {
    let dir = forge(head, WAITING);
    fs::write(dir.path().join("rows"), live_row(300 + n, &judge(n))).unwrap();
    assert_eq!(ctx(dir.path(), judge(n)).release(None, None, None), EXIT_HELD);
    dir
}

/// The acceptance path: two passes, a captain restart, and a third worker
/// whose comment read shows neither earlier pass.
#[test]
fn the_third_pass_holds_the_pr_after_a_restart_with_the_first_two_comments_hidden() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("passes.jsonl");
    let first = captain(&file);
    let _worker = Worker::of(&first.url());

    // Two passes on one thread: the second release reads the first both as
    // a comment and from the captain. Counted twice, it would trip here.
    let dir = forge(HEAD, WAITING);
    let d = dir.path();
    fs::write(d.join("rows"), live_row(301, &judge(1))).unwrap();
    assert_eq!(ctx(d, judge(1)).release(None, None, None), EXIT_HELD);
    let mut rows = fs::read_to_string(d.join("rows")).unwrap();
    assert!(rows.contains("verdict=none"), "the comment is still released as before");
    rows.push_str(&live_row(302, &judge(2)));
    fs::write(d.join("rows"), rows).unwrap();
    assert_eq!(ctx(d, judge(2)).release(None, None, None), EXIT_HELD);
    assert_eq!(kept(HEAD), ["step-judge-77-1", "step-judge-77-2"]);
    assert!(hold_comments(d).is_empty() && !operator_labelled(d), "two passes, not three");
    assert!(posted(d).is_empty(), "a pass posts no comment");

    let second = captain(&file);
    set_test_captain(Some((second.url(), "worker-b".to_string())));
    let dir = release_alone(3, HEAD);
    let holds = hold_comments(dir.path());
    assert_eq!(holds.len(), 1);
    assert!(holds[0].contains("count=3 role=judge"), "{}", holds[0]);
    for n in 1..=3 {
        assert!(holds[0].contains(&format!("| {n} | judge | no verdict | ")), "{}", holds[0]);
    }
    assert!(operator_labelled(dir.path()));
    assert_eq!(posted(dir.path()).len(), 1, "the hold alone");
}

#[test]
fn a_retry_counts_once_and_another_head_starts_its_own_count() {
    let home = TempDir::new().unwrap();
    let server = captain(&home.path().join("p"));
    let _worker = Worker::of(&server.url());
    let dir = release_alone(1, HEAD);
    assert_eq!(ctx(dir.path(), judge(1)).release(None, None, None), EXIT_HELD);
    assert_eq!(server.requests_to(NO_VERDICT_PATH).len(), 2, "the retry sends it again");
    assert_eq!(kept(HEAD), ["step-judge-77-1"]);

    release_alone(2, OTHER);
    let dir = release_alone(3, OTHER);
    assert_eq!(kept(OTHER).len(), 2);
    assert!(!operator_labelled(dir.path()), "two at this head, one at the other");
    let dir = release_alone(4, HEAD);
    assert!(!operator_labelled(dir.path()));
    let dir = release_alone(5, HEAD);
    assert!(operator_labelled(dir.path()));
}

/// The captain keeps exactly what the release grading calls an ordinary
/// no-verdict pass.
#[test]
fn only_an_ordinary_no_verdict_pass_is_kept() {
    let home = TempDir::new().unwrap();
    let server = captain(&home.path().join("p"));
    let _worker = Worker::of(&server.url());
    let young = format!(
        r#"{{"total_count":1,"check_runs":[{{"status":"in_progress","started_at":"{}"}}]}}"#,
        stamp(Utc::now() - chrono::Duration::minutes(5))
    );
    let me = judge(1);
    let pinned = |head: &str| row_at(301, Utc::now(), &me.lease_marker_at(Some(head)));
    let run = |labels: &str, row: String, checks: Option<&str>, skip: Option<&str>| {
        let dir = forge(HEAD, labels);
        fs::write(dir.path().join("rows"), row).unwrap();
        if let Some(checks) = checks {
            fs::write(dir.path().join("checks"), checks).unwrap();
        }
        assert_eq!(ctx(dir.path(), me.clone()).release(skip, None, None), EXIT_HELD);
    };
    run(r#""loom:pr""#, pinned(HEAD), None, None);
    run(WAITING, pinned(OTHER), None, None);
    run(WAITING, pinned(HEAD), Some(&young), None);
    run(WAITING, pinned(HEAD), None, Some("gate-refused:stale-read"));
    // A reap and a Doctor's pass are recorded on their comments alone.
    let dir = forge(HEAD, WAITING);
    fs::write(dir.path().join("rows"), pinned(HEAD)).unwrap();
    assert_eq!(ctx(dir.path(), me.clone()).reap("timeout", None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("reaped=timeout"));
    let doctor = who(Role::Doctor, "d");
    let dir = forge(HEAD, r#""loom:changes-requested""#);
    let row = row_at(301, Utc::now(), &doctor.lease_marker_at(Some(HEAD)));
    fs::write(dir.path().join("rows"), row).unwrap();
    assert_eq!(ctx(dir.path(), doctor).release(None, None, None), EXIT_HELD);
    assert!(patched(dir.path()).contains("verdict=none"));
    assert!(server.requests_to(NO_VERDICT_PATH).is_empty());

    run(WAITING, pinned(HEAD), None, None);
    assert_eq!(kept(HEAD), ["step-judge-77-1"]);
}

/// Comments written before the ledger count beside it, whoever's pass trips
/// the bound: a reaped Judge's and a Doctor's.
#[test]
fn older_comments_and_the_captains_passes_add_up() {
    let home = TempDir::new().unwrap();
    let server = captain(&home.path().join("p"));
    let _worker = Worker::of(&server.url());
    release_alone(1, HEAD);
    let reaped = row_at(
        250,
        Utc::now() - chrono::Duration::hours(40),
        &on("old", "step-judge-77-0").released_marker_with(&format!(
            " head={HEAD} verdict=none labels=review-requested reaped=timeout"
        )),
    );
    let dir = forge(HEAD, r#""loom:changes-requested""#);
    let doctor = who(Role::Doctor, "d");
    let live = row_at(302, Utc::now(), &doctor.lease_marker_at(Some(HEAD)));
    fs::write(dir.path().join("rows"), reaped + &live).unwrap();
    assert_eq!(ctx(dir.path(), doctor).release(None, None, None), EXIT_HELD);
    let holds = hold_comments(dir.path());
    assert_eq!(holds.len(), 1);
    assert!(
        holds[0].contains("| 1 | judge | no verdict (reaped=timeout) | "),
        "{}",
        holds[0]
    );
    assert!(holds[0].contains("| 2 | judge | no verdict | "), "{}", holds[0]);
    assert!(holds[0].contains("| 3 | doctor | no change | "), "{}", holds[0]);
}

fn clear(dir: &Path) -> i32 {
    let c = ctx(dir, on("host-op", "clear"));
    backstop::backstop_clear_on(&c.gh, &c.policy, backstop::ClearTarget::Pr(77), c.ttl)
}

#[test]
fn backstop_clear_clears_the_captains_passes_with_the_comments() {
    let home = TempDir::new().unwrap();
    let server = captain(&home.path().join("p"));
    let _worker = Worker::of(&server.url());
    release_alone(1, HEAD);
    let dir = release_alone(2, HEAD);
    release_alone(3, OTHER);
    assert_eq!(clear(dir.path()), EXIT_HELD);
    assert!(kept(HEAD).is_empty());
    assert_eq!(kept(OTHER).len(), 1, "another head's passes stand");
    assert!(!operator_labelled(release_alone(4, HEAD).path()));
}

/// A clear the captain never heard fails, and the cleared comments still
/// speak for the passes the captain has.
#[test]
fn a_clear_the_captain_missed_is_reported_and_the_cleared_comments_count() {
    let home = TempDir::new().unwrap();
    let server = captain(&home.path().join("p"));
    let _worker = Worker::of(&server.url());
    release_alone(1, HEAD);
    let dir = forge(HEAD, WAITING);
    let d = dir.path();
    let released = format!(" head={HEAD} verdict=none labels=review-requested");
    let first = row_at(301, Utc::now(), &judge(1).released_marker_with(&released));
    fs::write(d.join("rows"), first + &live_row(302, &judge(2))).unwrap();
    assert_eq!(ctx(d, judge(2)).release(None, None, None), EXIT_HELD);

    set_test_captain(Some((TestServer::dead_url(), "worker-a".to_string())));
    assert_eq!(clear(d), backstop::EXIT_CLEAR_FAILED);
    set_test_captain(Some((server.url(), "worker-a".to_string())));
    assert_eq!(kept(HEAD).len(), 2);
    let rows = fs::read_to_string(d.join("rows")).unwrap();
    assert_eq!(rows.matches("verdict=cleared").count(), 2, "{rows}");
    fs::write(d.join("rows"), rows + &live_row(303, &judge(3))).unwrap();
    assert_eq!(ctx(d, judge(3)).release(None, None, None), EXIT_HELD);
    assert!(!operator_labelled(d), "one pass since the clear");
}

/// Without a ledger to ask, the comments alone decide, as before.
#[test]
fn a_captain_that_cannot_answer_changes_neither_the_release_nor_the_bound() {
    let old = TestServer::start(|_, _| (404, serde_json::json!({})));
    for (url, clears) in [
        (old.url(), EXIT_HELD),
        (TestServer::dead_url(), backstop::EXIT_CLEAR_FAILED),
    ] {
        let _worker = Worker::of(&url);
        let dir = forge(HEAD, WAITING);
        let d = dir.path();
        let released = format!(" head={HEAD} verdict=none labels=review-requested");
        let mut rows = String::new();
        for n in 1..=2 {
            rows += &row_at(300 + n, Utc::now(), &judge(n).released_marker_with(&released));
        }
        fs::write(d.join("rows"), rows + &live_row(303, &judge(3))).unwrap();
        assert_eq!(ctx(d, judge(3)).release(None, None, None), EXIT_HELD);
        assert!(hold_comments(d)[0].contains("count=3 role=judge"));
        assert_eq!(clear(d), clears, "{url}");
    }
}
