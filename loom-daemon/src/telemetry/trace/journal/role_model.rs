//! The model a role attempt launched with, on its `loom.role_attempt` span
//! (#16148).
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

use std::collections::{BTreeMap, BTreeSet};

use super::Entry;
use crate::telemetry::trace::{SpanId, SpanName, SpanRecord};

/// `loom.model`: the key the launch's `loom.runtime.run` span carries.
pub const MODEL: &str = "loom.model";

/// The one model `runs` agree on. `None` when they name none, or disagree (a
/// containment re-exec that changed model is two launches, and neither speaks
/// for the attempt); a run that names none does not contradict the one that
/// does.
#[must_use]
pub fn agreed_model<'a>(runs: impl IntoIterator<Item = &'a SpanRecord>) -> Option<String> {
    let models: BTreeSet<&str> = runs
        .into_iter()
        .filter_map(|run| run.attributes.get(MODEL))
        .map(String::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .collect();
    match (models.iter().next(), models.len()) {
        (Some(model), 1) => Some((*model).to_owned()),
        _ => None,
    }
}

/// Per span that has `loom.runtime.run` spans directly under it, their
/// [`agreed_model`], keyed by that parent's span id. A run's started and
/// completed entries both count: a run never loses its model, so they agree.
/// Nothing else names a launch (a tool child's `loom.model` is not the
/// launch's), and a run under some other span is not this attempt's; the
/// journal consults the map for `loom.role_attempt` spans only.
pub(super) fn by_parent(entries: &[Entry]) -> BTreeMap<String, String> {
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
        .filter_map(|(parent, runs)| Some((parent.to_owned(), agreed_model(runs)?)))
        .collect()
}

#[cfg(test)]
#[path = "role_model/tests.rs"]
mod tests;
