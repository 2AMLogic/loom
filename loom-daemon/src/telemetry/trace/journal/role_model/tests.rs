//! #16148: the rule behind `loom.model` on a closing `loom.role_attempt` —
//! the launcher's run spans must agree — and the journal applying it at its
//! own close boundary.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::{SpanName, SpanStatus, TraceAttributes, TraceContext};
use chrono::Utc;

fn run(parent: &SpanId, model: Option<&str>, name: SpanName) -> SpanRecord {
    let mut attrs = TraceAttributes::new();
    attrs.insert("loom.runtime".into(), "opencode".into());
    if let Some(model) = model {
        attrs.insert(MODEL.into(), model.into());
    }
    SpanRecord {
        context: TraceContext::root(true).derived_child(&[name.as_str(), model.unwrap_or("none")]),
        parent_span_id: Some(parent.clone()),
        name,
        started_at: Utc::now(),
        ended_at: Utc::now(),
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
    let parent = TraceContext::root(true).span_id;
    let run = |model: Option<&str>| run(&parent, model, SpanName::RuntimeRun);
    assert_eq!(agreed_model(&[run(Some("glm-5.4"))]).as_deref(), Some("glm-5.4"));
    assert_eq!(
        agreed_model(&[run(Some("glm-5.4")), run(Some(" glm-5.4 "))]).as_deref(),
        Some("glm-5.4")
    );
    assert_eq!(agreed_model(&[run(None), run(Some(""))]), None);
    assert_eq!(agreed_model(&[] as &[SpanRecord]), None);
    assert_eq!(agreed_model(&[run(Some("glm-5.4")), run(Some("sonnet"))]), None);
    // A run that names none does not contradict the one that does.
    assert_eq!(agreed_model(&[run(None), run(Some("sonnet"))]).as_deref(), Some("sonnet"));
}

/// A step's shape, journalled through the real `Journal` API: a sweep root, a
/// phase, the attempt, and the launcher's run span under it.
fn journalled_step(
    path: &std::path::Path,
    model: Option<&str>,
    finish_run: bool,
) -> (Journal, TraceContext) {
    let journal = Journal::for_context(path);
    let root = TraceContext::root(true);
    let open = |parent: &TraceContext, name: SpanName, attrs: TraceAttributes| {
        journal
            .start(root.derived_child(&[name.as_str()]), Some(parent), name, Utc::now(), attrs)
            .unwrap()
    };
    let sweep = open(&root, SpanName::Sweep, Default::default());
    let phase = open(&sweep.record.context, SpanName::Phase, Default::default());
    let attempt = open(&phase.record.context, SpanName::RoleAttempt, Default::default());
    let mut launch = TraceAttributes::new();
    if let Some(model) = model {
        launch.insert(MODEL.into(), model.into());
    }
    let run = open(&attempt.record.context, SpanName::RuntimeRun, launch);
    if finish_run {
        journal
            .finish(&run, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
    }
    (journal, root)
}

fn completed(journal: &Journal) -> Vec<SpanRecord> {
    journal.completed().unwrap()
}

fn attempt_model(journal: &Journal) -> Option<String> {
    completed(journal)
        .into_iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .and_then(|s| s.attributes.get(MODEL).cloned())
}

/// Only the attempt takes the model: the phase above it and the sweep root
/// close without it, a run parented elsewhere is not the attempt's, and a
/// close that already names a model keeps its own.
#[test]
fn only_the_attempt_takes_the_model_and_a_named_close_keeps_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (journal, _root) = journalled_step(&dir.path().join("a.json"), Some("glm-5.4"), true);
    let active = journal.active().unwrap();
    for span in &active {
        journal
            .finish(span, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
    }
    let spans = completed(&journal);
    let model = |name: SpanName| {
        spans
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.attributes.get(MODEL).cloned())
    };
    assert_eq!(model(SpanName::RoleAttempt).as_deref(), Some("glm-5.4"));
    assert_eq!(model(SpanName::Phase), None);
    assert_eq!(model(SpanName::Sweep), None);

    // A run span under the phase, not the attempt, is not the attempt's launch.
    let (journal, root) = journalled_step(&dir.path().join("b.json"), None, true);
    let phase = journal
        .active()
        .unwrap()
        .into_iter()
        .find(|s| s.record.name == SpanName::Phase)
        .unwrap();
    let mut elsewhere = TraceAttributes::new();
    elsewhere.insert(MODEL.into(), "sonnet".into());
    journal
        .start(
            root.derived_child(&["elsewhere"]),
            Some(&phase.record.context),
            SpanName::RuntimeRun,
            Utc::now(),
            elsewhere,
        )
        .unwrap();
    let attempt = journal
        .active()
        .unwrap()
        .into_iter()
        .find(|s| s.record.name == SpanName::RoleAttempt)
        .unwrap();
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert_eq!(attempt_model(&journal), None);

    // A close that names a model keeps it over the run's.
    let (journal, _root) = journalled_step(&dir.path().join("c.json"), Some("glm-5.4"), true);
    let attempt = journal
        .active()
        .unwrap()
        .into_iter()
        .find(|s| s.record.name == SpanName::RoleAttempt)
        .unwrap();
    let mut named = TraceAttributes::new();
    named.insert(MODEL.into(), "opus".into());
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, named)
        .unwrap();
    assert_eq!(attempt_model(&journal).as_deref(), Some("opus"));
}
