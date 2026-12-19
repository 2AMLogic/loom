//! #16802: a Builder draw escalated to Codex walks that one tap alone.
//!
//! The GLM-first Builder route as the fleet configures it — OpenCode, then
//! Claude — on a host with a healthy Claude pool. Escalated, the walk offers
//! Codex only: with no Codex seat it fails closed (Claude is never asked),
//! with one it launches on Codex stamped as escalated, and an operator pin
//! still outranks it.

use super::resolve::{Resolution, Tap};
use super::tests::{fixture, provision_claude_pool, write_config, ClearedRuntimeEnv};
use super::{Decision, DispatchContext, PreferenceSource, RuntimeSource};
use crate::runtime_admission::{ResolvedRuntime, RuntimeRejection};
use crate::runtime_preference::{ContainmentPreparer, Intent};
use crate::step_dispatch::glm_escalation::Escalation;

/// The GLM-first Builder route as the fleet configures it (#600): OpenCode on
/// a Z.ai profile, then Claude. The profile declares no credential, so the
/// walk does not gate it: OpenCode serves the draw at tier 0, as it does on a
/// host whose Z.ai pool has a seat.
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

fn escalation() -> Escalation {
    Escalation {
        from: "opencode".to_string(),
        failures: 2,
    }
}

fn dispatch(dir: &std::path::Path, escalation: Option<&Escalation>) -> Decision {
    super::resolve_runtime_for(
        dir,
        "builder",
        None,
        0,
        DispatchContext {
            intent: Intent::Dispatch,
            role_tick: false,
            escalation,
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

/// An ordinary Builder draw runs the GLM-first route: OpenCode serves it at
/// tier 0, and Claude is the tap behind it. That is the list an escalation
/// replaces.
#[test]
#[serial_test::serial]
fn an_ordinary_builder_draw_runs_the_glm_first_route() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let Decision::Preference {
        source, resolution, ..
    } = dispatch(dir.path(), None)
    else {
        panic!("the preference list decides an ordinary draw");
    };
    assert_eq!(source, PreferenceSource::RolePreference);
    assert_eq!(
        resolution.order,
        vec![
            Tap {
                runtime: "opencode".to_string(),
                model_profile: Some("glm-fixture".to_string()),
                model: None
            },
            Tap::runtime("claude")
        ]
    );
    assert_eq!(chosen_runtime(&dispatch(dir.path(), None)).as_deref(), Some("opencode"));
}

/// No Codex headroom: the escalated draw fails closed over the one tap it
/// walked. Claude is healthy and listed for the role, and is never asked.
#[test]
#[serial_test::serial]
fn an_escalated_draw_with_no_codex_seat_fails_closed_and_never_takes_claude() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let escalation = escalation();
    let Decision::Preference {
        source,
        resolution,
        escalation: pinned,
        ..
    } = dispatch(dir.path(), Some(&escalation))
    else {
        panic!("an escalated draw takes the preference path");
    };
    assert_eq!(source, PreferenceSource::Escalation);
    assert_eq!(resolution.order, vec![Tap::runtime("codex")], "Codex is the only tap walked");
    assert!(resolution.chosen.is_none(), "no Codex seat serves the launch");
    assert_eq!(resolution.skipped.len(), 1);
    assert_eq!(resolution.skipped[0].tap, Tap::runtime("codex"));
    assert_eq!(pinned.as_deref(), Some(&escalation));
    assert!(
        resolution
            .exhausted_summary_line("builder")
            .contains("codex -> "),
        "{resolution:?}"
    );
}

/// A seat that can serve Builder on Codex (verified private-clone containment,
/// #8787) launches the escalated draw there, stamped as escalated: the marker,
/// the stamp and the admitted runtime all say why.
struct CodexSeat;

impl ContainmentPreparer for CodexSeat {
    fn contain(
        &mut self,
        role: &str,
        _explicit: Option<&str>,
        _drawn_model: Option<&str>,
        _intent: crate::runtime_preference::Intent,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        assert_eq!(role, "builder");
        assert!(rejection.containment_eligible(), "{rejection}");
        Ok(ResolvedRuntime {
            role: role.to_string(),
            runtime: "codex".to_string(),
            source: RuntimeSource::Preference,
            adapter: std::path::PathBuf::from("/adapter"),
            role_manifest: std::path::PathBuf::from("/role.json"),
            runtime_manifest: std::path::PathBuf::from("/runtime.json"),
            suggested_worker_type: None,
            preference: None,
            execution: None,
        })
    }
    fn release(&mut self) {}
}

fn escalated_on_codex(dir: &std::path::Path, escalation: &Escalation) -> Decision {
    // An explicit profile pin is the one setting under which the Codex account
    // pool is not the launch's wall (`codex_pool_is_the_wall`).
    std::env::set_var("LOOM_CODEX_PROFILE", "fixture-seat");
    let decision = super::resolve_runtime_contained(
        dir,
        "builder",
        None,
        0,
        DispatchContext {
            intent: Intent::Dispatch,
            role_tick: false,
            escalation: Some(escalation),
            ..Default::default()
        },
        &mut CodexSeat,
    )
    .unwrap();
    std::env::remove_var("LOOM_CODEX_PROFILE");
    decision
}

#[test]
#[serial_test::serial]
fn an_escalated_draw_with_a_codex_seat_launches_on_codex_stamped_escalated() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let escalation = escalation();
    let decision = escalated_on_codex(dir.path(), &escalation);
    let Decision::Preference {
        source,
        resolution,
        draw,
        ..
    } = &decision
    else {
        panic!("the escalated draw takes the preference path: {decision:?}");
    };
    assert_eq!(*source, PreferenceSource::Escalation);
    assert!(draw.is_none(), "no draw table was consulted");
    assert!(
        resolution.skipped.is_empty(),
        "no tap served the escalated draw: {}",
        resolution.skip_summary()
    );
    let chosen = resolution
        .chosen
        .as_ref()
        .expect("the Codex seat serves the launch");
    assert_eq!(chosen.tap, Tap::runtime("codex"));
    assert_eq!(decision.admitted().map(|a| a.runtime.as_str()), Some("codex"));

    let stamp = decision.stamp().expect("a chosen tap is stamped");
    assert_eq!(stamp.escalation.as_deref(), Some(&escalation));
    assert_eq!(stamp.marker, decision.marker_line().unwrap());
    let marker = &stamp.marker;
    assert!(
        marker.ends_with(" source=escalation escalated_from=opencode failures=2"),
        "{marker}"
    );
    assert!(marker.contains("order=codex tier=0 tap=codex"), "{marker}");

    // The launch path attaches the stamp to the admission it hands the
    // launcher (`runtime_preflight::check`), which then says the same.
    let admitted = decision.into_admission("builder").unwrap();
    assert_eq!(admitted.runtime, "codex");
}

/// A pin is a deliberate operator act: it outranks the escalation as it does
/// every preference, and the launch it decided is not stamped as escalated.
#[test]
#[serial_test::serial]
fn an_operator_pin_outranks_the_escalation() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    glm_first_builder(dir.path());
    let escalation = escalation();
    std::env::set_var("LOOM_RUNTIME_BUILDER", "claude");
    let decision = dispatch(dir.path(), Some(&escalation));
    std::env::remove_var("LOOM_RUNTIME_BUILDER");
    let Decision::Static { reason, result } = decision else {
        panic!("the operator pin takes the static path");
    };
    assert_eq!(reason, super::StaticReason::OperatorPin(RuntimeSource::RoleEnvironment));
    assert_eq!(result.unwrap().runtime, "claude");
}

/// An escalation asked for a role other than Builder pins that role's walk
/// the same way: the pin is an argument of the launch, not a Builder-only
/// branch inside the walk.
#[test]
#[serial_test::serial]
fn the_pin_is_the_walks_whatever_the_role() {
    let _env = ClearedRuntimeEnv::new();
    let dir = fixture();
    write_config(
        dir.path(),
        &serde_json::json!({"runtimes": {"rolePreference": {"curator": ["claude"]}}}),
    );
    provision_claude_pool(dir.path(), 3);
    let escalation = escalation();
    let Decision::Preference {
        source, resolution, ..
    } = super::resolve_runtime_for(
        dir.path(),
        "curator",
        None,
        0,
        DispatchContext {
            intent: Intent::Dispatch,
            role_tick: false,
            escalation: Some(&escalation),
            ..Default::default()
        },
    )
    .unwrap()
    else {
        panic!("the preference path");
    };
    assert_eq!(source, PreferenceSource::Escalation);
    assert_eq!(resolution.order, vec![Tap::runtime("codex")]);
    assert!(resolution.chosen.is_none(), "Curator has no Codex seat here either");

    // The source's wire name is stable for the marker and the logs.
    assert_eq!(PreferenceSource::Escalation.as_str(), "escalation");
    let order = Resolution::<()> {
        chosen: None,
        skipped: Vec::new(),
        order: vec![Tap::runtime("codex")],
    };
    assert_eq!(order.marker_line(), "# LOOM_RUNTIME_PREFERENCE order=codex tier=none tap=none");
}
