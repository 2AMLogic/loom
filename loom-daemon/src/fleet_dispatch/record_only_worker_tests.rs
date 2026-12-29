//! #18065: the worker's side of a claim on the captain's record alone.

use super::*;

fn switch(root: &Path, url: &str, on: bool) {
    crate::sweep_registry::test_support::write_config(
        root,
        &json!({"fleetDispatch": {"enabled": true, "url": url, "recordOnlyClaims": on}})
            .to_string(),
    );
}

/// A captain that grants, echoing `record_only` as asked.
fn echoing() -> TestServer {
    TestServer::start(|_, body| {
        (
            200,
            json!({"server_epoch":"e1","granted":true,"assignment_id":"a-1","ttl_s":1200,
                   "record_only": body["record_only"] == json!(true)}),
        )
    })
}

fn record_only_grant(ask: Ask) -> bool {
    match ask {
        Ask::Granted(grant) => grant.record_only(),
        other => panic!("expected a grant, got {other:?}"),
    }
}

/// Off by default; a flip applies to the next claim, with no restart; only
/// the two roles ever ask.
#[test]
#[serial]
fn the_switch_is_read_on_every_claim_and_covers_two_roles() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = echoing();
    enable(dir.path(), &server.url(), true);
    assert!(!record_only_enabled(dir.path()), "off by default");
    for (item, role) in [(1, StepRole::Curator), (2, StepRole::ChampionPromote)] {
        assert!(!record_only_grant(claim(dir.path(), item, role, None, false)));
    }
    switch(dir.path(), &server.url(), true);
    for (item, role) in [(3, StepRole::Curator), (4, StepRole::ChampionPromote)] {
        assert!(record_only_grant(claim(dir.path(), item, role, None, false)));
    }
    for (item, role) in [
        (5, StepRole::Judge),
        (6, StepRole::Doctor),
        (7, StepRole::Builder),
        (8, StepRole::ChampionMerge),
    ] {
        assert!(!record_only_grant(claim(dir.path(), item, role, None, false)));
    }
    let asked: Vec<bool> = server
        .requests_to(proto::CLAIM_PATH)
        .iter()
        .map(|b| b.get("record_only").is_some())
        .collect();
    assert_eq!(asked, [false, false, true, true, false, false, false, false]);
}

/// A captain from before the switch grants without saying `record_only`: the
/// worker takes the comment path.
#[test]
#[serial]
fn an_older_captains_grant_takes_the_comment_path() {
    reset_for_test();
    let dir = tempdir().unwrap();
    let server = granting();
    switch(dir.path(), &server.url(), true);
    assert!(!record_only_grant(claim(dir.path(), 1, StepRole::Curator, None, false)));
}

/// Unreachable or in `grace`, a record-only step waits where every other
/// claim takes the local path, in fallback too.
#[test]
#[serial]
fn an_unanswered_or_rebuilding_captain_makes_a_record_only_claim_wait() {
    let (curator, judge) = (StepRole::Curator, StepRole::Judge);
    let grace = refusing("grace");
    reset_for_test();
    let dir = tempdir().unwrap();
    switch(dir.path(), &grace.url(), true);
    assert_eq!(claim(dir.path(), 1, curator, None, false), Ask::Wait(WAIT_GRACE));
    assert_eq!(claim(dir.path(), 2, judge, None, false), Ask::FailOpen);

    reset_for_test();
    let dead = TestServer::dead_url();
    switch(dir.path(), &dead, true);
    for role in [curator, StepRole::ChampionPromote, curator] {
        assert_eq!(claim(dir.path(), 3, role, None, false), Ask::Wait(WAIT_UNANSWERED));
    }
    assert_eq!(mode(), Mode::Fallback);
    assert_eq!(claim(dir.path(), 4, curator, None, false), Ask::Wait(WAIT_UNANSWERED));
    assert_eq!(claim(dir.path(), 5, judge, None, false), Ask::FailOpen);

    // Switched off, the same claim is today's.
    switch(dir.path(), &dead, false);
    assert_eq!(claim(dir.path(), 4, curator, None, false), Ask::FailOpen);
    reset_for_test();
}
