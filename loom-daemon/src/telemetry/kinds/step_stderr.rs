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
//! 1. **The producer selects.** The step log holds stdout and stderr in one
//!    file, so selection keys on each line's event type: only structured
//!    `{"type":"error",...}` summaries and plain lines in a diagnostic's own
//!    shape (`error:`, `fatal:`, a panic, a traceback, a signal death) from
//!    the step's own dispatch section reach this record. Routine `# LOOM_*`
//!    launch headers, NDJSON session events, Codex `user` / `codex` /
//!    `thinking` / `exec` message blocks and every other plain line — an
//!    assistant reply among them — are dropped before scrubbing.
//! 2. **The producer scrubs, then bounds.** Selected text passes
//!    [`crate::telemetry::kinds::session_output::redact::scrub`] before it is
//!    clipped to [`MAX_STDERR_TAIL_BYTES`] (`2,000` UTF-8 bytes, matching
//!    `worker_spawn::phase_run::stderr_tail`), so clipping never cuts a secret
//!    in half. The raw pre-scrub bound cuts on a line boundary and carries an
//!    open private-key block across the cut.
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

/// The header lines of a `codex exec` stderr transcript (`spawn-codex.sh`,
/// "Stream split"): each opens a message block — the user prompt, the
/// assistant's text, its reasoning, a command and its output, the token
/// count — that runs to the next header. Their contents are the session's
/// conversation, not a diagnostic, wherever they land in the step log.
const CODEX_BLOCK_HEADERS: &[&str] = &["user", "codex", "thinking", "exec", "tokens used"];

/// A plain-text line that names a failure in a diagnostic's own shape: an
/// optional `[timestamp]` and `program:` prefix, then `error:` / `fatal:` /
/// `panic:` / `exception:` / `caused by:` (an optional `[code]` before the
/// colon, as rustc writes `error[E0425]:`), Codex's own upper-case `ERROR`
/// banner, a Rust panic, a Python traceback header, or a shell's report of a
/// signal death.
fn diagnostic_shape() -> &'static regex::Regex {
    static SHAPE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    SHAPE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        regex::Regex::new(
            r"^(?:\[[^\]]{1,64}\]\s*)?(?:[A-Za-z0-9_./-]{1,64}:\s+)?(?:(?i:error|fatal|panic|exception|caused by)(?:\[[^\]]{0,32}\])?:|ERROR\b|thread '[^']*' panicked|(?i:traceback \(most recent call last\))|(?:Killed|Segmentation fault|Aborted|Terminated|Bus error)\b)",
        )
        .expect("the diagnostic-shape pattern compiles")
    })
}

/// The start and end of every `-----BEGIN … PRIVATE KEY-----` /
/// `-----END … PRIVATE KEY-----` marker, the multiline class the producer
/// scrubber redacts from a BEGIN to its END (or to the end of the text).
fn private_key_markers() -> &'static regex::Regex {
    static MARKERS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    MARKERS.get_or_init(|| {
        #[allow(clippy::expect_used)]
        regex::Regex::new(r"(?i)-----(BEGIN|END)[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----")
            .expect("the private-key marker pattern compiles")
    })
}

/// Whether `prefix` ends inside a private-key block: its last marker is a
/// BEGIN with no END after it.
fn ends_inside_private_key(prefix: &str) -> bool {
    private_key_markers()
        .captures_iter(prefix)
        .last()
        .is_some_and(|marker| marker[1].eq_ignore_ascii_case("BEGIN"))
}

/// The marker [`crate::telemetry::kinds::session_output::redact::scrub`]
/// leaves for a private key.
const PRIVATE_KEY_REDACTED: &str = "[REDACTED:private-key]";

/// A Codex block header, after an optional `[timestamp]` prefix older CLIs
/// wrote before it.
fn codex_block_header(trimmed: &str) -> bool {
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map_or(trimmed, |(_, rest)| rest.trim_start());
    CODEX_BLOCK_HEADERS.contains(&bare)
}

/// Select the diagnostic lines of a step's dispatch `section`.
///
/// The step's log holds the worker's stdout and stderr in one file
/// (`spawn_process` points both at it), so a line's stream is not in the
/// log. The selection therefore keys on each line's event type instead, and
/// keeps a line only when it is positively a diagnostic:
///
/// - a structured `{"type":"error",…}` event, as its name and message;
/// - a plain-text line in a diagnostic's own shape ([`diagnostic_shape`]),
///   outside a Codex message block.
///
/// Every other line is dropped: launcher preamble, NDJSON session events
/// (and their truncated remnants), and plain text — which is what an
/// assistant reply on stdout and a Codex `user` / `codex` / `thinking` /
/// `exec` block on stderr both are. A Codex block runs from its header to
/// the next header, or to Codex's own `ERROR` banner, which is kept.
fn diagnostic_lines(section: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut in_codex_block = false;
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
        }
        if codex_block_header(trimmed) {
            in_codex_block = true;
            continue;
        }
        if !diagnostic_shape().is_match(trimmed) {
            continue;
        }
        if in_codex_block {
            // Only Codex's own banner ends a block: an `error:` the
            // assistant wrote inside its reply is still its reply.
            let banner = trimmed
                .strip_prefix('[')
                .and_then(|rest| rest.split_once(']'))
                .map_or(trimmed, |(_, rest)| rest.trim_start());
            if !banner.starts_with("ERROR") {
                continue;
            }
            in_codex_block = false;
        }
        lines.push(trimmed.to_owned());
    }
    lines
}

/// Extract, scrub and bound the diagnostic stderr tail from a step's own
/// dispatch `section`. Returns `(scrubbed_tail, truncated_bytes)`, or `None`
/// when the section holds no diagnostic output.
///
/// The raw text is cut to [`MAX_RAW_PRE_SCRUB_BYTES`] before scrubbing, on a
/// line boundary so no single-line secret is split. A cut that lands inside
/// a private-key block carries that state over: the kept text up to the
/// block's END marker (or all of it, when there is none) is redacted as the
/// scrubber would have redacted the whole block.
#[must_use]
pub fn extract_stderr_tail(section: &str) -> Option<(String, u64)> {
    let joined = diagnostic_lines(section).join("\n");
    let joined = joined.trim();
    if joined.is_empty() {
        return None;
    }
    let mut pre_start = joined.len().saturating_sub(MAX_RAW_PRE_SCRUB_BYTES);
    if pre_start > 0 {
        pre_start = joined[pre_start..].find('\n').map_or_else(
            || {
                // One line longer than the budget: keep its head.
                joined[..pre_start].rfind('\n').map_or(0, |at| at + 1)
            },
            |at| pre_start + at + 1,
        );
    }
    let pre_dropped = pre_start as u64;
    let mut kept = joined[pre_start..].to_owned();
    if kept.len() > MAX_RAW_PRE_SCRUB_BYTES {
        let mut end = MAX_RAW_PRE_SCRUB_BYTES;
        while !kept.is_char_boundary(end) {
            end -= 1;
        }
        kept.truncate(end);
    }
    if ends_inside_private_key(&joined[..pre_start]) {
        kept = match private_key_markers()
            .captures_iter(&kept)
            .find(|marker| marker[1].eq_ignore_ascii_case("END"))
            .and_then(|marker| marker.get(0))
        {
            Some(end) => {
                let line_end = kept[end.end()..]
                    .find('\n')
                    .map_or(kept.len(), |at| end.end() + at);
                format!("{PRIVATE_KEY_REDACTED}{}", &kept[line_end..])
            }
            None => PRIVATE_KEY_REDACTED.to_owned(),
        };
    }
    let scrubbed = crate::telemetry::kinds::session_output::redact::scrub(&kept);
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
