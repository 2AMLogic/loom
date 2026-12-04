//! #16148: the rule behind `loom.model` on a closing `loom.role_attempt` —
//! the launcher's run spans must agree — and the journal applying it at its
//! own close boundary. #16598: the same rule, on its own terms, for
//! `loom.pool.key`.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::telemetry::trace::journal::{ActiveSpan, Journal};
use crate::telemetry::trace::{SpanName, SpanStatus, TraceAttributes, TraceContext};
use chrono::Utc;

fn run(parent: &SpanId, id: &str, launch: &[(&str, &str)], name: SpanName) -> SpanRecord {
    let mut attrs = TraceAttributes::new();
    attrs.insert("loom.runtime".into(), "opencode".into());
    for (key, value) in launch {
        attrs.insert((*key).to_owned(), (*value).to_owned());
    }
    SpanRecord {
        context: TraceContext::root(true).derived_child(&[name.as_str(), id]),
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

/// Under either key, alone: runs that agree name their value; a blank names
/// nothing; a disagreement (two launches under one attempt) names neither; no
/// run names nothing; and a run that names none does not contradict the one
/// that does. The keys are independent — a model is not a pool label.
#[test]
fn the_runs_must_agree_on_one_named_value_under_either_key() {
    let parent = TraceContext::root(true).span_id;
    let named = |id: &str, key: &'static str, value: Option<&str>| {
        run(
            &parent,
            id,
            &value.map_or_else(Vec::new, |value| vec![(key, value)]),
            SpanName::RuntimeRun,
        )
    };
    for key in [MODEL, POOL_KEY] {
        assert_eq!(
            agreed_under(&[named("a", key, Some("seat-7"))], key).as_deref(),
            Some("seat-7")
        );
        assert_eq!(
            agreed_under(
                &[
                    named("a", key, Some("seat-7")),
                    named("b", key, Some(" seat-7 "))
                ],
                key
            )
            .as_deref(),
            Some("seat-7")
        );
        assert_eq!(agreed_under(&[named("a", key, None), named("b", key, Some(""))], key), None);
        assert_eq!(agreed_under(&[] as &[SpanRecord], key), None);
        assert_eq!(
            agreed_under(
                &[
                    named("a", key, Some("seat-7")),
                    named("b", key, Some("seat-9"))
                ],
                key
            ),
            None
        );
        // A run that names none does not contradict the one that does.
        assert_eq!(
            agreed_under(&[named("a", key, None), named("b", key, Some("seat-9"))], key).as_deref(),
            Some("seat-9")
        );
    }
    let both = run(&parent, "c", &[(MODEL, "glm-5.4"), (POOL_KEY, "seat-7")], SpanName::RuntimeRun);
    let launched = std::slice::from_ref(&both);
    assert_eq!(agreed_under(launched, MODEL).as_deref(), Some("glm-5.4"));
    assert_eq!(agreed_under(launched, POOL_KEY).as_deref(), Some("seat-7"));
}

/// A step's shape, journalled through the real `Journal` API: a sweep root, a
/// phase, the attempt, and the launcher's run span under it, carrying
/// `launch`.
fn journalled_step(
    path: &std::path::Path,
    launch: &[(&str, &str)],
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
    let launch = launch
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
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

fn attempt_of(journal: &Journal) -> SpanRecord {
    completed(journal)
        .into_iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap()
}

fn active_attempt(journal: &Journal) -> ActiveSpan {
    journal
        .active()
        .unwrap()
        .into_iter()
        .find(|s| s.record.name == SpanName::RoleAttempt)
        .unwrap()
}

fn close_active(journal: &Journal) {
    for span in journal.active().unwrap() {
        journal
            .finish(&span, Utc::now(), SpanStatus::Ok, Default::default())
            .unwrap();
    }
}

/// Only the attempt takes the model: the phase above it and the sweep root
/// close without it, a run parented elsewhere is not the attempt's, and a
/// close that already names a model keeps its own.
#[test]
fn only_the_attempt_takes_the_model_and_a_named_close_keeps_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (journal, _root) = journalled_step(&dir.path().join("a.json"), &[(MODEL, "glm-5.4")], true);
    close_active(&journal);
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
    let (journal, root) = journalled_step(&dir.path().join("b.json"), &[], true);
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
    let attempt = active_attempt(&journal);
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert_eq!(attempt_of(&journal).attributes.get(MODEL), None);

    // A close that names a model keeps it over the run's.
    let (journal, _root) = journalled_step(&dir.path().join("c.json"), &[(MODEL, "glm-5.4")], true);
    let attempt = active_attempt(&journal);
    let mut named = TraceAttributes::new();
    named.insert(MODEL.into(), "opus".into());
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, named)
        .unwrap();
    assert_eq!(
        attempt_of(&journal)
            .attributes
            .get(MODEL)
            .map(String::as_str),
        Some("opus")
    );
}

/// #16598: the pool label rides beside the model on its own terms. A run
/// that names a label and no model gives the attempt the label alone, and
/// only the attempt; a model alone gives no label; two launches under one
/// attempt naming different labels give it neither; a label on a run that is
/// not the attempt's is not carried; a close that already names one keeps its
/// own.
#[test]
fn the_pool_key_rides_beside_the_model_and_neither_depends_on_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let step_path = |path: &str| dir.path().join(path);

    // A label and no model: the attempt takes the label alone.
    let (journal, _root) = journalled_step(&step_path("a.json"), &[(POOL_KEY, "seat-7")], true);
    close_active(&journal);
    let spans = completed(&journal);
    let carried = |name: SpanName, key: &str| {
        spans
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.attributes.get(key).cloned())
    };
    assert_eq!(carried(SpanName::RoleAttempt, "loom.pool.key").as_deref(), Some("seat-7"));
    assert_eq!(carried(SpanName::RoleAttempt, MODEL), None);
    assert_eq!(carried(SpanName::Phase, "loom.pool.key"), None);
    assert_eq!(carried(SpanName::Sweep, "loom.pool.key"), None);

    // A model alone: no label.
    let (journal, _root) = journalled_step(&step_path("b.json"), &[(MODEL, "glm-5.4")], true);
    close_active(&journal);
    let attempt = attempt_of(&journal);
    assert_eq!(attempt.attributes.get(MODEL).map(String::as_str), Some("glm-5.4"));
    assert!(!attempt.attributes.contains_key("loom.pool.key"));

    // Two launches under the one attempt, on different labels: neither, and
    // the model they do agree on still lands.
    let (journal, root) =
        journalled_step(&step_path("c.json"), &[(MODEL, "glm-5.4"), (POOL_KEY, "seat-7")], true);
    let first = active_attempt(&journal);
    let mut second = TraceAttributes::new();
    second.insert(MODEL.to_owned(), "glm-5.4".to_owned());
    second.insert(POOL_KEY.to_owned(), "seat-9".to_owned());
    journal
        .start(
            root.derived_child(&["second"]),
            Some(&first.record.context),
            SpanName::RuntimeRun,
            Utc::now(),
            second,
        )
        .unwrap();
    journal
        .finish(&first, Utc::now(), SpanStatus::Error, Default::default())
        .unwrap();
    let attempt = attempt_of(&journal);
    assert!(!attempt.attributes.contains_key("loom.pool.key"));
    assert_eq!(attempt.attributes.get(MODEL).map(String::as_str), Some("glm-5.4"));

    // A label on a run under the phase, not the attempt, is not the attempt's.
    let (journal, root) = journalled_step(&step_path("d.json"), &[], true);
    let phase = journal
        .active()
        .unwrap()
        .into_iter()
        .find(|s| s.record.name == SpanName::Phase)
        .unwrap();
    let mut elsewhere = TraceAttributes::new();
    elsewhere.insert(POOL_KEY.to_owned(), "seat-7".to_owned());
    journal
        .start(
            root.derived_child(&["elsewhere"]),
            Some(&phase.record.context),
            SpanName::RuntimeRun,
            Utc::now(),
            elsewhere,
        )
        .unwrap();
    let attempt = active_attempt(&journal);
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, Default::default())
        .unwrap();
    assert!(!attempt_of(&journal)
        .attributes
        .contains_key("loom.pool.key"));

    // A close that names a label keeps it over the run's.
    let (journal, _root) = journalled_step(&step_path("e.json"), &[(POOL_KEY, "seat-7")], true);
    let attempt = active_attempt(&journal);
    let mut named = TraceAttributes::new();
    named.insert(POOL_KEY.to_owned(), "seat-mine".to_owned());
    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, named)
        .unwrap();
    assert_eq!(
        attempt_of(&journal)
            .attributes
            .get("loom.pool.key")
            .map(String::as_str),
        Some("seat-mine")
    );
}

/// The agreement rule at the journal's own boundary: a run still open (a
/// step a roll or a crash took) still names the attempt's label when recovery
/// closes the journal.
#[test]
fn an_open_run_span_still_names_the_attempts_pool_key_on_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let (journal, _root) =
        journalled_step(&dir.path().join("a.json"), &[(POOL_KEY, "seat-7")], false);
    journal
        .finish_abandoned(|_| true, Default::default())
        .unwrap();
    assert_eq!(
        attempt_of(&journal)
            .attributes
            .get("loom.pool.key")
            .map(String::as_str),
        Some("seat-7")
    );
}
