//! #16148: a `loom.role_attempt` carries the model its launch resolved, read
//! back off its own `loom.runtime.run` span — for every runtime, since the
//! launcher is the one that knows, and for every close, since the journal is
//! the one that copies it.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use super::*;
use crate::observability::lifecycle::{
    attributes, role_command, role_invocation, RoleSlot, ROLE_CONTEXT,
};
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::journal::role_model::MODEL;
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
    finish_run: bool,
) -> (tempfile::TempDir, Span) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
    let sweep = begin(dir.path(), execution, SpanName::Sweep, TraceAttributes::new()).unwrap();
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
    let mut launch = attributes(&[("loom.runtime", runtime)]);
    if let Some(model) = model {
        launch.insert(MODEL.into(), model.into());
    }
    let run = Span {
        journal: sweep.journal.clone(),
        active: begun,
    }
    .child(SpanName::RuntimeRun, launch)
    .unwrap();
    if finish_run {
        run.finish("success", SpanStatus::Ok);
    }
    (dir, sweep)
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
        let (dir, sweep) = step_attempt("step-observed", runtime, Some(model), true);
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
    let (dir, sweep) = step_attempt("step-unobserved", "opencode", Some("glm-5.4"), false);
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
    let (_dir, sweep) = step_attempt("step-abandoned", "opencode", Some("glm-5.4"), true);
    sweep
        .journal
        .finish_abandoned(|_| true, attributes(&[("loom.result", "process_lost")]))
        .unwrap();
    let attempt = step_attempt_span(&sweep);
    assert_eq!(attempt.attributes["loom.result"], "process_lost");
    assert_eq!(attempt.attributes["loom.model"], "glm-5.4");

    // A launch that named none leaves the swept attempt without one.
    let (dir, sweep) = step_attempt("step-unnamed", "opencode", None, true);
    finish_execution(dir.path(), "step-unnamed", "success", TraceAttributes::new()).unwrap();
    let attempt = step_attempt_span(&sweep);
    assert!(!attempt.attributes.contains_key("loom.model"));
}

/// `finish_attempt` is the close a rejected launch gives the attempt it
/// opened; one that launched first closes the same way.
#[test]
fn finish_attempt_carries_the_run_spans_model() {
    let (_dir, sweep) = step_attempt("step-rejected", "opencode", Some("glm-5.4"), true);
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
