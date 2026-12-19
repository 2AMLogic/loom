//! Run one CLI invocation as the worker of a step the step engine dispatched,
//! and read that step's closing `loom.role_attempt` (#17194).

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Output};

use loom_daemon::observability::lifecycle::{self, Span};
use loom_daemon::telemetry::trace::journal::Journal;
use loom_daemon::telemetry::trace::store::{TraceStore, CONTEXT_FILE_ENV, TRACEPARENT_ENV};
use loom_daemon::telemetry::trace::{SpanName, TraceAttributes};

/// This process's inherited trace, pointed at `root`'s `execution` until
/// dropped: what the step engine's launch environment hands `worker_spawn`.
struct InheritedTrace {
    traceparent: Option<OsString>,
    context_file: Option<OsString>,
}

impl InheritedTrace {
    fn of(root: &Path, execution: &str, span: &Span) -> Self {
        let previous = Self {
            traceparent: std::env::var_os(TRACEPARENT_ENV),
            context_file: std::env::var_os(CONTEXT_FILE_ENV),
        };
        std::env::set_var(TRACEPARENT_ENV, span.context().traceparent());
        std::env::set_var(CONTEXT_FILE_ENV, TraceStore::new(root).path(root, execution));
        previous
    }
}

impl Drop for InheritedTrace {
    fn drop(&mut self) {
        for (key, value) in [
            (TRACEPARENT_ENV, &self.traceparent),
            (CONTEXT_FILE_ENV, &self.context_file),
        ] {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Run one CLI invocation as the worker of a step dispatched under `role`, and
/// read that step's closing `loom.role_attempt`.
///
/// The shape `worker_spawn::run` launches: a `loom.sweep` root, the
/// `loom.phase` + `loom.role_attempt` pair [`lifecycle::worker_attempt`] opens
/// for the role, and the `loom.runtime.run` the invocation itself runs under,
/// all closed by the execution's end. `None` when the role opens no attempt:
/// the worker then runs under the root alone, with no `RoleAttempt` for a
/// forge output to fold into.
pub fn run_in_step_attempt(role: &str, command: &mut Command) -> (Output, Option<TraceAttributes>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(
        root.join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
    let execution = format!("step-{role}-42-1");
    let span = lifecycle::begin(
        root,
        &execution,
        SpanName::Sweep,
        lifecycle::attributes(&[
            ("loom.pr_number", "42"),
            ("loom.role", role),
            ("loom.sweep_id", &execution),
        ]),
    )
    .unwrap();
    let attempt = {
        let _inherited = InheritedTrace::of(root, &execution, &span);
        lifecycle::worker_attempt(root, role)
    };
    let run = attempt
        .as_ref()
        .and_then(|attempt| attempt.child(SpanName::RuntimeRun, TraceAttributes::new()));
    if let Some(run) = run.as_ref() {
        run.command(command);
    }
    let out = command.output().unwrap();
    // The step's end was observed, so the swept pair mirrors it (#14407).
    lifecycle::finish_execution_observing(
        root,
        &execution,
        "success",
        TraceAttributes::new(),
        Some(&lifecycle::StepEndObserved {
            result: "success".into(),
            runtime: None,
        }),
    )
    .unwrap();
    let closed = attempt.map(|attempt| {
        let context = attempt.context().clone();
        Journal::for_context(&TraceStore::new(root).path(root, &execution))
            .completed()
            .unwrap()
            .into_iter()
            .find(|span| span.context == context)
            .expect("the step's attempt closed with the execution")
            .attributes
    });
    (out, closed)
}
