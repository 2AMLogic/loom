//! Owned Rust launch/tool contracts. Real provider canaries are separate evidence.
#[allow(dead_code)]
mod common;

use loom_daemon::{
    observability::{lifecycle, queue::DurableQueue},
    telemetry::{
        trace::{store::TraceStore, SpanName, SpanStatus, TraceContext},
        TelemetryRecord,
    },
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

#[path = "support/worker_cli.rs"]
mod worker_cli;
use worker_cli::fixture;

fn root() -> tempfile::TempDir {
    common::stub_gh_bin_in_process();
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".loom")).unwrap();
    fs::write(dir.path().join(".loom/config.json"), json!({"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}).to_string()).unwrap();
    dir
}
fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    common::deny_real_gh(&mut cmd);
    cmd.current_dir(root)
        .env("LOOM_WORKSPACE", root)
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("LOOM_SHARED_API_KEYS_DIR", "")
        .env_remove("LOOM_ROLE")
        .env_remove("LOOM_MODEL")
        .env_remove("LOOM_MODEL_PROFILE")
        .env("LOOM_OBSERVABILITY_ENABLED", "true")
        .env("LOOM_OBSERVABILITY_EXPORTER", "otlp")
        .env("LOOM_OBSERVABILITY_ENDPOINT", "http://127.0.0.1:4318")
        .env("LOOM_PI_BIN", fixture())
        .env("LOOM_OPENCODE_BIN", fixture())
        .env("FIXTURE_VERSION", "1.18.31")
        .env("FIXTURE_PRINT_ENV", "LOOM_TRACEPARENT,LOOM_TRACE_CONTEXT_FILE")
        .env(
            "LOOM_NATIVE_GUARD_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
        );
    cmd
}
fn spans(root: &Path) -> Vec<loom_daemon::telemetry::trace::SpanRecord> {
    let queue = DurableQueue::open(root.join("queue.jsonl"), 1000);
    lifecycle::backfill(root, &queue);
    queue
        .peek_batch(1000)
        .into_iter()
        .filter_map(|e| match e.record {
            TelemetryRecord::Span(span) => Some(span),
            _ => None,
        })
        .collect()
}

#[test]
fn failed_spawn_completes_and_retires_the_prepared_root() {
    let dir = root();
    let root = dir.path();
    let execution = "missing-executable";
    let mut cmd = Command::new(root.join("does-not-exist"));
    loom_daemon::observability::tracing::prepare_child(
        &mut cmd,
        root,
        execution,
        &Default::default(),
    );
    assert!(TraceStore::new(root).path(root, execution).exists());
    let error = lifecycle::spawn_child(&mut cmd, root, execution).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    let records = spans(root);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].name, SpanName::Sweep);
    assert_eq!(records[0].status, SpanStatus::Error);
    assert_eq!(records[0].attributes["loom.result"], "spawn_failed");
    assert!(!TraceStore::new(root).path(root, execution).exists());
}

fn git_repo_with_origin(root: &Path, origin: &str) {
    for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
}

fn issue_sweeps(
    root: &Path,
    executions: &[&str],
    issue: u32,
) -> Vec<loom_daemon::telemetry::trace::SpanRecord> {
    let mut sweeps = Vec::new();
    for execution in executions {
        let mut cmd = Command::new(root.join("does-not-exist"));
        loom_daemon::observability::tracing::prepare_child(
            &mut cmd,
            root,
            execution,
            &loom_daemon::observability::lifecycle::StepKeys::issue(Some(issue)),
        );
        lifecycle::spawn_child(&mut cmd, root, execution).unwrap_err();
        sweeps.extend(
            spans(root).into_iter().filter(|s| {
                s.name == SpanName::Sweep && s.attributes["loom.sweep_id"] == *execution
            }),
        );
        // The drained execution retires instead of leaking its context.
        assert!(!TraceStore::new(root).path(root, execution).exists());
    }
    sweeps
}

#[test]
fn issue_execution_is_its_own_root_and_still_retires() {
    let dir = root();
    let root = dir.path();
    git_repo_with_origin(root, "git@github.com:RJWalters/Loom.git");
    loom_daemon::telemetry::repo_identity::seed(
        "RJWalters/Loom",
        loom_daemon::telemetry::repo_identity::parse("1073994527 rjwalters/loom"),
    );
    let sweeps = issue_sweeps(root, &["issue-attempt-1", "issue-attempt-2"], 9038);
    assert_eq!(sweeps.len(), 2);
    for sweep in &sweeps {
        assert_eq!(sweep.parent_span_id, None);
        assert_eq!(sweep.attributes["loom.issue"], "9038");
        assert_eq!(sweep.attributes["loom.repo"], "rjwalters/loom");
        for key in ["loom.story_id", "loom.story", "loom.story.key_version"] {
            assert!(!sweep.attributes.contains_key(key), "{key} must be absent");
        }
    }
    assert_ne!(sweeps[0].context.trace_id, sweeps[1].context.trace_id);
    assert_ne!(sweeps[0].context.span_id, sweeps[1].context.span_id);
}

/// #10637: a sweep's `loom.repo` is GitHub's spelling of the repo (the one
/// `loom.dispatch.*` carries), not the origin's, and never lowercased.
#[test]
fn issue_sweep_names_its_repo_as_github_spells_it() {
    let dir = root();
    let root = dir.path();
    git_repo_with_origin(root, "git@github.com:twoam-fixture/story-case.git");
    loom_daemon::telemetry::repo_identity::seed(
        "twoam-fixture/story-case",
        loom_daemon::telemetry::repo_identity::parse("4242 TwoAM-Fixture/Story-Case"),
    );
    let sweeps = issue_sweeps(root, &["case-attempt-1"], 10637);
    assert_eq!(sweeps.len(), 1);
    assert_eq!(sweeps[0].attributes["loom.repo"], "TwoAM-Fixture/Story-Case");
}

#[test]
fn unresolvable_repo_identity_still_names_the_issue() {
    let dir = root();
    let root = dir.path();
    git_repo_with_origin(root, "git@github.com:unresolvable-owner/no-repo-id.git");
    loom_daemon::telemetry::repo_identity::seed("unresolvable-owner/no-repo-id", None);
    let sweeps = issue_sweeps(root, &["orphan-attempt-1", "orphan-attempt-2"], 7);
    assert_eq!(sweeps.len(), 2);
    for sweep in &sweeps {
        assert_eq!(sweep.parent_span_id, None);
        for key in ["loom.story_id", "loom.story", "loom.story.key_version"] {
            assert!(!sweep.attributes.contains_key(key), "{key} must be absent");
        }
        // #11982: the issue is a plain fact, whatever the identity lookup said.
        assert_eq!(sweep.attributes["loom.issue"], "7");
    }
    assert_ne!(sweeps[0].context.trace_id, sweeps[1].context.trace_id);
}

#[test]
fn successful_process_exit_does_not_imply_independent_task_acceptance() {
    let dir = root();
    let root = dir.path();
    let execution = "independent-verification";
    let sweep = lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
    let runtime = sweep
        .child(SpanName::RuntimeRun, Default::default())
        .unwrap();
    lifecycle::child_spawned(root, execution, std::process::id());
    lifecycle::child_exited(root, execution, "success");
    lifecycle::finish_execution(root, execution, "verification_failed", Default::default());
    let records = spans(root);
    let observed_runtime = records
        .iter()
        .find(|s| s.context == *runtime.context())
        .unwrap();
    assert_eq!(observed_runtime.status, SpanStatus::Ok);
    assert_eq!(observed_runtime.attributes["loom.result"], "success");
    let observed_root = records
        .iter()
        .find(|s| s.context == *sweep.context())
        .unwrap();
    assert_eq!(observed_root.status, SpanStatus::Error);
    assert_eq!(observed_root.attributes["loom.result"], "verification_failed");
}

#[cfg(unix)]
#[test]
fn backfill_after_worker_exit_preserves_the_supervisors_authoritative_result() {
    for adopted in [false, true] {
        let dir = root();
        let root = dir.path();
        let execution = "supervised-exit";
        let sweep = lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
        let runtime = sweep
            .child(SpanName::RuntimeRun, Default::default())
            .unwrap();
        let mut child =
            lifecycle::spawn_child(&mut Command::new("/usr/bin/true"), root, execution).unwrap();
        let context_path = TraceStore::new(root).path(root, execution);
        let journal = loom_daemon::telemetry::trace::journal::Journal::for_context(&context_path);
        journal.set_owner(runtime.context(), child.id()).unwrap();
        assert!(child.wait().unwrap().success());
        if adopted {
            // A previous supervisor is gone; the new authoritative supervisor
            // must renew protection without replacing the observed worker PID.
            journal.set_supervisor(sweep.context(), child.id()).unwrap();
            journal
                .set_supervisor(runtime.context(), child.id())
                .unwrap();
            lifecycle::execution_adopted(root, execution);
        }
        let queue = DurableQueue::open(root.join("supervised-queue.jsonl"), 1000);
        assert_eq!(lifecycle::backfill(root, &queue), 0);
        assert!(context_path.exists(), "backfill must not retire supervised work");
        assert_eq!(journal.active().unwrap().len(), 2);
        lifecycle::child_exited(root, execution, "success");
        // Independent verification can take time after the child was reaped.
        lifecycle::backfill(root, &queue);
        assert!(context_path.exists());
        lifecycle::finish_execution(root, execution, "verification_failed", Default::default());
        lifecycle::backfill(root, &queue);
        let records: Vec<_> = queue
            .peek_batch(1000)
            .into_iter()
            .filter_map(|e| match e.record {
                TelemetryRecord::Span(span) => Some(span),
                _ => None,
            })
            .collect();
        assert_eq!(records.len(), 2);
        let child_record = records
            .iter()
            .find(|s| s.context == *runtime.context())
            .unwrap();
        assert_eq!(child_record.status, SpanStatus::Ok);
        let result = records
            .iter()
            .find(|s| s.context == *sweep.context())
            .unwrap();
        assert_eq!(result.status, SpanStatus::Error);
        assert_eq!(result.attributes["loom.result"], "verification_failed");
        assert!(records
            .iter()
            .all(|s| !s.attributes.contains_key("loom.recovered")));
        assert!(!context_path.exists(), "retirement follows the actual terminal result");
    }
}

#[test]
fn pi_and_opencode_launch_and_native_read_preserve_authoritative_context() {
    for runtime in ["pi", "opencode"] {
        let dir = root();
        let root = dir.path();
        assert!(Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(root)
            .status()
            .unwrap()
            .success());
        let sweep = lifecycle::begin(
            root,
            "fixture-sweep",
            SpanName::Sweep,
            lifecycle::attributes(&[("loom.issue", "18")]),
        )
        .unwrap();
        let mut cmd = command(root);
        cmd.args(["spawn-worker", "--", "-p", "PRIVATE_PROMPT_SENTINEL"])
            .env("LOOM_RUNTIME", runtime);
        sweep.command(&mut cmd);
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let text = String::from_utf8(output.stdout).unwrap();
        let inherited = text
            .lines()
            .find_map(|l| l.strip_prefix("child_env LOOM_TRACEPARENT="))
            .unwrap();
        let context = TraceContext::parse(inherited).unwrap();
        assert_eq!(context.trace_id, sweep.context().trace_id);
        assert_ne!(context.span_id, sweep.context().span_id);
        fs::write(root.join("sample.txt"), "PRIVATE_SOURCE_SENTINEL").unwrap();
        let mut tool = command(root);
        tool.args(["runtime-tool", "--workspace"])
            .arg(root)
            .arg("--cwd")
            .arg(root)
            .env("LOOM_TRACEPARENT", inherited)
            .env("LOOM_TRACE_CONTEXT_FILE", TraceStore::new(root).path(root, "fixture-sweep"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = tool.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"tool":"read","input":{"path":"sample.txt"}})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        lifecycle::finish_execution(root, "fixture-sweep", "success", Default::default());
        let records = spans(root);
        assert_eq!(records.len(), 4, "{records:?}");
        let run = records
            .iter()
            .find(|s| s.name == SpanName::RuntimeRun)
            .unwrap();
        assert_eq!(run.context, context);
        assert_eq!(run.attributes["loom.runtime"], runtime);
        assert_eq!(run.attributes["loom.model"], "glm-5.3-flash");
        // #15418: no pool seat was resolved for this launch (the API-key pool
        // is disabled), so the span names none rather than a guess.
        assert!(!run.attributes.contains_key("llm.account"), "{runtime}");
        // #16598: and no API-key pool label either.
        assert!(!run.attributes.contains_key("loom.pool.key"), "{runtime}");
        let tool = records.iter().find(|s| s.name == SpanName::Tool).unwrap();
        assert_eq!(tool.parent_span_id.as_ref(), Some(&context.span_id));
        assert_eq!(tool.attributes["loom.tool.name"], "read");
        let bytes = serde_json::to_string(&records).unwrap();
        assert!(!bytes.contains("PRIVATE_PROMPT_SENTINEL"));
        assert!(!bytes.contains("PRIVATE_SOURCE_SENTINEL"));
        assert!(
            !TraceStore::new(root).path(root, "fixture-sweep").exists(),
            "completed context retires only after durable backfill"
        );
    }
}

#[test]
fn rejected_preflight_has_no_runtime_run_and_distinct_attempt_failure() {
    let dir = root();
    let root = dir.path();
    let roles = root.join(".loom/roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(roles.join("builder.json"), r#"{"runtimeRequirements":["mcp"]}"#).unwrap();
    let sweep = lifecycle::begin(root, "rejection", SpanName::Sweep, Default::default()).unwrap();
    let mut cmd = command(root);
    cmd.args(["spawn-worker", "--", "-p", "/loom:builder 18"])
        .env("LOOM_RUNTIME", "pi");
    sweep.command(&mut cmd);
    assert_eq!(cmd.output().unwrap().status.code(), Some(78));
    lifecycle::finish_execution(root, "rejection", "failure", Default::default());
    let records = spans(root);
    assert!(!records.iter().any(|s| s.name == SpanName::RuntimeRun));
    assert!(records
        .iter()
        .any(|s| s.name == SpanName::RuntimePreflight && s.status == SpanStatus::Error));
    assert!(records
        .iter()
        .any(|s| s.name == SpanName::RoleAttempt && s.attributes["loom.result"] == "rejected"));
}

#[test]
fn identical_issue_numbers_in_distinct_roots_keep_distinct_trace_ids_after_reload() {
    let a = root();
    let b = root();
    let one = lifecycle::begin(a.path(), "issue-18", SpanName::Sweep, Default::default()).unwrap();
    let two = lifecycle::begin(b.path(), "issue-18", SpanName::Sweep, Default::default()).unwrap();
    assert_ne!(one.context().trace_id, two.context().trace_id);
    let restored =
        lifecycle::begin(a.path(), "issue-18", SpanName::Sweep, Default::default()).unwrap();
    assert_eq!(one.context(), restored.context());
    lifecycle::finish_execution(a.path(), "issue-18", "cancelled", Default::default());
    lifecycle::finish_execution(b.path(), "issue-18", "crashed", Default::default());
    assert_eq!(spans(a.path())[0].attributes["loom.result"], "cancelled");
    assert_eq!(spans(b.path())[0].attributes["loom.result"], "crashed");
}

#[test]
fn actual_checkpoint_cli_preserves_rapid_judge_doctor_repair_waterfall() {
    let dir = root();
    let root = dir.path();
    // The scope `prepare_execution` stamps on a sweep root (#10637).
    let scope = lifecycle::attributes(&[
        ("loom.repo", "TwoAM-Fixture/Repair"),
        ("loom.sweep_id", "repair"),
    ]);
    let sweep = lifecycle::begin(root, "repair", SpanName::Sweep, scope.clone()).unwrap();
    for (phase, attempt) in [
        ("builder-done", "1"),
        ("judge-rejected", "1"),
        ("doctor-done", "2"),
        ("judge-done", "2"),
        ("merge-done", "2"),
    ] {
        let mut cmd = command(root);
        cmd.args([
            "sweep-checkpoint",
            "write",
            "18",
            phase,
            "--pr-number",
            "42",
            "--attempt",
            attempt,
        ]);
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    lifecycle::finish_execution(root, "repair", "success", Default::default());
    let records = spans(root);
    assert_eq!(records.len(), 11);
    let judges: Vec<_> = records
        .iter()
        .filter(|s| s.name == SpanName::RoleAttempt && s.attributes["loom.role"] == "judge")
        .collect();
    assert_eq!(judges.len(), 2);
    assert_eq!(judges[0].status, SpanStatus::Error);
    assert_eq!(judges[1].status, SpanStatus::Ok);
    assert_ne!(judges[0].context.span_id, judges[1].context.span_id);
    assert!(judges.iter().all(|s| s.started_at == s.ended_at
        && s.attributes["loom.timing_source"] == "checkpoint_write_observed"));
    // #10637: every checkpoint span names its execution's repo and sweep.
    for span in records.iter().filter(|s| s.name != SpanName::Sweep) {
        for (key, value) in &scope {
            assert_eq!(span.attributes.get(key), Some(value), "{key} on {:?}", span.name);
        }
    }
}

/// #14167: with no inherited context (tracing disabled), the scope a child
/// can stamp is the repo alone — the item stays absent rather than guessed.
#[test]
fn a_child_without_an_inherited_context_stamps_only_the_repo() {
    let dir = root();
    let root = dir.path();
    let scope = lifecycle::inherited_scope(root);
    assert!(scope.contains_key("loom.repo"));
    assert!(!scope.contains_key("loom.issue"));
    assert!(!scope.contains_key("loom.pr_number"));
    assert!(!scope.contains_key("loom.sweep_id"));
    assert!(!scope.contains_key("loom.role"));
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;

/// #14167: every runtime's `loom.runtime.run` span carries the identity facts
/// — role, repo, item and sweep id, stamped from the inherited execution
/// root and the pinned environment — and only the launch facts its runtime
/// actually resolves: a native harness its profile selection, a legacy
/// adapter its documented precedence (the handed-over `--model`/`--effort`
/// argv, then the `LOOM_MODEL` / `LOOM_CODEX_MODEL` / `LOOM_EFFORT` env
/// tier). A runtime that reports no launched model leaves `loom.model`
/// ABSENT. Only the Codex seat attribute may name an account (#15291).
#[test]
fn runtime_run_spans_carry_identity_and_only_reported_launch_facts() {
    // Native (opencode): identity plus the selection it launched with.
    {
        let dir = root();
        let root = dir.path();
        // A role-tagged launch is admitted against its role manifest; the
        // fixture role carries no runtime requirements.
        let roles = root.join(".loom/roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("builder.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
        let sweep = lifecycle::begin(
            root,
            "identity-sweep",
            SpanName::Sweep,
            lifecycle::attributes(&[
                ("loom.repo", "acme/widget"),
                ("loom.issue", "18"),
                ("loom.sweep_id", "identity-sweep"),
                ("loom.role", "builder"),
            ]),
        )
        .unwrap();
        let mut cmd = command(root);
        cmd.args([
            "spawn-worker",
            "--",
            "-p",
            "hello",
            "--model",
            "example/model-v2",
            "--effort",
            "high",
        ])
        .env("LOOM_RUNTIME", "opencode")
        .env("LOOM_ROLE", "builder")
        .env("LOOM_SWEEP_ID", "identity-sweep")
        .env_remove("LOOM_EFFORT");
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        lifecycle::finish_execution(root, "identity-sweep", "success", Default::default());
        let run = spans(root)
            .into_iter()
            .find(|s| s.name == SpanName::RuntimeRun)
            .unwrap();
        assert_eq!(run.attributes["loom.runtime"], "opencode");
        assert_eq!(run.attributes["loom.role"], "builder");
        assert_eq!(run.attributes["loom.repo"], "acme/widget");
        assert_eq!(run.attributes["loom.issue"], "18");
        assert_eq!(run.attributes["loom.sweep_id"], "identity-sweep");
        // The opencode adapter splits `provider/model`; the span names the
        // model half it launched (the provider rides `loom.provider`).
        assert_eq!(run.attributes["loom.model"], "model-v2");
        assert_eq!(run.attributes["loom.provider"], "example");
        assert_eq!(run.attributes["loom.effort"], "high");
    }
    // Legacy claude/codex: the handed-over argv, the env tier, or absence.
    // `env_effort` is `LOOM_EFFORT`; `expect_effort` is `None` for "absent".
    type LegacyRow = (
        &'static str,
        bool,
        &'static str,
        Option<&'static str>,
        &'static str,
        Option<&'static str>,
        &'static [&'static str],
    );
    const UNRELATED_CONFIG: &str =
        r#"--config=developer_instructions="model_reasoning_effort=low""#;
    // #15975: an unpinned Claude launch draws its seat in the launcher, so the
    // legacy rows run against a pool of their own holding exactly the one
    // account the launcher's environment names — never the host's real pool.
    let claude_pool = tempfile::tempdir().unwrap();
    fs::write(
        claude_pool.path().join("SECRET-ACCOUNT-NAME.token"),
        "fake-oauth-secret-account",
    )
    .unwrap();
    let legacy_rows: [LegacyRow; 14] = [
        ("claude", true, "", Some("sonnet"), "", Some("high"), &[]),
        ("codex", true, "", Some("gpt-5.1"), "", Some("high"), &[]),
        // Nothing on argv and nothing in the env tier: absent, never the
        // configured value (there is none to fill it with here).
        ("claude", false, "", None, "", None, &[]),
        // Codex's static per-seat default is the env tier of last resort.
        ("codex", false, "LOOM_CODEX_MODEL", Some("seat-model"), "", None, &[]),
        // #14302: the adapter splits `model@effort` on the first `@`; the
        // span records the base as the model and the suffix as the effort.
        (
            "codex",
            false,
            "LOOM_CODEX_MODEL=gpt-5-codex@high",
            Some("gpt-5-codex"),
            "",
            Some("high"),
            &[],
        ),
        // `LOOM_EFFORT` outranks the suffix, as in the adapter.
        (
            "codex",
            false,
            "LOOM_CODEX_MODEL=gpt-5-codex@high",
            Some("gpt-5-codex"),
            "low",
            Some("low"),
            &[],
        ),
        // An empty suffix is no effort; an empty base is no model.
        (
            "codex",
            false,
            "LOOM_CODEX_MODEL=gpt-5-codex@",
            Some("gpt-5-codex"),
            "",
            None,
            &[],
        ),
        ("codex", false, "LOOM_CODEX_MODEL=@high", None, "", None, &[]),
        // An explicit model arg suppresses the env split (and its suffix).
        (
            "codex",
            true,
            "LOOM_CODEX_MODEL=seat@low",
            Some("gpt-5.1"),
            "",
            Some("high"),
            &[],
        ),
        // #14414: an explicit `-c model_reasoning_effort=` outranks `--effort`
        // and `LOOM_EFFORT`, with or without a model arg, and the span records
        // what the adapter launches rather than the lower-tier value.
        (
            "codex",
            true,
            "",
            Some("gpt-5.1"),
            "",
            Some("low"),
            &["-c", "model_reasoning_effort=low"],
        ),
        // An unrelated inline value suppresses the launcher's fallback but
        // supplies no effort of its own. A genuine assignment still wins.
        ("codex", true, "", Some("gpt-5.1"), "", None, &[UNRELATED_CONFIG]),
        (
            "codex",
            true,
            "",
            Some("gpt-5.1"),
            "",
            Some("medium"),
            &["-c", "model_reasoning_effort=medium", UNRELATED_CONFIG],
        ),
        (
            "codex",
            true,
            "",
            Some("gpt-5.1"),
            "",
            Some("medium"),
            &[
                UNRELATED_CONFIG,
                "--config",
                "model_reasoning_effort=medium",
            ],
        ),
        (
            "codex",
            false,
            "LOOM_CODEX_MODEL=gpt-5-codex@high",
            Some("gpt-5-codex"),
            "medium",
            Some("low"),
            &["-c", "model_reasoning_effort=low"],
        ),
    ];
    for (runtime, model_arg, env_tier, expect_model, env_effort, expect_effort, extra_args) in
        legacy_rows
    {
        let dir = root();
        let root = dir.path();
        let pool = tempfile::tempdir().unwrap();
        fs::copy(
            claude_pool.path().join("SECRET-ACCOUNT-NAME.token"),
            pool.path().join("SECRET-ACCOUNT-NAME.token"),
        )
        .unwrap();
        let scripts = root.join(".loom/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::copy(fixture(), scripts.join(format!("spawn-{runtime}.sh"))).unwrap();
        let roles = root.join(".loom/roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("builder.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
        let sweep = lifecycle::begin(
            root,
            "legacy-sweep",
            SpanName::Sweep,
            lifecycle::attributes(&[
                ("loom.repo", "acme/widget"),
                ("loom.issue", "18"),
                ("loom.sweep_id", "legacy-sweep"),
            ]),
        )
        .unwrap();
        let mut cmd = command(root);
        cmd.arg("spawn-worker").arg("--").arg("-p").arg("hello");
        if model_arg {
            let model = if runtime == "codex" {
                "gpt-5.1"
            } else {
                "sonnet"
            };
            cmd.args(["--model", model, "--effort", "high"]);
        }
        cmd.args(extra_args);
        cmd.env("LOOM_RUNTIME", runtime)
            .env("LOOM_ROLE", "builder")
            .env("LOOM_SWEEP_ID", "legacy-sweep")
            // The launcher names an account, as a session-started daemon's
            // environment does. A span carries the pool KIND, never this
            // name -- with one sanctioned exception (#15291, #15418, #15975):
            // a launch's seat keys, `llm.account` and (Codex only) its
            // `loom.codex.account` alias, carry the seat the launch resolved
            // and nowhere else. Codex resolves its profile pin here; a Claude
            // launch's seat is the one the launcher draws from the pool.
            .env("LOOM_ACCOUNT_PROVIDER", "codex")
            .env("LOOM_ACCOUNT_NAME", "SECRET-ACCOUNT-NAME")
            .env("LOOM_SHARED_TOKENS_DIR", pool.path())
            .env_remove("LOOM_TOKEN_NAME")
            .env_remove("LOOM_SPAWN_NO_EXPORT")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_EFFORT");
        if !env_effort.is_empty() {
            cmd.env("LOOM_EFFORT", env_effort);
        }
        if runtime == "codex" {
            // #8787's private-clone containment is pool machinery no fixture
            // has; the adapter's explicit-credential env bypasses it.
            cmd.env("LOOM_CODEX_NO_EXEC", "1")
                .env_remove("CODEX_HOME")
                .env_remove("LOOM_CODEX_HOME")
                .env_remove("LOOM_SPAWN_NO_EXPORT")
                .env("LOOM_CODEX_PROFILE", "SECRET-ACCOUNT-NAME");
        }
        if env_tier == "LOOM_CODEX_MODEL" {
            cmd.env("LOOM_CODEX_MODEL", "seat-model");
        } else if let Some(value) = env_tier.strip_prefix("LOOM_CODEX_MODEL=") {
            cmd.env("LOOM_CODEX_MODEL", value);
        } else {
            cmd.env_remove("LOOM_CODEX_MODEL");
        }
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{runtime}: {}", String::from_utf8_lossy(&out.stderr));
        lifecycle::finish_execution(root, "legacy-sweep", "success", Default::default());
        let records = spans(root);
        let run = records
            .iter()
            .find(|s| s.name == SpanName::RuntimeRun)
            .unwrap();
        assert_eq!(run.attributes["loom.runtime"], runtime, "{runtime}");
        assert_eq!(run.attributes["loom.role"], "builder", "{runtime}");
        assert_eq!(run.attributes["loom.repo"], "acme/widget", "{runtime}");
        assert_eq!(run.attributes["loom.issue"], "18", "{runtime}");
        assert_eq!(run.attributes["loom.sweep_id"], "legacy-sweep", "{runtime}");
        assert_eq!(run.attributes.get("loom.model").map(String::as_str), expect_model, "{runtime}");
        assert_eq!(
            run.attributes.get("loom.effort").map(String::as_str),
            expect_effort,
            "{runtime} {env_tier} effort"
        );
        // The name may appear only as the value of the launch's seat keys:
        // strip those, then the name must be gone everywhere else (any other
        // attribute, any other span). The Codex alias rides beside the seat
        // with the identical value; a Claude launch carries the seat alone.
        let mut value = serde_json::to_value(&records).unwrap();
        let mut seat_spans = 0;
        for record in value.as_array_mut().unwrap() {
            let Some(attrs) = record["attributes"].as_object_mut() else {
                continue;
            };
            let seat = attrs.remove("llm.account");
            let alias = attrs.remove("loom.codex.account");
            // #16598: a subscription seat is not an API-key pool label.
            assert_eq!(
                attrs.remove("loom.pool.key"),
                None,
                "{runtime}: a subscription launch names no pool key"
            );
            if seat.is_some() || alias.is_some() {
                if runtime == "codex" {
                    assert_eq!(seat, alias, "{runtime}: the alias carries the identical value");
                } else {
                    assert_eq!(alias, None, "{runtime}: no Codex alias on a Claude launch");
                }
                assert_eq!(
                    seat.as_ref().and_then(serde_json::Value::as_str),
                    Some("SECRET-ACCOUNT-NAME"),
                    "{runtime} seat value"
                );
                seat_spans += 1;
            }
        }
        assert!(seat_spans > 0, "{runtime} carries no seat");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("fake-oauth-secret-account"),
            "{runtime}: credential material reached the child's output"
        );
        assert!(
            !value.to_string().contains("SECRET-ACCOUNT-NAME"),
            "{runtime} leaks an account name outside its seat keys"
        );
    }
}

/// Compare the account seen by the CLI behind the shipped adapter to all
/// three exported span types, on both sides of the private-inventory branch.
#[test]
fn runtime_spans_follow_the_account_launched_by_the_codex_adapter() {
    use loom_daemon::observability::runtime_usage::journal_usage;
    use loom_daemon::script_helpers::sweep_experiment::ModelUsageTotals;
    use std::os::unix::fs::symlink;

    for binding in ["pool", "mixed", "profile", "home"] {
        for parent in [None, Some("agent-9")] {
            let repo = root();
            let root = repo.path();
            let home = tempfile::tempdir().unwrap();
            let profiles = home.path().join("profiles");
            let profile = profiles.join("credential-dir");
            fs::create_dir_all(&profile).unwrap();
            fs::write(profile.join("auth.json"), r#"{"synthetic":true}"#).unwrap();
            let mut accounts = vec![
                json!({"provider":"codex","name":"agent-2","credential_kind":"codex_home","credential_reference":"credential-dir","enabled":true}),
            ];
            if binding == "mixed" {
                accounts.push(json!({"provider":"codex","name":"private","credential_kind":"codex_home","credential_reference":"private","enabled":true}));
                // A private sibling makes Selection::prepare resolve the
                // named shared seat; the private seat itself is never used.
                fs::create_dir(profiles.join("private")).unwrap();
                fs::write(profiles.join("private/auth.json"), r#"{"synthetic":true}"#).unwrap();
                let state = profiles.join(".private-sessions/private");
                fs::create_dir_all(&state).unwrap();
                fs::write(state.join("workspace.json"), "{}").unwrap();
            }
            fs::write(
                root.join(".loom/accounts.json"),
                json!({"version":1,"accounts":accounts}).to_string(),
            )
            .unwrap();
            symlink(fixture(), home.path().join("codex")).unwrap();
            let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
            let execution = "codex-seat-test";
            let sweep =
                lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
            cmd.current_dir(root)
                .env_clear()
                .args(["spawn-worker", "--scripts-dir"])
                .arg(&scripts)
                .args(["--", "-p", "hello"])
                .env("HOME", home.path())
                .env(
                    "PATH",
                    std::env::join_paths(
                        std::iter::once(home.path().to_owned())
                            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                    )
                    .unwrap(),
                )
                .env("LOOM_WORKSPACE", root)
                .env("LOOM_CONFIG_DEFAULTS_FILE", "")
                .env("LOOM_RUNTIME", "codex")
                .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
                .env("LOOM_DAEMON_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
                .env("LOOM_DAEMON_SELF_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
                .env("LOOM_SWEEP_NICE", "0")
                .env("LOOM_CODEX_NO_CAPTURE", "1")
                .env(
                    "FIXTURE_PRINT_ENV",
                    "CODEX_HOME,LOOM_CODEX_HOME,LOOM_ACCOUNT_NAME,LOOM_ACCOUNT_PROVIDER",
                );
            match binding {
                "mixed" => {
                    cmd.env("LOOM_CODEX_PROFILE", "agent-2");
                }
                "profile" => {
                    cmd.env("LOOM_CODEX_PROFILE", "credential-dir");
                }
                "home" => {
                    cmd.env("CODEX_HOME", &profile);
                }
                _ => {}
            }
            if let Some(name) = parent {
                cmd.env("LOOM_ACCOUNT_NAME", name)
                    .env("LOOM_ACCOUNT_PROVIDER", "codex");
            }
            sweep.command(&mut cmd);
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let stdout = String::from_utf8(out.stdout).unwrap();
            let child = stdout
                .lines()
                .find_map(|line| line.strip_prefix("child_env LOOM_ACCOUNT_NAME="))
                .unwrap();
            assert_eq!(child, "agent-2", "binding {binding}, parent {parent:?}");
            assert!(stdout
                .lines()
                .any(|line| line == format!("child_env CODEX_HOME={}", profile.display())));
            if binding == "pool" {
                assert!(stdout
                    .lines()
                    .any(|line| line == "child_env LOOM_CODEX_HOME="));
            }
            assert!(stdout
                .lines()
                .any(|line| line == "child_env LOOM_ACCOUNT_PROVIDER=codex"));

            lifecycle::finish_execution(root, execution, "success", Default::default()).unwrap();
            let now = chrono::Utc::now();
            let totals = ModelUsageTotals {
                model: "gpt-test".into(),
                input: 1,
                ..Default::default()
            };
            journal_usage(root, execution, (now, now), Some(&[totals]), Some("codex")).unwrap();
            let records = spans(root);
            for name in [
                SpanName::RuntimePreflight,
                SpanName::RuntimeRun,
                SpanName::RuntimeUsage,
            ] {
                let matching: Vec<_> = records.iter().filter(|s| s.name == name).collect();
                assert_eq!(matching.len(), 1, "{name:?}");
                let span = matching[0];
                if name == SpanName::RuntimePreflight {
                    assert_eq!(span.attributes["loom.result"], "accepted");
                }
                // #15418: the provider-neutral key, and the Codex alias
                // beside it with the identical value.
                for key in ["llm.account", "loom.codex.account"] {
                    assert_eq!(
                        span.attributes.get(key).map(String::as_str),
                        Some(child),
                        "{key}, {name:?}, binding {binding}, parent {parent:?}"
                    );
                }
            }
        }
    }
}

/// #15418: a native harness's API-key pool seat (the Z.ai profiles). The
/// launcher's environment names a different account; every span names the one
/// whose key the child received, read back off the child itself, and the
/// stale name and the key reach no span at all.
///
/// #16598: the launch's identity also carries `loom.pool.key`, that label
/// alone, on the run span a closing attempt reads it off. The label and the
/// key are distinct strings, so a search for one cannot be satisfied by the
/// other: the label appears only under its two keys, and the key nowhere.
#[test]
fn runtime_spans_name_the_api_key_pool_seat_the_child_received() {
    use loom_daemon::api_keys_pool::{paths::per_repo_api_keys_dir, registry};
    use loom_daemon::observability::runtime_usage::journal_usage;
    use loom_daemon::script_helpers::sweep_experiment::ModelUsageTotals;

    const LABEL: &str = "agent-2";
    const KEY: &str = "FAKE-ZAI-CREDENTIAL-7QX9";
    for runtime in ["pi", "opencode"] {
        let dir = root();
        let root = dir.path();
        assert!(Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(root)
            .status()
            .unwrap()
            .success());
        registry::add(&per_repo_api_keys_dir(root), "zai", LABEL, "ZAI_API_KEY", KEY, false)
            .unwrap();
        let sweep =
            lifecycle::begin(root, "zai-seat", SpanName::Sweep, Default::default()).unwrap();
        let mut cmd = command(root);
        cmd.args(["spawn-worker", "--", "-p", "hello"])
            .env("LOOM_RUNTIME", runtime)
            // The seat the launcher's environment names -- not the one the
            // pool holds -- and nothing of the operator's own credential.
            .env("LOOM_ACCOUNT_PROVIDER", "zai")
            .env("LOOM_ACCOUNT_NAME", "agent-9")
            .env_remove("ZAI_API_KEY")
            .env_remove("ZHIPU_API_KEY")
            .env("FIXTURE_PRINT_ENV", "ZAI_API_KEY,ZHIPU_API_KEY,LOOM_ACCOUNT_NAME");
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8(out.stdout).unwrap();
        let child_key = |target: &str| stdout.lines().find_map(|l| l.strip_prefix(target));
        let key = child_key("child_env ZHIPU_API_KEY=")
            .filter(|key| !key.is_empty())
            .or_else(|| child_key("child_env ZAI_API_KEY="))
            .unwrap();
        assert_eq!(key, KEY, "{runtime}: the child holds {LABEL}'s key");
        assert_eq!(child_key("child_env LOOM_ACCOUNT_NAME="), Some("agent-9"), "{runtime}");

        lifecycle::finish_execution(root, "zai-seat", "success", Default::default()).unwrap();
        let now = chrono::Utc::now();
        let totals = ModelUsageTotals {
            model: "glm-test".into(),
            input: 1,
            ..Default::default()
        };
        journal_usage(root, "zai-seat", (now, now), Some(&[totals]), Some(runtime)).unwrap();
        let records = spans(root);
        for name in [
            SpanName::RuntimePreflight,
            SpanName::RuntimeRun,
            SpanName::RuntimeUsage,
        ] {
            let matching: Vec<_> = records.iter().filter(|s| s.name == name).collect();
            assert_eq!(matching.len(), 1, "{name:?} {runtime}");
            let span = matching[0];
            assert_eq!(
                span.attributes.get("llm.account").map(String::as_str),
                Some(LABEL),
                "{name:?} {runtime}"
            );
            assert!(!span.attributes.contains_key("loom.codex.account"), "{name:?} {runtime}");
        }
        // #16598: the run — and the accepted preflight, the same launch
        // identity — name the label alone under `loom.pool.key`.
        for name in [SpanName::RuntimePreflight, SpanName::RuntimeRun] {
            let span = records.iter().find(|s| s.name == name).unwrap();
            assert_eq!(
                span.attributes.get("loom.pool.key").map(String::as_str),
                Some(LABEL),
                "{name:?} {runtime}"
            );
        }
        // The label appears only as the value of its two keys: strip those,
        // then it must be gone from every other attribute of every span.
        let mut value = serde_json::to_value(&records).unwrap();
        for record in value.as_array_mut().unwrap() {
            let Some(attrs) = record["attributes"].as_object_mut() else {
                continue;
            };
            for key in ["llm.account", "loom.pool.key"] {
                if let Some(seat) = attrs.remove(key) {
                    assert_eq!(seat.as_str(), Some(LABEL), "{runtime} {key} value");
                }
            }
        }
        assert!(
            !value.to_string().contains(LABEL),
            "{runtime}: the label leaked outside its keys: {value}"
        );
        let wire = serde_json::to_string(&records).unwrap();
        assert!(!wire.contains("agent-9"), "{runtime}: the launcher's seat name leaked: {wire}");
        assert!(!wire.contains(KEY), "{runtime}: key material leaked: {wire}");
    }
}

/// #16598: `loom.pool.key` names only a selection the API-key pool made. With
/// the pool registered and able to select, a credential the environment
/// supplied and one the gateway holds each leave it off every span, and no
/// credential — the pool's, the environment's, the gateway's virtual key —
/// reaches the trace.
#[test]
fn a_launch_the_api_pool_did_not_select_names_no_pool_key() {
    use loom_daemon::api_keys_pool::{paths::per_repo_api_keys_dir, registry};

    const POOL_CREDENTIAL: &str = "FAKE-POOL-CREDENTIAL-7QX9";
    const ENV_CREDENTIAL: &str = "FAKE-ENV-CREDENTIAL-3KLM";
    const VIRTUAL_KEY: &str = "FAKE-GATEWAY-VK-8QWERTYUIOP";
    for runtime in ["pi", "opencode"] {
        for source in ["env", "gateway"] {
            let dir = root();
            let root = dir.path();
            assert!(Command::new("git")
                .args(["init", "-q", "-b", "main"])
                .arg(root)
                .status()
                .unwrap()
                .success());
            // A role-tagged launch, as every daemon dispatch is: Pi's gateway
            // override needs the per-launch agent directory one provisions.
            let roles = root.join(".loom/roles");
            fs::create_dir_all(&roles).unwrap();
            fs::write(roles.join("builder.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
            registry::add(
                &per_repo_api_keys_dir(root),
                "zai",
                "agent-2",
                "ZAI_API_KEY",
                POOL_CREDENTIAL,
                false,
            )
            .unwrap();
            let sweep =
                lifecycle::begin(root, "no-pool-key", SpanName::Sweep, Default::default()).unwrap();
            let mut cmd = command(root);
            cmd.args(["spawn-worker", "--", "-p", "hello"])
                .env("LOOM_RUNTIME", runtime)
                .env("LOOM_ROLE", "builder")
                .env_remove("ZAI_API_KEY")
                .env_remove("ZHIPU_API_KEY");
            for name in [
                "LOOM_LLM_GATEWAY_URL",
                "LOOM_LLM_GATEWAY_PROFILES",
                "LOOM_LLM_GATEWAY_VK",
                "LOOM_LLM_GATEWAY_VK_FILE",
                "LOOM_LLM_GATEWAY_VK_HEADER",
            ] {
                cmd.env_remove(name);
            }
            // The credential the child must hold: the environment's, which
            // outranks the pool, or the gateway's virtual key, which replaces
            // the pool's key altogether.
            let expected = match source {
                "env" => {
                    cmd.env("ZAI_API_KEY", ENV_CREDENTIAL);
                    ENV_CREDENTIAL
                }
                _ => {
                    let vk = root.join("gateway.vk");
                    fs::write(&vk, format!("LOOM_LLM_GATEWAY_VK={VIRTUAL_KEY}\n")).unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&vk, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    cmd.env("LOOM_LLM_GATEWAY_URL", "http://llm-gateway.example.net:8080/v1")
                        .env("LOOM_LLM_GATEWAY_PROFILES", "zai-flash")
                        .env("LOOM_LLM_GATEWAY_VK_FILE", &vk);
                    VIRTUAL_KEY
                }
            };
            cmd.env("FIXTURE_PRINT_ENV", "ZAI_API_KEY,ZHIPU_API_KEY");
            sweep.command(&mut cmd);
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{source} {runtime}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout).unwrap();
            let child_key = |target: &str| stdout.lines().find_map(|l| l.strip_prefix(target));
            let key = child_key("child_env ZHIPU_API_KEY=")
                .filter(|key| !key.is_empty())
                .or_else(|| child_key("child_env ZAI_API_KEY="))
                .unwrap();
            assert_eq!(
                key, expected,
                "{source} {runtime}: the child holds the {source} credential"
            );

            lifecycle::finish_execution(root, "no-pool-key", "success", Default::default())
                .unwrap();
            let records = spans(root);
            assert!(
                records.iter().any(|s| s.name == SpanName::RuntimeRun),
                "{source} {runtime}: the launch opened its run span"
            );
            for span in &records {
                assert!(
                    !span.attributes.contains_key("loom.pool.key"),
                    "{source} {runtime} {:?} {span:?}",
                    span.name
                );
            }
            let wire = serde_json::to_string(&records).unwrap();
            for credential in [POOL_CREDENTIAL, ENV_CREDENTIAL, VIRTUAL_KEY] {
                assert!(
                    !wire.contains(credential),
                    "{source} {runtime}: {credential} leaked: {wire}"
                );
            }
        }
    }
}

/// A Claude runtime workspace for the seat tests: the launcher's
/// `spawn-worker` dispatching `.loom/scripts/spawn-claude.sh` over a shared
/// pool the test provisioned.
struct ClaudeLaunch {
    dir: tempfile::TempDir,
    pool: tempfile::TempDir,
}

/// The shipped adapter's own gate and nothing else: it draws a seat only when
/// nobody handed over a credential, and refuses — loudly — rather than prove
/// nothing by drawing under a pin. It then reports the child's environment.
const GATED_CLAUDE_ADAPTER: &str = r#"#!/usr/bin/env bash
set -euo pipefail
if [[ -z "${LOOM_SPAWN_NO_EXPORT:-}" && -z "${CLAUDE_CODE_OAUTH_TOKEN:-}" ]]; then
    echo "ADAPTER_WOULD_DRAW" >&2
    exit 99
fi
echo "child_env LOOM_TOKEN_NAME=${LOOM_TOKEN_NAME:-}"
echo "child_env CLAUDE_CODE_OAUTH_TOKEN=${CLAUDE_CODE_OAUTH_TOKEN:-}"
echo "child_env LOOM_ACCOUNT_UPSTREAM_ID=${LOOM_ACCOUNT_UPSTREAM_ID:-}"
echo "child_env ANTHROPIC_API_KEY=${ANTHROPIC_API_KEY:-}"
"#;

/// The hand-off the shipped adapter makes when it draws its own seat: run
/// `tokens select`, marked as THE draw, and export the pick for the CLI.
const DRAWING_CLAUDE_ADAPTER: &str = r#"#!/usr/bin/env bash
set -euo pipefail
_selection_output="$(LOOM_TOKENS_SELECT_FOR_LAUNCH=1 "$LOOM_DAEMON_BIN" tokens select \
    --workspace "$LOOM_WORKSPACE" --provider claude --export 2>/dev/null)"
eval "$_selection_output"
echo "child_env LOOM_TOKEN_NAME=${LOOM_TOKEN_NAME:-}"
echo "child_env CLAUDE_CODE_OAUTH_TOKEN=${CLAUDE_CODE_OAUTH_TOKEN:-}"
echo "child_env LOOM_ACCOUNT_NAME=${LOOM_ACCOUNT_NAME:-}"
"#;

fn claude_launch(adapter: &str, seats: &[&str]) -> ClaudeLaunch {
    use std::os::unix::fs::PermissionsExt;
    let dir = root();
    let pool = tempfile::tempdir().unwrap();
    for seat in seats {
        fs::write(pool.path().join(format!("{seat}.token")), format!("fake-oauth-{seat}")).unwrap();
    }
    let scripts = dir.path().join(".loom/scripts");
    fs::create_dir_all(&scripts).unwrap();
    let path = scripts.join("spawn-claude.sh");
    fs::write(&path, adapter).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    ClaudeLaunch { dir, pool }
}

impl ClaudeLaunch {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn pool(&self) -> &Path {
        self.pool.path()
    }

    /// The dispatch a daemon makes for an unpinned Claude launch, scrubbed of
    /// every variable this suite's own agent session may carry: the pool the
    /// test provisioned, and the launcher's environment naming `agent-9` — a
    /// real account, one the pool has marked exhausted — and nothing that pins.
    fn command(&self) -> Command {
        let mut cmd = command(self.path());
        cmd.args(["spawn-worker", "--scripts-dir"])
            .arg(self.path().join(".loom/scripts"))
            .args(["--", "-p", "hello"])
            .env("LOOM_RUNTIME", "claude")
            .env("LOOM_DAEMON_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("LOOM_SHARED_TOKENS_DIR", self.pool())
            .env("LOOM_TOKEN_NAME", "agent-9")
            .env_remove("LOOM_SPAWN_NO_EXPORT")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("LOOM_ACCOUNT_UPSTREAM_ID")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("LOOM_RESUME_ACCOUNT")
            .env_remove("LOOM_RESUME_SESSION_STORE")
            .env_remove("LOOM_SPAWN_CONTAINERIZED")
            .env_remove("LOOM_CLAUDE_SEAT_ACTIVE")
            .env_remove("LOOM_PRIVATE_LEASE_FD")
            .env_remove("LOOM_ACCOUNT_PROVIDER")
            .env_remove("LOOM_ACCOUNT_NAME");
        cmd
    }

    fn child<'a>(&self, stdout: &'a str, key: &str) -> Option<&'a str> {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(&format!("child_env {key}=")))
    }
}

/// Run a traced `spawn-worker` dispatch under `execution`'s sweep and journal
/// one usage record for it, so all three span types exist.
fn traced_claude_launch(
    launch: &ClaudeLaunch,
    execution: &str,
    cmd: &mut Command,
) -> std::process::Output {
    use loom_daemon::observability::runtime_usage::journal_usage;
    use loom_daemon::script_helpers::sweep_experiment::ModelUsageTotals;
    let root = launch.path();
    let sweep = lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
    sweep.command(cmd);
    let out = cmd.output().unwrap();
    let _ = lifecycle::finish_execution(root, execution, "success", Default::default());
    let now = chrono::Utc::now();
    let totals = ModelUsageTotals {
        model: "claude-test".into(),
        input: 1,
        ..Default::default()
    };
    journal_usage(root, execution, (now, now), Some(&[totals]), Some("claude")).unwrap();
    out
}

fn span_of(
    records: &[loom_daemon::telemetry::trace::SpanRecord],
    name: SpanName,
) -> Option<&loom_daemon::telemetry::trace::SpanRecord> {
    let matching: Vec<_> = records.iter().filter(|s| s.name == name).collect();
    assert!(matching.len() <= 1, "{} {name:?} spans", matching.len());
    matching.first().copied()
}

/// #15975: an unpinned Claude launch's seat is drawn by the launcher, so the
/// accepted preflight names it. The launcher's environment names `agent-9`, an
/// account the pool has marked exhausted; the pool hands the child `agent-2`;
/// all three span types say `agent-2`, read back off the child, and the
/// stale name and the credential reach no span. The adapter, handed the
/// launcher's pin, draws nothing — it refuses if it would have to.
#[test]
fn runtime_spans_name_the_claude_seat_the_launcher_drew() {
    use loom_daemon::tokens_pool::bad_tokens::mark_bad_in_dir;

    let launch = claude_launch(GATED_CLAUDE_ADAPTER, &["agent-2", "agent-9"]);
    mark_bad_in_dir(launch.pool(), "agent-9", "exhausted").unwrap();
    let mut cmd = launch.command();
    cmd.env("ANTHROPIC_API_KEY", "ambient-console-key");
    let out = traced_claude_launch(&launch, "claude-launcher-seat", &mut cmd);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        out.status.success(),
        "status={:?}\nstdout:\n{}\nstderr:\n{stderr}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    // The launcher's draw is the only draw: the adapter honored the pin.
    assert!(!stderr.contains("ADAPTER_WOULD_DRAW"), "{stderr}");
    assert_eq!(launch.child(&stdout, "LOOM_TOKEN_NAME"), Some("agent-2"), "{stdout}");
    assert_eq!(
        launch.child(&stdout, "CLAUDE_CODE_OAUTH_TOKEN"),
        Some("fake-oauth-agent-2"),
        "{stdout}"
    );
    // Gate 5: the ambient credential the adapter would have scrubbed is
    // scrubbed by the launcher instead, loudly and by name.
    assert_eq!(launch.child(&stdout, "ANTHROPIC_API_KEY"), Some(""), "{stdout}");
    assert!(stderr.contains("unsetting ambient ANTHROPIC_API_KEY"), "{stderr}");
    assert!(
        !stderr.contains("ambient-console-key"),
        "the scrub warning leaked the key: {stderr}"
    );
    // The account marker the daemon attributes the run by, as the adapter's
    // own draw writes it.
    assert!(stderr.contains("# LOOM_ACCOUNT name=agent-2"), "{stderr}");
    assert!(
        !stderr.contains("fake-oauth"),
        "credential material on the launch log: {stderr}"
    );

    let records = spans(launch.path());
    for name in [
        SpanName::RuntimePreflight,
        SpanName::RuntimeRun,
        SpanName::RuntimeUsage,
    ] {
        let span = span_of(&records, name).unwrap_or_else(|| panic!("{name:?}"));
        if name == SpanName::RuntimePreflight {
            assert_eq!(span.attributes["loom.result"], "accepted");
        }
        assert_eq!(
            span.attributes.get("llm.account").map(String::as_str),
            Some("agent-2"),
            "{name:?}"
        );
        assert!(!span.attributes.contains_key("loom.codex.account"), "{name:?}");
    }
    let wire = serde_json::to_string(&records).unwrap();
    assert!(!wire.contains("agent-9"), "the launcher's seat name leaked: {wire}");
    assert!(!wire.contains("fake-oauth"), "credential material leaked: {wire}");
}

/// #15418's carry-back, for the launch the launcher does not draw: a
/// contained copy owns its draw, and its `tokens select` carries the seat
/// back to the open run span. The preflight — closed before that draw — stays
/// without one. Direct `spawn-claude.sh` use and an older launcher have the
/// same shape.
#[test]
fn runtime_spans_follow_the_claude_seat_the_adapter_drew() {
    use loom_daemon::tokens_pool::bad_tokens::mark_bad_in_dir;

    let launch = claude_launch(DRAWING_CLAUDE_ADAPTER, &["agent-2", "agent-9"]);
    mark_bad_in_dir(launch.pool(), "agent-9", "exhausted").unwrap();
    // The recursion sentinel: this process is already inside the container,
    // where the adapter's copy draws from the mounted pool.
    let mut cmd = launch.command();
    cmd.env("LOOM_SPAWN_CONTAINERIZED", "1");
    let out = traced_claude_launch(&launch, "claude-adapter-seat", &mut cmd);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        out.status.success(),
        "status={:?}\nstdout:\n{}\nstderr:\n{stderr}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(launch.child(&stdout, "LOOM_TOKEN_NAME"), Some("agent-2"), "{stdout}");
    assert_eq!(
        launch.child(&stdout, "CLAUDE_CODE_OAUTH_TOKEN"),
        Some("fake-oauth-agent-2"),
        "{stdout}"
    );
    assert!(
        !stderr.contains("# LOOM_ACCOUNT name="),
        "the launcher drew inside a container: {stderr}"
    );

    let records = spans(launch.path());
    for name in [SpanName::RuntimeRun, SpanName::RuntimeUsage] {
        let span = span_of(&records, name).unwrap();
        assert_eq!(
            span.attributes.get("llm.account").map(String::as_str),
            Some("agent-2"),
            "{name:?}"
        );
        assert!(!span.attributes.contains_key("loom.codex.account"), "{name:?}");
    }
    let preflight = span_of(&records, SpanName::RuntimePreflight).unwrap();
    assert_eq!(preflight.attributes["loom.result"], "accepted");
    assert!(!preflight.attributes.contains_key("llm.account"));
    let wire = serde_json::to_string(&records).unwrap();
    assert!(!wire.contains("agent-9"), "the launcher's seat name leaked: {wire}");
    assert!(!wire.contains("fake-oauth"), "credential material leaked: {wire}");
}

/// #15975 AC 6: a caller that already pinned is byte-identical — the launcher
/// neither draws (an empty pool is no refusal) nor scrubs, the preflight names
/// the pinned seat as it did (#15418), and the adapter's skipped branch keeps
/// the child's environment exactly as the caller left it.
#[test]
fn a_caller_pinned_claude_launch_is_untouched_by_the_launcher_draw() {
    for (bypass, value, token) in [
        ("LOOM_SPAWN_NO_EXPORT", "1", ""),
        ("CLAUDE_CODE_OAUTH_TOKEN", "caller-opaque", "caller-opaque"),
    ] {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &[]);
        let mut cmd = launch.command();
        cmd.env(bypass, value)
            .env("ANTHROPIC_API_KEY", "ambient-console-key");
        let out = traced_claude_launch(&launch, "claude-caller-pinned", &mut cmd);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{bypass}: status={:?}\n{stderr}", out.status.code());
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert_eq!(launch.child(&stdout, "LOOM_TOKEN_NAME"), Some("agent-9"), "{bypass}: {stdout}");
        assert_eq!(
            launch.child(&stdout, "CLAUDE_CODE_OAUTH_TOKEN"),
            Some(token),
            "{bypass}: {stdout}"
        );
        assert_eq!(
            launch.child(&stdout, "ANTHROPIC_API_KEY"),
            Some("ambient-console-key"),
            "{bypass}: the skipped branch keeps the environment byte-identical"
        );
        assert!(!stderr.contains("# LOOM_ACCOUNT name="), "{bypass}: {stderr}");
        let records = spans(launch.path());
        let preflight = span_of(&records, SpanName::RuntimePreflight).unwrap();
        assert_eq!(preflight.attributes["loom.result"], "accepted", "{bypass}");
        assert_eq!(
            preflight.attributes.get("llm.account").map(String::as_str),
            Some("agent-9"),
            "{bypass}: the caller's pinned seat, as before"
        );
    }
}

/// #15975 AC 5: a draw that cannot be honoured refuses the launch closed at
/// the credential boundary — exit 78, the typed rejection marker, a rejected
/// preflight naming the stage, no run span — and the adapter never runs, so
/// there is no fallthrough to a second draw.
#[test]
fn a_launcher_draw_failure_refuses_the_launch_at_the_credential_stage() {
    use loom_daemon::tokens_pool::bad_tokens::mark_bad_in_dir;
    let all_bad: fn(&Path) = |pool: &Path| {
        for seat in ["agent-2", "agent-9"] {
            mark_bad_in_dir(pool, seat, "exhausted").unwrap();
        }
    };
    let agent_9_bad: fn(&Path) =
        |pool: &Path| mark_bad_in_dir(pool, "agent-9", "exhausted").unwrap();
    for (seats, prepare, resume, expected) in [
        (vec![], None::<fn(&Path)>, None, "Token directory does not exist"),
        (vec!["agent-2", "agent-9"], Some(all_bad), None, "All 2 tokens"),
        // Gate 3: a resume pin on an unusable account never falls back to the
        // healthy agent-2 a draw would hand out.
        (
            vec!["agent-2", "agent-9"],
            Some(agent_9_bad),
            Some("agent-9"),
            "Pinned account 'agent-9' cannot be used",
        ),
        (
            vec!["agent-2", "agent-9"],
            Some(agent_9_bad),
            Some("gone"),
            "Pinned account 'gone' cannot be used",
        ),
    ] {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &seats);
        if let Some(prepare) = prepare {
            prepare(launch.pool());
        }
        let execution = "claude-refused";
        let root = launch.path();
        let sweep = lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
        let mut cmd = launch.command();
        if let Some(pin) = resume {
            cmd.env("LOOM_RESUME_ACCOUNT", pin);
        }
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(
            out.status.code(),
            Some(78),
            "EX_CONFIG, the code the adapter exits with:\n{stderr}"
        );
        assert!(
            stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=credential"),
            "{expected}:\n{stderr}"
        );
        assert!(stderr.contains("Claude account selection failed"), "{expected}:\n{stderr}");
        assert!(stderr.contains(expected), "{expected}:\n{stderr}");
        assert!(!stdout.contains("child_env"), "the adapter ran:\n{stdout}");
        assert!(
            stdout.is_empty() && !stderr.contains("ADAPTER_WOULD_DRAW"),
            "{stdout}\n{stderr}"
        );
        assert!(!stderr.contains("fake-oauth"), "{stderr}");
        let _ = lifecycle::finish_execution(root, execution, "rejected", Default::default());
        let records = spans(root);
        let preflight = span_of(&records, SpanName::RuntimePreflight).unwrap();
        assert_eq!(preflight.attributes["loom.result"], "rejected", "{expected}");
        assert_eq!(preflight.attributes["loom.admission.stage"], "credential", "{expected}");
        assert!(
            span_of(&records, SpanName::RuntimeRun).is_none(),
            "{expected}: a refused launch runs nothing"
        );
        assert!(!serde_json::to_string(&records)
            .unwrap()
            .contains("fake-oauth"));
    }
}

/// #15975 AC 4: every gate of the adapter's own selection block, through the
/// real launcher — the `--model` precedence, `--auto-unpin`, the `LOOM_ROLE`
/// affinity key, and the stand-down for a non-`claude` account provider.
#[test]
fn the_launcher_draw_passes_the_adapter_gates_to_the_pool() {
    use loom_daemon::tokens_pool::{affinity, bad_tokens};
    let seats = ["agent-2", "agent-9"];
    let seat_of =
        |launch: &ClaudeLaunch, tag: &str, tune: &mut dyn FnMut(&mut Command)| -> String {
            let mut cmd = launch.command();
            tune(&mut cmd);
            let out = traced_claude_launch(launch, tag, &mut cmd);
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "{tag}: status={:?}\n{stderr}", out.status.code());
            assert!(stderr.contains("# LOOM_ACCOUNT name="), "{tag}: {stderr}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            launch
                .child(&stdout, "LOOM_TOKEN_NAME")
                .unwrap_or_default()
                .to_owned()
        };

    // Gate 2: the `.bad_tokens` skip narrows to the class of the model the
    // adapter will run — an explicit `--model` over `LOOM_MODEL`. `agent-2` is
    // bad for `sonnet` only and the one allowlisted account, so whenever it is
    // eligible it is the seat.
    {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &seats);
        // The pool's control files are written straight into the shared pool
        // the launch is pointed at: a workspace-anchored writer would resolve
        // this test process's own pool instead.
        bad_tokens::mark_bad_in_dir(
            launch.pool(),
            "agent-2",
            &bad_tokens::scoped_reason("exhausted", Some("sonnet")),
        )
        .unwrap();
        fs::write(launch.pool().join(".allowlist"), "agent-2\n").unwrap();
        let mut none = |_: &mut Command| {};
        assert_eq!(
            seat_of(&launch, "claude-model-opus", &mut |cmd: &mut Command| {
                cmd.args(["--model", "opus"]);
            }),
            "agent-2",
            "bad only for sonnet"
        );
        assert_eq!(
            seat_of(&launch, "claude-model-sonnet", &mut |cmd: &mut Command| {
                cmd.args(["--model", "sonnet"]);
            }),
            "agent-9",
            "bad for sonnet"
        );
        assert_eq!(
            seat_of(&launch, "claude-model-none", &mut none),
            "agent-9",
            "no model: account-wide"
        );
        assert_eq!(
            seat_of(&launch, "claude-env-model", &mut |cmd: &mut Command| {
                cmd.env("LOOM_MODEL", "opus");
            }),
            "agent-2",
            "the env tier"
        );
        assert_eq!(
            seat_of(&launch, "claude-model-wins", &mut |cmd: &mut Command| {
                cmd.env("LOOM_MODEL", "opus").args(["--model", "sonnet"]);
            }),
            "agent-9",
            "the flag wins over the env tier"
        );
    }
    // Gate 1: `--auto-unpin` runs before the draw. Every pinned account is
    // over the failure threshold, so the pin is cleared instead of trapping
    // the launch on an exhausted account.
    {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &seats);
        bad_tokens::mark_bad_in_dir(launch.pool(), "agent-9", "exhausted").unwrap();
        fs::write(launch.pool().join(".allowlist"), "agent-9\n").unwrap();
        fs::write(
            launch.pool().join(".failure_counts"),
            json!({"agent-9": {"count": loom_daemon::tokens_pool::failure_counts::DEFAULT_THRESHOLD,
                               "last_failure": "2026-12-01T00:00:00Z"}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(seat_of(&launch, "claude-auto-unpin", &mut |_| {}), "agent-2");
        assert!(!launch.pool().join(".allowlist").exists(), "the exhausted pin was cleared");
        assert!(
            !launch.pool().join(".failure_counts").exists(),
            "the failure counters were reset with it"
        );
    }
    // Gate 6: `LOOM_ROLE` is the prompt-cache affinity key — a role's launch
    // lands on the account that last ran it, ahead of the rotation.
    {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &seats);
        fs::write(
            launch.path().join(".loom/config.json"),
            json!({
                "observability": {"enabled": true, "exporter": "otlp", "endpoint": "http://127.0.0.1:4318"},
                "tokens": {"cacheAffinity": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        fs::create_dir_all(launch.path().join(".loom/roles")).unwrap();
        fs::write(launch.path().join(".loom/roles/builder.json"), r#"{"runtimeRequirements":[]}"#)
            .unwrap();
        fs::write(
            launch.pool().join(".ranking"),
            "agent-9|available|0.10\nagent-2|available|0.10\n",
        )
        .unwrap();
        fs::write(launch.pool().join(".rotation_cursor"), "0").unwrap();
        let at = (chrono::Utc::now() - chrono::Duration::seconds(60))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        fs::write(
            launch.pool().join(affinity::STATE_FILE),
            json!({ affinity::affinity_key(launch.path(), "builder"): {"account": "agent-2", "at": at} }).to_string(),
        )
        .unwrap();
        // The affinity switches are env > config, so the suite's own agent
        // session must not carry one in.
        fn as_role(role: Option<&str>) -> impl FnMut(&mut Command) + '_ {
            move |cmd: &mut Command| {
                cmd.env_remove("LOOM_TOKEN_CACHE_AFFINITY")
                    .env_remove("LOOM_TOKEN_CACHE_AFFINITY_ROLES");
                match role {
                    Some(role) => cmd.env("LOOM_ROLE", role),
                    None => cmd.env_remove("LOOM_ROLE"),
                };
            }
        }
        for tag in [
            "claude-affinity-1",
            "claude-affinity-2",
            "claude-affinity-3",
        ] {
            assert_eq!(
                seat_of(&launch, tag, &mut as_role(Some("builder"))),
                "agent-2",
                "{tag}: the role's warm account"
            );
        }
        // An affine pick is no rotation: the cursor is untouched, so a launch
        // with no role still gets the rotation's first account.
        assert_eq!(seat_of(&launch, "claude-rotation", &mut as_role(None)), "agent-9");
    }
    // Gate 4: only the `claude` pool is launcher-drawn. Under any other
    // `accountProvider` the launcher pins nothing and the adapter's own
    // selection is exactly what decides the launch.
    {
        let launch = claude_launch(GATED_CLAUDE_ADAPTER, &seats);
        let runtimes = launch.path().join(".loom/runtimes");
        fs::create_dir_all(&runtimes).unwrap();
        fs::write(runtimes.join("claude.json"), r#"{"accountProvider":"codex"}"#).unwrap();
        let execution = "claude-other-provider";
        let root = launch.path();
        let sweep = lifecycle::begin(root, execution, SpanName::Sweep, Default::default()).unwrap();
        let mut cmd = launch.command();
        sweep.command(&mut cmd);
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(
            out.status.code(),
            Some(99),
            "the adapter, and only it, was left to draw:\n{stderr}"
        );
        assert!(stderr.contains("ADAPTER_WOULD_DRAW"), "{stderr}");
        assert!(!stderr.contains("# LOOM_ACCOUNT name="), "{stderr}");
        let _ = lifecycle::finish_execution(root, execution, "exited", Default::default());
        let records = spans(root);
        let preflight = span_of(&records, SpanName::RuntimePreflight).unwrap();
        assert_eq!(preflight.attributes["loom.result"], "accepted");
        assert!(!preflight.attributes.contains_key("llm.account"));
    }
}

/// The two halves of the carry-back contract: the shipped adapter marks its
/// one launch-time `tokens select` -- the command that runs the argument list
/// it built for that draw -- with the variable the daemon keys on, and nothing
/// else does. The wrapper's mid-run rotation reselect and the Codex adapter's
/// own draw name a seat the launcher is accountable for in another way.
#[test]
fn the_shipped_claude_adapter_marks_exactly_its_launch_time_draw() {
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    let shipped = |file: &str| fs::read_to_string(scripts.join(file)).unwrap();
    let adapter = shipped("spawn-claude.sh");
    assert!(
        adapter.contains("_select_args=(tokens select "),
        "the argument list the marked command runs is the `tokens select` one"
    );
    let marked: Vec<&str> = adapter
        .lines()
        .filter(|line| line.contains("LOOM_TOKENS_SELECT_FOR_LAUNCH=1"))
        .collect();
    assert_eq!(marked.len(), 1, "{marked:?}");
    assert!(
        marked[0].contains("\"${_select_args[@]}\""),
        "the marker rides the launch-time draw itself: {}",
        marked[0]
    );
    for file in ["claude-wrapper.sh", "spawn-codex.sh", "spawn-worker.sh"] {
        assert!(
            !shipped(file).contains("LOOM_TOKENS_SELECT_FOR_LAUNCH"),
            "{file} must not mark a draw"
        );
    }
}
