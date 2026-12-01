//! #16148: a `loom.role_attempt` carries the model its launch resolved, read
//! back off its own `loom.runtime.run` span — for every runtime, since the
//! launcher is the one that knows.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use super::*;
use crate::observability::lifecycle::{
    attributes, role_command, role_invocation, RoleSlot, ROLE_CONTEXT,
};
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::{
    journal::Journal, store::TraceStore, SpanName, SpanStatus, TraceContext,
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

fn run(parent: &TraceContext, model: Option<&str>) -> SpanRecord {
    let mut attrs = TraceAttributes::new();
    attrs.insert("loom.runtime".into(), "opencode".into());
    if let Some(model) = model {
        attrs.insert(MODEL.into(), model.into());
    }
    SpanRecord {
        context: parent.derived_child(&["loom.runtime.run", model.unwrap_or("none")]),
        parent_span_id: Some(parent.span_id.clone()),
        name: SpanName::RuntimeRun,
        started_at: chrono::Utc::now(),
        ended_at: chrono::Utc::now(),
        status: SpanStatus::Ok,
        attributes: attrs,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Runs that agree name their model; a blank names nothing; a disagreement
/// (two launches under one attempt) names neither; no run names nothing.
#[test]
fn the_runs_must_agree_on_one_named_model() {
    let parent = TraceContext::root(true);
    assert_eq!(agreed_model(&[run(&parent, Some("glm-5.4"))])[MODEL], "glm-5.4");
    assert_eq!(
        agreed_model(&[
            run(&parent, Some("glm-5.4")),
            run(&parent, Some(" glm-5.4 "))
        ])[MODEL],
        "glm-5.4"
    );
    assert!(agreed_model(&[run(&parent, None), run(&parent, Some(""))]).is_empty());
    assert!(agreed_model(&[]).is_empty());
    assert!(agreed_model(&[run(&parent, Some("glm-5.4")), run(&parent, Some("sonnet"))]).is_empty());
    // A run that names none does not contradict the one that does.
    assert_eq!(
        agreed_model(&[run(&parent, None), run(&parent, Some("sonnet"))])[MODEL],
        "sonnet"
    );
}
