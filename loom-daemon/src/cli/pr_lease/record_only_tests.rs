//! #18065: `lease pr` beside a record-only claim, against the stub forge and
//! a loopback captain. A comment creation is a line in the stub's `posted`.

use std::sync::atomic::{AtomicUsize, Ordering as Count};

use serde_json::{json, Value};
use serial_test::serial;

use super::*;
use crate::fleet_dispatch::proto;
use crate::fleet_dispatch::test_server::TestServer;
use crate::fleet_dispatch::worker;

/// The two roles that can be held on the record alone.
const RECORD_ROLES: [(Role, StepRole); 2] = [
    (Role::Curator, StepRole::Curator),
    (Role::Champion, StepRole::ChampionPromote),
];

fn switch(dir: &Path, url: &str, on: bool) {
    crate::sweep_registry::test_support::write_config(
        dir,
        &json!({"fleetDispatch": {"enabled": true, "url": url, "recordOnlyClaims": on}})
            .to_string(),
    );
}

fn free() -> Value {
    json!({"server_epoch":"e1","held":false,"grace":false})
}

fn row_for(step: StepRole) -> Value {
    json!({"server_epoch":"e1","held":true,"host":"other-host","step":step.as_str(),
           "assignment_id":"a-1","state":"live","grace":false,"record_only":true})
}

/// A captain answering `held` with `answer(n)` for the n-th read.
fn captain(answer: impl Fn(usize) -> Value + Send + Sync + 'static) -> TestServer {
    let reads = AtomicUsize::new(0);
    TestServer::start(move |_, _| (200, answer(reads.fetch_add(1, Count::SeqCst))))
}

fn step_sweep(step: StepRole) -> String {
    format!("step-{}-77-1", step.as_str())
}

fn step_identity(role: Role, step: StepRole) -> Identity {
    Identity::new(role, "host-a".into(), step_sweep(step), Some(step)).unwrap()
}

/// The daemon's pre-claim of a record-only step: it writes nothing.
fn pre_claim(dir: &Path, role: Role, step: StepRole) -> Ctx {
    let mut c = ctx(dir, step_identity(role, step));
    c.common.lease_deferred = true;
    c
}

/// The step's own session: no `--step`, the step's sweep id and lease file.
fn session(dir: &Path, role: Role, step: StepRole) -> Ctx {
    let me = Identity::new(role, "host-a".into(), step_sweep(step), None).unwrap();
    let mut c = ctx(dir, me);
    c.common.step = None;
    c.lease_file = Some(crate::pr_lease_reap::path_for(dir, &step_sweep(step)));
    c
}

/// A claim made with no `--step`: the identity takes the role's default step,
/// the arguments none, as from the command line.
fn by_hand(dir: &Path, role: Role) -> Ctx {
    let me = Identity::new(role, "host-b".into(), "attended".into(), None).unwrap();
    let mut c = ctx(dir, me);
    c.common.step = None;
    c
}

/// The whole record-only step creates no comment: not the daemon's pre-claim,
/// not the session's `claim`, `check` or `release`.
#[test]
#[serial]
fn a_record_only_step_creates_no_comment() {
    for (role, step) in RECORD_ROLES {
        worker::reset_for_test();
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let server = captain(move |_| row_for(step));
        switch(dir.path(), &server.url(), true);

        assert_eq!(pre_claim(dir.path(), role, step).claim(), EXIT_HELD);
        assert!(server.requests().is_empty(), "the pre-claim holds the grant already");
        crate::pr_lease_reap::mark_record_only(dir.path(), &step_sweep(step), 77, role.as_str())
            .unwrap();
        assert_eq!(session(dir.path(), role, step).claim(), EXIT_HELD);
        assert_eq!(session(dir.path(), role, step).claim(), EXIT_HELD);
        assert_eq!(session(dir.path(), role, step).check(), EXIT_HELD);
        assert_eq!(
            session(dir.path(), role, step).record_check(),
            Some((vec!["PR_LEASE_STATE=held-self".to_string()], EXIT_HELD))
        );
        session(dir.path(), role, step).release(None, None, None);
        assert!(posted(dir.path()).is_empty(), "{role:?}: {:?}", posted(dir.path()));
    }
}

/// A claim made by hand after the grant stands down without a comment, and
/// `check` names the holder. The row decides, whatever this host's switch.
#[test]
#[serial]
fn a_hand_claim_after_the_grant_stands_down_and_writes_nothing() {
    for (role, step) in RECORD_ROLES {
        for on in [true, false] {
            worker::reset_for_test();
            let dir = TempDir::new().unwrap();
            fake_gh(dir.path());
            let server = captain(move |_| row_for(step));
            switch(dir.path(), &server.url(), on);

            assert_eq!(by_hand(dir.path(), role).claim(), EXIT_PEER);
            assert!(posted(dir.path()).is_empty());
            assert_eq!(by_hand(dir.path(), role).check(), EXIT_PEER);
            assert_eq!(
                by_hand(dir.path(), role).record_check(),
                Some((
                    vec![
                        "PR_LEASE_STATE=held-peer".to_string(),
                        "PR_LEASE_HOLDER_HOST=other-host".to_string(),
                    ],
                    EXIT_PEER
                ))
            );
        }
    }
}

/// The reverse order: the hand claim's comment is there first, and the
/// daemon's pre-claim of the record-only step stands down to it.
#[test]
#[serial]
fn a_hand_claim_before_the_grant_is_honoured() {
    for (role, step) in RECORD_ROLES {
        worker::reset_for_test();
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        let server = captain(|_| free());
        switch(dir.path(), &server.url(), true);

        assert_eq!(by_hand(dir.path(), role).claim(), EXIT_HELD);
        assert_eq!(posted(dir.path()).len(), 1, "a hand claim still posts its lease");
        assert_eq!(pre_claim(dir.path(), role, step).claim(), EXIT_PEER);
        assert_eq!(posted(dir.path()).len(), 1);
    }
}

/// The race: the grant lands between the hand claim's two questions, so the
/// pre-claim may have read the thread before the post. The second question
/// sees the grant and the hand claim withdraws.
#[test]
#[serial]
fn a_grant_made_during_a_hand_claim_withdraws_it() {
    worker::reset_for_test();
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let server = captain(|n| {
        if n == 0 {
            free()
        } else {
            row_for(StepRole::Curator)
        }
    });
    switch(dir.path(), &server.url(), true);

    assert_eq!(by_hand(dir.path(), Role::Curator).claim(), EXIT_PEER);
    assert_eq!(posted(dir.path()).len(), 1);
    assert!(
        patched(dir.path()).contains("loom:pr-lease-released role=curator"),
        "{}",
        patched(dir.path())
    );
}

/// With the switch on, a captain that is unreachable or rebuilding leaves a
/// hand claim waiting; with it off the forge decides, as before.
#[test]
#[serial]
fn an_unanswered_captain_makes_a_hand_claim_wait_only_with_the_switch_on() {
    let rebuilding = captain(|_| json!({"server_epoch":"e2","held":false,"grace":true}));
    for url in [TestServer::dead_url(), rebuilding.url()] {
        worker::reset_for_test();
        let dir = TempDir::new().unwrap();
        fake_gh(dir.path());
        switch(dir.path(), &url, true);
        assert_eq!(by_hand(dir.path(), Role::Curator).claim(), EXIT_UNVERIFIED);
        assert_eq!(by_hand(dir.path(), Role::Curator).check(), EXIT_UNVERIFIED);
        assert!(posted(dir.path()).is_empty());

        switch(dir.path(), &url, false);
        assert_eq!(by_hand(dir.path(), Role::Curator).claim(), EXIT_HELD);
        assert_eq!(posted(dir.path()).len(), 1);
    }
}

/// Roles never held on the record alone ask the captain nothing.
#[test]
#[serial]
fn a_judge_claim_asks_the_captain_nothing() {
    worker::reset_for_test();
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let server = captain(|_| row_for(StepRole::Judge));
    switch(dir.path(), &server.url(), true);
    assert_eq!(by_hand(dir.path(), Role::Judge).claim(), EXIT_HELD);
    assert!(server.requests_to(proto::HELD_PATH).is_empty());
}
