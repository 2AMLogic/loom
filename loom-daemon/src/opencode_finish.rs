//! An OpenCode step's final assistant message, per session (#16938).
//!
//! # Why this module exists
//!
//! A Builder step that exits 0 having written no outcome line closes
//! `no-outcome-line` (#12500), and until now every such step looked alike in
//! the trace store: `loom.result=failure`,
//! `loom.failure_class=no-outcome-line`, `loom.step.outcome.class=none` and
//! one execution-scoped `loom.runtime.usage` span. On `loom-crew-5` on
//! 2026-12-06 five OpenCode Builder steps closed that way for three reasons
//! only the worker's own step log and OpenCode's store could tell apart
//! (2am#9308, #13521):
//!
//! - four ended on a **length cut** — the last `step_finish` said
//!   `reason=length` with 31,999 reasoning tokens, 1 output token and no text
//!   part;
//! - one wrote an outcome line the parser **refuses**, `LOOM_STEP_OUTCOME
//!   role=builder target=none …` (`capture::parse_outcome_line` requires a
//!   numeric target), in a text event, with a final `reason=stop`;
//! - a **`stop` final on ordinary text** that carries no outcome line at all
//!   is the third ending, which no finish reason tells from the second.
//!
//! The usage span cannot supply the split: `opencode_usage::fold_sessions`
//! adds a session's reasoning tokens into `output`, so its counters are the
//! whole session's and say nothing about the last message.
//!
//! # What it records
//!
//! [`attempts`] is a pure function of a step's own dispatch region — the text
//! after its `sweep_id=` header, the region the step's session ids and usage
//! are read from. An **attempt** is one OpenCode session: one `sessionID`,
//! the key the usage reader already selects by, in first-appearance order. An
//! assistant message is one `step_finish` event, and a session's **final** is
//! its last one. For each attempt it reads:
//!
//! - the final's finish reason (`reason`) and reasoning-token count
//!   (`tokens.reasoning`);
//! - what the session's own **text** events said about the outcome line:
//!   whether one carries the step's line, or every one was refused and which
//!   check the last one failed — the step parser's own test
//!   ([`capture::outcome_line_verdict`]), so a span and the step's close
//!   cannot disagree about what counts as the line.
//!
//! [`finish_spans`] turns them into one `loom.runtime.finish` span per
//! attempt, a child of the step's `loom.sweep` root over its window, and
//! [`journal_step`] writes them to the step's trace journal.
//!
//! # Unknown is absent, never zero
//!
//! A session that finished no message has a missing final: no reason and no
//! count. A final whose event carries no reasoning counter has no count. A
//! counter the harness reported as `0` is `0`. Only counters and closed
//! vocabularies are recorded — no message text, no session id and no path
//! reaches a span — and a finish reason that is not one bounded token is
//! recorded as `other`, never as the text itself. The execution-scoped usage
//! span and the step's outcome classification are untouched.
//!
//! # Shape provenance
//!
//! Verified against the `--format json` streams in a fleet worker's
//! `.loom/logs/step-*.log` on 2026-12-06 (the host ran `opencode-ai` 1.18.31
//! and 1.19.6; a log does not name which install wrote its stream): one JSON
//! object per line, each carrying `type`, `timestamp` (epoch milliseconds),
//! `sessionID`, and a `part` with `id`, `messageID`, `sessionID` and `type` —
//! `{"type":"text","part":{"type":"text","text":…}}` for text and
//! `{"type":"step_finish","part":{"type":"step-finish","reason":…,"tokens":
//! {"input","output","reasoning","cache":{"read","write"},"total"}}}` for a
//! finished message. As every reader of a native stream here, it is lenient
//! about the spelling: the hyphenated event type, and a `reason`, `tokens`
//! or `text` on the event itself, read the same as the nested ones.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::observability::lifecycle::RoleTrace;
use crate::observability::runtime_usage::spans::append_new;
use crate::sweep_registry::step_spawn::capture::{
    outcome_line_verdict, OutcomeLineReject, OutcomeLineVerdict,
};
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::store::TraceStore;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};

/// The event types that finish an assistant message.
const FINISH_EVENT_TYPES: &[&str] = &["step_finish", "step-finish"];

/// The event type carrying the session's own text.
const TEXT_EVENT_TYPE: &str = "text";

/// Spellings of the reasoning-token counter the sibling readers accept
/// (`tap_usage`'s `REASONING_FIELDS`).
const REASONING_FIELDS: &[&str] = &["reasoning", "reasoning_tokens", "reasoningTokens"];

/// Longest finish reason recorded as the harness wrote it.
const REASON_MAX_CHARS: usize = 32;

/// The finish reason of an event whose `reason` is not one bounded token.
const OTHER_REASON: &str = "other";

/// `loom.finish.reason`: the finish reason on the session's last
/// `step_finish`.
pub const REASON: &str = "loom.finish.reason";
/// `loom.finish.reasoning_tokens`: that message's reasoning-token count.
pub const REASONING_TOKENS: &str = "loom.finish.reasoning_tokens";
/// `loom.finish.outcome_line`: what the session's text said about the step's
/// outcome line.
pub const OUTCOME_LINE: &str = "loom.finish.outcome_line";
/// `loom.finish.outcome_line_reject`: the check the last refused line failed.
pub const OUTCOME_LINE_REJECT: &str = "loom.finish.outcome_line_reject";

/// Every `loom.finish.*` attribute a finish span can carry.
pub const KEYS: &[&str] = &[REASON, REASONING_TOKENS, OUTCOME_LINE, OUTCOME_LINE_REJECT];

/// What the session's own text said about the step's outcome line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeLine {
    /// A text event carried the step's outcome line.
    Accepted,
    /// Every outcome-line-shaped text was refused; the last one failed this
    /// check.
    Rejected(OutcomeLineReject),
    /// No text event of the session carried an outcome-line-shaped text.
    Absent,
}

impl OutcomeLine {
    /// The `loom.finish.outcome_line` token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected(_) => "rejected",
            Self::Absent => "none",
        }
    }
}

/// One OpenCode session's final assistant message, as a step's own dispatch
/// region shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptFinish {
    /// The `sessionID` every event of the attempt names — the usage reader's
    /// own key. It derives the span's id and is never an attribute.
    session_id: String,
    /// The finish reason on the session's last `step_finish`: the harness's
    /// token, `other` when it is not one bounded token, `None` when the
    /// session finished no message or named no reason.
    pub finish_reason: Option<String>,
    /// The reasoning-token count on that event: `None` when it carried no
    /// counter; a reported `0` is `0`.
    pub reasoning_tokens: Option<i64>,
    /// What the session's text events said about the step's outcome line.
    /// `None` for a step that was asked nothing about one.
    pub outcome_line: Option<OutcomeLine>,
}

/// What one session's events have said so far.
#[derive(Debug, Default)]
struct Session {
    finish_reason: Option<String>,
    reasoning_tokens: Option<i64>,
    accepted: bool,
    rejected: Option<OutcomeLineReject>,
}

/// Every OpenCode session `region` names, in first-appearance order, with its
/// final assistant message and its word on the outcome line. An attempt is a
/// session exactly as [`crate::usage_source::native_session_ids`] counts
/// one, so a finish span and a usage row never disagree about what ran.
///
/// `outcome` is the `(role name, item)` the step's own parser matches an
/// outcome line against; `None` for a step whose role writes no
/// `LOOM_STEP_OUTCOME` line. Pure: an unparseable line is skipped, never
/// guessed at, and a region naming no session yields no attempt.
#[must_use]
pub fn attempts(region: &str, outcome: Option<(&str, u32)>) -> Vec<AttemptFinish> {
    let mut sessions: Vec<(String, Session)> = Vec::new();
    for line in region.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = event
            .get("sessionID")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let index = match sessions.iter().position(|(known, _)| known == id) {
            Some(index) => index,
            None => {
                sessions.push((id.to_owned(), Session::default()));
                sessions.len() - 1
            }
        };
        let session = &mut sessions[index].1;
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            continue;
        };
        if FINISH_EVENT_TYPES.contains(&kind) {
            session.finish_reason = finish_reason(&event);
            session.reasoning_tokens = reasoning_tokens(&event);
        } else if kind == TEXT_EVENT_TYPE {
            let Some(text) = event_string(&event, &["text"]) else {
                continue;
            };
            match outcome.and_then(|(role, item)| outcome_line_verdict(text, role, item)) {
                Some(OutcomeLineVerdict::Accepted(_)) => session.accepted = true,
                Some(OutcomeLineVerdict::Rejected(reject)) => session.rejected = Some(reject),
                None => {}
            }
        }
    }
    sessions
        .into_iter()
        .map(|(session_id, session)| AttemptFinish {
            session_id,
            finish_reason: session.finish_reason,
            reasoning_tokens: session.reasoning_tokens,
            // The step's own rule: its line is the last one the parser
            // accepts, so an accepted line outranks a refused one; with none,
            // the last refusal says why.
            outcome_line: outcome.map(|_| {
                if session.accepted {
                    OutcomeLine::Accepted
                } else if let Some(reject) = session.rejected {
                    OutcomeLine::Rejected(reject)
                } else {
                    OutcomeLine::Absent
                }
            }),
        })
        .collect()
}

/// `loom.finish.reason` of a message the harness ended on the model's
/// output-length cap.
pub const LENGTH: &str = "length";

/// Whether the run a step's dispatch `region` shows ended on the model's
/// output-length cap (#13521): its last harness event — the last line that
/// parses to a JSON object naming a string `type`, whatever session it
/// belongs to — is a `step_finish` whose reason is `length`. The run's own
/// last event, not the last session's: a sub-session cut before the main one
/// went on and stopped is no cap. A line after the last event that is not a
/// harness event (the lease-renewal loop's own) is skipped, not read as
/// one; a later harness event of any kind means the run went on. `false`
/// for a region naming no event and for any other last event. Pure.
#[must_use]
pub fn run_ended_on_length_cap(region: &str) -> bool {
    region.lines().rev().find_map(|line| {
        let event = serde_json::from_str::<Value>(line.trim()).ok()?;
        let kind = event.get("type").and_then(Value::as_str)?;
        Some(
            FINISH_EVENT_TYPES.contains(&kind)
                && event_string(&event, &["reason"]).map(str::trim) == Some(LENGTH),
        )
    }) == Some(true)
}

/// The finish reason on a `step_finish` event: the harness's token when
/// `reason` is one bounded run of value characters, `other` when it is
/// anything else, `None` when the event names none.
fn finish_reason(event: &Value) -> Option<String> {
    let reason = event_string(event, &["reason"])?.trim();
    if reason.is_empty() {
        return None;
    }
    let token = reason.len() <= REASON_MAX_CHARS
        && reason
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    Some(if token {
        reason.to_owned()
    } else {
        OTHER_REASON.to_owned()
    })
}

/// The reasoning-token count on a `step_finish` event: `None` for a counter
/// that is absent, `null`, negative or not an integer.
fn reasoning_tokens(event: &Value) -> Option<i64> {
    let tokens = event.get("part").and_then(|part| part.get("tokens"));
    let mut scopes = tokens.into_iter().chain(event.get("tokens")).chain([event]);
    scopes
        .find_map(|scope| {
            REASONING_FIELDS
                .iter()
                .find_map(|field| scope.get(*field))
                .filter(|value| !value.is_null())
        })?
        .as_i64()
        .filter(|count| *count >= 0)
}

/// The first string `keys` names under the event's `part`, then on the event
/// itself.
pub(crate) fn event_string<'a>(event: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let field = |scope: &'a Value| {
        keys.iter()
            .find_map(|key| scope.get(*key))
            .and_then(Value::as_str)
    };
    event.get("part").and_then(field).or_else(|| field(event))
}

/// The attributes every finish span of one step carries: its role, sweep id
/// and runtime, as the step's usage span carries them.
#[must_use]
pub fn common_attributes(role: &str, sweep_id: &str, runtime: Option<&str>) -> TraceAttributes {
    let mut common = TraceAttributes::new();
    common.insert("loom.role".into(), role.to_string());
    common.insert("loom.sweep_id".into(), sweep_id.to_string());
    if let Some(runtime) = runtime {
        common.insert("loom.runtime".into(), runtime.to_string());
    }
    common
}

/// One `loom.runtime.finish` span per attempt, children of the step's root
/// over its window: `loom.attempt` is the attempt's 1-based index, beside
/// the attempt's own facts. An unknown fact is an absent attribute. The span
/// id derives from the root and the session, so a re-emit yields the same
/// ids and [`append_new`] skips it. Pure.
#[must_use]
pub fn finish_spans(
    parent: &TraceContext,
    window: (DateTime<Utc>, DateTime<Utc>),
    attempts: &[AttemptFinish],
    common: &TraceAttributes,
) -> Vec<SpanRecord> {
    let (started_at, ended_at) = window;
    attempts
        .iter()
        .enumerate()
        .map(|(index, attempt)| {
            let mut attributes = common.clone();
            attributes.retain(|_, value| !value.is_empty());
            attributes.insert("loom.attempt".into(), (index + 1).to_string());
            if let Some(reason) = &attempt.finish_reason {
                attributes.insert(REASON.into(), reason.clone());
            }
            if let Some(tokens) = attempt.reasoning_tokens {
                attributes.insert(REASONING_TOKENS.into(), tokens.to_string());
            }
            if let Some(line) = attempt.outcome_line {
                attributes.insert(OUTCOME_LINE.into(), line.as_str().to_owned());
                if let OutcomeLine::Rejected(reject) = line {
                    attributes.insert(OUTCOME_LINE_REJECT.into(), reject.as_str().to_owned());
                }
            }
            crate::telemetry::trace::provenance::stamp(&mut attributes);
            SpanRecord {
                context: parent
                    .derived_child(&[SpanName::RuntimeFinish.as_str(), &attempt.session_id]),
                parent_span_id: Some(parent.span_id.clone()),
                name: SpanName::RuntimeFinish,
                started_at,
                ended_at: ended_at.max(started_at),
                status: SpanStatus::Ok,
                attributes,
                events: Vec::new(),
                links: Vec::new(),
            }
            .bounded()
        })
        .collect()
}

/// Journal an OpenCode step's finish spans under its root. Best-effort:
/// logs, never fails.
pub fn journal_step(
    root: &Path,
    trace: &RoleTrace,
    role: &str,
    ended_at: DateTime<Utc>,
    runtime: Option<&str>,
    attempts: &[AttemptFinish],
) {
    let spans = finish_spans(
        &trace.context,
        (trace.started_at, ended_at),
        attempts,
        &common_attributes(role, &trace.execution, runtime),
    );
    if spans.is_empty() {
        return;
    }
    let store = TraceStore::new(root);
    let journal = Journal::for_context(&store.path(root, &trace.execution));
    if let Err(error) = append_new(&journal, spans) {
        log::warn!("opencode_finish: {role} step finish spans not journalled (#16938): {error}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
