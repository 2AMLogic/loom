//! The model a role attempt launched with, on its `loom.role_attempt` span
//! (#16148), and the API-key pool account it launched on (#16598).
//!
//! The outcome span named a model only when the role draw pinned one
//! (`loom.role_draw.model`). An OpenCode tick — whose model the native model
//! profile resolves, not the draw — and a Claude or Codex tick launched with
//! its role's configured `--model` both closed with no model at all, so a
//! per-model success rate needed a join against `loom.runtime.usage` that the
//! attempts without a usage span could not make.
//!
//! The launch already knows. The launcher stamps `loom.model` on the
//! `loom.runtime.run` child it opens under the attempt, from the source the
//! adapter actually runs with (`worker_spawn`: the profile selection for a
//! native harness, the documented `--model` / env precedence for Claude and
//! Codex). [`super::Journal::finish`] copies that onto the attempt when the
//! attempt closes, under the same `loom.model` key the run and usage spans
//! carry, so `loom.role_attempt` groups by model exactly as they do — no
//! join.
//!
//! The copy is the journal's own, at the one boundary every close passes
//! through, because whichever code owns an attempt closes it: the role
//! runner's close of a tick's root, the step close that sweeps a
//! step-dispatched attempt (#14407), a rejected launch's `finish_attempt`, or
//! recovery's [`super::Journal::finish_abandoned`]. The first cut (#16175)
//! made the copy in the role runner's close alone, so a step-dispatched
//! attempt — every Builder step, which runs on no other path — closed with no
//! model while its run span named one.
//!
//! Copied, never resolved here: the attempt's run spans must agree on one
//! model, and a run that names none (a CLI picking its own default) leaves
//! the key absent rather than filled with a guess. The draw's own selection
//! (`loom.role_draw.model`) is untouched beside it.
//!
//! #16598 rides the same copy for `loom.pool.key`, the label of the API-key
//! pool account the launch selected. The 2026-12-02 incident counted 133
//! `provider-exhausted` OpenCode launches across eight hosts and could only
//! infer, from agreeing reset times, that one key was rediscovered host by
//! host: no span said which account a run used. `llm.account` cannot answer
//! that — it names whichever seat the launch resolved, a Claude or Codex
//! subscription seat included — so the launcher stamps the pool's label alone
//! under [`POOL_KEY`], and the attempt takes it off its run spans exactly as
//! it takes the model. The two keys are read on their own terms: a run may
//! name a label and no model, and the label does not depend on the runs
//! agreeing on a model.

use std::collections::{BTreeMap, BTreeSet};

use super::Entry;
use crate::telemetry::trace::{SpanId, SpanName, SpanRecord};

/// `loom.model`: the key the launch's `loom.runtime.run` span carries.
pub const MODEL: &str = "loom.model";
/// `loom.pool.key` (#16598): the API-key pool label the run span carries,
/// carried onto the attempt beside the model, on its own terms.
pub const POOL_KEY: &str = crate::observability::llm_account::POOL_KEY;

/// The one value `runs` agree on under `key`. `None` when they name none, or
/// disagree (a containment re-exec that changed model is two launches, and
/// neither speaks for the attempt); a run that names none does not
/// contradict the one that does.
#[must_use]
pub fn agreed_under<'a>(
    runs: impl IntoIterator<Item = &'a SpanRecord>,
    key: &str,
) -> Option<String> {
    let values: BTreeSet<&str> = runs
        .into_iter()
        .filter_map(|run| run.attributes.get(key))
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    match (values.iter().next(), values.len()) {
        (Some(value), 1) => Some((*value).to_owned()),
        _ => None,
    }
}

/// `loom.effort`: the reasoning effort the launch resolved, stamped on its
/// `loom.runtime.run` span beside [`MODEL`] (#16734).
pub const EFFORT: &str = "loom.effort";

/// The model and effort a step's launch resolved (#16734), read off the
/// `loom.runtime.run` spans of its own trace. The registry knows only the
/// model its dispatch configured, so a runtime whose model profile resolves
/// the model at launch (OpenCode) closed with neither: a failed step's span
/// could not say which model ran. The launcher is the one that knows, for
/// every runtime, and it already stamps both on the run span.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LaunchFacts {
    /// `loom.model`: the one model the runs agree on.
    pub model: Option<String>,
    /// `loom.effort`: the one effort the runs agree on.
    pub effort: Option<String>,
    /// The runs named more than one model: `model` is `None` because the
    /// evidence disagrees, not because it is absent.
    pub model_disputed: bool,
    /// The runs named more than one effort.
    pub effort_disputed: bool,
}

impl LaunchFacts {
    /// Whether the runs said nothing: no agreed value and no disagreement.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.effort.is_none()
            && !self.model_disputed
            && !self.effort_disputed
    }
}

/// The [`LaunchFacts`] of `runs`, each key on its own terms: a run that names
/// no effort does not contradict the one that does, and runs that disagree on
/// a key name none for it and record the disagreement.
#[must_use]
pub fn launch_facts<'a>(runs: impl IntoIterator<Item = &'a SpanRecord>) -> LaunchFacts {
    let runs: Vec<&SpanRecord> = runs.into_iter().collect();
    LaunchFacts {
        model: agreed_under(runs.iter().copied(), MODEL),
        effort: agreed_under(runs.iter().copied(), EFFORT),
        model_disputed: disputed_under(runs.iter().copied(), MODEL),
        effort_disputed: disputed_under(runs.iter().copied(), EFFORT),
    }
}

/// Whether `runs` name more than one non-blank value under `key`.
#[must_use]
pub fn disputed_under<'a>(runs: impl IntoIterator<Item = &'a SpanRecord>, key: &str) -> bool {
    runs.into_iter()
        .filter_map(|run| run.attributes.get(key))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<BTreeSet<&str>>()
        .len()
        > 1
}

/// What a closing `loom.role_attempt` copies off its own `loom.runtime.run`
/// spans, each key on its own terms.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Launched {
    /// `loom.model`: the one model the runs agree on.
    pub model: Option<String>,
    /// `loom.pool.key`: the one API-key pool label the runs agree on.
    pub pool_key: Option<String>,
}

impl Launched {
    /// Whether the runs agreed on nothing, so a parent holding this is not
    /// worth an entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.pool_key.is_none()
    }
}

/// Per span that has `loom.runtime.run` spans directly under it, their
/// [`Launched`] facts, keyed by that parent's span id. A run's started and
/// completed entries both count: a run never loses its model or its label, so
/// they agree. Nothing else names a launch (a tool child's `loom.model` is
/// not the launch's), and a run under some other span is not this attempt's;
/// the journal consults the map for `loom.role_attempt` spans only.
pub(super) fn by_parent(entries: &[Entry]) -> BTreeMap<String, Launched> {
    let mut runs: BTreeMap<&str, Vec<&SpanRecord>> = BTreeMap::new();
    for record in entries.iter().filter_map(|entry| match entry {
        Entry::Started(active) => Some(&active.record),
        Entry::Completed(record) => Some(record),
        Entry::Owner { .. } | Entry::Supervisor { .. } => None,
    }) {
        if record.name == SpanName::RuntimeRun {
            if let Some(parent) = record.parent_span_id.as_ref().map(SpanId::as_str) {
                runs.entry(parent).or_default().push(record);
            }
        }
    }
    runs.into_iter()
        .filter_map(|(parent, runs)| {
            let launched = Launched {
                model: agreed_under(runs.iter().copied(), MODEL),
                pool_key: agreed_under(runs.iter().copied(), POOL_KEY),
            };
            (!launched.is_empty()).then(|| (parent.to_owned(), launched))
        })
        .collect()
}

#[cfg(test)]
#[path = "role_model/tests.rs"]
mod tests;
