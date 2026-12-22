//! #16601: a rate-limited step's relaunch walks the runtime it ran on.
//!
//! The GLM-first Builder route as the fleet configures it — OpenCode, then
//! Claude — on a host with a healthy Claude pool. A relaunch pinned to the
//! runtime the refused launch ran on walks that one tap alone, like an
//! escalation; once that runtime's budget is spent the fallback is the
//! ordinary walk with the given-up runtime left out; and an escalation in
//! force still outranks a pin.

use super::resolve::Tap;
use super::tests::{fixture, provision_claude_pool, write_config, ClearedRuntimeEnv};
use super::{Decision, DispatchContext, PreferenceSource};
use crate::runtime_preference::Intent;
use crate::step_dispatch::glm_escalation::Escalation;
use crate::step_dispatch::rate_limit_retry::RelaunchPlan;

fn glm_first_builder(dir: &std::path::Path) {
    write_config(
        dir,
        &serde_json::json!({"runtimes": {
            "rolePreference": {"builder": [
                {"runtime": "opencode", "modelProfile": "glm-fixture"}, "claude"
            ]},
            "modelProfiles": {"glm-fixture": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"}
            }}
        }}),
    );
    provision_claude_pool(dir, 3);
}

fn relaunch(
    dir: &std::path::Path,
    plan: Option<&RelaunchPlan>,
    escalation: Option<&Escalation>,
) -> Decision {
    super::resolve_runtime_for(
        dir,
        "builder",
        None,
        0,
        DispatchContext {
            intent: Intent::Dispatch,
            role_tick: false,
            escalation,
            relaunch: plan,
            ..Default::default()
        },
    )
    .unwrap()
}

fn chosen_runtime(decision: &Decision) -> Option<String> {
    match decision {
        Decision::Static { result, .. } => result.as_ref().ok().map(|a| a.runtime.clone()),
        Decision::Preference { resolution, .. } => resolution
            .chosen
            .as_ref()
            .map(|chosen| chosen.admitted.runtime.clone()),
    }
}

fn pinned(runtime: &str) -> RelaunchPlan {
    RelaunchPlan::Pinned {
        runtime: runtime.to_string(),
    }
}

/// Pinned to the runtime the refused launch ran on, the relaunch walks that
/// tap alone — never the list's first tap, which an ordinary draw takes.
#[test]
#[serial_test::serial]
fn a_pinned_relaunch_walks_the_runtime_it_ran_on_alone() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    assert_eq!(
        chosen_runtime(&relaunch(dir.path(), None, None)).as_deref(),
        Some("opencode"),
        "an ordinary draw takes the GLM-first route's first tap"
    );
    let plan = pinned("claude");
    let Decision::Preference {
        source,
        resolution,
        draw,
        ..
    } = relaunch(dir.path(), Some(&plan), None)
    else {
        panic!("a pinned relaunch takes the preference path");
    };
    assert_eq!(source, PreferenceSource::Relaunch);
    assert_eq!(source.as_str(), "relaunch");
    assert!(draw.is_none(), "no draw table was consulted");
    assert_eq!(resolution.order, vec![Tap::runtime("claude")], "the one tap walked");
    assert!(resolution.skipped.is_empty(), "{}", resolution.skip_summary());
    assert_eq!(
        chosen_runtime(&relaunch(dir.path(), Some(&plan), None)).as_deref(),
        Some("claude")
    );
}

/// A pinned runtime with no seat fails closed over that tap: the relaunch is
/// never moved to another runtime on its own, so the step's worktree is never
/// left behind by the walk itself.
#[test]
#[serial_test::serial]
fn a_pinned_relaunch_with_no_seat_fails_closed_over_that_tap() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    write_config(
        dir.path(),
        &serde_json::json!({"runtimes": {"rolePreference": {"builder": ["claude"]}}}),
    );
    provision_claude_pool(dir.path(), 3);
    let Decision::Preference {
        source, resolution, ..
    } = relaunch(dir.path(), Some(&pinned("codex")), None)
    else {
        panic!("the preference path");
    };
    assert_eq!(source, PreferenceSource::Relaunch);
    assert_eq!(resolution.order, vec![Tap::runtime("codex")]);
    assert!(resolution.chosen.is_none(), "no Codex seat serves the relaunch");
    assert_eq!(resolution.skipped.len(), 1);
    assert_eq!(resolution.skipped[0].tap, Tap::runtime("codex"));
}

/// The fallback is the ordinary walk with the given-up runtime left out.
#[test]
#[serial_test::serial]
fn a_fallback_relaunch_leaves_the_given_up_runtime_out_of_the_walk() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let plan = RelaunchPlan::Fallback {
        excluded: vec!["opencode".to_string()],
    };
    let Decision::Preference {
        source, resolution, ..
    } = relaunch(dir.path(), Some(&plan), None)
    else {
        panic!("the preference path");
    };
    assert_eq!(source, PreferenceSource::RolePreference);
    assert_eq!(
        resolution
            .skipped
            .iter()
            .map(|s| s.tap.clone())
            .collect::<Vec<_>>(),
        vec![Tap {
            runtime: "opencode".to_string(),
            model_profile: Some("glm-fixture".to_string()),
            model: None
        }],
        "the given-up runtime is passed over at admission"
    );
    assert_eq!(resolution.chosen.as_ref().map(|c| c.tap.clone()), Some(Tap::runtime("claude")));
    assert_eq!(
        chosen_runtime(&relaunch(dir.path(), Some(&plan), None)).as_deref(),
        Some("claude")
    );
    // Nothing given up: the fallback is the list as it stands.
    let plan = RelaunchPlan::Fallback {
        excluded: Vec::new(),
    };
    assert_eq!(
        chosen_runtime(&relaunch(dir.path(), Some(&plan), None)).as_deref(),
        Some("opencode")
    );
}

/// An escalation in force outranks the relaunch's placement, as it outranks
/// every preference; and an operator pin outranks both.
#[test]
#[serial_test::serial]
fn an_escalation_and_an_operator_pin_outrank_a_relaunch() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let escalation = Escalation {
        from: "opencode".to_string(),
        failures: 2,
    };
    let Decision::Preference {
        source, resolution, ..
    } = relaunch(dir.path(), Some(&pinned("claude")), Some(&escalation))
    else {
        panic!("the preference path");
    };
    assert_eq!(source, PreferenceSource::Escalation);
    assert_eq!(
        resolution.order,
        vec![Tap::runtime("codex")],
        "the escalation's tap, not the pin's"
    );

    std::env::set_var("LOOM_RUNTIME_BUILDER", "claude");
    let decision = relaunch(dir.path(), Some(&pinned("opencode")), None);
    std::env::remove_var("LOOM_RUNTIME_BUILDER");
    let Decision::Static { reason, result } = decision else {
        panic!("the operator pin takes the static path");
    };
    assert_eq!(
        reason,
        super::StaticReason::OperatorPin(crate::runtime_admission::RuntimeSource::RoleEnvironment)
    );
    assert_eq!(result.unwrap().runtime, "claude");
}
