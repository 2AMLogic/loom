//! Read-only usage accounting for Google's Antigravity CLI (`agy`, Issue
//! #16152; the Gemini pilot's second route, #14945) from the launch's own log
//! — modelled on [`crate::pi_usage`].
//!
//! # Why the launch log, not `agy`'s own state
//!
//! `spawn-agy.sh` gives every launch a fresh per-launch `HOME` under `TMPDIR`
//! (`loom-agy-*`) holding the CLI's settings file and whatever session state
//! the CLI writes under `.gemini/antigravity-cli/`. That tree is private,
//! credential-adjacent — it is where a cached Google login would live — and
//! reclaimed by the next launch, so a post-hoc reader could neither find it
//! by path nor rely on it still existing. The launch's own `--log` is Loom's:
//! `worker_spawn::attach_log` points the child's stdout **and** stderr at it,
//! and `spawn-generic.sh` combines the two (`2>&1`) before replaying them, so
//! one file holds the CLI's `--output-format stream-json` events beside its
//! own Go-log lines.
//!
//! # Security: one guarded open, of a Loom launch log only
//!
//! [`read_log`] is the only function in this module that touches the
//! filesystem, and it refuses any path [`is_launch_log_path`] rejects: a
//! `sweep-issue-<N>.log`, `role-<role>.log` or `step-<role>-<item>.log`
//! directly under a `.loom/logs/` directory — nothing under a per-launch
//! `HOME`, nothing under the operator's. `tests::the_only_file_open_in_this_module_is_the_guarded_log_reader`
//! pins that against this module's own **source text**, the way
//! `pi_usage`'s does, so a future edit that adds a second open, or names the
//! CLI's state tree, fails a test that says why. Every open is read-only.
//!
//! What is lifted *out* of the log is equally narrow: a model id the CLI
//! itself wrote, and the counters of its `result` event. Nothing the model
//! printed, no tool argument or result, is retained.
//!
//! # Schema provenance
//!
//! Recorded on build `1.5.18-6386224290725888` (linux-x64) on 2026-12-02, on
//! a host that ran the recorded pin out of a scratch directory: one pooled
//! launch through `LOOM_RUNTIME=agy .loom/scripts/spawn-worker.sh -p …` with
//! `--output-format stream-json` passed as an extra argument, on the `gemini`
//! pool. What the CLI wrote to stdout and stderr is committed byte for byte
//! as `loom-daemon/tests/fixtures/agy/stream-json-1.5.18-6386224290725888.jsonl`
//! (8 lines) and read by every test below. The earlier pooled run on #15474
//! (2026-11-27, same build, four launches) agrees wherever both record a
//! fact: the `init` event's fields, and a `result` total of the same order
//! (12,349 / 15,473 / 12,541 / 12,407 there, 12,087 here).
//!
//! The stream is NDJSON, one object per line, discriminated by `"event"` —
//! not `"type"` — with the payload under a key of the event's own name:
//!
//! - `{"event":"init","conversation_id":…,"init":{"model":"gemini-4-neon",
//!   "cwd":…,"tools":[60 names],"permission_mode":"request-review"}}` opens
//!   the launch. `init.model` is the id as **requested**.
//! - `{"event":"step_update","step_update":{…}}` narrates the turn; an
//!   `agent_response` step that reaches `DONE` carries that step's `usage`.
//! - `{"event":"result","result":{"conversation_id":…,"status":"SUCCESS",
//!   "response":…,"duration_seconds":…,"num_turns":…,"usage":{"input_tokens":
//!   11850,"output_tokens":237,"thinking_tokens":170,"cache_read_tokens":7502,
//!   "total_tokens":12087}}}` closes it: `result.usage` is the launch's total.
//!
//! # Mapping to [`ModelUsageTotals`]
//!
//! The capture settles the arithmetic in all three of its `usage` objects
//! (two `agent_response` steps, one `result`):
//!
//! - `total_tokens == input_tokens + output_tokens` in each (9,559 + 121 =
//!   9,680; 2,291 + 116 = 2,407; 11,850 + 237 = 12,087), and the `result`'s
//!   counters are the sum of the steps' — so the `result` alone is read, and
//!   a step's `usage` is never added to it.
//! - `cache_read_tokens` is **outside** `input_tokens`: the second step
//!   reported 7,502 cached against 2,291 input, which no subset could be.
//!   `input_tokens` is therefore the uncached prompt and maps one-to-one to
//!   `input`, exactly as Pi's and Claude's `input` do; `cache_read_tokens`
//!   maps to `cache_read`.
//! - `thinking_tokens` is never added to `output`: the CLI's own total does
//!   not add it, and in each object it is at most `output_tokens` (83 of 121,
//!   87 of 116, 170 of 237) — the shape of a subset. It is kept for display.
//! - There is no cache-write counter; both write buckets stay `0`.
//!
//! [`AgyLaunchUsage::is_measured`] enforces the first rule: a `usage` whose
//! `total_tokens` is not `input_tokens + output_tokens` was written under
//! arithmetic this mapping was not recorded against, and is not a row. An
//! all-zero `usage` is not one either — the guard Pi's reader keeps against a
//! fabricated zero-token badge.
//!
//! A log is counted whole or not at all ([`results_in_stream`]): one `result`
//! that is unmeasured, or that neither an alias line nor an `init` names a
//! model for, yields no row for the log rather than a sum it hides inside.
//!
//! # The effort variant (#15059)
//!
//! `agy models` lists `-low/medium/high/xhigh` variants, and on the recorded
//! build a bare `gemini-4-neon` resolved to `gemini-4-neon-medium`. The
//! resolution is logged as `model alias "<requested>" resolved to
//! "<resolved>"`, and a row's `model` is that resolved id whenever the launch
//! log carries the line ([`resolved_model`]), else the `init` id
//! ([`requested_model`]): the variant is carried by the model string exactly
//! as the CLI wrote it, never stripped and never inferred.
//!
//! **On the recorded build the line does not reach the launch log.** The CLI
//! writes its own log to a file under the per-launch `HOME`
//! (`log/cli-<timestamp>.log`), not to stdout or stderr, so a bare alias is
//! published as it was requested (`gemini-4-neon`) and the variant it
//! selected is not observable from anything this reader may open. (Found by
//! inspecting that file by hand after the capture; the reader itself never
//! opens it. `agy --help` on the build lists `--log-file` as an override for
//! that path and no stderr sink.) An explicitly requested variant
//! (`--model gemini-4-neon-high`) is expected to be reported as requested in
//! `init.model`; that was not run.
//!
//! # Cost
//!
//! A row is priced by the existing `observability::runtime_usage::cost` path
//! off the same Gemini rows the OpenCode route uses. A row published under
//! the bare alias (`gemini-4-neon`) matches the card; one under an effort
//! variant (`gemini-4-neon-medium`) is unpriced, and warned about, until the
//! effort ids are aliased onto that row (#16165).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde_json::Value;

use crate::api_keys_pool::ingest::LAUNCH_RECORD_PREFIX;
use crate::observability::runtime_usage::missing::UsageMissing;
use crate::script_helpers::sweep_experiment::ModelUsageTotals;

/// The `speed`/`service_tier` bucket every `agy` row is grouped under: the
/// stream has neither axis (see "Mapping").
const DEFAULT_BUCKET: &str = "standard";

/// The key every stream line discriminates on, and the two event names read.
const EVENT_KEY: &str = "event";
const INIT_EVENT: &str = "init";
const RESULT_EVENT: &str = "result";

/// `result.usage`'s counters, as the recorded build names them.
const INPUT_TOKENS: &str = "input_tokens";
const OUTPUT_TOKENS: &str = "output_tokens";
const THINKING_TOKENS: &str = "thinking_tokens";
const CACHE_READ_TOKENS: &str = "cache_read_tokens";
const TOTAL_TOKENS: &str = "total_tokens";

/// The CLI's own log line, up to the requested alias: `model alias "`.
const ALIAS_ANCHOR: &str = "model alias \"";

/// The rest of that line between the two ids: `" resolved to "`.
const RESOLVED_TO: &str = "\" resolved to \"";

/// The role runner's per-invocation header, as it begins a line: that log is
/// append-only across every invocation of the role.
const ROLE_RUNNER_HEADER: &str = "\n==== loom-daemon role_runner:";

/// Whether `path` is a Loom launch log this reader may open: a
/// `sweep-issue-<N>.log`, `role-<name>.log` or `step-<role>-<item>.log` whose
/// parent directory is `logs` inside a `.loom` directory. Everything else —
/// a per-launch `HOME`, the operator's own state — is refused before any
/// open.
///
/// The step shape is here because the daemon dispatches every role session
/// as a step (#11898), logging to `step-<role>-<item>.log` — a sweep log name
/// alone would refuse the very file a step-dispatched launch writes.
#[must_use]
pub fn is_launch_log_path(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let in_loom_logs = parent.file_name().is_some_and(|n| n == "logs")
        && parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == ".loom");
    if !in_loom_logs {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(issue) = stem.strip_prefix("sweep-issue-") {
        return digits(issue);
    }
    if let Some(role) = stem.strip_prefix("role-") {
        return is_name_segment(role);
    }
    if let Some(rest) = stem.strip_prefix("step-") {
        let Some((role, item)) = rest.rsplit_once('-') else {
            return false;
        };
        return is_name_segment(role) && digits(item);
    }
    false
}

/// A role-shaped log-name segment: non-empty, and only the characters a role
/// name is written with — which also rules out every path separator and dot,
/// so no `..` can ride in through a name.
fn is_name_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Read a launch log, or `None` when `path` is not one ([`is_launch_log_path`])
/// or cannot be read. The single file open in this module.
fn read_log(path: &Path) -> Option<String> {
    if !is_launch_log_path(path) {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// A model id as the CLI writes one: non-empty, no whitespace, no quote.
fn is_model_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_' || b == b'/')
}

/// The `model alias "<requested>" resolved to "<resolved>"` line, when `line`
/// IS one. Only a non-JSON line can be the CLI speaking: everything the model
/// printed — a reply, a tool result — travels inside a JSON event, so a line
/// that starts with `{` is the stream and is never consulted, however
/// exactly its text quotes the CLI's own log.
fn resolved_model_line(line: &str) -> Option<String> {
    if line.starts_with('{') {
        return None;
    }
    let (_, rest) = line.split_once(ALIAS_ANCHOR)?;
    let (requested, rest) = rest.split_once(RESOLVED_TO)?;
    // The closing quote is required: a line the capture cut off mid-id
    // (`…"gemini-4-neon-med`) is still id-shaped, and reading it would
    // publish a model that never ran.
    let (resolved, _) = rest.split_once('"')?;
    (is_model_id(requested) && is_model_id(resolved)).then(|| resolved.to_string())
}

/// The id the CLI **resolved** the launch's model to, off the first
/// `model alias "<requested>" resolved to "<resolved>"` line in `region` —
/// `gemini-4-neon-medium` for a launch of the bare `gemini-4-neon` on the
/// recorded build, so the effort variant is carried, not stripped. `None`
/// when the CLI logged no such line; never guessed.
#[must_use]
pub fn resolved_model(region: &str) -> Option<String> {
    region.lines().map(str::trim).find_map(resolved_model_line)
}

fn non_empty_str(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The `model` of an `init` event: a JSON object whose `event` is `init`
/// whose `init` payload carries it. Any other shape names nothing — the
/// reader was recorded against this one and reads no field by position.
fn init_model(value: &Value) -> Option<String> {
    (value.get(EVENT_KEY).and_then(Value::as_str) == Some(INIT_EVENT))
        .then(|| value.get(INIT_EVENT))
        .flatten()
        .and_then(|init| non_empty_str(init, "model"))
}

/// The `usage` of a `result` event: a JSON object whose `event` is `result`
/// whose `result` payload carries a `usage` object.
fn result_usage(value: &Value) -> Option<&Value> {
    (value.get(EVENT_KEY).and_then(Value::as_str) == Some(RESULT_EVENT))
        .then(|| value.get(RESULT_EVENT))
        .flatten()
        .and_then(|result| result.get("usage"))
        .filter(|usage| usage.is_object())
}

/// The model as **requested**, off the `init` event's `init.model` in
/// `region`. On the recorded build this is the bare alias (`gemini-4-neon`),
/// which does not say which effort ran; it is a fallback for [`model`], not
/// the id a row is published under when the launch log carries a resolution.
/// `None` when no `init` event carried a non-empty `model`.
#[must_use]
pub fn requested_model(region: &str) -> Option<String> {
    region
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('{'))
        .find_map(|line| init_model(&serde_json::from_str::<Value>(line).ok()?))
}

/// The model a row is published under: the id the CLI resolved
/// ([`resolved_model`]), else the id it reported as requested
/// ([`requested_model`]). `None` when the log names neither — a row is then
/// not emitted at all rather than published under a guessed model.
#[must_use]
pub fn model(region: &str) -> Option<String> {
    resolved_model(region).or_else(|| requested_model(region))
}

/// A non-negative integer counter, or `None` when absent or not a number.
fn counter(usage: &Value, field: &str) -> Option<i64> {
    let value = usage.get(field)?;
    value
        .as_i64()
        .or_else(|| value.as_f64().filter(|v| v.is_finite()).map(|v| v as i64))
        .map(|v| v.max(0))
}

/// One launch's `result` event, as the CLI reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyLaunchUsage {
    /// The id the row is published under ([`model`]): the CLI's resolved id
    /// when its alias line is in the launch log, else the `init` id.
    pub model: String,
    /// `input_tokens`: the uncached prompt.
    pub input: i64,
    /// `output_tokens`: the completion, thinking included.
    pub output: i64,
    /// `thinking_tokens`, kept for display: never added to `output`.
    pub thinking: Option<i64>,
    /// `cache_read_tokens`.
    pub cache_read: i64,
    /// `total_tokens`, when the CLI reported it.
    pub total: Option<i64>,
}

impl AgyLaunchUsage {
    /// Whether this is a row: at least one token counted, and — when the CLI
    /// reported a total — the arithmetic the mapping was recorded against
    /// (`total_tokens == input_tokens + output_tokens`). An all-zero `usage`
    /// would publish a fabricated zero-token badge, and a total that does not
    /// add up was written under rules this reader does not know.
    #[must_use]
    pub fn is_measured(&self) -> bool {
        let counted = self.input != 0 || self.output != 0 || self.cache_read != 0;
        counted
            && self
                .total
                .is_none_or(|total| total == self.input.saturating_add(self.output))
    }
}

/// Decode a `result` event's `usage` under `model`. `None` for a `usage` that
/// reports neither `input_tokens` nor `output_tokens` (unmeasured, not zero)
/// or that is not [`AgyLaunchUsage::is_measured`].
fn decode_usage(usage: &Value, model: String) -> Option<AgyLaunchUsage> {
    let input = counter(usage, INPUT_TOKENS);
    let output = counter(usage, OUTPUT_TOKENS);
    if input.is_none() && output.is_none() {
        return None;
    }
    let launch = AgyLaunchUsage {
        model,
        input: input.unwrap_or(0),
        output: output.unwrap_or(0),
        thinking: counter(usage, THINKING_TOKENS),
        cache_read: counter(usage, CACHE_READ_TOKENS).unwrap_or(0),
        total: counter(usage, TOTAL_TOKENS),
    };
    launch.is_measured().then_some(launch)
}

/// Every launch's `result` in a captured stream, in stream order — `None`
/// when there is none, or when any one of them is not a measured, attributed
/// launch: a log is counted whole or not at all, so a launch whose count is
/// unknown never hides inside a sum.
///
/// Line-oriented and lenient the way every reader of these logs is: any line
/// that is not JSON is skipped, unless it is the CLI's alias line. A
/// `# LOOM_LAUNCH` record starts a new launch, so the model learned about the
/// last one — its alias line, its `init` — is dropped there rather than
/// leaking forward.
#[must_use]
pub fn results_in_stream(text: &str) -> Option<Vec<AgyLaunchUsage>> {
    let mut resolved: Option<String> = None;
    let mut requested: Option<String> = None;
    let mut found = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with(LAUNCH_RECORD_PREFIX) {
            resolved = None;
            requested = None;
        } else if !line.starts_with('{') {
            resolved = resolved_model_line(line).or(resolved);
        } else if let Ok(value) = serde_json::from_str::<Value>(line) {
            let event = value.get(EVENT_KEY).and_then(Value::as_str);
            if event == Some(INIT_EVENT) {
                requested = init_model(&value);
            } else if event == Some(RESULT_EVENT) {
                let model = resolved.clone().or_else(|| requested.clone())?;
                found.push(decode_usage(result_usage(&value)?, model)?);
            }
        }
    }
    (!found.is_empty()).then_some(found)
}

/// [`results_in_stream`] over one launch log: `None` when `path` is refused
/// or unreadable, or when the stream yielded nothing.
#[must_use]
pub fn results_in_log(log_path: &Path) -> Option<Vec<AgyLaunchUsage>> {
    read_log(log_path).and_then(|text| results_in_stream(&text))
}

/// The lines of the **last** invocation in a per-role log — after the last
/// line-anchored `==== loom-daemon role_runner:` header — or the whole text
/// when there is none. That log is append-only across every invocation of the
/// role and a tick reads it at its own end, so the last invocation is the
/// tick's own: without this the Nth tick's span would carry every earlier
/// tick's usage too. A header quoted inside a line — a model's text, inside
/// an event — does not begin an invocation.
#[must_use]
pub fn last_invocation(text: &str) -> &str {
    text.rfind(ROLE_RUNNER_HEADER)
        .map_or(text, |at| &text[at + 1..])
}

/// Fold launches into per-model totals — the whole of this module's
/// arithmetic (see the module doc's "Mapping" section).
#[must_use]
pub fn fold_launches(
    launches: impl IntoIterator<Item = AgyLaunchUsage>,
) -> Option<Vec<ModelUsageTotals>> {
    let mut totals: BTreeMap<String, ModelUsageTotals> = BTreeMap::new();
    for launch in launches {
        let entry = totals
            .entry(launch.model.clone())
            .or_insert_with(|| ModelUsageTotals {
                model: launch.model.clone(),
                speed: DEFAULT_BUCKET.to_string(),
                service_tier: DEFAULT_BUCKET.to_string(),
                ..ModelUsageTotals::default()
            });
        entry.input = entry.input.saturating_add(launch.input);
        entry.output = entry.output.saturating_add(launch.output);
        entry.cache_read = entry.cache_read.saturating_add(launch.cache_read);
    }
    (!totals.is_empty()).then(|| totals.into_values().collect())
}

/// Read one launch log — a step's or a sweep's, holding one launch or one
/// sweep's worth — and say what could be counted off it.
///
/// `Err(StoreUnreadable)` when `log_path` is not a Loom launch log or cannot
/// be read; otherwise `Err(NoAttributableUsage)` — the log was read, and no
/// `result` event in it is a measured, attributed launch. Never a row for a
/// count the CLI did not report: an unknown count is not `0`.
pub fn close(log_path: &Path) -> Result<Vec<ModelUsageTotals>, UsageMissing> {
    close_region(log_path, None)
}

/// [`close`] for a per-role log, of which only its [last
/// invocation](last_invocation) is this tick's.
pub fn close_last_invocation(log_path: &Path) -> Result<Vec<ModelUsageTotals>, UsageMissing> {
    close_region(log_path, Some(last_invocation))
}

fn close_region(
    log_path: &Path,
    region: Option<fn(&str) -> &str>,
) -> Result<Vec<ModelUsageTotals>, UsageMissing> {
    let Some(text) = read_log(log_path) else {
        return Err(UsageMissing::StoreUnreadable);
    };
    let text = region.map_or(text.as_str(), |select| select(&text));
    results_in_stream(text)
        .and_then(fold_launches)
        .ok_or(UsageMissing::NoAttributableUsage)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
