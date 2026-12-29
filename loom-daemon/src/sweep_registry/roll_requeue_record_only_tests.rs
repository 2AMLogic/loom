//! #18065: the roll release of a Curator or promotion step beside a
//! record-only claim.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{json, Value};
use serial_test::serial;
use tempfile::tempdir;

use super::*;
use crate::fleet_dispatch::test_server::TestServer;
use crate::fleet_dispatch::worker::reset_for_test;

const ITEM: u32 = 42;
const SWEEP: &str = "step-curator-42-1";

/// A registry whose stub `gh` serves `rows` for the comments read.
fn registry(dir: &std::path::Path, url: &str, rows: &str) -> SweepRegistry {
    crate::sweep_registry::test_support::write_config(
        dir,
        &json!({"fleetDispatch": {"enabled": true, "url": url}}).to_string(),
    );
    crate::sweep_registry::test_support::fixture_registry_with_lease_gh(dir, rows, 0)
}

fn lease_of(sweep: &str) -> String {
    let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    format!(
        r#"{{"id":5,"updated_at":"{at}","body":"<!-- loom:pr-lease role=curator host=other sweep={sweep} -->"}}"#
    )
}

/// The lease verdict for a Curator step under `url`'s answers.
fn verdict(url: &str, record_only: bool, rows: &str) -> std::result::Result<StepLease, String> {
    reset_for_test();
    let dir = tempdir().unwrap();
    let reg = registry(dir.path(), url, rows);
    if record_only {
        crate::pr_lease_reap::mark_record_only(dir.path(), SWEEP, u64::from(ITEM), "curator")
            .unwrap();
    }
    reg.roll_step_lease(ITEM, StepRole::Curator, "h", SWEEP)
}

fn answering(answer: Value) -> TestServer {
    TestServer::start(move |_, _| (200, answer.clone()))
}

#[test]
#[serial]
fn a_roll_release_leaves_a_captain_held_item_to_its_holder() {
    let other = answering(json!({"server_epoch":"e1","held":true,"host":"other-host",
        "step":"curator","assignment_id":"a-1","state":"live","grace":false,"record_only":true}));
    for record_only in [true, false] {
        assert!(matches!(verdict(&other.url(), record_only, ""), Ok(StepLease::Peer)));
    }
}

/// A record-only step owns its claim with no lease comment to prove it,
/// unless a by-hand claim's comment stands.
#[test]
#[serial]
fn a_record_only_step_releases_its_claim_without_a_lease_comment() {
    let free = answering(json!({"server_epoch":"e1","held":false,"grace":false}));
    for url in [free.url(), TestServer::dead_url()] {
        assert!(matches!(verdict(&url, true, ""), Ok(StepLease::Own { role_row: None })));
        assert!(matches!(verdict(&url, true, &lease_of("attended")), Ok(StepLease::Peer)));
    }
    // A step that wrote a comment is still judged by the thread alone.
    assert!(matches!(verdict(&free.url(), false, ""), Ok(StepLease::Gone)));
}
