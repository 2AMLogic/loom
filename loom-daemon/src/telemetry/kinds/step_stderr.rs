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
//! 1. **The producer selects.** Within this dispatch, the producer skips
//!    Codex message blocks and selects structured `{"type":"error",...}`
//!    summaries and diagnostic-shaped lines such as `error:` and `fatal:`.
//!    The log combines stdout and stderr. Outside a recognized block, an
//!    assistant reply written in the shape of a diagnostic can be selected.
//!    Only the section's last `tokens used` trailer ends a block, because a
//!    command's output inside a block can print an older trailer. One case
//!    stays open to any line-based reader: if a session dies inside a block
//!    after a command printed a trailer, that printed trailer is the last
//!    one. The diagnostic-shaped lines after it are then selected. The safe
//!    result would be to export nothing from an unterminated block, but the
//!    real trailer and a printed one are the same text.
//! 2. **The producer scrubs, then bounds.** Selected text passes
//!    [`crate::telemetry::kinds::session_output::redact::scrub`] before it is
//!    clipped to [`MAX_STDERR_TAIL_BYTES`] (`2,000` UTF-8 bytes, matching
//!    `worker_spawn::phase_run::stderr_tail`), so clipping never cuts a secret
//!    in half. The raw pre-scrub bound cuts on a line boundary and carries an
//!    open private-key block across the cut. A final line that alone exceeds
//!    the raw budget is replaced with an omission marker.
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

/// A plain-text line that names a failure in a diagnostic's own shape: an
/// optional `[timestamp]` and `program:` prefix, then `error:` / `fatal:` /
/// `panic:` / `exception:` / `caused by:` (an optional `[code]` before the
/// colon, as rustc writes `error[E0425]:`), Codex's own upper-case `ERROR`
/// banner, a Rust panic, a Python traceback header, or a shell's report of a
/// signal death. Plus the three shapes a failed Claude step leaves (#17686):
/// `claude-wrapper.sh::log_error`'s `[<UTC timestamp>] [ERROR] …` (its
/// `[INFO]` and `[WARN]` lines are progress, not a diagnostic), and the CLI's
/// own `API Error: …` and bare `Execution error`.
fn diagnostic_shape() -> &'static regex::Regex {
    static SHAPE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    SHAPE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        regex::Regex::new(
            r"^\[\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z\] \[ERROR\] |^API Error: |^Execution error$|^(?:\[[^\]]{1,64}\]\s*)?(?:[A-Za-z0-9_./-]{1,64}:\s+)?(?:(?i:error|fatal|panic|exception|caused by)(?:\[[^\]]{0,32}\])?:|ERROR\b|thread '[^']*' panicked|(?i:traceback \(most recent call last\))|(?:Killed|Segmentation fault|Aborted|Terminated|Bus error)\b)",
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

/// Older Codex CLIs timestamped their transcript headers.
fn without_timestamp(trimmed: &str) -> &str {
    trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map_or(trimmed, |(_, rest)| rest.trim_start())
}

/// The count on the second line of the Codex `tokens used` trailer.
fn codex_token_count(raw: &str) -> bool {
    let cleaned = strip_ansi_and_controls(raw);
    let count = without_timestamp(cleaned.trim());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match count.split_once(',') {
        None => digits(count),
        Some((first, rest)) => {
            first.len() <= 3
                && digits(first)
                && rest
                    .split(',')
                    .all(|group| group.len() == 3 && digits(group))
        }
    }
}

/// Whether `raw` is the first line of the Codex `tokens used` trailer.
fn is_codex_trailer(raw: &str) -> bool {
    without_timestamp(strip_ansi_and_controls(raw).trim()) == "tokens used"
}

/// The index of the section's last complete trailer: a `tokens used` line
/// followed by its count line.
fn last_codex_trailer(source: &[&str]) -> Option<usize> {
    (0..source.len()).rev().find(|&at| {
        is_codex_trailer(source[at]) && source.get(at + 1).is_some_and(|n| codex_token_count(n))
    })
}

/// Select the diagnostic lines of a step's dispatch `section`.
///
/// A Codex transcript's `user`, `codex`, `thinking` and `exec` blocks can
/// contain arbitrary text, including JSON error events and terminal banners.
/// Skip their contents until the trailer: the section's last `tokens used`
/// line followed by its count. Codex does not escape command output, so an
/// `exec` block can contain an earlier trailer, for example an agent running
/// `cat` on an older Codex log. A `tokens used` line and count before the
/// last pair leave the block state unchanged. A section with more than one
/// Codex session therefore skips everything from the first block to the last
/// session's trailer, including earlier sessions' own terminal errors.
///
/// Residual: if a session dies inside a block after a command printed a
/// trailer, the printed trailer is the section's last pair. No line-based
/// reader can tell it from a real trailer. The diagnostic-shaped lines after
/// it are selected, although the safe result would be to export nothing from
/// the unterminated block.
///
/// Outside those blocks, keep JSON error summaries and plain lines matching
/// [`diagnostic_shape`]. Since stdout and stderr share the log, an unframed
/// assistant reply that matches the same shape can also reach the scrubber.
fn diagnostic_lines(section: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut in_codex_block = false;
    let source: Vec<&str> = section.lines().collect();
    let final_trailer = last_codex_trailer(&source);
    let mut at = 0;
    while let Some(&raw) = source.get(at) {
        let index = at;
        at += 1;
        let cleaned = strip_ansi_and_controls(raw);
        let trimmed = cleaned.trim();
        match without_timestamp(trimmed) {
            "user" | "codex" | "thinking" | "exec" => {
                in_codex_block = true;
                continue;
            }
            "tokens used" => {
                if final_trailer == Some(index) {
                    in_codex_block = false;
                    at += 1;
                } else if source.get(at).is_some_and(|n| codex_token_count(n)) {
                    // An earlier pair: block content, or a stray count line.
                    at += 1;
                } else {
                    in_codex_block = true;
                }
                continue;
            }
            _ if in_codex_block => continue,
            _ => {}
        }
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
        if diagnostic_shape().is_match(trimmed) {
            lines.push(trimmed.to_owned());
        }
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
    let min_start = joined.len().saturating_sub(MAX_RAW_PRE_SCRUB_BYTES);
    let pre_start = if min_start == 0 {
        0
    } else {
        // The budget is in bytes. Slice the string only after an ASCII newline,
        // including one immediately before the window if a whole line just fits.
        let Some(offset) = joined.as_bytes()[min_start - 1..]
            .iter()
            .position(|&b| b == b'\n')
        else {
            return Some(("[oversized diagnostic line omitted]".to_owned(), joined.len() as u64));
        };
        min_start + offset
    };
    let pre_dropped = pre_start as u64;
    let mut kept = joined[pre_start..].to_owned();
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
    let start = scrubbed.ceil_char_boundary(scrubbed.len().saturating_sub(MAX_STDERR_TAIL_BYTES));
    let post_dropped = start as u64;
    Some((scrubbed[start..].to_owned(), pre_dropped.saturating_add(post_dropped)))
}
