//! #17963: the walk asks each candidate's **execution environment** whether
//! it holds the item's declared capabilities, once its seat is reserved, and
//! every static or pinned launch is asked the same before it starts.

use super::resolve::SkipReason;
use super::{
    require_capabilities, resolve_for_dispatch_with, DispatchContext, Intent, NoContainment,
    PreferenceSource,
};
use crate::capability::{LaunchEnvironment, CAPABILITY_MISSING_REASON, WORKER_CAPABILITIES_ENV};
use crate::runtime_admission::{
    resolve_and_admit, ResolvedRuntime, RuntimeRejection, RuntimeSource,
};
use crate::runtime_preference::tests::{fixture, provision_claude_pool, ClearedRuntimeEnv};
use crate::runtime_preference::{is_capability_missing, ContainmentPreparer, Decision};
use std::fs;
use std::path::Path;

const HELD_VARS: [&str; 4] = [
    WORKER_CAPABILITIES_ENV,
    "LOOM_SEAT_CAPABILITIES_CLAUDE",
    "LOOM_SEAT_CAPABILITIES_CODEX",
    "LOOM_SEAT_CAPABILITIES_OPENCODE",
];

/// A preparer that places each runtime where the test says, and holds nothing.
struct Placements(&'static [(&'static str, LaunchEnvironment)]);

impl ContainmentPreparer for Placements {
    fn contain(
        &mut self,
        _role: &str,
        _explicit: Option<&str>,
        _drawn_model: Option<&str>,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        Err(rejection)
    }
    fn release(&mut self) {}
    fn environment(&self, admitted: &ResolvedRuntime) -> LaunchEnvironment {
        self.0
            .iter()
            .find(|(runtime, _)| *runtime == admitted.runtime)
            .map_or(LaunchEnvironment::Seat, |(_, environment)| *environment)
    }
}

/// Isolates every variable the gate reads: the runtime pins and Codex
/// profile root (`ClearedRuntimeEnv`), the host's and the seats' holdings.
fn isolated() -> (ClearedRuntimeEnv, crate::env_test_support::EnvGuard) {
    let env = ClearedRuntimeEnv::new();
    let caps = crate::env_test_support::EnvGuard::clear(&HELD_VARS);
    (env, caps)
}

/// A bare-metal Codex account under the guard's isolated profile root, so
/// the curator walk finds codex spawnable (`seat_readiness_tests`).
fn provision_codex_account(name: &str) {
    let root = std::env::var_os("LOOM_CODEX_PROFILE_ROOT").expect("ClearedRuntimeEnv sets it");
    fs::create_dir_all(Path::new(&root).join(name)).unwrap();
}

fn required(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

fn marked(names: &[&str]) -> DispatchContext<'static> {
    DispatchContext {
        intent: Intent::Dispatch,
        required_capabilities: Box::leak(required(names).into_boxed_slice()),
        ..Default::default()
    }
}

/// `[codex, claude]` for Curator: a role Codex is natively admitted for, so
/// the only thing that can pass Codex over here is the capability gate.
fn workspace(claude_pool: usize, codex_account: bool) -> tempfile::TempDir {
    let dir = fixture();
    provision_claude_pool(dir.path(), claude_pool);
    if codex_account {
        provision_codex_account("bare-1");
    }
    crate::runtime_preference::tests::write_config(
        dir.path(),
        &serde_json::json!({"runtimes": {"preference": ["codex", "claude"]}}),
    );
    dir
}

fn walk(
    dir: &Path,
    context: DispatchContext<'_>,
    placements: &'static [(&'static str, LaunchEnvironment)],
) -> super::Resolution<ResolvedRuntime> {
    let mut preparer = Placements(placements);
    let Decision::Preference {
        source, resolution, ..
    } = crate::runtime_preference::resolve_runtime_contained(
        dir,
        "curator",
        None,
        0,
        context,
        &mut preparer,
    )
    .unwrap()
    else {
        panic!("a preference list must take the walk");
    };
    assert_eq!(source, PreferenceSource::FleetPreference);
    resolution
}

const CODEX_SEAT: &[(&str, LaunchEnvironment)] = &[("codex", LaunchEnvironment::Seat)];
const SEAT_AND_HOST: &[(&str, LaunchEnvironment)] = &[
    ("codex", LaunchEnvironment::Seat),
    ("claude", LaunchEnvironment::Host),
];

/// AC: an item marked `cloud-profile:x`, on a host that declares it, with
/// Codex and Claude available, starts on Claude — the Codex seat does not
/// hold what the host does.
#[test]
#[serial_test::serial]
fn a_seat_lacking_the_capability_is_passed_over_for_the_host_runtime() {
    let (_env, _caps) = isolated();
    let dir = workspace(3, true);
    std::env::set_var(WORKER_CAPABILITIES_ENV, "cloud-profile:x");
    // Unmarked, Codex is the preferred tap: the gate is what moved the launch.
    let plain = walk(dir.path(), DispatchContext::default(), SEAT_AND_HOST);
    assert_eq!(plain.chosen.as_ref().unwrap().admitted.runtime, "codex");
    let resolution = walk(dir.path(), marked(&["cloud-profile:x"]), SEAT_AND_HOST);
    let chosen = resolution
        .chosen
        .as_ref()
        .expect("claude, on the host, holds it");
    assert_eq!(chosen.admitted.runtime, "claude");
    assert_eq!(chosen.tier, 1);
    assert_eq!(resolution.skipped.len(), 1);
    let SkipReason::Capability { detail } = &resolution.skipped[0].reason else {
        panic!("codex is passed over for the capability: {:?}", resolution.skipped);
    };
    assert_eq!(resolution.skipped[0].reason.kind(), CAPABILITY_MISSING_REASON);
    assert!(detail.contains("cloud-profile:x not held by codex (seat)"), "{detail}");
    assert!(resolution.capability_missing("curator").is_none());
}

/// AC: the same item where only Codex seats are free is not started, and the
/// refusal names the capability and the runtime.
#[test]
#[serial_test::serial]
fn with_only_a_seat_free_the_walk_fails_closed_naming_the_capability() {
    let (_env, _caps) = isolated();
    let dir = workspace(0, true);
    std::env::set_var(WORKER_CAPABILITIES_ENV, "cloud-profile:x");
    let resolution = walk(dir.path(), marked(&["cloud-profile:x"]), CODEX_SEAT);
    assert!(resolution.chosen.is_none(), "nothing free holds the capability");
    let rejection = resolution
        .capability_missing("curator")
        .expect("a capability refusal");
    assert!(is_capability_missing(&rejection));
    // The one line names the seat that lacks the capability and the host
    // runtime that holds it but is dry, so the wait is readable.
    let line = rejection.refusal_line();
    assert!(
        line.starts_with(&format!(
            "{CAPABILITY_MISSING_REASON} role=curator: codex -> {CAPABILITY_MISSING_REASON}\
         (cloud-profile:x not held by codex (seat); the item stays in the pool for a runtime \
         that holds it)"
        )),
        "{line}"
    );
    assert!(line.contains("; claude -> unavailable("), "{line}");
    assert!(rejection.to_string().contains('\n'), "the operator diagnostic");
}

/// AC: a seat the configuration declares as holding the capability may take
/// the item, and one it does not (or an unknown value) may not.
#[test]
#[serial_test::serial]
fn a_seat_declared_to_hold_the_capability_takes_the_item() {
    let (_env, _caps) = isolated();
    let dir = workspace(3, true);
    std::env::set_var("LOOM_SEAT_CAPABILITIES_CODEX", "cloud-profile:x, host-sud");
    let resolution = walk(dir.path(), marked(&["cloud-profile:x"]), CODEX_SEAT);
    assert_eq!(resolution.chosen.as_ref().unwrap().admitted.runtime, "codex");
    assert!(resolution.skipped.is_empty(), "the seat holds it");
    // The seat's own typo grants nothing: a requirement naming it is held
    // nowhere, and so is a requirement the seat never declared.
    let resolution = walk(dir.path(), marked(&["host-sud"]), CODEX_SEAT);
    assert!(resolution.chosen.is_none());
    assert!(resolution.capability_missing("curator").is_some());
    std::env::set_var("LOOM_SEAT_CAPABILITIES_CODEX", "forge-admin-token");
    let resolution = walk(dir.path(), marked(&["cloud-profile:x"]), CODEX_SEAT);
    assert!(resolution.chosen.is_none());
}

/// AC: an operator pin onto a runtime lacking the capability starts nothing;
/// onto one that holds it, it goes through as the same pin.
#[test]
#[serial_test::serial]
fn an_operator_pin_onto_a_runtime_without_the_capability_is_refused() {
    let (_env, _caps) = isolated();
    let dir = workspace(3, true);
    std::env::set_var("LOOM_RUNTIME", "claude");
    std::env::set_var(WORKER_CAPABILITIES_ENV, "cloud-profile:x");
    let need = required(&["cloud-profile:x"]);
    // A path whose preparer cannot say where Claude runs credits it with a
    // seat's declarations only: refused, with nothing declared for the seat.
    let rejection =
        resolve_for_dispatch_with(dir.path(), "curator", None, &mut NoContainment, &need)
            .unwrap_err();
    assert!(is_capability_missing(&rejection), "{rejection}");
    assert_eq!(rejection.runtime, "claude");
    assert!(rejection
        .refusal_line()
        .contains("cloud-profile:x not held by claude (seat)"));
    // Declared for the seat, or placed on the host: the same pin admitted.
    std::env::set_var("LOOM_SEAT_CAPABILITIES_CLAUDE", "cloud-profile:x");
    let admitted =
        resolve_for_dispatch_with(dir.path(), "curator", None, &mut NoContainment, &need)
            .unwrap()
            .admitted
            .unwrap();
    assert_eq!(
        (admitted.runtime.as_str(), admitted.source),
        ("claude", RuntimeSource::GlobalEnvironment)
    );
    std::env::remove_var("LOOM_SEAT_CAPABILITIES_CLAUDE");
    let mut on_host = Placements(&[("claude", LaunchEnvironment::Host)]);
    let admitted = resolve_for_dispatch_with(dir.path(), "curator", None, &mut on_host, &need)
        .unwrap()
        .admitted
        .unwrap();
    assert_eq!(admitted.runtime, "claude");
    assert!(admitted.preference.is_none(), "a pin is never a preference decision");
}

/// AC: an unmarked item is routed as today — the walk never asks the
/// environment, and a preparer that knows nothing changes nothing.
#[test]
#[serial_test::serial]
fn an_unmarked_item_never_asks_the_environment() {
    let (_env, _caps) = isolated();
    let dir = workspace(3, true);
    let resolution = walk(dir.path(), DispatchContext::default(), &[]);
    assert_eq!(resolution.chosen.as_ref().unwrap().admitted.runtime, "codex");
    assert!(resolution.capability_missing("curator").is_none());
    std::env::set_var("LOOM_RUNTIME", "claude");
    let admitted = resolve_for_dispatch_with(dir.path(), "curator", None, &mut NoContainment, &[])
        .unwrap()
        .admitted
        .unwrap();
    let baseline = resolve_and_admit(dir.path(), "curator", None).unwrap();
    assert_eq!(admitted.runtime, baseline.runtime);
    assert!(admitted.preference.is_none());
}

/// A dry pool is reported as dry, never as a capability skip: a walk that
/// found nothing spawnable owes the pool's own refusal, not a capability's.
#[test]
#[serial_test::serial]
fn a_dry_pool_is_unavailable_not_capability_missing() {
    let (_env, _caps) = isolated();
    let dir = workspace(0, false);
    let resolution = walk(dir.path(), marked(&["cloud-profile:x"]), SEAT_AND_HOST);
    assert!(resolution.chosen.is_none());
    assert!(resolution
        .skipped
        .iter()
        .all(|s| matches!(s.reason, SkipReason::Unavailable { .. })));
    assert!(resolution.capability_missing("curator").is_none());
}

/// The one question every static and pinned path asks, in isolation.
#[test]
fn require_capabilities_names_what_the_environment_lacks() {
    let dir = fixture();
    let admitted =
        crate::runtime_admission::resolve_and_admit(dir.path(), "curator", Some("codex")).unwrap();
    assert_eq!(admitted.runtime, "codex");
    let rejection =
        require_capabilities(Ok(admitted), &required(&["host-sudo", "cloud-profile:x"]), |_| {
            LaunchEnvironment::Seat
        })
        .unwrap_err();
    assert!(is_capability_missing(&rejection));
    // Every missing value is named, in order, with the pin's own source kept.
    assert_eq!(
        rejection.refusal_line(),
        format!(
            "{CAPABILITY_MISSING_REASON}: host-sudo, cloud-profile:x not held by codex (seat); \
             the item stays in the pool for a runtime that holds it"
        )
    );
    // An admission rejection passes through untouched, and an unmarked item
    // is identity.
    let refusal = RuntimeRejection {
        role: "curator".into(),
        runtime: "codex".into(),
        source: RuntimeSource::Explicit,
        unmet_capabilities: vec!["worktreeIsolation".into()],
        reason: "unmet capabilities: worktreeIsolation".into(),
        exhausted_summary_line: None,
    };
    let passed = require_capabilities(Err(refusal.clone()), &required(&["host-sudo"]), |_| {
        LaunchEnvironment::Seat
    })
    .unwrap_err();
    assert_eq!(passed.reason, refusal.reason);
    assert!(!is_capability_missing(&passed));
}

/// The walk's skip renders on the marker and in the diagnostic like the
/// others, under the `capability_missing` token.
#[test]
fn a_capability_skip_renders_its_kind_and_detail() {
    let reason = SkipReason::Capability {
        detail: "cloud-profile:x not held by codex (seat)".into(),
    };
    assert_eq!(reason.kind(), CAPABILITY_MISSING_REASON);
    assert_eq!(
        reason.to_string(),
        "capability_missing(cloud-profile:x not held by codex (seat))"
    );
}

/// #17963: the `spawn-generic.sh` adapters reserve no seat, so they hold what
/// their launch environment does; an unknown transport holds only what both do.
#[test]
#[serial_test::serial]
fn adapter_transport_decides_the_placement() {
    use crate::tokens_pool::private_workspace::{containment::Preparer, JobKind};
    let _env = crate::env_test_support::EnvGuard::clear(&["LOOM_SPAWN_CONTAINERIZED"]);
    let dir = tempfile::tempdir().unwrap();
    let preparer =
        Preparer::new(dir.path(), JobKind::Sweep, None, "o".into(), Box::new(|_, _| None));
    let admitted = |runtime: &str, adapter: &str| ResolvedRuntime {
        role: "builder".into(),
        runtime: runtime.into(),
        source: crate::runtime_admission::RuntimeSource::DefaultConfig,
        adapter: dir.path().join(adapter),
        role_manifest: dir.path().join("role.json"),
        runtime_manifest: dir.path().join("runtime.json"),
        suggested_worker_type: None,
        preference: None,
        execution: None,
    };
    for (setting, native) in [
        ("0", LaunchEnvironment::Host),
        ("1", LaunchEnvironment::Seat),
    ] {
        let _containment =
            crate::env_test_support::EnvGuard::set("LOOM_NATIVE_CONTAINERIZED", setting);
        assert_eq!(preparer.environment(&admitted("pi", "spawn-worker.sh")), native);
        assert_eq!(preparer.environment(&admitted("agy", "spawn-agy.sh")), LaunchEnvironment::Host);
    }
    assert_eq!(
        preparer.environment(&admitted("other", "spawn-other.sh")),
        LaunchEnvironment::Unresolved
    );
}
