//! #18065: the step's release beside a record-only claim. The stub forge
//! holds no lease comment; the loopback captain says who holds the item.

use serde_json::{json, Value};
use serial_test::serial;

use super::*;
use crate::fleet_dispatch::test_server::TestServer;
use crate::fleet_dispatch::worker;

const ITEM: u32 = 42;

fn fleet_mode(dir: &std::path::Path, url: &str) {
    crate::sweep_registry::test_support::write_config(
        dir,
        &json!({"fleetDispatch": {"enabled": true, "url": url, "recordOnlyClaims": true}})
            .to_string(),
    );
}

fn answering(answer: Value) -> TestServer {
    TestServer::start(move |_, _| (200, answer.clone()))
}

fn row(host: &str, step: &str) -> Value {
    json!({"server_epoch":"e1","held":true,"host":host,"step":step,"assignment_id":"a-1",
           "state":"live","grace":false,"record_only":true})
}

fn ended(secs: u64) -> Value {
    json!({"server_epoch":"e1","held":false,"grace":false,"record_only_ended_s":secs})
}

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

/// Whether the step's claim is someone else's, by the captain's `answer`, for
/// a step started `age` ago whose claim label was applied `label` after that;
/// `record_only` is how the step claimed.
fn elsewhere(url: &str, role: StepRole, record_only: bool, age: i64, label: i64) -> bool {
    worker::reset_for_test();
    let dir = tempdir().unwrap();
    let start = Utc::now() - minutes(age);
    let (reg, log) = registry_with_label_time(dir.path(), "", start + minutes(label));
    fleet_mode(dir.path(), url);
    let sweep = format!("step-{role}-{ITEM}-1");
    if record_only {
        crate::pr_lease_reap::mark_record_only(
            dir.path(),
            &sweep,
            u64::from(ITEM),
            role.role_name(),
        )
        .unwrap();
    }
    let held = reg.step_claim_held_elsewhere(ITEM, role, &sweep, start);
    assert!(
        std::fs::read_to_string(&log).unwrap_or_default().is_empty(),
        "a read writes nothing"
    );
    held
}

/// A row for another host, or another step, leaves the claim alone, with no
/// lease comment to say so, however the ending step itself claimed.
#[test]
#[serial]
fn a_captain_held_item_is_never_stripped() {
    let me = crate::host_identity::host_identity();
    for role in [StepRole::Curator, StepRole::ChampionPromote] {
        for answer in [row("other-host", role.as_str()), row(&me, "judge")] {
            let server = answering(answer);
            for record_only in [true, false] {
                assert!(elsewhere(&server.url(), role, record_only, 2, 0), "{role}");
            }
        }
    }
}

/// A record-only step's own claim label, applied while the record covered it,
/// is restored; one applied after the record ended is another claimant's.
#[test]
#[serial]
fn a_record_only_steps_own_label_is_judged_by_when_the_record_ended() {
    let me = crate::host_identity::host_identity();
    let own = answering(row(&me, "curator"));
    assert!(!elsewhere(&own.url(), StepRole::Curator, true, 40, 5));
    let just_ended = answering(ended(30));
    assert!(!elsewhere(&just_ended.url(), StepRole::Curator, true, 40, 5));
    let long_ended = answering(ended(20 * 60));
    assert!(elsewhere(&long_ended.url(), StepRole::Curator, true, 40, 30));
}

/// An unanswered captain: a step younger than a lease's life still owns its
/// claim; an older one leaves it.
#[test]
#[serial]
fn an_unanswered_captain_bounds_a_record_only_claim_by_the_lease_life() {
    let dead = TestServer::dead_url();
    assert!(!elsewhere(&dead, StepRole::Curator, true, 3, 2));
    assert!(elsewhere(&dead, StepRole::Curator, true, 40, 2));
}
