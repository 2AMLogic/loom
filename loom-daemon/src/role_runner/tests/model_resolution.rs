//! Tests for `role_runner/model_resolution.rs` — which model a scheduled role
//! tick resolves (#4501/#5001), the `"default"` CLI pass-through sentinel and
//! the unpinned-conflict degradation (#7894), and the #5028 mismatch refusal
//! that still fires on an explicit pin. Split out of `role_runner/tests.rs`.

use super::*;
// #9548: gate-reaching tests hold the default serial key; see `crate::write_scope_test_support`.

/// Shared fixture for the #5028 end-to-end mismatch tests: a workspace
/// admitted onto the `codex` runtime for `judge`, with a real per-repo
/// token pool (so the #4642 preflight does not short-circuit first) and a
/// fake `spawn-worker.sh` (the actual script `resolve_spawn_bin` resolves
/// and `invoke` runs — mirrors `mixed_runtime_role_launch_is_admitted_and_pinned_before_spawn`)
/// that writes a marker file if it is ever actually invoked — proving a
/// refused launch never reaches the spawn. The marker's *contents* are the
/// adapter's own argv, one argument per line, so a test can additionally assert
/// whether a `--model` pin was forwarded (#7894).
fn setup_codex_judge_fixture(root: &Path, config_extra: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    for sub in [
        ".loom/roles",
        ".loom/runtimes",
        ".loom/scripts",
        ".loom/tokens",
    ] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::write(root.join(".loom/tokens/fake.token"), "sk-ant-oat01-fake").unwrap();
    write_config(
        root,
        &format!(r#"{{"runtimes":{{"roles":{{"judge":"codex"}}}}{}}}"#, config_extra),
    );
    fs::write(root.join(".loom/roles/judge.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    fs::write(
        root.join(".loom/runtimes/codex.json"),
        r#"{"runtime":"codex","capabilities":{}}"#,
    )
    .unwrap();
    // Admission (`resolve_and_admit`) validates that the `codex` adapter
    // file exists on disk before admitting the runtime at all — it is
    // never actually exec'd in this fixture (that's `spawn-worker.sh`
    // below), but its mere absence would itself refuse the launch with a
    // `RuntimeRejected`, which is not what these tests are exercising.
    let adapter = root.join(".loom/scripts/spawn-codex.sh");
    fs::write(&adapter, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o755)).unwrap();

    let marker = root.join("spawn-ran");
    let worker = root.join(".loom/scripts/spawn-worker.sh");
    fs::write(
        &worker,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
    marker
}

/// Issue #5028 (#5001 AC2/AC3), narrowed to an EXPLICIT pin by #7894:
/// `runtimes.roles.judge = "codex"` with
/// `autonomous.roleRunner.roleModels.judge = "sonnet"` states an intent that is
/// provably wrong — a Claude-shaped model forwarded to the Codex adapter, which
/// 400s. `invoke` must still refuse it as `ModelRuntimeMismatch` BEFORE the
/// spawn, never create the adapter's marker file, and increment the dedicated
/// skip counter — never a bare `Failure`/`RuntimeRejected`. This is the
/// no-regression half of #7894's acceptance criteria.
#[test]
#[serial]
fn test_invoke_refuses_a_provable_model_runtime_mismatch_before_spawning() {
    let _env_guard = ClearedLoomRuntimeEnv::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = setup_codex_judge_fixture(
        root,
        r#","autonomous":{"roleRunner":{"roleModels":{"judge":"sonnet"}}}"#,
    );

    let before = MODEL_RUNTIME_MISMATCH_SKIP_COUNT.on_this_thread();
    let mut runner =
        ScriptRoleInvocationRunner::new(root.to_path_buf()).with_timeout(Duration::from_secs(5));
    let outcome = runner.invoke("judge", "/loom:judge");

    let RoleTickOutcome::ModelRuntimeMismatch(mismatch) = outcome else {
        panic!("expected ModelRuntimeMismatch, got {outcome:?}");
    };
    assert_eq!(mismatch.role, "judge");
    assert_eq!(mismatch.runtime, "codex");
    assert_eq!(mismatch.model, "sonnet", "the explicitly pinned Claude-shaped model");
    assert_eq!(
        mismatch.model_source, "autonomous.roleRunner.roleModels.judge",
        "the refusal must name the tier that stated the wrong intent"
    );
    assert!(!marker.exists(), "a doomed launch must never actually spawn the adapter");
    assert_eq!(MODEL_RUNTIME_MISMATCH_SKIP_COUNT.on_this_thread(), before + 1);
}

/// Issue #7894 (the bug #6565 hit in production): `runtimes.roles.judge =
/// "codex"` with NO `roleModels.judge` pin used to resolve the Claude-shaped
/// shipped default (`sonnet`) and get refused as a `ModelRuntimeMismatch` —
/// every tick, forever (453+ consecutive skips on the affected host), with no
/// escape, because a ChatGPT-plan Codex seat then rejected an explicit pin too
/// (since #14121 it accepts one its own catalog lists). That
/// configuration must now ADMIT: the unpinned conflict degrades to the runtime
/// CLI's own default, so the adapter is actually spawned and receives no
/// `--model` argument at all.
#[test]
#[serial]
fn test_invoke_admits_an_unpinned_codex_role_with_no_model_pin() {
    let _env_guard = ClearedLoomRuntimeEnv::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = setup_codex_judge_fixture(root, "");

    let before = MODEL_RUNTIME_MISMATCH_SKIP_COUNT.on_this_thread();
    let ws = crate::write_scope_test_support::WritableRoot::register(std::path::Path::new(&root));
    let mut runner = ScriptRoleInvocationRunner::new(root.to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_timeout(Duration::from_secs(5));
    let outcome = runner.invoke("judge", "/loom:judge");

    assert_eq!(
        outcome,
        RoleTickOutcome::Success,
        "an unpinned codex role must not skip (#7894)"
    );
    assert_eq!(
        MODEL_RUNTIME_MISMATCH_SKIP_COUNT.on_this_thread(),
        before,
        "the unpinned case must not count as a mismatch skip at all"
    );
    let argv = fs::read_to_string(&marker).expect("the adapter must actually have been spawned");
    assert!(
        !argv.lines().any(|a| a == "--model"),
        "an unpinned codex role must forward NO model pin, letting the CLI choose: {argv}"
    );
    // The Claude-shaped default in particular must never reach the adapter —
    // forwarding it is the original #5001 outage.
    assert!(!argv.lines().any(|a| a == "sonnet"), "{argv}");
}

/// Issue #7894: the same admission is reachable *deliberately* — a
/// `roleModels.<role> = "default"` pin is an explicit "let the runtime CLI pick
/// its own model" statement (the guaranteed-working shape on any seat,
/// including a ChatGPT-plan Codex seat, which also accepts a pin its own
/// catalog lists since #14121), and it must spawn with no `--model` rather
/// than being resolved to a model name or falling through to the shipped
/// Claude default.
#[test]
#[serial]
fn test_invoke_admits_an_explicit_cli_default_sentinel_pin() {
    let _env_guard = ClearedLoomRuntimeEnv::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = setup_codex_judge_fixture(
        root,
        r#","autonomous":{"roleRunner":{"model":"sonnet","roleModels":{"judge":"default"}}}"#,
    );

    let ws = crate::write_scope_test_support::WritableRoot::register(std::path::Path::new(&root));
    let mut runner = ScriptRoleInvocationRunner::new(root.to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_timeout(Duration::from_secs(5));
    let outcome = runner.invoke("judge", "/loom:judge");

    assert_eq!(outcome, RoleTickOutcome::Success);
    let argv = fs::read_to_string(&marker).expect("the adapter must actually have been spawned");
    assert!(!argv.lines().any(|a| a == "--model"), "{argv}");
    assert!(
        !argv.lines().any(|a| a == "sonnet"),
        "the sentinel must NOT fall through to the global roleRunner.model tier: {argv}"
    );
}

/// Issue #5028: the SAME fixture with `roleModels.judge` pointed at a
/// Codex-valid model spawns successfully — proving the check is a
/// targeted refusal, not a blanket block on Judge-on-Codex, and that it
/// self-heals the moment the config is corrected (no restart needed).
#[test]
#[serial]
fn test_invoke_succeeds_once_role_models_supplies_a_matching_model() {
    let _env_guard = ClearedLoomRuntimeEnv::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = setup_codex_judge_fixture(
        root,
        r#","autonomous":{"roleRunner":{"roleModels":{"judge":"gpt-5-codex"}}}"#,
    );

    let ws = crate::write_scope_test_support::WritableRoot::register(std::path::Path::new(&root));
    let mut runner = ScriptRoleInvocationRunner::new(root.to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_timeout(Duration::from_secs(5));
    let outcome = runner.invoke("judge", "/loom:judge");

    assert_eq!(outcome, RoleTickOutcome::Success);
    assert!(marker.exists(), "a matching model must let the launch actually spawn");
}

/// Issue #7894: a `"default"` pin is a sentinel, not a model name — it resolves
/// to the empty string (which `run_role_with_timeout` renders as *no* `--model`
/// argument) instead of falling through to a lower tier or being run through
/// the `sweep.modelAliases` map. This is the guaranteed-working configuration on
/// any seat, including a ChatGPT-plan Codex seat (which also accepts a pin its
/// own catalog lists, #14121).
#[test]
#[serial(loom_config_env)]
fn test_resolve_role_runner_model_cli_default_sentinel() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    // Per-role sentinel: does NOT fall through to the global tier below it.
    let per_role = tempfile::tempdir().unwrap();
    write_config(
        per_role.path(),
        r#"{"autonomous": {"model": "opus", "roleRunner": {
                "model": "sonnet",
                "roleModels": {"judge": "default", "curator": "cli-default"}
            }}}"#,
    );
    assert_eq!(
        resolve_role_runner_model(per_role.path(), "judge"),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (CLI default)".to_string()
        )
    );
    // `cli-default` is the more explicit synonym.
    assert_eq!(
        resolve_role_runner_model(per_role.path(), "curator"),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.curator (CLI default)".to_string()
        )
    );
    // Roles with no sentinel entry are untouched.
    assert_eq!(
        resolve_role_runner_model(per_role.path(), "champion"),
        ("sonnet".to_string(), "autonomous.roleRunner.model".to_string())
    );

    // The global role-runner tier accepts the sentinel too, for a fleet whose
    // every role runs on a seat where the CLI's own default is the safest choice.
    let global = tempfile::tempdir().unwrap();
    write_config(global.path(), r#"{"autonomous": {"roleRunner": {"model": "Default"}}}"#);
    assert_eq!(
        resolve_role_runner_model(global.path(), "guide"),
        (String::new(), "autonomous.roleRunner.model (CLI default)".to_string()),
        "the sentinel match is case-insensitive"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #7894: the sentinel predicate recognizes only the two documented
/// spellings (trimmed, case-insensitive) — never a real model name.
#[test]
fn test_is_cli_default_model_sentinel() {
    for value in [
        "default",
        "Default",
        "  DEFAULT  ",
        "cli-default",
        "CLI-Default",
    ] {
        assert!(is_cli_default_model_sentinel(value), "{value:?} must be the sentinel");
    }
    for value in [
        "sonnet",
        "gpt-5-codex",
        "claude-opus-5",
        "",
        "   ",
        "defaults",
        "default-x",
    ] {
        assert!(!is_cli_default_model_sentinel(value), "{value:?} must NOT be the sentinel");
    }
}

/// Issue #7894 (the unit-level statement of the fix): only a model that came
/// from the SHIPPED-DEFAULT tier degrades to the runtime CLI's own default on a
/// cross-family conflict. Anything an operator configured is returned verbatim,
/// so #5028's refusal of an explicit mismatched pin is preserved.
#[test]
fn test_reconcile_unpinned_model_with_runtime() {
    // Unpinned + conflicting runtime -> pass through to the CLI's own default.
    let (model, source) = reconcile_unpinned_model_with_runtime(
        "codex",
        sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(),
        "default".to_string(),
    );
    assert_eq!(model, "", "an unpinned conflict must emit no model at all");
    assert!(source.contains("CLI default"), "the source label must explain why: {source}");

    // Unpinned + agreeing runtime -> completely untouched.
    assert_eq!(
        reconcile_unpinned_model_with_runtime(
            "claude",
            sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(),
            "default".to_string()
        ),
        (sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(), "default".to_string())
    );

    // Unpinned + an unclassifiable runtime -> untouched (fail-open, #5028).
    assert_eq!(
        reconcile_unpinned_model_with_runtime(
            "aider",
            sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(),
            "default".to_string()
        ),
        (sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(), "default".to_string())
    );

    // EXPLICITLY pinned + conflicting runtime -> untouched, so the caller's
    // #5028 preflight still refuses it. This is the no-regression guarantee.
    for source in [
        "autonomous.roleRunner.roleModels.judge",
        "autonomous.roleRunner.model",
        "autonomous.model",
        "override",
    ] {
        assert_eq!(
            reconcile_unpinned_model_with_runtime(
                "codex",
                "sonnet".to_string(),
                source.to_string()
            ),
            ("sonnet".to_string(), source.to_string()),
            "an explicit {source} pin must stay refusable"
        );
    }
}

/// Issue #7894 AC4: the mismatch detail no longer presents a `roleModels` model
/// pin as the ONLY remedy — when #6565 was filed, no pin was viable at all on a
/// ChatGPT-plan Codex seat (catalog-listed pins have worked there since
/// #14121), so the text must also name the CLI-default pass-through, the
/// guaranteed-working shape on any seat.
#[test]
fn test_model_runtime_mismatch_detail_offers_the_cli_default_passthrough() {
    let detail = ModelRuntimeMismatch {
        role: "judge".to_string(),
        runtime: "codex".to_string(),
        model: "sonnet".to_string(),
        model_source: "autonomous.roleRunner.roleModels.judge".to_string(),
        reason: "runtime \"codex\" only accepts Codex models".to_string(),
    }
    .detail();
    assert!(detail.contains("autonomous.roleRunner.roleModels.judge"), "{detail}");
    assert!(detail.contains("\"default\""), "must name the sentinel verbatim: {detail}");
    assert!(
        detail.contains("ChatGPT-plan"),
        "must say why a pin may be impossible: {detail}"
    );
}

// ===================================================================
// Reasoning-effort resolution (#8054)
// ===================================================================

/// Issue #8054: the `roleEfforts.<role>` > `effort` > unset precedence chain,
/// and its blank-is-unset contract at both tiers.
///
/// NOTE: `#[serial(loom_config_env)]` + the emptied private-defaults env for
/// the same reason `test_resolve_role_runner_model_precedence_chain` needs
/// them (#4593) — `resolve_role_runner_effort` reads the full four-tier
/// effective config, so a machine-level `defaults.json` on the host running
/// the suite would otherwise leak into these assertions.
#[test]
#[serial(loom_config_env)]
fn test_resolve_role_runner_effort_precedence_chain() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    // No config at all -> UNSET (empty string), labelled `unset`. This is the
    // no-regression case: the emission site turns an empty effort into no
    // `--effort` argument at all.
    let bare = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve_role_runner_effort(bare.path(), "curator"),
        (String::new(), UNSET_EFFORT_SOURCE.to_string())
    );

    // Global `effort` only -> that value for every role, labelled with the key.
    let global = tempfile::tempdir().unwrap();
    write_config(global.path(), r#"{"autonomous": {"roleRunner": {"effort": "medium"}}}"#);
    for role in ["curator", "judge", "champion"] {
        assert_eq!(
            resolve_role_runner_effort(global.path(), role),
            ("medium".to_string(), "autonomous.roleRunner.effort".to_string()),
            "the global effort applies to {role}"
        );
    }

    // Per-role override beats the global, and names its own tier.
    let both = tempfile::tempdir().unwrap();
    write_config(
        both.path(),
        r#"{"autonomous": {"roleRunner": {
                "effort": "medium",
                "roleEfforts": {"curator": "low"}
            }}}"#,
    );
    assert_eq!(
        resolve_role_runner_effort(both.path(), "curator"),
        ("low".to_string(), "autonomous.roleRunner.roleEfforts.curator".to_string())
    );
    // A role with no per-role entry still falls through to the global tier.
    assert_eq!(
        resolve_role_runner_effort(both.path(), "judge"),
        ("medium".to_string(), "autonomous.roleRunner.effort".to_string())
    );

    // Per-role override with NO global: the named role gets its override,
    // every other role falls all the way through to UNSET (never the
    // override, and never an invented default).
    let no_global = tempfile::tempdir().unwrap();
    write_config(
        no_global.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"curator": "low"}}}}"#,
    );
    assert_eq!(
        resolve_role_runner_effort(no_global.path(), "curator"),
        ("low".to_string(), "autonomous.roleRunner.roleEfforts.curator".to_string())
    );
    assert_eq!(
        resolve_role_runner_effort(no_global.path(), "judge"),
        (String::new(), UNSET_EFFORT_SOURCE.to_string())
    );

    // The per-role lookup is case-insensitive: a `Curator` config key matches
    // the lower-cased `curator` role name the runner dispatches under.
    let cased = tempfile::tempdir().unwrap();
    write_config(
        cased.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"  Curator ": "low"}}}}"#,
    );
    assert_eq!(
        resolve_role_runner_effort(cased.path(), "curator"),
        ("low".to_string(), "autonomous.roleRunner.roleEfforts.curator".to_string())
    );

    // A blank per-role value is dropped at parse time and falls through to the
    // global tier — never `--effort ""`.
    let blank_per_role = tempfile::tempdir().unwrap();
    write_config(
        blank_per_role.path(),
        r#"{"autonomous": {"roleRunner": {"effort": "medium", "roleEfforts": {"curator": "   "}}}}"#,
    );
    assert!(read_role_runner_config(blank_per_role.path())
        .role_efforts
        .is_empty());
    assert_eq!(
        resolve_role_runner_effort(blank_per_role.path(), "curator"),
        ("medium".to_string(), "autonomous.roleRunner.effort".to_string())
    );

    // A blank global value is dropped too, and falls through to UNSET.
    let blank_global = tempfile::tempdir().unwrap();
    write_config(blank_global.path(), r#"{"autonomous": {"roleRunner": {"effort": "  "}}}"#);
    assert_eq!(read_role_runner_config(blank_global.path()).effort, None);
    assert_eq!(
        resolve_role_runner_effort(blank_global.path(), "curator"),
        (String::new(), UNSET_EFFORT_SOURCE.to_string())
    );

    // Blank at BOTH tiers still resolves to UNSET, never to `""`-with-a-tier.
    let blank_both = tempfile::tempdir().unwrap();
    write_config(
        blank_both.path(),
        r#"{"autonomous": {"roleRunner": {"effort": "", "roleEfforts": {"curator": ""}}}}"#,
    );
    assert_eq!(
        resolve_role_runner_effort(blank_both.path(), "curator"),
        (String::new(), UNSET_EFFORT_SOURCE.to_string())
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #14017: `roleEfforts.<role>@<runtime>` > `roleEfforts.<role>` >
/// `effort` > the Codex default (Codex only) > unset, and the qualified key
/// scopes to its own runtime.
#[test]
#[serial(loom_config_env)]
fn test_resolve_role_runner_effort_is_runtime_aware() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let at = |root: &Path, role: &str, rt: Option<&str>| {
        resolve_role_runner_effort_for_runtime(root, role, rt)
    };

    // A role that draws both runtimes: claude keeps the per-role value, codex
    // takes its own (mixed-case key and runtime id still match).
    let mixed = tempfile::tempdir().unwrap();
    write_config(
        mixed.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium", " Builder@Codex ": "high"}}}}"#,
    );
    assert_eq!(
        at(mixed.path(), "builder", Some("claude")),
        ("medium".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string())
    );
    assert_eq!(
        at(mixed.path(), "builder", Some("codex")),
        (
            "high".to_string(),
            "autonomous.roleRunner.roleEfforts.builder@codex".to_string()
        )
    );
    assert_eq!(at(mixed.path(), "builder", Some(" CODEX ")).0, "high");
    // The qualified key does not leak to another role, or to no runtime at all.
    assert_eq!(at(mixed.path(), "judge", Some("codex")).1, CODEX_DEFAULT_EFFORT_SOURCE);
    assert_eq!(at(mixed.path(), "builder", None).0, "medium");

    // Codex default only when nothing is configured at any tier; never for
    // another runtime (no `--effort` there, #8054) or an unknown one.
    let bare = tempfile::tempdir().unwrap();
    assert_eq!(
        at(bare.path(), "builder", Some("codex")),
        (CODEX_DEFAULT_EFFORT.to_string(), CODEX_DEFAULT_EFFORT_SOURCE.to_string())
    );
    assert_ne!(CODEX_DEFAULT_EFFORT, "none");
    for rt in [
        Some("claude"),
        Some("opencode"),
        Some("nope"),
        Some(" "),
        None,
    ] {
        assert_eq!(
            at(bare.path(), "builder", rt),
            (String::new(), UNSET_EFFORT_SOURCE.to_string()),
            "{rt:?} stays unset"
        );
    }

    // The global tier beats the Codex default.
    let global = tempfile::tempdir().unwrap();
    write_config(global.path(), r#"{"autonomous": {"roleRunner": {"effort": "low"}}}"#);
    assert_eq!(
        at(global.path(), "builder", Some("codex")),
        ("low".to_string(), "autonomous.roleRunner.effort".to_string())
    );

    // Malformed qualified keys and blank values are dropped, never fatal: the
    // role falls through to the per-role value, and the well-formed sibling holds.
    let bad = tempfile::tempdir().unwrap();
    write_config(
        bad.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {
            "builder": "medium", "builder@": "xhigh", "@codex": "xhigh",
            "a@b@c": "xhigh", "builder@codex": "  ", "judge@ghost": "low"}}}}"#,
    );
    let cfg = read_role_runner_config(bad.path());
    assert_eq!(
        cfg.role_efforts
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["builder", "judge@ghost"]
    );
    assert_eq!(at(bad.path(), "builder", Some("codex")).0, "medium");
    // A well-formed key naming an unknown runtime is kept and never matches.
    assert_eq!(at(bad.path(), "judge", Some("codex")).0, CODEX_DEFAULT_EFFORT);

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #14017, role-runner launch path: a Codex-admitted judge with no effort
/// anywhere gets the shipped default on the real argv, and a
/// `roleEfforts.judge@codex` entry beats a per-role one for it.
#[test]
#[serial]
fn test_invoke_passes_the_admitted_codex_runtime_to_the_effort_resolver() {
    let _env_guard = ClearedLoomRuntimeEnv::new();
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    for (extra, want) in [
        ("", CODEX_DEFAULT_EFFORT),
        (
            r#","autonomous":{"roleRunner":{"roleEfforts":{"judge":"low","judge@codex":"high"}}}"#,
            "high",
        ),
        (
            r#","autonomous":{"roleRunner":{"roleEfforts":{"judge":"low","judge@claude":"high"}}}"#,
            "low",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let marker = setup_codex_judge_fixture(root, extra);
        let ws = crate::write_scope_test_support::WritableRoot::register(root);
        let mut runner = ScriptRoleInvocationRunner::new(root.to_path_buf())
            .with_gh_bin(ws.gh.clone())
            .with_timeout(Duration::from_secs(5));
        assert_eq!(runner.invoke("judge", "/loom:judge"), RoleTickOutcome::Success, "{extra}");
        let argv = fs::read_to_string(&marker).expect("the adapter must have been spawned");
        assert!(
            argv.contains(&format!("--effort\n{want}\n")),
            "codex must launch with effort {want} for config {extra:?}; argv: {argv}"
        );
    }
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #8054: the parse contract itself — soft-fail shapes that must not
/// take the whole config (or the whole field) down with them, mirroring
/// `roleModels`.
#[test]
#[serial(loom_config_env)]
fn test_read_role_runner_config_effort_soft_fails() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    // Non-string / non-object values soft-fail the field, not the block: the
    // sibling `model` key in the same object must still parse.
    let malformed = tempfile::tempdir().unwrap();
    write_config(
        malformed.path(),
        r#"{"autonomous": {"roleRunner": {"model": "sonnet", "effort": 3, "roleEfforts": "low"}}}"#,
    );
    let cfg = read_role_runner_config(malformed.path());
    assert_eq!(cfg.effort, None, "a non-string effort is unset, not `3`");
    assert!(cfg.role_efforts.is_empty(), "a non-object roleEfforts is an empty map");
    assert_eq!(cfg.model.as_deref(), Some("sonnet"), "the sibling key must be unaffected");

    // Per-ENTRY soft-fail: one bad entry must not discard its well-formed
    // siblings (the contract `roleModels` set, and the reason `roleEfforts`
    // does not soft-fail the whole field).
    let mixed = tempfile::tempdir().unwrap();
    write_config(
        mixed.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {
                "curator": "low", "judge": 7, "guide": "  ", "": "high", "doctor": "medium"
            }}}}"#,
    );
    let cfg = read_role_runner_config(mixed.path());
    assert_eq!(cfg.role_efforts.get("curator").map(String::as_str), Some("low"));
    assert_eq!(cfg.role_efforts.get("doctor").map(String::as_str), Some("medium"));
    assert_eq!(
        cfg.role_efforts.len(),
        2,
        "bad entries dropped, good ones kept: {:?}",
        cfg.role_efforts
    );

    // Values are trimmed but NOT lower-cased and NOT validated — the runtime
    // owns the vocabulary, so a level it rejects must reach the CLI and fail
    // the tick loudly rather than be silently swallowed here.
    let opaque = tempfile::tempdir().unwrap();
    write_config(
        opaque.path(),
        r#"{"autonomous": {"roleRunner": {"effort": " XHIGH ", "roleEfforts": {"judge": "not-a-level"}}}}"#,
    );
    let cfg = read_role_runner_config(opaque.path());
    assert_eq!(cfg.effort.as_deref(), Some("XHIGH"));
    assert_eq!(cfg.role_efforts.get("judge").map(String::as_str), Some("not-a-level"));

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #8054, the no-regression criterion: with nothing configured anywhere,
/// the spawned argv must be byte-identical to the pre-#8054 argv — **no
/// `--effort` token at all**, so the runtime CLI's own session-default effort
/// survives end-to-end on all of today's workspaces.
#[test]
#[serial(loom_config_env)]
fn test_invoke_omits_effort_entirely_when_nothing_is_configured() {
    test_invoke_omits_effort_entirely_when_nothing_is_configured_body();
}

#[serial]
fn test_invoke_omits_effort_entirely_when_nothing_is_configured_body() {
    // #9360: "nothing configured anywhere" includes the environment. An ambient
    // native pin (`LOOM_RUNTIME=opencode` on a dispatch worker's agent session)
    // puts `resolve_dispatch_model` on its no-default native branch, so the
    // `--model` pin asserted below disappears and the test fails for a reason
    // that has nothing to do with `--effort`.
    let _runtime_env = ClearedLoomRuntimeEnv::new();
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    let tmp = tempfile::tempdir().unwrap();
    let script =
        write_fake_script(tmp.path(), "fake-spawn.sh", "printf '%s\\n' \"$@\" > argv.txt; exit 0");
    let ws = crate::write_scope_test_support::WritableRoot::register(tmp.path());
    let mut runner = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script);
    assert_eq!(runner.invoke("curator", "/loom:curator"), RoleTickOutcome::Success);
    let argv = fs::read_to_string(tmp.path().join("argv.txt")).unwrap();
    let args: Vec<&str> = argv.lines().collect();
    assert!(
        !args.contains(&"--effort"),
        "an unconfigured workspace must emit NO --effort token; argv: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.is_empty()),
        "and certainly never an empty value: {args:?}"
    );
    // The pre-#8054 argv shape, positionally: the model value is immediately
    // followed by the permissions flag, with nothing wedged between them.
    let model_idx = args
        .iter()
        .position(|a| *a == "--model")
        .expect("--model must still be pinned");
    assert_eq!(
        args[model_idx + 2],
        "--dangerously-skip-permissions",
        "nothing may be inserted between the model pin and the permissions flag: {args:?}"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #8054: a configured global `effort` reaches the real argv, positioned
/// immediately after `--model` — the same positional contract the
/// sweep-dispatch path documents (`-p`, `--model`, `--effort`,
/// `--dangerously-skip-permissions`).
#[test]
#[serial(loom_config_env)]
fn test_invoke_emits_configured_effort_immediately_after_model() {
    test_invoke_emits_configured_effort_immediately_after_model_body();
}

#[serial]
fn test_invoke_emits_configured_effort_immediately_after_model_body() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    let tmp = tempfile::tempdir().unwrap();
    write_config(
        tmp.path(),
        r#"{"autonomous": {"roleRunner": {"enabled": true, "model": "sonnet", "effort": "low"}}}"#,
    );
    let script =
        write_fake_script(tmp.path(), "fake-spawn.sh", "printf '%s\\n' \"$@\" > argv.txt; exit 0");
    let ws = crate::write_scope_test_support::WritableRoot::register(tmp.path());
    let mut runner = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script);
    assert_eq!(runner.invoke("curator", "/loom:curator"), RoleTickOutcome::Success);
    let argv = fs::read_to_string(tmp.path().join("argv.txt")).unwrap();
    let args: Vec<&str> = argv.lines().collect();
    assert_eq!(
        args[..5],
        ["-p", "/loom:curator", "--model", "sonnet", "--effort"],
        "argv order must match the dispatch path's contract; argv: {args:?}"
    );
    assert_eq!(args[5], "low");
    assert_eq!(args[6], "--dangerously-skip-permissions");

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #8054: end-to-end, a `roleEfforts.<role>` override reaches that role's
/// actual `--effort` argv while a peer role (no override) still gets the global
/// `autonomous.roleRunner.effort` — the argv-level proof of the per-role tier,
/// mirroring `test_invoke_per_role_model_override_reaches_argv`.
#[test]
#[serial(loom_config_env)]
fn test_invoke_per_role_effort_override_reaches_argv() {
    test_invoke_per_role_effort_override_reaches_argv_body();
}

#[serial]
fn test_invoke_per_role_effort_override_reaches_argv_body() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    let tmp = tempfile::tempdir().unwrap();
    write_config(
        tmp.path(),
        r#"{"autonomous": {"roleRunner": {
                "enabled": true,
                "effort": "medium",
                "roleEfforts": {"curator": "low"}
            }}}"#,
    );
    let script = write_fake_script(
        tmp.path(),
        "fake-spawn.sh",
        "printf '%s\\n' \"$@\" > argv-last.txt; exit 0",
    );

    let ws = crate::write_scope_test_support::WritableRoot::register(tmp.path());
    let mut curator = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script.clone());
    assert_eq!(curator.invoke("curator", "/loom:curator"), RoleTickOutcome::Success);
    let curator_argv = fs::read_to_string(tmp.path().join("argv-last.txt")).unwrap();
    assert!(
        curator_argv.contains("--effort\nlow\n"),
        "curator must get its per-role effort; argv: {curator_argv}"
    );

    let mut judge = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script);
    assert_eq!(judge.invoke("judge", "/loom:judge"), RoleTickOutcome::Success);
    let judge_argv = fs::read_to_string(tmp.path().join("argv-last.txt")).unwrap();
    assert!(
        judge_argv.contains("--effort\nmedium\n"),
        "judge must keep the global effort; argv: {judge_argv}"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

/// Issue #8054: the per-role log header reports the resolved effort and the
/// tier that supplied it, alongside the pre-existing model fields — the surface
/// the transcript-side cost telemetry (#8052/#8059) attributes a tick's spend
/// to. Cover both the configured service tier and the original unset shape.
#[test]
fn test_role_log_header_reports_configured_values_with_sources() {
    use crate::role_runner::model_resolution::role_log_header;

    let set = role_log_header(
        "2026-09-17T00:00:00+00:00",
        "curator",
        "haiku",
        "autonomous.roleRunner.roleModels.curator",
        "low",
        "autonomous.roleRunner.roleEfforts.curator",
        Some(("flex", "autonomous.roleRunner.serviceTier")),
    );
    assert_eq!(
        set,
        "==== loom-daemon role_runner: 2026-09-17T00:00:00+00:00 role=curator model=haiku \
         (source=autonomous.roleRunner.roleModels.curator) effort=low \
         (source=autonomous.roleRunner.roleEfforts.curator) \
         service_tier=flex (source=autonomous.roleRunner.serviceTier) ===="
    );

    // Unset effort renders as a NAME, not as `effort=` followed by nothing —
    // the same `<runtime CLI default>` placecard the model field already uses
    // for its own pass-through, for the same reason.
    let unset = role_log_header(
        "2026-09-17T00:00:00+00:00",
        "curator",
        "sonnet",
        "default",
        "",
        UNSET_EFFORT_SOURCE,
        None,
    );
    assert_eq!(
        unset,
        "==== loom-daemon role_runner: 2026-09-17T00:00:00+00:00 role=curator model=sonnet \
         (source=default) effort=<runtime CLI default> (source=unset) ===="
    );
}

/// Issue #8054: the header is actually written to `role-<role>.log` by a real
/// invocation — the unit test above pins the format, this pins the wiring (the
/// log file is the only artifact an operator inspects on a live host).
#[test]
#[serial(loom_config_env)]
fn test_invoke_writes_resolved_effort_into_the_role_log_header() {
    test_invoke_writes_resolved_effort_into_the_role_log_header_body();
}

#[serial]
fn test_invoke_writes_resolved_effort_into_the_role_log_header_body() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");

    let tmp = tempfile::tempdir().unwrap();
    write_config(
        tmp.path(),
        r#"{"autonomous": {"roleRunner": {"enabled": true, "roleEfforts": {"curator": "low"}}}}"#,
    );
    let script = write_fake_script(tmp.path(), "fake-spawn.sh", "exit 0");
    let ws = crate::write_scope_test_support::WritableRoot::register(tmp.path());
    let mut runner = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script.clone());
    assert_eq!(runner.invoke("curator", "/loom:curator"), RoleTickOutcome::Success);
    let log = fs::read_to_string(tmp.path().join(".loom/logs/role-curator.log")).unwrap();
    assert!(
        log.contains("effort=low (source=autonomous.roleRunner.roleEfforts.curator)"),
        "role-curator.log header must attribute the effort to its tier: {log}"
    );

    // A role with no entry at any tier records the unset rendering instead.
    let mut judge = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script);
    assert_eq!(judge.invoke("judge", "/loom:judge"), RoleTickOutcome::Success);
    let judge_log = fs::read_to_string(tmp.path().join(".loom/logs/role-judge.log")).unwrap();
    assert!(
        judge_log.contains("effort=<runtime CLI default> (source=unset)"),
        "an unconfigured role's header must say so by name: {judge_log}"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}

#[test]
#[serial(loom_config_env)]
fn autonomous_role_overrides_interactive_parent_origin() {
    autonomous_role_overrides_interactive_parent_origin_body();
}

#[serial]
fn autonomous_role_overrides_interactive_parent_origin_body() {
    let old = std::env::var_os(crate::provenance::origin::ENV);
    std::env::set_var(crate::provenance::origin::ENV, "interactive");
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_script(
        tmp.path(),
        "origin-spawn.sh",
        "printf '%s' \"$LOOM_WORK_ORIGIN\" > origin.txt",
    );
    let ws = crate::write_scope_test_support::WritableRoot::register(tmp.path());
    let mut runner = ScriptRoleInvocationRunner::new(tmp.path().to_path_buf())
        .with_gh_bin(ws.gh.clone())
        .with_spawn_bin(script);
    let result = runner.invoke("doctor", "/loom:doctor");
    if let Some(old) = old {
        std::env::set_var(crate::provenance::origin::ENV, old);
    } else {
        std::env::remove_var(crate::provenance::origin::ENV);
    }
    assert_eq!(result, RoleTickOutcome::Success);
    assert_eq!(fs::read_to_string(tmp.path().join("origin.txt")).unwrap(), "autonomous");
}

/// Issue #14454: `serviceTier` / `roleServiceTiers` parse with `roleEfforts`'s
/// contract and resolve `<role>@<runtime>` > `<role>` > global > unset.
#[test]
#[serial(loom_config_env)]
fn test_resolve_role_runner_service_tier_precedence_and_unset() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let at = |root: &Path, role: &str, rt: Option<&str>| {
        resolve_role_runner_service_tier_for_runtime(root, role, rt)
    };
    let src = |k: &str| format!("autonomous.roleRunner.{k}");

    // Unset at every tier resolves to nothing: no export, not even for Codex.
    let none = tempfile::tempdir().unwrap();
    write_config(none.path(), r#"{"autonomous": {"roleRunner": {"effort": "low"}}}"#);
    assert_eq!(at(none.path(), "builder", Some("codex")), None);
    assert_eq!(at(none.path(), "builder", None), None);

    let full = tempfile::tempdir().unwrap();
    write_config(
        full.path(),
        r#"{"autonomous": {"roleRunner": {"serviceTier": " flex ",
            "roleServiceTiers": {"Builder": "default", " Builder@Codex ": "priority"}}}}"#,
    );
    assert_eq!(
        at(full.path(), "builder", Some("codex")),
        Some(("priority".into(), src("roleServiceTiers.builder@codex")))
    );
    assert_eq!(at(full.path(), "builder", Some(" CODEX ")).unwrap().0, "priority");
    assert_eq!(
        at(full.path(), "builder", Some("claude")),
        Some(("default".into(), src("roleServiceTiers.builder")))
    );
    assert_eq!(
        at(full.path(), "builder", None),
        Some(("default".into(), src("roleServiceTiers.builder")))
    );
    assert_eq!(
        at(full.path(), "judge", Some("codex")),
        Some(("flex".into(), src("serviceTier")))
    );

    // Malformed keys and blank values drop per entry; siblings and the global hold.
    let bad = tempfile::tempdir().unwrap();
    write_config(
        bad.path(),
        r#"{"autonomous": {"roleRunner": {"serviceTier": "  ",
            "roleServiceTiers": {"builder": "fast", "builder@": "x", "@codex": "x",
            "a@b@c": "x", "judge": "  ", "doctor": 7, "curator@ghost": "slow"}}}}"#,
    );
    let cfg = read_role_runner_config(bad.path());
    assert_eq!(cfg.service_tier, None);
    assert_eq!(
        cfg.role_service_tiers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["builder", "curator@ghost"]
    );
    assert_eq!(at(bad.path(), "judge", Some("codex")), None);

    // A non-object map soft-fails to empty.
    let odd = tempfile::tempdir().unwrap();
    write_config(
        odd.path(),
        r#"{"autonomous": {"roleRunner": {"roleServiceTiers": "priority"}}}"#,
    );
    assert!(read_role_runner_config(odd.path())
        .role_service_tiers
        .is_empty());
}

// ===================================================================
// Launch-time effort reconciliation against native profiles (#14963)
// ===================================================================

/// Issue #14963: `resolve_role_runner_effort_for_launch` drops an
/// **unqualified** effort (`roleEfforts.<role>` or the global
/// `roleRunner.effort`) that the native model profile the launch will select
/// does not allow, while a runtime-qualified pin, an allowed value, a profile
/// without an `allowedEfforts` vocabulary, an unknown profile and every
/// non-native runtime keep the resolved effort verbatim.
///
/// NOTE: `#[serial(loom_config_env)]` + the emptied private-defaults env for
/// the same reason `test_resolve_role_runner_effort_precedence_chain` needs
/// them — both the role-runner keys and the profile definitions are read from
/// the full effective config, so a machine-level `defaults.json` on the host
/// running the suite would otherwise leak in. `LOOM_MODEL_PROFILE` is
/// save/cleared/restored because the profile fallback reads it.
#[test]
#[serial(loom_config_env)]
fn test_launch_effort_reconciles_unqualified_effort_with_native_profile() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let saved_profile = std::env::var_os("LOOM_MODEL_PROFILE");
    std::env::remove_var("LOOM_MODEL_PROFILE");
    let launch = |root: &Path, role: &str, rt: Option<&str>, profile: Option<&str>| {
        resolve_role_runner_effort_for_launch(root, role, rt, profile, None)
    };

    // The reported incident, verbatim: a bare `roleEfforts.builder` meant for
    // the Claude and Codex picks meeting the bundled zai-flash profile
    // (allowedEfforts low/high/max) on an OpenCode draw. The effort is dropped
    // (the profile's own `effort` launches) instead of the launch being
    // refused at profile_selection, and the source label names the drop.
    let bare = tempfile::tempdir().unwrap();
    write_config(
        bare.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}}}"#,
    );
    assert_eq!(
        launch(bare.path(), "builder", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleEfforts.builder (profile default for opencode:zai-flash)"
                .to_string(),
        ),
        "an unqualified effort the native profile disallows is dropped, not refused"
    );
    // The same bare value on a non-native runtime is forwarded untouched.
    assert_eq!(
        launch(bare.path(), "builder", Some("claude"), None),
        ("medium".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string(),),
        "a Claude launch keeps the bare role effort verbatim"
    );

    // The global `roleRunner.effort` tier is unqualified too — same drop.
    let global = tempfile::tempdir().unwrap();
    write_config(global.path(), r#"{"autonomous": {"roleRunner": {"effort": "medium"}}}"#);
    assert_eq!(
        launch(global.path(), "builder", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.effort (profile default for opencode:zai-flash)".to_string(),
        ),
        "the global effort tier reconciles exactly like the bare role tier"
    );

    // A runtime-qualified pin is an explicit statement of intent about that
    // runtime: forwarded verbatim even when the profile disallows it, so
    // `worker_spawn::profiles::select` still refuses it loudly (exit 78).
    let qualified = tempfile::tempdir().unwrap();
    write_config(
        qualified.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder@opencode": "medium"}}}}"#,
    );
    assert_eq!(
        launch(qualified.path(), "builder", Some("opencode"), None),
        (
            "medium".to_string(),
            "autonomous.roleRunner.roleEfforts.builder@opencode".to_string(),
        ),
        "a runtime-qualified pin is never silently dropped"
    );

    // An unqualified effort the profile DOES allow is kept and forwarded.
    let allowed = tempfile::tempdir().unwrap();
    write_config(
        allowed.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "high"}}}}"#,
    );
    assert_eq!(
        launch(allowed.path(), "builder", Some("opencode"), None),
        ("high".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string(),),
        "an allowed unqualified effort keeps the documented override behaviour"
    );

    // A profile whose `allowedEfforts` is empty/absent expresses no
    // vocabulary: the unqualified effort is kept for it too.
    let open = tempfile::tempdir().unwrap();
    write_config(
        open.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}},
             "runtimes": {"modelProfiles": {"open": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"}
             }}}}"#,
    );
    assert_eq!(
        launch(open.path(), "builder", Some("opencode"), Some("open")),
        ("medium".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string(),),
        "a profile without an allowedEfforts vocabulary keeps the effort"
    );

    // The preference tap's own modelProfile names the judged profile.
    let strict = tempfile::tempdir().unwrap();
    write_config(
        strict.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}},
             "runtimes": {"modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"},
                "allowedEfforts": ["low", "high", "max"]
             }}}}"#,
    );
    assert_eq!(
        launch(strict.path(), "builder", Some("opencode"), Some("strict")),
        (
            String::new(),
            "autonomous.roleRunner.roleEfforts.builder (profile default for opencode:strict)"
                .to_string(),
        ),
        "the tap's modelProfile is the profile the effort is judged against"
    );
    // A value that profile allows is kept.
    write_config(
        strict.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "low"}}},
             "runtimes": {"modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"},
                "allowedEfforts": ["low", "high", "max"]
             }}}}"#,
    );
    assert_eq!(
        launch(strict.path(), "builder", Some("opencode"), Some("strict")),
        ("low".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string(),)
    );

    // `LOOM_MODEL_PROFILE` names the profile a bare tap is judged against.
    let env_pinned = tempfile::tempdir().unwrap();
    write_config(
        env_pinned.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}},
             "runtimes": {"modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"},
                "allowedEfforts": ["low", "high", "max"]
             }}}}"#,
    );
    std::env::set_var("LOOM_MODEL_PROFILE", "strict");
    assert_eq!(
        launch(env_pinned.path(), "builder", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleEfforts.builder (profile default for opencode:strict)"
                .to_string(),
        ),
        "LOOM_MODEL_PROFILE picks the judged profile for a bare tap"
    );
    std::env::remove_var("LOOM_MODEL_PROFILE");

    // `runtimes.defaultModelProfile` does the same when the env is unset.
    let defaulted = tempfile::tempdir().unwrap();
    write_config(
        defaulted.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}},
             "runtimes": {"defaultModelProfile": "strict", "modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"},
                "allowedEfforts": ["low", "high", "max"]
             }}}}"#,
    );
    assert_eq!(
        launch(defaulted.path(), "builder", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleEfforts.builder (profile default for opencode:strict)"
                .to_string(),
        ),
        "runtimes.defaultModelProfile picks the judged profile for a bare tap"
    );

    // An unknown profile is left to the launch's own fail-closed diagnostic
    // (`profiles::select` reports it), never judged — the effort survives.
    let unknown = tempfile::tempdir().unwrap();
    write_config(
        unknown.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}}}"#,
    );
    assert_eq!(
        launch(unknown.path(), "builder", Some("opencode"), Some("nope")),
        ("medium".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string(),),
        "an unknown profile is untouched here; select refuses it at launch"
    );

    // Unset stays byte-identical: nothing configured, nothing dropped, and
    // the Codex default is never reconciled (Codex is not native anyway).
    let unset = tempfile::tempdir().unwrap();
    assert_eq!(
        launch(unset.path(), "builder", Some("opencode"), None),
        (String::new(), UNSET_EFFORT_SOURCE.to_string())
    );
    assert_eq!(
        launch(unset.path(), "builder", Some("codex"), None),
        (CODEX_DEFAULT_EFFORT.to_string(), CODEX_DEFAULT_EFFORT_SOURCE.to_string())
    );

    // Issue #15205: a qualified `provider/model` pin on a bare native pick is
    // honoured by `select` before any profile lookup — effort included — so
    // the unqualified `roleEfforts` value (`medium`, which zai-flash
    // disallows) is kept rather than dropped.
    let pinned = tempfile::tempdir().unwrap();
    write_config(
        pinned.path(),
        r#"{"autonomous": {"roleRunner": {"roleEfforts": {"builder": "medium"}}}}"#,
    );
    let launch_with_model = |model: Option<&str>, profile: Option<&str>| {
        resolve_role_runner_effort_for_launch(
            pinned.path(),
            "builder",
            Some("opencode"),
            profile,
            model,
        )
    };
    let kept = ("medium".to_string(), "autonomous.roleRunner.roleEfforts.builder".to_string());
    assert_eq!(
        launch_with_model(Some("google/gemini-2.5-pro"), None),
        kept,
        "a qualified pin with no explicit profile keeps the unqualified effort"
    );
    let dropped = (
        String::new(),
        "autonomous.roleRunner.roleEfforts.builder (profile default for opencode:zai-flash)"
            .to_string(),
    );
    assert_eq!(
        launch_with_model(Some("google/gemini-2.5-pro"), Some("zai-flash")),
        dropped,
        "an explicit tap profile still judges the effort even with a qualified model"
    );
    assert_eq!(
        launch_with_model(Some("glm-5.3"), None),
        dropped,
        "a bare model falls through to the profile judgment"
    );
    assert_eq!(
        launch_with_model(Some("google/"), None),
        dropped,
        "a malformed qualified model falls through to the profile judgment"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    if let Some(v) = saved_profile {
        std::env::set_var("LOOM_MODEL_PROFILE", v);
    }
}

// ===================================================================
// Launch-time model reconciliation against native profiles (#14962)
// ===================================================================

/// Issue #14962: `resolve_role_runner_model_for_launch` drops a
/// **configured-tier** model (`roleModels.<role>`, `roleRunner.model`,
/// `autonomous.model`) that differs from the native model profile the launch
/// will select, while the shipped default, the CLI-default sentinel, an
/// allowed value, an unknown profile and every non-native runtime keep the
/// resolved model verbatim (the launch sites forward a drawn pin untouched,
/// outside this resolver).
///
/// NOTE: `#[serial(loom_config_env)]` + the emptied private-defaults env for
/// the same reason the #14963 effort test needs them — both the role-runner
/// keys and the profile definitions are read from the full effective config,
/// so a machine-level `defaults.json` on the host running the suite would
/// otherwise leak in. `LOOM_MODEL_PROFILE` is save/clear/restored because the
/// profile fallback reads it.
#[test]
#[serial(loom_config_env)]
fn test_launch_model_reconciles_configured_tier_with_native_profile() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let saved_profile = std::env::var_os("LOOM_MODEL_PROFILE");
    std::env::remove_var("LOOM_MODEL_PROFILE");
    let launch = |root: &Path, role: &str, rt: Option<&str>, profile: Option<&str>| {
        resolve_role_runner_model_for_launch(root, role, rt, profile)
    };

    // The reported incident, verbatim: a `roleModels.judge = "opus"` meant for
    // the Claude picks meeting the bundled zai-flash profile (model glm-5.3)
    // on an OpenCode profile draw. `opus` reaches the alias ladder first
    // (#3982), so the compared value is `claude-opus-5`; either way it differs
    // from the profile's model, and the pin is dropped (the profile's own
    // model launches) instead of the launch being refused at
    // profile_selection, with the source label naming the drop.
    let bare = tempfile::tempdir().unwrap();
    write_config(
        bare.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "opus"}}}}"#,
    );
    assert_eq!(
        launch(bare.path(), "judge", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (profile model for opencode:zai-flash)"
                .to_string(),
        ),
        "a configured tier the native profile's model differs from is dropped, not refused"
    );
    // The same pin on a non-native runtime is forwarded untouched — Claude
    // launches with the alias-resolved pin, and Codex keeps #5028's
    // `model_runtime_mismatch` refusal at the launch site.
    assert_eq!(
        launch(bare.path(), "judge", Some("claude"), None),
        (
            "claude-opus-5".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "a Claude launch keeps the configured model verbatim"
    );
    assert_eq!(
        launch(bare.path(), "judge", Some("codex"), None),
        (
            "claude-opus-5".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "a Codex launch keeps the pin so the mismatch refusal still fires"
    );

    // The global `roleRunner.model` tier reconciles exactly the same way.
    let global = tempfile::tempdir().unwrap();
    write_config(global.path(), r#"{"autonomous": {"roleRunner": {"model": "opus"}}}"#);
    assert_eq!(
        launch(global.path(), "judge", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.model (profile model for opencode:zai-flash)".to_string(),
        ),
        "the role-runner global model tier reconciles like the per-role tier"
    );

    // The shared `autonomous.model` tier does too.
    let shared = tempfile::tempdir().unwrap();
    write_config(shared.path(), r#"{"autonomous": {"model": "opus"}}"#);
    assert_eq!(
        launch(shared.path(), "judge", Some("opencode"), None),
        (
            String::new(),
            "autonomous.model (profile model for opencode:zai-flash)".to_string(),
        ),
        "the shared autonomous.model tier reconciles like the per-role tier"
    );

    // A configured model equal to the profile's own model is kept (a no-op:
    // `profiles::select` accepts `--model` that literally matches).
    let matching = tempfile::tempdir().unwrap();
    write_config(
        matching.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "glm-5.3-flash"}}}}"#,
    );
    assert_eq!(
        launch(matching.path(), "judge", Some("opencode"), None),
        (
            "glm-5.3-flash".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "the profile's own model is forwarded verbatim"
    );

    // The preference tap's own modelProfile names the judged profile.
    let strict = tempfile::tempdir().unwrap();
    write_config(
        strict.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "opus"}}},
             "runtimes": {"modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"}
             }}}}"#,
    );
    assert_eq!(
        launch(strict.path(), "judge", Some("opencode"), Some("strict")),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (profile model for opencode:strict)"
                .to_string(),
        ),
        "the tap's modelProfile is the profile the model is judged against"
    );

    // `runtimes.defaultModelProfile` names it for a bare tap too.
    let defaulted = tempfile::tempdir().unwrap();
    write_config(
        defaulted.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "opus"}}},
             "runtimes": {"defaultModelProfile": "strict", "modelProfiles": {"strict": {
                "model": "glm-5.3", "providers": {"opencode": "zai-coding-plan"}
             }}}}"#,
    );
    assert_eq!(
        launch(defaulted.path(), "judge", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (profile model for opencode:strict)"
                .to_string(),
        ),
        "runtimes.defaultModelProfile picks the judged profile for a bare tap"
    );

    // A qualified `provider/model` configured tier is the documented native
    // shape (configuring-resources.md): with no profile requested, `select`
    // honours it verbatim before any profile lookup, so it must be kept — not
    // dropped for the fallback profile's model (which would also swap the
    // credentials the launch needs).
    let qualified = tempfile::tempdir().unwrap();
    write_config(
        qualified.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "google/gemini-2.5-pro"}}}}"#,
    );
    assert_eq!(
        launch(qualified.path(), "judge", Some("opencode"), None),
        (
            "google/gemini-2.5-pro".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "a qualified pin on a bare native pick is forwarded verbatim"
    );
    // ...but once the tap names a profile, `select` compares the full string
    // against that profile's model, so the differing qualified pin is dropped.
    assert_eq!(
        launch(qualified.path(), "judge", Some("opencode"), Some("zai-flash")),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (profile model for opencode:zai-flash)"
                .to_string(),
        ),
        "a qualified pin that differs from an explicitly requested profile is dropped"
    );

    // An unknown profile is left to the launch's own fail-closed diagnostic
    // (`profiles::select` reports it), never judged — the model survives.
    let unknown = tempfile::tempdir().unwrap();
    write_config(
        unknown.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "opus"}}}}"#,
    );
    assert_eq!(
        launch(unknown.path(), "judge", Some("opencode"), Some("nope")),
        (
            "claude-opus-5".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "an unknown profile is untouched here; select refuses it at launch"
    );

    // The shipped default tier is not this resolver's to touch: it is never
    // operator-configured, and the launch sites' follow-up
    // `reconcile_unpinned_model_with_runtime` (#7894) already drops it for a
    // native runtime.
    let unpinned = tempfile::tempdir().unwrap();
    assert_eq!(
        launch(unpinned.path(), "judge", Some("opencode"), None),
        (sweep_registry::DEFAULT_DISPATCH_MODEL.to_string(), "default".to_string()),
        "the shipped default passes through for the #7894 reconciliation"
    );

    // The CLI-default pass-through sentinel (#7894) is already an empty model
    // — nothing to drop, and the source keeps naming the requesting tier.
    let sentinel = tempfile::tempdir().unwrap();
    write_config(
        sentinel.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "default"}}}}"#,
    );
    assert_eq!(
        launch(sentinel.path(), "judge", Some("opencode"), None),
        (
            String::new(),
            "autonomous.roleRunner.roleModels.judge (CLI default)".to_string(),
        ),
        "the CLI-default sentinel resolves unchanged"
    );

    // No runtime known (a hermetic fixture shape): nothing to reconcile.
    let no_runtime = tempfile::tempdir().unwrap();
    write_config(
        no_runtime.path(),
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "opus"}}}}"#,
    );
    assert_eq!(
        launch(no_runtime.path(), "judge", None, None),
        (
            "claude-opus-5".to_string(),
            "autonomous.roleRunner.roleModels.judge".to_string(),
        ),
        "an unknown runtime leaves the resolution untouched"
    );

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    if let Some(v) = saved_profile {
        std::env::set_var("LOOM_MODEL_PROFILE", v);
    }
}

/// #17558: the model and effort a new role launch resolves follow the burst
/// overlay — per-repo fleet < burst < host-local — and the baseline again
/// once it ends. A launch resolves them once, at its start, so a run that
/// straddles a transition keeps what it resolved.
#[test]
#[serial(loom_config_env)]
fn test_the_burst_overlay_decides_the_model_and_effort_of_new_work() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let root = tempfile::tempdir().unwrap();
    let tier = |rel: &str, body: &str| {
        let path = root.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    tier(
        ".loom-local/fleet-repo.json",
        r#"{"autonomous": {"roleRunner": {"model": "fleet-model", "roleModels": {"judge": "fleet-judge"},
            "effort": "low"}}}"#,
    );
    let _scope = crate::fleet_burst::overlay::TestScope::new(root.path());
    let overlay = crate::fleet_burst::overlay::BurstState {
        interval: "20261221T090000Z-1".into(),
        until: chrono::Utc::now() + chrono::Duration::hours(1),
        overlay: serde_json::json!({"autonomous": {"roleRunner": {
            "model": "burst-model", "roleModels": {"judge": "burst-judge"},
            "effort": "high", "roleEfforts": {"judge": "burst-effort"}
        }}}),
    };
    let baseline = (
        resolve_role_runner_model(root.path(), "judge"),
        resolve_role_runner_model(root.path(), "curator"),
        resolve_role_runner_effort(root.path(), "judge"),
    );
    assert_eq!((baseline.0).0, "fleet-judge");
    assert_eq!((baseline.1).0, "fleet-model");
    assert_eq!((baseline.2).0, "low");

    assert!(crate::fleet_burst::overlay::apply(root.path(), Some(overlay)));
    assert_eq!(resolve_role_runner_model(root.path(), "judge").0, "burst-judge");
    assert_eq!(resolve_role_runner_model(root.path(), "curator").0, "burst-model");
    assert_eq!(resolve_role_runner_effort(root.path(), "judge").0, "burst-effort");
    assert_eq!(resolve_role_runner_effort(root.path(), "curator").0, "high");

    // The host's own pin of one role beats the burst; the rest is the burst's.
    tier(
        ".loom-local/local.json",
        r#"{"autonomous": {"roleRunner": {"roleModels": {"judge": "local-judge"}}}}"#,
    );
    assert_eq!(resolve_role_runner_model(root.path(), "judge").0, "local-judge");
    assert_eq!(resolve_role_runner_model(root.path(), "curator").0, "burst-model");
    assert_eq!(resolve_role_runner_effort(root.path(), "judge").0, "burst-effort");

    // The burst ends: the baseline, under the host's pin.
    assert!(crate::fleet_burst::overlay::apply(root.path(), None));
    assert_eq!(resolve_role_runner_model(root.path(), "judge").0, "local-judge");
    assert_eq!(resolve_role_runner_model(root.path(), "curator").0, "fleet-model");
    assert_eq!(resolve_role_runner_effort(root.path(), "judge").0, "low");

    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
}
