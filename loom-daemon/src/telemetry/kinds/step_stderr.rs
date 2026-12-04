//! `step.stderr` (#16734): the bounded, producer-scrubbed diagnostic stderr
//! tail of a failed step, emitted as a log record tied to the failing
//! `loom.sweep` span (`trace_id` + `span_id`).
//!
//! # Why a log record and not a span attribute
//!
//! Span attributes are allowlist-bounded (`<= 256` bytes per value) and feed
//! low-cardinality group-by queries. Putting free-form stderr in an attribute
//! either clips the diagnostic past recognition or blows up attribute
//! cardinality. Putting it in the **body** of one `step.stderr` log record
//! joined to the failing `loom.sweep` span keeps the span's attributes bounded
//! while an operator inspecting a failed Builder span reads the exact tail in
//! one click (`trace_id` + `span_id`), without opening the host log.
//!
//! # Wire safety
//!
//! Mirrors `session.output`'s three-layer contract (#9764):
//!
//! 1. **The producer selects.** Only diagnostic/stderr lines and structured
//!    `{"type":"error",...}` summaries from the step's own dispatch section
//!    reach this record. Routine `# LOOM_*` launch headers and NDJSON session
//!    events (`step_start`, `tool_use`, `step_finish`, `text`, `thinking`,
//!    `tool_result`, prompts, assistant replies) are dropped before scrubbing,
//!    including truncated NDJSON lines cut off mid-write.
//! 2. **The producer scrubs, then bounds.** Selected text passes
//!    [`crate::telemetry::kinds::session_output::redact::scrub`] before it is
//!    clipped to [`MAX_STDERR_TAIL_BYTES`] (`2,000` UTF-8 bytes, matching
//!    `worker_spawn::phase_run::stderr_tail`), so clipping never cuts a secret
//!    in half.
//! 3. **Gateway defence in depth.** [`REDACTION_KEY`] scopes
//!    `transform/step_stderr_redaction` in `defaults/observability/collector/config.yaml`,
//!    re-applying the same secret classes ahead of `transform/privacy`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::telemetry::RepoVisibility;

/// Maximum UTF-8 bytes of scrubbed stderr kept on one `step.stderr` record
/// (matches `worker_spawn::phase_run`'s `DIAGNOSTIC_TAIL_BYTES`).
pub const MAX_STDERR_TAIL_BYTES: usize = 2_000;

/// Applied producer redaction policy (`loom.step.stderr.redaction`).
pub const REDACTION_POLICY: &str = crate::telemetry::kinds::session_output::redact::POLICY;

/// Unique marker attribute scoping `transform/step_stderr_redaction` at the
/// gateway collector (`BODY_EXCEPTIONS` in `tests/collector_filelog.rs`).
pub const REDACTION_KEY: &str = "loom.step.stderr.redaction";

/// UTF-8 bytes dropped from the front of the diagnostic stream to fit
/// [`MAX_STDERR_TAIL_BYTES`], when non-zero.
pub const TRUNCATED_BYTES_KEY: &str = "loom.step.stderr.truncated_bytes";

/// Every log attribute key `step.stderr` exports besides the shared
/// `loom.record_id`, `loom.kind`, `loom.repo` and `loom.repo.visibility`.
pub const STEP_STDERR_LOG_ATTRIBUTE_KEYS: &[&str] = &[
    "loom.sweep_id",
    "loom.role",
    "loom.stage",
    "loom.issue",
    "loom.pr_number",
    "loom.runtime",
    "loom.failure_class",
    "loom.step.failure_category",
    REDACTION_KEY,
    TRUNCATED_BYTES_KEY,
];

const fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// One failed step's bounded, producer-scrubbed diagnostic stderr tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepStderrRecord {
    /// `owner/repo` when resolved as a valid forge slug; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Visibility of `repo` (fail-closed `private`).
    #[serde(default)]
    pub visibility: RepoVisibility,
    /// Step's `loom.sweep_id`.
    pub sweep_id: String,
    /// Canonical role name (`builder`, `judge`, …).
    pub role: String,
    /// Wire `StepRole` stage (`builder`, `champion_merge`, …).
    pub stage: String,
    /// Target issue when the step acts on an issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u32>,
    /// Target or opened PR number when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u32>,
    /// Runtime that ran the step, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// The `loom.failure_class` of the failing `loom.sweep` close.
    pub failure_class: String,
    /// The `loom.step.failure_category` of the failing `loom.sweep` close.
    pub failure_category: String,
    /// Producer redaction policy applied to [`Self::text`].
    pub redaction: String,
    /// UTF-8 bytes dropped ahead of the kept tail (`0` when unclipped).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub truncated_bytes: u64,
    /// Producer-scrubbed diagnostic tail (`<= MAX_STDERR_TAIL_BYTES` bytes).
    pub text: String,
    /// When the step's end observed the tail.
    pub observed_at: DateTime<Utc>,
}

/// Raw bytes scanned before scrubbing so a pathological log cannot stall regex
/// passes; still 8x [`MAX_STDERR_TAIL_BYTES`] so a secret straddling the final
/// 2,000-byte cut is scrubbed whole before clipping.
const MAX_RAW_PRE_SCRUB_BYTES: usize = 16 * 1024;

/// Routine launcher preamble markers written to stderr on every launch.
const LAUNCHER_PREAMBLE_PREFIXES: &[&str] = &[
    "loom_locate_daemon_bin:",
    "spawn-worker: runtime=",
    "spawn-worker: opencode seat=",
    "# LOOM_RUNTIME_RESOLVED",
    "# LOOM_LAUNCH ",
    "# LOOM_CARGO_",
    "# LOOM_SCCACHE_",
    "# LOOM_RUNTIME_PREFERENCE",
    "# LOOM_CLI_START",
    "# LOOM_SEAT",
    "# LOOM_CONTAINMENT",
    "# LOOM_EGRESS_PROXY",
    "# LOOM_LLM_GATEWAY",
    "# LOOM_ACCOUNT",
];

fn strip_ansi_and_controls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if (ch.is_control() && ch != '\t') || ch == '\u{7f}' {
            continue;
        }
        out.push(ch);
    }
    out
}

fn json_error_summary(map: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if map.get("type").and_then(serde_json::Value::as_str) != Some("error") {
        return None;
    }
    fn non_empty(v: Option<&serde_json::Value>) -> Option<&str> {
        v.and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    if let Some(err) = map.get("error") {
        if let Some(obj) = err.as_object() {
            let name = non_empty(obj.get("name"));
            let msg = obj
                .get("data")
                .and_then(|d| non_empty(d.get("message")))
                .or_else(|| non_empty(obj.get("message")));
            return match (name, msg) {
                (Some(n), Some(m)) => Some(format!("{n}: {m}")),
                (None, Some(m)) => Some(m.to_owned()),
                (Some(n), None) => Some(n.to_owned()),
                (None, None) => None,
            };
        }
        if let Some(s) = non_empty(Some(err)) {
            return Some(s.to_owned());
        }
    }
    non_empty(map.get("message")).map(str::to_owned)
}

fn is_truncated_stdout_event(trimmed: &str) -> bool {
    (trimmed.starts_with(r#"{"type":""#) && !trimmed.starts_with(r#"{"type":"error""#))
        || trimmed.starts_with(r#"{"sessionId":""#)
        || trimmed.starts_with(r#"{"timestamp":""#)
}

/// Extract, scrub and bound the diagnostic stderr tail from a step's own
/// dispatch `section`. Returns `(scrubbed_tail, truncated_bytes)`, or `None`
/// when the section holds no diagnostic output.
#[must_use]
pub fn extract_stderr_tail(section: &str) -> Option<(String, u64)> {
    let mut lines: Vec<String> = Vec::new();
    for raw in section.lines() {
        let cleaned = strip_ansi_and_controls(raw);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || LAUNCHER_PREAMBLE_PREFIXES
                .iter()
                .any(|p| trimmed.starts_with(p))
        {
            continue;
        }
        if trimmed.starts_with('{') {
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(trimmed)
            {
                if let Some(summary) = json_error_summary(&map) {
                    lines.push(summary);
                }
                continue;
            }
            if is_truncated_stdout_event(trimmed) {
                continue;
            }
        }
        lines.push(trimmed.to_owned());
    }
    let joined = lines.join("\n");
    let joined = joined.trim();
    if joined.is_empty() {
        return None;
    }
    let mut pre_start = joined.len().saturating_sub(MAX_RAW_PRE_SCRUB_BYTES);
    while !joined.is_char_boundary(pre_start) {
        pre_start += 1;
    }
    let pre_dropped = pre_start as u64;
    let scrubbed = crate::telemetry::kinds::session_output::redact::scrub(&joined[pre_start..]);
    let scrubbed = scrubbed.trim();
    if scrubbed.is_empty() {
        return None;
    }
    if scrubbed.len() <= MAX_STDERR_TAIL_BYTES {
        return Some((scrubbed.to_owned(), pre_dropped));
    }
    let mut start = scrubbed.len() - MAX_STDERR_TAIL_BYTES;
    while !scrubbed.is_char_boundary(start) {
        start += 1;
    }
    let post_dropped = start as u64;
    Some((scrubbed[start..].to_owned(), pre_dropped.saturating_add(post_dropped)))
}
