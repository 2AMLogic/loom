//! The model a role tick launched with, on its `loom.role_attempt` span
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
//! Codex). `launch_attributes` reads that back off the journal at the
//! attempt's close and puts it on the attempt itself, under the same
//! `loom.model` key the run and usage spans carry, so `loom.role_attempt`
//! groups by model exactly as they do — no join.
//!
//! Copied, never resolved here: the attempt's run spans must agree on one
//! model, and a run that names none (a CLI picking its own default) leaves
//! the key absent rather than filled with a guess. The draw's own selection
//! (`loom.role_draw.model`) is untouched beside it.

use super::Span;
use crate::telemetry::trace::{SpanName, SpanRecord, TraceAttributes};

/// `loom.model`: the key the launch's `loom.runtime.run` span carries.
pub const MODEL: &str = "loom.model";

/// The `loom.runtime.run` spans the journal holds directly under `attempt`,
/// completed or still open (a tick killed at its ceiling never closes its
/// child's). Unreadable journal: none.
pub(super) fn runs(attempt: &Span) -> Vec<SpanRecord> {
    let id = attempt.context().span_id.as_str();
    let under = |span: &SpanRecord| {
        span.name == SpanName::RuntimeRun
            && span
                .parent_span_id
                .as_ref()
                .is_some_and(|parent| parent.as_str() == id)
    };
    let mut runs = attempt
        .journal
        .completed()
        .unwrap_or_default()
        .into_iter()
        .filter(under)
        .collect::<Vec<_>>();
    runs.extend(
        attempt
            .journal
            .active()
            .unwrap_or_default()
            .into_iter()
            .map(|active| active.record)
            .filter(under),
    );
    runs
}

/// The one model `runs` agree on, as the attributes that name it. Empty when
/// they name none, or disagree (a containment re-exec that changed model is
/// two launches, and neither speaks for the attempt).
#[must_use]
pub fn agreed_model(runs: &[SpanRecord]) -> TraceAttributes {
    let models: Vec<&str> = runs
        .iter()
        .filter_map(|run| run.attributes.get(MODEL))
        .map(String::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut attrs = TraceAttributes::new();
    if let [model] = models.as_slice() {
        attrs.insert(MODEL.to_owned(), (*model).to_owned());
    }
    attrs
}

/// [`agreed_model`] over `attempt`'s own run spans.
pub(super) fn launch_attributes(attempt: &Span) -> TraceAttributes {
    agreed_model(&runs(attempt))
}

#[cfg(test)]
#[path = "role_model/tests.rs"]
mod tests;
