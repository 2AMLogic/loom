//! Exact per-execution token usage joined to the execution's trace (Issue
//! #8908, phase 3 of #8860).
//!
//! A `loom.runtime.run` span closes when its child exits, before anything
//! has totalled what the child spent, and a completed span cannot be amended.
//! The per-sweep usage readers (`usage_source::sweep_tokens_by_model`:
//! Claude transcripts, OpenCode, Kimi, Codex, Pi) do total it, at the sweep's
//! terminal transition, right beside `lifecycle::finish_execution`. So that
//! is where [`record_execution_usage`] journals one late **`loom.runtime.usage`**
//! span into the execution's own trace journal:
//!
//! - parented to a sole completed `loom.runtime.run` span
//!   (a `worker_spawn` launch journals one), else to the execution's root
//!   span, and covering the run span's interval (else the sweep window);
//! - **one span per model** ([`spans`], #9204/#9303), each with
//!   `loom.usage.scope=execution`, `loom.sweep_id`, `loom.model`, that model's
//!   `loom.tokens.{input,output,cache_read,cache_write,total}` (plus the
//!   `cache_write_5m`/`cache_write_1h` split and the `gen_ai.usage.*`
//!   aliases), and a USD estimate from the daemon's rate card ([`cost`]).
//!   `input` is uncached input and `total` is the four counters added
//!   together. Summed over the spans, the counters equal the execution's old
//!   single-span totals;
//! - **only when usage is known**: a reader that found nothing (`None`)
//!   journals no span, so unknown never reads as zero (nor does an empty row
//!   set: there is no model to name), while a model row's measured-zero
//!   counter is exported as `"0"`.
//!
//! The same span shape records one role attempt's usage with
//! `loom.usage.scope=attempt` for single-target role-runner ticks
//! (`role_tick_telemetry::usage`); the daemon's own work only.
//!
//! Only counters are exported: no prompt, tool argument or transcript text.
//! The span drains to the OTLP queue with every other journalled span.
//!
//! [`join`] is the other half: it lets the transcript-ingest pass stamp a
//! `session.summary` log with the same execution's trace context, so the log
//! and the usage span share one trace id in SigNoz.

mod billing;
pub mod cost;
pub mod join;
pub mod missing;
pub mod spans;

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::script_helpers::sweep_experiment::ModelUsageTotals;
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::store::TraceStore;
use crate::telemetry::trace::{SpanName, SpanRecord, TraceAttributes};

/// Classify an execution id into its dispatch lane (`loom.lane`) so
/// `loom.runtime.usage` and `loom.sweep` consumers can group by lane without
/// parsing `loom.sweep_id` prefixes.
#[must_use]
pub fn lane_for_execution(execution: &str) -> &'static str {
    if execution.starts_with("step-") {
        "step"
    } else if execution.starts_with("role-ratification-") {
        "ratification"
    } else if execution.starts_with("role-") {
        "role_tick"
    } else {
        "sweep"
    }
}

/// Trace-wide work-item identity keys copied onto `loom.runtime.usage` so cost
/// queries by repo, PR, issue, or story points need no cross-span join.
/// Legitimately sparse across spans of one trace (e.g., `loom.pr_number` is
/// absent before PR creation; `loom.story_points` lives on the root span).
const TRACE_IDENTITY_KEYS: [&str; 4] = [
    "loom.repo",
    "loom.pr_number",
    "loom.issue",
    "loom.story_points",
];

/// Launch- and attempt-scoped routing keys. Unlike [`TRACE_IDENTITY_KEYS`],
/// these must never be borrowed from another attempt or stamped onto an
/// aggregate execution span from a subset of runs (cf. `llm_account::agreed_under`).
const LAUNCH_SCOPED_KEYS: [&str; 3] = ["loom.effort", "loom.role", "loom.configured_model"];

fn agreed_non_empty<'a>(
    spans: impl IntoIterator<Item = &'a TraceAttributes>,
    key: &str,
) -> Option<String> {
    let mut agreed: Option<&str> = None;
    for attrs in spans {
        let Some(val) = attrs.get(key).map(String::as_str).filter(|v| !v.is_empty()) else {
            continue;
        };
        match agreed {
            None => agreed = Some(val),
            Some(prev) if prev == val => {}
            Some(_) => return None,
        }
    }
    agreed.map(str::to_owned)
}

/// Strict universal agreement: every span in `spans` (which must be non-empty)
/// must carry the exact same non-empty value for `key`. If any span omits `key`
/// or two spans disagree, returns `None` — never letting one launch speak for
/// all launches in the set.
fn all_agree_non_empty<'a>(
    spans: impl IntoIterator<Item = &'a TraceAttributes>,
    key: &str,
) -> Option<String> {
    let mut agreed: Option<&str> = None;
    let mut any = false;
    for attrs in spans {
        let val = attrs
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())?;
        if any && agreed != Some(val) {
            return None;
        }
        any = true;
        agreed = Some(val);
    }
    agreed.map(str::to_owned)
}

fn stamp_trace_identity(common: &mut TraceAttributes, trace_attrs: &[&TraceAttributes]) {
    for key in TRACE_IDENTITY_KEYS {
        if common.get(key).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        if let Some(val) = agreed_non_empty(trace_attrs.iter().copied(), key) {
            common.insert(key.into(), val);
        }
    }
}

/// Copy execution-scoped context onto `common` without overwriting keys
/// already set:
/// - [`TRACE_IDENTITY_KEYS`] are resolved across `trace_spans` (sparse-tolerant
///   when all non-empty occurrences agree).
/// - [`LAUNCH_SCOPED_KEYS`] require universal agreement across `runs` (when any
///   run carries the key), falling back to root spans (`parent_span_id.is_none()`)
///   only when no run carries it, and are always withheld if any span in
///   `trace_spans` carries a conflicting value.
/// - If `loom.configured_model` is still absent and every run in `runs` agrees
///   on `loom.model`, that launch alias/name is recorded as
///   `loom.configured_model`.
pub(crate) fn stamp_trace_context<'a>(
    common: &mut TraceAttributes,
    trace_spans: impl IntoIterator<Item = &'a SpanRecord>,
    runs: &[SpanRecord],
) {
    let trace_list: Vec<&SpanRecord> = trace_spans.into_iter().collect();
    let trace_attrs: Vec<&TraceAttributes> = trace_list.iter().map(|s| &s.attributes).collect();
    let root_attrs: Vec<&TraceAttributes> = trace_list
        .iter()
        .filter(|s| s.parent_span_id.is_none())
        .map(|s| &s.attributes)
        .collect();
    let run_attrs: Vec<&TraceAttributes> = runs.iter().map(|r| &r.attributes).collect();

    stamp_trace_identity(common, &trace_attrs);

    for key in LAUNCH_SCOPED_KEYS {
        if common.get(key).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        let any_run_sets = run_attrs
            .iter()
            .any(|a| a.get(key).is_some_and(|v| !v.is_empty()));
        let candidate = if any_run_sets {
            all_agree_non_empty(run_attrs.iter().copied(), key)
        } else {
            agreed_non_empty(root_attrs.iter().copied(), key)
        };
        if let Some(val) = candidate {
            let conflicts_with_trace = trace_attrs.iter().any(|a| {
                a.get(key)
                    .map(String::as_str)
                    .filter(|v| !v.is_empty())
                    .is_some_and(|v| v != val)
            });
            if !conflicts_with_trace {
                common.insert(key.into(), val);
            }
        }
    }
    if !common
        .get("loom.configured_model")
        .is_some_and(|v| !v.is_empty())
    {
        if let Some(model) = all_agree_non_empty(run_attrs.iter().copied(), "loom.model") {
            common.insert("loom.configured_model".into(), model);
        }
    }
}

/// Copy attempt-scoped context onto `common` for one `loom.role_attempt`:
/// - [`TRACE_IDENTITY_KEYS`] come from `trace_spans` (shared work-item identity).
/// - [`LAUNCH_SCOPED_KEYS`] and the `loom.model` → `loom.configured_model`
///   fallback come strictly from `attempt_runs` (requiring universal agreement
///   across the attempt's own runs) and `attempt.attributes` — never borrowing
///   from sibling attempts or unrelated runs in `trace_spans`.
pub(crate) fn stamp_attempt_context<'a>(
    common: &mut TraceAttributes,
    trace_spans: impl IntoIterator<Item = &'a SpanRecord>,
    attempt: &SpanRecord,
    attempt_runs: &[&SpanRecord],
) {
    let trace_attrs: Vec<&TraceAttributes> =
        trace_spans.into_iter().map(|s| &s.attributes).collect();
    let run_attrs: Vec<&TraceAttributes> = attempt_runs.iter().map(|r| &r.attributes).collect();

    stamp_trace_identity(common, &trace_attrs);

    for key in LAUNCH_SCOPED_KEYS {
        if common.get(key).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        let any_run_sets = run_attrs
            .iter()
            .any(|a| a.get(key).is_some_and(|v| !v.is_empty()));
        let candidate = if any_run_sets {
            all_agree_non_empty(run_attrs.iter().copied(), key)
        } else {
            attempt
                .attributes
                .get(key)
                .filter(|v| !v.is_empty())
                .cloned()
        };
        if let Some(val) = candidate {
            common.insert(key.into(), val);
        }
    }
    if !common
        .get("loom.configured_model")
        .is_some_and(|v| !v.is_empty())
    {
        if let Some(model) = all_agree_non_empty(run_attrs.iter().copied(), "loom.model") {
            common.insert("loom.configured_model".into(), model);
        }
    }
}

/// One execution's token totals, in Claude's disjoint vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

impl TokenUsage {
    /// The totals over every per-model row a usage reader returned.
    #[must_use]
    pub fn from_models(rows: &[ModelUsageTotals]) -> Self {
        rows.iter().fold(Self::default(), |sum, row| Self {
            input: sum.input.saturating_add(row.input),
            output: sum.output.saturating_add(row.output),
            cache_read: sum.cache_read.saturating_add(row.cache_read),
            cache_write: sum
                .cache_write
                .saturating_add(row.cache_write_5m)
                .saturating_add(row.cache_write_1h),
        })
    }

    /// Every counter added together.
    #[must_use]
    pub fn total(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// The `(tokens_in, tokens_out)` split `sweep.outcome` reports (Issue
    /// #9443): every input-side counter summed — uncached input, cache reads and
    /// cache writes — against `output` alone.
    ///
    /// Mirrors [`crate::sweep_usage::flatten`] exactly, so a per-phase split
    /// derived from per-model rows reconciles against the sweep total that
    /// function produces. Negative counters (impossible from a
    /// real reader) clamp to `0` rather than wrapping.
    #[must_use]
    pub fn split(&self) -> (u64, u64) {
        let input = self
            .input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
        (u64::try_from(input).unwrap_or(0), u64::try_from(self.output).unwrap_or(0))
    }

    /// The `loom.tokens.*` span attributes.
    #[must_use]
    pub fn attributes(&self) -> TraceAttributes {
        [
            ("loom.tokens.input", self.input),
            ("loom.tokens.output", self.output),
            ("loom.tokens.cache_read", self.cache_read),
            ("loom.tokens.cache_write", self.cache_write),
            ("loom.tokens.total", self.total()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }
}

/// Journal `execution`'s per-model usage spans, when tracing is on and usage
/// is known. Call before `lifecycle::finish_execution`, which lets the journal
/// retire.
pub fn record_execution_usage(
    root: &Path,
    execution: &str,
    window: (DateTime<Utc>, DateTime<Utc>),
    tokens_by_model: Option<&[ModelUsageTotals]>,
    runtime: Option<&str>,
) {
    if !super::tracing::enabled(root) {
        return;
    }
    if let Err(error) = journal_usage(root, execution, window, tokens_by_model, runtime) {
        log::warn!("observability: runtime usage span not journalled: {error}");
    }
}

/// The sweep terminal's one call (Issue #8908): journal the per-model usage
/// spans (`scope=execution`) from the per-model totals the outcome record
/// already carries, and close the session join entry [`join::open`] wrote at
/// dispatch. Call before `lifecycle::finish_execution`.
///
/// `missing` is a sweep-level absence reason. Completed OpenCode runs can
/// also lack their own usage evidence within a sweep that has aggregate rows.
pub fn finish_sweep(
    root: &Path,
    execution: &str,
    started_at: Option<DateTime<Utc>>,
    tokens_by_model: Option<&[ModelUsageTotals]>,
    missing: Option<missing::UsageMissing>,
    runtime: Option<&str>,
) {
    let now = Utc::now();
    let window = (started_at.unwrap_or(now), now);
    record_execution_usage(root, execution, window, tokens_by_model, runtime);
    let aggregate_known = tokens_by_model.is_some_and(|rows| !rows.is_empty());
    if super::tracing::enabled(root) {
        if let Err(error) =
            journal_missing(root, execution, window, missing, runtime, aggregate_known)
        {
            log::warn!("observability: runtime usage_missing span not journalled: {error}");
        }
    }
    join::close(root, execution, now);
}

/// Journal one absence marker per completed run that lacks attributable
/// usage. Fall back to the execution root only when there is no run span.
pub fn journal_missing(
    root: &Path,
    execution: &str,
    window: (DateTime<Utc>, DateTime<Utc>),
    reason: Option<missing::UsageMissing>,
    runtime: Option<&str>,
    aggregate_known: bool,
) -> anyhow::Result<Vec<SpanRecord>> {
    let store = TraceStore::new(root);
    let path = store.path(root, execution);
    if !path.exists() {
        if let Some(reason) = reason {
            log::warn!(
                "observability: {execution} usage is missing ({}) and it has no trace to say so on",
                reason.as_str()
            );
        }
        return Ok(Vec::new());
    }
    let saved = TraceStore::load(&path)?;
    let journal = Journal::for_context(&path);
    let completed = journal
        .completed()?
        .into_iter()
        .filter(|span| span.context.trace_id == saved.context.trace_id)
        .collect::<Vec<_>>();
    let runs = completed
        .iter()
        .filter(|span| span.name == SpanName::RuntimeRun)
        .cloned()
        .collect::<Vec<_>>();
    let marker =
        |parent: &crate::telemetry::trace::TraceContext, window, reason, runtime: Option<&str>| {
            let mut common = TraceAttributes::new();
            common.insert("loom.sweep_id".into(), execution.to_string());
            common.insert("loom.lane".into(), lane_for_execution(execution).to_string());
            if let Some(runtime) = runtime.filter(|r| !r.is_empty()) {
                common.insert("loom.runtime".into(), runtime.to_string());
            }
            missing::span(parent, window, reason, spans::UsageScope::Execution, &common)
        };
    if runs.is_empty() {
        let spans = reason
            .filter(|_| !aggregate_known)
            .map(|reason| marker(&saved.context, window, reason, runtime))
            .into_iter()
            .collect();
        return spans::append_new(&journal, spans);
    }
    if runs.len() == 1 && aggregate_known {
        return Ok(Vec::new());
    }
    let covered = runs_with_usage(&journal, &completed, &runs)?;
    let markers = runs
        .iter()
        .filter(|run| !covered.contains(run.context.span_id.as_str()))
        .filter_map(|run| {
            let runtime = run
                .attributes
                .get("loom.runtime")
                .map(String::as_str)
                .or(runtime);
            let reason = reason.or_else(|| {
                // #16152: `agy` joins `opencode` — a run its reader could not
                // count (no `result` event, an unmeasured one, an unreadable
                // log) says so instead of staying silent.
                matches!(runtime, Some("opencode" | "agy"))
                    .then_some(missing::UsageMissing::NoAttributableUsage)
            })?;
            Some(marker(&run.context, (run.started_at, run.ended_at), reason, runtime))
        })
        .collect();
    spans::append_new(&journal, markers)
}

/// The markers saying that no close pass ever read a journal's runs (#15911).
/// Recovery passes `closed` — every span of a journal whose daemon exited
/// first, as it stands once recovery closes it — and journals what this
/// returns inside the same locked pass
/// ([`Journal::recover_abandoned`]). Every `loom.runtime.run` span — the ones
/// recovery closes and any that had closed before the loss — gets one
/// `loom.runtime.usage_missing` marker for `reason`: a child of the run itself
/// over the run's own interval, carrying the execution's id and the run's
/// role and runtime. A run something already speaks for is left alone: a
/// usage span (as [`runs_with_usage`] counts one), or a `usage_missing` span
/// under the run, or under its attempt when that attempt has no other run —
/// so a session whose close pass, or whose owed debt, already named a reason
/// gets no second one. Pure: nothing is read, since the reader that would
/// have measured these runs went down with its daemon.
pub(crate) fn unread_runs(closed: &[SpanRecord], reason: missing::UsageMissing) -> Vec<SpanRecord> {
    let runs = closed
        .iter()
        .filter(|span| span.name == SpanName::RuntimeRun)
        .cloned()
        .collect::<Vec<_>>();
    if runs.is_empty() {
        return Vec::new();
    }
    let execution = closed
        .iter()
        .find(|span| span.parent_span_id.is_none())
        .and_then(|root| root.attributes.get("loom.sweep_id"));
    let covered = covered_runs(
        closed,
        closed,
        &runs,
        &[SpanName::RuntimeUsage, SpanName::RuntimeUsageMissing],
    );
    runs.iter()
        .filter(|run| !covered.contains(run.context.span_id.as_str()))
        .map(|run| {
            let mut common = TraceAttributes::new();
            for (key, value) in [
                ("loom.sweep_id", run.attributes.get("loom.sweep_id").or(execution)),
                ("loom.role", run.attributes.get("loom.role")),
                ("loom.runtime", run.attributes.get("loom.runtime")),
            ] {
                if let Some(value) = value {
                    common.insert(key.to_owned(), value.clone());
                }
            }
            missing::span(
                &run.context,
                (run.started_at, run.ended_at),
                reason,
                spans::UsageScope::Execution,
                &common,
            )
        })
        .collect()
}

/// Direct usage is evidence for its run. Attempt totals can cover a run
/// only when the same association used to assign billing names exactly one.
fn runs_with_usage(
    journal: &Journal,
    completed: &[SpanRecord],
    runs: &[SpanRecord],
) -> anyhow::Result<BTreeSet<String>> {
    let mut trace = completed.to_vec();
    trace.extend(journal.active()?.into_iter().map(|active| active.record));
    Ok(covered_runs(&trace, completed, runs, &[SpanName::RuntimeUsage]))
}

/// [`runs_with_usage`] over records already in hand: the runs a completed
/// span named in `names` speaks for — directly as the run's child, or as the
/// child of an attempt `trace` associates with that run alone.
fn covered_runs(
    trace: &[SpanRecord],
    completed: &[SpanRecord],
    runs: &[SpanRecord],
    names: &[SpanName],
) -> BTreeSet<String> {
    let mut covered = BTreeSet::new();
    for usage in completed.iter().filter(|span| names.contains(&span.name)) {
        let Some(parent) = usage.parent_span_id.as_ref() else {
            continue;
        };
        if runs.iter().any(|run| &run.context.span_id == parent) {
            covered.insert(parent.as_str().to_owned());
        } else if let Some(attempt) = completed
            .iter()
            .find(|span| span.name == SpanName::RoleAttempt && &span.context.span_id == parent)
        {
            if let [run] = billing::runs_for_attempt(trace, runs, attempt).as_slice() {
                covered.insert(run.context.span_id.as_str().to_owned());
            }
        }
    }
    covered
}

/// One phase attempt's usage, exactly as `sweep.outcome`'s `phase_durations`
/// carries it (Issue #9443) — the input to [`record_phase_usage`].
#[derive(Debug, Clone, Copy)]
pub struct PhaseUsage<'a> {
    /// The lifecycle phase / role name (`"curator"`, `"builder"`, `"judge"`, …).
    pub role: &'a str,
    /// 1-based attempt index within the sweep for this role.
    pub attempt: u32,
    /// The attempt's sampled window.
    pub window: (DateTime<Utc>, DateTime<Utc>),
    /// The attempt's per-model usage. Empty journals nothing.
    pub rows: &'a [ModelUsageTotals],
}

/// Journal each phase attempt's per-model usage as `scope=attempt`
/// `loom.runtime.usage` spans under the execution's own matching
/// `loom.role_attempt` span (Issue #9443), so the OTLP path carries the same
/// per-phase numbers `sweep.outcome`'s `phase_durations` do and the two cannot
/// disagree about what a phase cost.
///
/// Matching is on the attempt span's own `loom.role` plus, when it carries one,
/// `loom.attempt`; otherwise the role's spans are taken in start order and the
/// Nth matches attempt N. A phase with **no** attempt span in the journal is
/// skipped rather than given a fabricated parent — `sweep.outcome` still reports
/// its usage, and an invented span would claim a role attempt the trace never
/// observed.
///
/// Span ids derive from `(parent, scope, model)`, so a phase whose usage was
/// already journalled keeps that span: the first writer wins and the counters
/// are never double-counted. Call before
/// `lifecycle::finish_execution`, which lets the journal retire.
pub fn record_phase_usage(
    root: &Path,
    execution: &str,
    phases: &[PhaseUsage<'_>],
    runtime: Option<&str>,
) {
    if !super::tracing::enabled(root) || phases.is_empty() {
        return;
    }
    if let Err(error) = journal_phase_usage(root, execution, phases, runtime) {
        log::warn!("observability: per-phase usage spans not journalled: {error}");
    }
}

/// [`record_phase_usage`] without the enablement check. Returns the journalled
/// spans.
pub fn journal_phase_usage(
    root: &Path,
    execution: &str,
    phases: &[PhaseUsage<'_>],
    runtime: Option<&str>,
) -> anyhow::Result<Vec<SpanRecord>> {
    let store = TraceStore::new(root);
    let path = store.path(root, execution);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let saved = TraceStore::load(&path)?;
    let journal = Journal::for_context(&path);
    let completed: Vec<SpanRecord> = journal
        .completed()?
        .into_iter()
        .filter(|span| span.context.trace_id == saved.context.trace_id)
        .collect();
    let of_name = |name: SpanName| -> Vec<SpanRecord> {
        completed
            .iter()
            .filter(|span| span.name == name)
            .cloned()
            .collect()
    };
    let mut attempts = of_name(SpanName::RoleAttempt);
    attempts.sort_by_key(|span| span.started_at);
    // #10749: the billing class lives on each launch's `loom.runtime.run` span.
    let runs = of_name(SpanName::RuntimeRun);
    // Every span of the trace (open ones too), for attempt/run ancestry.
    let mut trace = completed.clone();
    trace.extend(
        journal
            .active()?
            .into_iter()
            .map(|active| active.record)
            .filter(|span| span.context.trace_id == saved.context.trace_id),
    );
    let pricing = cost::Pricing::active();
    let mut spans = Vec::new();
    for phase in phases {
        if phase.rows.is_empty() {
            continue;
        }
        let Some(attempt) = match_attempt(&attempts, phase.role, phase.attempt) else {
            continue;
        };
        let parent = &attempt.context;
        let attempt_runs = billing::runs_for_attempt(&trace, &runs, attempt);
        let mut common = TraceAttributes::new();
        billing::attempt(&trace, &runs, attempt).stamp(&mut common);
        crate::observability::llm_account::stamp_agreed(
            &mut common,
            attempt_runs.iter().map(|run| &run.attributes),
        );
        common.insert("loom.sweep_id".into(), execution.to_string());
        common.insert("loom.lane".into(), lane_for_execution(execution).to_string());
        common.insert("loom.role".into(), phase.role.to_string());
        common.insert("loom.phase".into(), phase.role.to_string());
        common.insert("loom.attempt".into(), phase.attempt.to_string());
        if let Some(runtime) = runtime.filter(|r| !r.is_empty()) {
            common.insert("loom.runtime".into(), runtime.to_string());
        }
        stamp_attempt_context(&mut common, &trace, attempt, &attempt_runs);
        spans.extend(spans::model_usage_spans(
            parent,
            phase.window,
            phase.rows,
            spans::UsageScope::Attempt,
            &common,
            &pricing,
        ));
    }
    spans::append_new(&journal, spans)
}

/// The `loom.role_attempt` span `attempt` of `role` refers to: the one whose own
/// `loom.attempt` says so, else the `attempt`-th of that role's spans in start
/// order (`attempts` must already be sorted).
fn match_attempt<'a>(
    attempts: &'a [SpanRecord],
    role: &str,
    attempt: u32,
) -> Option<&'a SpanRecord> {
    let of_role: Vec<&SpanRecord> = attempts
        .iter()
        .filter(|span| span.attributes.get("loom.role").is_some_and(|r| r == role))
        .collect();
    let labelled = of_role
        .iter()
        .find(|span| {
            span.attributes
                .get("loom.attempt")
                .is_some_and(|a| a == &attempt.to_string())
        })
        .copied();
    labelled.or_else(|| {
        let index = usize::try_from(attempt).ok()?.checked_sub(1)?;
        of_role.get(index).copied()
    })
}

/// [`record_execution_usage`] without the enablement check. Returns the
/// journalled spans — none when usage is unknown or the execution has no
/// persisted trace context.
pub fn journal_usage(
    root: &Path,
    execution: &str,
    window: (DateTime<Utc>, DateTime<Utc>),
    tokens_by_model: Option<&[ModelUsageTotals]>,
    runtime: Option<&str>,
) -> anyhow::Result<Vec<SpanRecord>> {
    let Some(rows) = tokens_by_model.filter(|rows| !rows.is_empty()) else {
        return Ok(Vec::new());
    };
    let store = TraceStore::new(root);
    let path = store.path(root, execution);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let saved = TraceStore::load(&path)?;
    let journal = Journal::for_context(&path);
    let completed: Vec<SpanRecord> = journal
        .completed()?
        .into_iter()
        .filter(|span| span.context.trace_id == saved.context.trace_id)
        .collect();
    let runs: Vec<SpanRecord> = completed
        .iter()
        .filter(|span| span.name == SpanName::RuntimeRun)
        .cloned()
        .collect();
    let mut trace = completed;
    trace.extend(
        journal
            .active()?
            .into_iter()
            .map(|active| active.record)
            .filter(|span| span.context.trace_id == saved.context.trace_id),
    );
    // An execution total with several runs cannot be attributed to the last
    // run. Keep it at the root so it cannot stand in for run-level evidence.
    let (parent, started_at, ended_at) = match runs.as_slice() {
        [run] => (&run.context, run.started_at, run.ended_at),
        _ => (&saved.context, window.0, window.1),
    };
    let mut common = TraceAttributes::new();
    common.insert("loom.sweep_id".into(), execution.to_string());
    common.insert("loom.lane".into(), lane_for_execution(execution).to_string());
    if let Some(runtime) = runtime.filter(|r| !r.is_empty()) {
        common.insert("loom.runtime".into(), runtime.to_string());
    }
    // #10749: the per-model totals span every launch of the execution, so
    // they carry only a class all launches share (mixed: `unknown`).
    billing::execution(&runs).stamp(&mut common);
    crate::observability::llm_account::stamp_agreed(
        &mut common,
        runs.iter().map(|run| &run.attributes),
    );
    stamp_trace_context(&mut common, &trace, &runs);
    let spans = spans::model_usage_spans(
        parent,
        (started_at, ended_at),
        rows,
        spans::UsageScope::Execution,
        &common,
        &cost::Pricing::active(),
    );
    spans::append_new(&journal, spans)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "runtime_usage/tests.rs"]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "runtime_usage/model_tests.rs"]
mod model_tests;

// `llm.billing` on sweep-scope usage spans (Issue #10749).
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
#[path = "runtime_usage/billing_tests.rs"]
mod billing_tests;

// Billing attribution never borrows an unrelated launch's class (#10749).
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
#[path = "runtime_usage/attribution_tests.rs"]
mod attribution_tests;

// Per-phase usage on the execution's `loom.role_attempt` spans (Issue #9443).
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
#[path = "runtime_usage/phase_tests.rs"]
mod phase_tests;
