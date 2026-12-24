//! `autonomous.roleRunner.championMode` (#11859), retired with no modes left
//! (#11911): the key is parsed only to warn, Champion's prompt is always
//! non-item, and that prompt reaches a real interval admission.

use super::*;
use crate::role_runner::champion_mode::{prompt_arg, retired_champion_mode, NON_ITEM_ARG};

fn champion_spec() -> RoleSpec {
    *DEFAULT_ROLES
        .iter()
        .find(|s| s.name == "champion")
        .expect("champion is shipped")
}

#[test]
fn champion_mode_non_item_and_absent_are_not_retired_values() {
    let block = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
    assert_eq!(retired_champion_mode(&block(r"{}")), None, "absent");
    for ok in [
        r#"{"championMode":"non-item"}"#,
        r#"{"championMode":"  Non-Item "}"#,
    ] {
        assert_eq!(retired_champion_mode(&block(ok)), None, "{ok}");
    }
}

/// Every other value is reported (so it is warned about) and never rejected:
/// the config still loads and Champion still runs non-item.
#[test]
fn champion_mode_any_other_value_is_reported_as_retired() {
    let block = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
    for (cfg, want) in [
        (r#"{"championMode":"all"}"#, r#""all""#),
        (r#"{"championMode":"nonitem"}"#, r#""nonitem""#),
        (r#"{"championMode":""}"#, r#""""#),
        (r#"{"championMode":true}"#, "true"),
        (r#"{"championMode":null}"#, "null"),
    ] {
        assert_eq!(retired_champion_mode(&block(cfg)).as_deref(), Some(want), "{cfg}");
    }
}

#[test]
fn champion_always_runs_non_item_and_no_other_role_gets_the_argument() {
    assert_eq!(prompt_arg("champion"), Some(NON_ITEM_ARG));
    for spec in DEFAULT_ROLES.iter().filter(|s| s.name != "champion") {
        assert_eq!(prompt_arg(spec.name), None, "{}", spec.name);
    }
}

#[test]
#[serial]
fn champion_resolves_to_its_non_item_prompt() {
    std::env::remove_var(ARCHITECT_MAX_PROPOSALS_ENV);
    // There is no configuration that resolves Champion to anything else.
    assert_eq!(
        resolve_role_prompt(&champion_spec(), &RoleRunnerConfig::default()),
        "/loom:champion --non-item"
    );
}

/// The item roles never fire on the idle edge (#11909); their interval loops
/// are never spawned (`daemon_service`).
#[test]
fn item_roles_never_resolve_for_the_idle_edge() {
    for role in crate::role_runner::champion_mode::STEP_ROLES {
        assert!(crate::role_runner::champion_mode::is_step_role(role));
        let cfg = RoleRunnerConfig {
            on_idle: Some(vec![role.to_string(), "guide".to_string()]),
            ..Default::default()
        };
        let names: Vec<&str> = resolve_on_idle_roles(&cfg).iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["guide"], "{role}");
    }
    assert!(!crate::role_runner::champion_mode::is_step_role("champion"));
}

/// A root whose config still sets the retired key, to any value, loads the
/// same role-runner config as one that never set it.
#[test]
#[serial(loom_config_env)]
fn a_config_that_sets_the_retired_key_loads_like_one_that_does_not() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let absent = tempfile::tempdir().unwrap();
    write_config(absent.path(), r#"{"autonomous":{"roleRunner":{"enabled":true}}}"#);
    let unset = read_role_runner_config(absent.path());
    let mut loaded = Vec::new();
    for mode in [r#""non-item""#, r#""all""#, "7"] {
        let tmp = tempfile::tempdir().unwrap();
        write_config(
            tmp.path(),
            &format!(
                r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"championMode":{mode}}}}}}}"#
            ),
        );
        loaded.push((mode, read_role_runner_config(tmp.path())));
    }
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    for (mode, set) in loaded {
        assert_eq!(set, unset, "championMode = {mode}");
        // The key does not touch role membership: champion stays in the list.
        assert!(resolve_roles(&set).iter().any(|r| r.name == "champion"), "{mode}");
        assert_eq!(resolve_role_prompt(&champion_spec(), &set), "/loom:champion --non-item");
    }
}

/// End to end through the interval admission path: the prompt the tick is
/// admitted with is the one the session is launched with.
#[test]
#[serial]
fn non_item_is_the_admitted_interval_prompt_whatever_the_retired_key_says() {
    let _env = ShardEnvGuard::capture();
    for mode in ["non-item", "all"] {
        let tmp = tempfile::tempdir().unwrap();
        write_config(
            tmp.path(),
            &format!(
                r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"roles":["champion"],"championMode":"{mode}"}}}}}}"#
            ),
        );
        let in_progress = new_in_progress_guard();
        let decision = decide_root_tick(
            tmp.path(),
            &champion_spec(),
            &in_progress,
            &mut HashSet::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
        );
        let (prompt, _guard) = decision.expect("champion is enabled and listed");
        assert_eq!(prompt, "/loom:champion --non-item", "championMode = {mode}");
    }
}

/// Status and health report the interval loops that run, not the step roles
/// a config still names (#12049).
#[test]
fn reported_interval_roles_exclude_step_roles() {
    use crate::role_runner::champion_mode::resolve_interval_roles;
    let names = |cfg: &RoleRunnerConfig| -> Vec<&'static str> {
        resolve_interval_roles(cfg).iter().map(|s| s.name).collect()
    };

    let cfg = RoleRunnerConfig {
        roles: Some(vec![
            "curator".to_string(),
            "guide".to_string(),
            "judge".to_string(),
        ]),
        ..Default::default()
    };
    assert_eq!(names(&cfg), vec!["guide"]);

    let only_steps = RoleRunnerConfig {
        roles: Some(
            crate::role_runner::champion_mode::STEP_ROLES
                .map(String::from)
                .to_vec(),
        ),
        ..Default::default()
    };
    assert!(names(&only_steps).is_empty());

    let default = names(&RoleRunnerConfig::default());
    assert!(default
        .iter()
        .all(|n| !crate::role_runner::champion_mode::is_step_role(n)));
}
