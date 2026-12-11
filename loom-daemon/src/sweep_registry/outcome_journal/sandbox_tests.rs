//! The Landlock launcher's verdict in `sweep.outcome` telemetry (#17187).
//!
//! A sibling module, like `credential_tests`, so `tests` does not grow.

use super::*;
use crate::sweep_registry::test_support::*;
use tempfile::tempdir;

/// Reap one dead sweep whose log is `body` after its dispatch header and
/// return its telemetry `config` map.
fn reaped_config(issue: u32, body: &str) -> std::collections::BTreeMap<String, String> {
    let dir = tempdir().unwrap();
    let (mut registry, _rec) = fixture_registry(dir.path());
    let sweep_id = format!("sweep-issue-{issue}-0");
    insert_dead_running_with_log(
        &mut registry,
        issue,
        0,
        "unknown",
        &format!("==== loom-daemon dispatch: sweep_id={sweep_id} issue={issue} ====\n{body}"),
    );
    registry.reap_once();
    let path = registry.config().resolve_outcome_telemetry_path();
    sweep_outcomes::read_all_sweep_outcomes(&path)
        .into_iter()
        .find(|r| r.issue == issue)
        .expect("terminal outcome must be journaled")
        .config
}

#[test]
fn an_enforced_launch_records_status_ruleset_and_denied_writes() {
    let config = reaped_config(
        17187,
        "# LOOM_SANDBOX status=enforced abi=3 ruleset=d1g3st\n\
         touch: cannot touch '/etc/x': Permission denied\n",
    );
    assert_eq!(config.get("sandbox").map(String::as_str), Some("enforced"));
    assert_eq!(config.get("sandbox_ruleset").map(String::as_str), Some("d1g3st"));
    assert_eq!(config.get("sandbox_denied_writes").map(String::as_str), Some("1"));
}

#[test]
fn an_unsupported_kernel_records_the_status_and_no_denial_count() {
    let config = reaped_config(17188, "# LOOM_SANDBOX status=unsupported abi=none ruleset=r\n");
    assert_eq!(config.get("sandbox").map(String::as_str), Some("unsupported"));
    assert!(!config.contains_key("sandbox_denied_writes"));
}

#[test]
fn a_launch_without_the_flag_adds_no_sandbox_keys() {
    let config = reaped_config(17189, "no marker here\n");
    assert!(config.keys().all(|k| !k.starts_with("sandbox")), "{config:?}");
}
