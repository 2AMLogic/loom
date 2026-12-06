//! #16148: a `loom.role_attempt` carries the model its launch resolved, read
//! back off its own `loom.runtime.run` span — for every runtime, since the
//! launcher is the one that knows, and for every close, since the journal is
//! the one that copies it.
//!
//! #16598: the same close carries `loom.pool.key`, the API-key pool label the
//! launch selected, on the same rule — read off the attempt's own run span,
//! whatever became of the attempt and whatever model it launched.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use super::*;
use crate::observability::lifecycle::{
    attributes, role_command, role_invocation, RoleSlot, ROLE_CONTEXT,
};
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::journal::role_model::{MODEL, POOL_KEY};
use crate::telemetry::trace::{
    journal::Journal, store::TraceStore, SpanName, SpanRecord, SpanStatus, TraceContext,
};

fn traced_root() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("Loom-UI-")
        .tempdir()
        .unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
    dir
}

fn drained(root: &Path, trace: &crate::observability::lifecycle::RoleTrace) -> Vec<SpanRecord> {
    let store = TraceStore::new(root);
    let journal = Journal::for_context(&store.path(root, &trace.execution));
    let mut spans = Vec::new();
    journal
        .drain(|s| {
            spans.push(s);
            Ok(())
        })
        .unwrap();
    spans
}

/// Stand-in for `role_runner::launch` + `worker_spawn::run`: the attempt is
/// opened with the launch's runtime noted, then the run span the launcher
/// opens under it carries whatever identity it resolved. `finish` is how a
/// child whose exit was observed closes it; an open one stays `Started`.
fn launch_run(runtime: &str, attrs: TraceAttributes, finish: bool) {
    let mut command = Command::new("true");
    crate::observability::lifecycle::role_runtime::note_launch(&command, Some(runtime));
    role_command(&mut command);
    ROLE_CONTEXT.with(|slot| {
        let slot = slot.borrow();
        let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
            panic!("the launch opened the attempt");
        };
        let run = attempt.child(SpanName::RuntimeRun, attrs).unwrap();
        if finish {
            run.finish("success", SpanStatus::Ok);
        }
    });
}

fn attempt_of<'a>(spans: &'a [SpanRecord], context: &TraceContext) -> &'a SpanRecord {
    spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt && s.context == *context)
        .unwrap()
}

/// The reported shape: an OpenCode tick's draw pins no model, so before this
/// its attempt carried none; the launcher's profile selection is on the run
/// span, and the attempt now takes it from there.
#[test]
#[serial_test::serial] // `loom.repo` resolution reads the process-global `LOOM_REPO`
fn an_attempt_carries_the_model_its_run_span_launched_with() {
    for (runtime, model) in [
        ("opencode", "glm-5.4"),
        ("claude", "sonnet"),
        ("codex", "gpt-5.3-codex"),
    ] {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "builder", || {
            launch_run(
                runtime,
                attributes(&[("loom.runtime", runtime), ("loom.model", model)]),
                true,
            );
            RoleTickOutcome::Success
        });
        let trace = trace.expect("a launched tick returns its trace");
        let spans = drained(dir.path(), &trace);
        let attempt = attempt_of(&spans, &trace.context);
        assert_eq!(attempt.attributes["loom.runtime"], runtime);
        assert_eq!(attempt.attributes["loom.model"], model, "{runtime}");
        assert_eq!(attempt.attributes["loom.result"], "success");
        // The key is the lifecycle allowlist's own, so export keeps it.
        assert_eq!(attempt.clone().bounded().attributes["loom.model"], model);
    }
}

/// A tick killed at its ceiling leaves the child's run span open; its model
/// is still the attempt's.
#[test]
#[serial_test::serial]
fn an_open_run_span_still_names_the_attempts_model() {
    let dir = traced_root();
    let (_, trace) = role_invocation(dir.path(), "judge", || {
        launch_run(
            "opencode",
            attributes(&[("loom.runtime", "opencode"), ("loom.model", "glm-5.4")]),
            false,
        );
        RoleTickOutcome::Failure("timed out".into())
    });
    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace);
    let attempt = attempt_of(&spans, &trace.context);
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");
}

/// A launch that named no model (a CLI on its own default) leaves the attempt
/// without one — absent, never an empty value — and a model on some other
/// child of the attempt is not the launch's.
#[test]
#[serial_test::serial]
fn an_attempt_whose_launch_named_no_model_carries_none() {
    let dir = traced_root();
    let (_, trace) = role_invocation(dir.path(), "champion", || {
        launch_run("claude", attributes(&[("loom.runtime", "claude")]), true);
        ROLE_CONTEXT.with(|slot| {
            let slot = slot.borrow();
            let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
                panic!("the launch opened the attempt");
            };
            attempt
                .child(SpanName::Tool, attributes(&[("loom.model", "not-the-launch")]))
                .unwrap()
                .finish("success", SpanStatus::Ok);
        });
        RoleTickOutcome::Success
    });
    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace);
    let attempt = attempt_of(&spans, &trace.context);
    assert!(!attempt.attributes.contains_key("loom.model"));
    assert!(!attempt.attributes.contains_key("loom.role_draw.model"));
}

/// A step-dispatched attempt's shape: the step's `loom.sweep` root, a
/// `loom.phase` under it, the attempt under that, and the launcher's run span
/// under the attempt — named after the journal a live `step-builder-16148`
/// trace on 0.20.69 held. `finish_run` is how a child whose exit was observed
/// closes its run span; an open one is a step a roll or a crash took.
fn step_attempt(
    execution: &str,
    runtime: &str,
    model: Option<&str>,
    pool_key: Option<&str>,
    finish_run: bool,
) -> (tempfile::TempDir, Span) {
    let dir = traced_root();
    let sweep = begin(dir.path(), execution, SpanName::Sweep, TraceAttributes::new()).unwrap();
    step_launch(&sweep, runtime, model, pool_key, finish_run);
    (dir, sweep)
}

/// The launch's `loom.runtime.run` attributes, as `worker_spawn` opens them:
/// the runtime, and the model and API-key pool label it resolved, if any.
fn launch_attributes(
    runtime: &str,
    model: Option<&str>,
    pool_key: Option<&str>,
) -> TraceAttributes {
    let mut launch = attributes(&[("loom.runtime", runtime)]);
    if let Some(model) = model {
        launch.insert(MODEL.into(), model.into());
    }
    if let Some(pool_key) = pool_key {
        launch.insert(POOL_KEY.into(), pool_key.into());
    }
    launch
}

/// Open a step's attempt under `sweep` — the shape `sweep-checkpoint begin`
/// journals — and the launcher's run span under it. The attempt, still open.
fn step_launch(
    sweep: &Span,
    runtime: &str,
    model: Option<&str>,
    pool_key: Option<&str>,
    finish_run: bool,
) -> Span {
    let begun = checkpoint_begin_observation(
        &sweep.journal,
        sweep.context(),
        None,
        16148,
        "builder",
        None,
        None,
        "o/r",
    )
    .unwrap();
    let attempt = Span {
        journal: sweep.journal.clone(),
        active: begun,
    };
    let run = attempt
        .child(SpanName::RuntimeRun, launch_attributes(runtime, model, pool_key))
        .unwrap();
    if finish_run {
        run.finish("success", SpanStatus::Ok);
    }
    attempt
}

/// A second attempt under the same sweep, opened beside the first. The
/// checkpoint open supersedes an active attempt of the same role, which a
/// real retry never meets (it is a new step), so this journals the step's
/// shape directly.
fn sibling_attempt(
    sweep: &Span,
    runtime: &str,
    model: Option<&str>,
    pool_key: Option<&str>,
    finish_run: bool,
) -> Span {
    let step = attributes(&[("loom.phase", "builder"), ("loom.role", "builder")]);
    let attempt = sweep
        .child(SpanName::Phase, step.clone())
        .unwrap()
        .child(SpanName::RoleAttempt, step)
        .unwrap();
    let run = attempt
        .child(SpanName::RuntimeRun, launch_attributes(runtime, model, pool_key))
        .unwrap();
    if finish_run {
        run.finish("success", SpanStatus::Ok);
    }
    attempt
}

fn step_attempt_span(sweep: &Span) -> SpanRecord {
    drained_spans(sweep)
        .into_iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap()
}

/// A step's attempt is closed by the step's `loom.sweep` close, which sweeps
/// it (#14407) — never by the role runner's close, so the role runner's copy
/// never ran for it and every step-dispatched attempt (every Builder step
/// among them) exported with no model. The model lands on it there too.
#[test]
fn a_step_attempt_swept_by_its_sweep_close_carries_the_run_spans_model() {
    for (runtime, model) in [("opencode", "glm-5.4"), ("claude", "sonnet")] {
        let (dir, sweep) = step_attempt("step-observed", runtime, Some(model), None, true);
        let observed = StepEndObserved {
            result: "success".into(),
            runtime: Some(runtime.into()),
        };
        finish_execution_observing(
            dir.path(),
            "step-observed",
            "success",
            TraceAttributes::new(),
            Some(&observed),
        )
        .unwrap();
        let spans = drained_spans(&sweep);
        let attempt = spans
            .iter()
            .find(|s| s.name == SpanName::RoleAttempt)
            .unwrap();
        assert_eq!(attempt.attributes["loom.timing_source"], "terminal_observed");
        assert_eq!(attempt.attributes["loom.runtime"], runtime);
        assert_eq!(attempt.attributes["loom.model"], model, "{runtime}");
        // The phase above the attempt is not the launch.
        let phase = spans.iter().find(|s| s.name == SpanName::Phase).unwrap();
        assert!(!phase.attributes.contains_key("loom.model"));
    }

    // A close that observed nothing (a kill, a lost step) still names the
    // launch, from a run span that is still open.
    let (dir, sweep) = step_attempt("step-unobserved", "opencode", Some("glm-5.4"), None, false);
    finish_execution(
        dir.path(),
        "step-unobserved",
        "process_lost",
        attributes(&[(FAILURE_CLASS, "supervisor-lost")]),
    )
    .unwrap();
    let attempt = step_attempt_span(&sweep);
    assert_eq!(attempt.attributes["loom.result"], "exit_unobserved");
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");

    // Recovery's own close of a whole abandoned journal.
    let (_dir, sweep) = step_attempt("step-abandoned", "opencode", Some("glm-5.4"), None, true);
    sweep
        .journal
        .finish_abandoned(|_| true, attributes(&[("loom.result", "process_lost")]))
        .unwrap();
    let attempt = step_attempt_span(&sweep);
    assert_eq!(attempt.attributes["loom.result"], "process_lost");
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");

    // A launch that named none leaves the swept attempt without one.
    let (dir, sweep) = step_attempt("step-unnamed", "opencode", None, None, true);
    finish_execution(dir.path(), "step-unnamed", "success", TraceAttributes::new()).unwrap();
    let attempt = step_attempt_span(&sweep);
    assert!(!attempt.attributes.contains_key("loom.model"));
}

/// `finish_attempt` is the close a rejected launch gives the attempt it
/// opened; one that launched first closes the same way.
#[test]
fn finish_attempt_carries_the_run_spans_model() {
    let (_dir, sweep) = step_attempt("step-rejected", "opencode", Some("glm-5.4"), None, true);
    let active = sweep
        .journal
        .active()
        .unwrap()
        .into_iter()
        .find(|a| a.record.name == SpanName::RoleAttempt)
        .unwrap();
    Span {
        journal: sweep.journal.clone(),
        active,
    }
    .finish_attempt("failure", SpanStatus::Error, Some(false));
    let attempt = step_attempt_span(&sweep);
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");
    assert_eq!(attempt.attributes["loom.attempt.worked"], "false");
}

/// #16598: a role-runner tick's own close carries `loom.pool.key`, the API-key
/// pool label its launch selected, beside the outcome — for the launch that
/// succeeded and the one the provider refused alike.
#[test]
#[serial_test::serial]
fn a_standalone_attempt_carries_the_pool_key_of_its_launch_however_it_ended() {
    let dir = traced_root();
    let (_, trace) = role_invocation(dir.path(), "builder", || {
        launch_run(
            "opencode",
            launch_attributes("opencode", Some("glm-5.4"), Some("zai-seat-a")),
            true,
        );
        RoleTickOutcome::Success
    });
    let trace = trace.expect("a launched tick returns its trace");
    let spans = drained(dir.path(), &trace);
    let attempt = attempt_of(&spans, &trace.context);
    assert_eq!(attempt.attributes["loom.result"], "success");
    assert_eq!(attempt.attributes["loom.pool.key"], "zai-seat-a");
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");
    // The key is the allowlist's own, so export keeps it.
    assert_eq!(attempt.clone().bounded().attributes["loom.pool.key"], "zai-seat-a");

    // The launch the provider refused: the attempt still names the seat.
    let dir = traced_root();
    let (_, trace) = role_invocation(dir.path(), "builder", || {
        launch_run(
            "opencode",
            launch_attributes("opencode", Some("glm-5.4"), Some("zai-seat-a")),
            false,
        );
        note_role_failure(step::PROVIDER_EXHAUSTED.failure(Some(1)));
        RoleTickOutcome::Failure("provider exhausted".into())
    });
    let trace = trace.unwrap();
    let spans = drained(dir.path(), &trace);
    let attempt = attempt_of(&spans, &trace.context);
    assert_eq!(attempt.attributes["loom.result"], "failure");
    assert_eq!(attempt.attributes[FAILURE_CLASS], "step-provider-exhausted");
    assert_eq!(attempt.attributes["loom.pool.key"], "zai-seat-a");
}

/// A subscription seat is not an API-key pool label: a launch that named only
/// `llm.account`, or no seat at all, leaves the attempt without `loom.pool.key`.
#[test]
#[serial_test::serial]
fn a_standalone_attempt_without_an_api_pool_selection_carries_no_pool_key() {
    for seat in [Some("agent-9"), None] {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "champion", || {
            let mut launch = launch_attributes("claude", Some("sonnet"), None);
            if let Some(seat) = seat {
                launch.insert("llm.account".into(), seat.into());
            }
            launch_run("claude", launch, true);
            RoleTickOutcome::Success
        });
        let trace = trace.unwrap();
        let spans = drained(dir.path(), &trace);
        let attempt = attempt_of(&spans, &trace.context);
        assert_eq!(attempt.attributes["loom.model"], "sonnet");
        assert!(!attempt.attributes.contains_key("loom.pool.key"), "{seat:?}");
    }
}

/// A step's attempt, swept by the step's `loom.sweep` close (#14407 — every
/// Builder step): the label lands beside the mirrored outcome, for the step
/// that succeeded and the one that ended provider-exhausted alike.
#[test]
fn a_step_attempt_carries_the_pool_key_of_its_launch_however_it_ended() {
    let (dir, sweep) =
        step_attempt("step-ok", "opencode", Some("glm-5.4"), Some("zai-seat-b"), true);
    let observed = StepEndObserved {
        result: "success".into(),
        runtime: Some("opencode".into()),
    };
    finish_execution_observing(
        dir.path(),
        "step-ok",
        "success",
        TraceAttributes::new(),
        Some(&observed),
    )
    .unwrap();
    let attempt = step_attempt_span(&sweep);
    assert_eq!(attempt.attributes["loom.result"], "success");
    assert_eq!(attempt.attributes["loom.pool.key"], "zai-seat-b");
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");

    let (dir, sweep) =
        step_attempt("step-exhausted", "opencode", Some("glm-5.4"), Some("zai-seat-a"), true);
    let observed = StepEndObserved {
        result: "failure".into(),
        runtime: Some("opencode".into()),
    };
    finish_execution_observing(
        dir.path(),
        "step-exhausted",
        "failure",
        step::PROVIDER_EXHAUSTED.failure(Some(1)).attributes(),
        Some(&observed),
    )
    .unwrap();
    let spans = drained_spans(&sweep);
    let attempt = spans
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(attempt.attributes["loom.result"], "failure");
    assert_eq!(attempt.attributes[FAILURE_CLASS], "step-provider-exhausted");
    assert_eq!(attempt.attributes["loom.pool.key"], "zai-seat-a");
    // The key is the allowlist's own, so export keeps it.
    assert_eq!(attempt.clone().bounded().attributes["loom.pool.key"], "zai-seat-a");
    // The phase above the attempt is not the launch.
    let phase = spans.iter().find(|s| s.name == SpanName::Phase).unwrap();
    assert!(!phase.attributes.contains_key("loom.pool.key"));
}

/// A retry is another account in the same trace (#16598): the attempt the
/// provider exhausted and its successful retry each keep their own label,
/// located by their exact trace and span ids. The retry's run names no model,
/// so the label is read off the run span on its own, never with the model.
#[test]
fn each_attempt_in_one_trace_keeps_its_own_pool_key_across_a_retry() {
    let dir = traced_root();
    let sweep = begin(dir.path(), "step-retry", SpanName::Sweep, TraceAttributes::new()).unwrap();
    let exhausted = step_launch(&sweep, "opencode", Some("glm-5.4"), Some("zai-seat-a"), true);
    let retried = sibling_attempt(&sweep, "opencode", None, Some("zai-seat-b"), true);
    // The retry closes first, with the exhausted attempt's run in the journal.
    retried.finish_attempt("success", SpanStatus::Ok, Some(true));
    // The exhausted attempt is swept by the step's close.
    let observed = StepEndObserved {
        result: "failure".into(),
        runtime: Some("opencode".into()),
    };
    finish_execution_observing(
        dir.path(),
        "step-retry",
        "failure",
        step::PROVIDER_EXHAUSTED.failure(Some(1)).attributes(),
        Some(&observed),
    )
    .unwrap();

    let spans = drained_spans(&sweep);
    let first = attempt_of(&spans, exhausted.context());
    let second = attempt_of(&spans, retried.context());
    assert_eq!(first.context.trace_id, second.context.trace_id);
    assert_ne!(first.context.span_id, second.context.span_id);
    assert_eq!(first.attributes["loom.result"], "failure");
    assert_eq!(first.attributes[FAILURE_CLASS], "step-provider-exhausted");
    assert_eq!(first.attributes["loom.pool.key"], "zai-seat-a");
    assert_eq!(first.attributes["loom.model"], "glm-5.4");
    assert_eq!(second.attributes["loom.result"], "success");
    assert_eq!(second.attributes["loom.pool.key"], "zai-seat-b");
    assert!(!second.attributes.contains_key("loom.model"));
}

fn drained_spans(sweep: &Span) -> Vec<SpanRecord> {
    let mut spans = Vec::new();
    sweep
        .journal
        .drain(|s| {
            spans.push(s);
            Ok(())
        })
        .unwrap();
    spans
}
