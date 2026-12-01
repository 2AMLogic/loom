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
//! itself wrote, and — once a capture records the shape — the counters of its
//! `result` event. Nothing the model printed, no tool argument or result, is
//! retained.
//!
//! # Schema provenance — what is recorded, and what is not
//!
//! No host this reader was built on had `agy` installed, so nothing below was
//! observed first-hand. The **recorded** facts come from the pooled live run
//! on build `1.5.18-6386224290725888` (linux-x64, 2026-11-27, four launches
//! through `LOOM_RUNTIME=agy .loom/scripts/spawn-worker.sh` with
//! `--output-format stream-json` passed as an extra argument;
//! https://github.com/2AMLogic/loom/issues/15474#issuecomment-7206255449,
//! summarised in the `agy` section of `defaults/docs/runtime-adapters.md`):
//!
//! - the `init` event carried `model` (`gemini-4-neon`, the id as requested),
//!   `cwd`, `permission_mode` (`request-review`) and a 60-entry `tools` list;
//! - the CLI's own log carried
//!   `model alias "gemini-4-neon" resolved to "gemini-4-neon-medium"` — the
//!   **effort variant lives on this line**, not in the `init` id;
//! - a `result` event carried a per-launch total token count (12,349 / 15,473
//!   / 12,541 / 12,407 across the four launches).
//!
//! **Not recorded**: the `result` event's field names, and whether it splits
//! input / cached / output at all; and the `type` discriminator of the `init`
//! event (the record names the event `init`; `"type":"init"` is the
//! stream-json convention, unconfirmed on this build).
//!
//! The consequence is deliberate: **no counter is decoded here yet.** A
//! parser written against guessed field names would either find nothing —
//! misreporting a counted run as uncounted — or, worse, publish a wrong
//! number, and the Gemini-on-OpenCode vs Gemini-on-Antigravity comparison this
//! reader exists to serve is only as good as its counts. [`close`] therefore
//! reads the log, names why it could not count, and never returns a row; the
//! first capture on a host that has the binary (#16152's live step) supplies
//! the shape the decode is written against.
//!
//! # The effort variant (#15059)
//!
//! `agy models` lists `-low/medium/high/xhigh` variants, and on the recorded
//! build a bare `gemini-4-neon` resolved to `gemini-4-neon-medium`. A row's
//! `model` is therefore the id the CLI **resolved** ([`resolved_model`]), and
//! the `init` id only when the CLI logged no resolution ([`model`]): the
//! variant is carried by the model string exactly as the CLI wrote it, never
//! stripped to the requested alias and never inferred.
//!
//! # Cost
//!
//! A row would be priced by the existing `observability::runtime_usage::cost`
//! path off the same Gemini rows the OpenCode route uses — with one gap the
//! live step inherits: the card aliases `gemini-4-neon` exactly, so a
//! resolved `gemini-4-neon-medium` is unpriced (and warned about) until the
//! effort ids are aliased onto that row.

use std::io::Read;
use std::path::Path;

use serde_json::Value;

use crate::observability::runtime_usage::missing::UsageMissing;
use crate::script_helpers::sweep_experiment::ModelUsageTotals;

/// The `init` event of `--output-format stream-json` (see "Schema
/// provenance": the event's name is recorded; the discriminator is the
/// stream-json convention).
const INIT_EVENT: &str = "init";

/// The CLI's own log line, up to the requested alias: `model alias "`.
const ALIAS_ANCHOR: &str = "model alias \"";

/// The rest of that line between the two ids: `" resolved to "`.
const RESOLVED_TO: &str = "\" resolved to \"";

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

/// The model as **requested**, off the `init` event's `model` in `region`.
/// On the recorded build this is the bare alias (`gemini-4-neon`), which does
/// not say which effort ran; it is a fallback for [`model`], not the id a row
/// is published under when the CLI logged a resolution. `None` when no
/// `init` event carried a non-empty `model`.
#[must_use]
pub fn requested_model(region: &str) -> Option<String> {
    region
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('{'))
        .find_map(|line| {
            let event = serde_json::from_str::<Value>(line).ok()?;
            (event.get("type").and_then(Value::as_str) == Some(INIT_EVENT))
                .then(|| non_empty_str(&event, "model"))
                .flatten()
        })
}

/// The model a row is published under: the id the CLI resolved
/// ([`resolved_model`]), else the id it reported as requested
/// ([`requested_model`]). `None` when the log names neither — a row is then
/// not emitted at all rather than published under a guessed model.
#[must_use]
pub fn model(region: &str) -> Option<String> {
    resolved_model(region).or_else(|| requested_model(region))
}

/// Read one launch log and say what could be counted off it.
///
/// `Err(StoreUnreadable)` when `log_path` is not a Loom launch log or cannot
/// be read; otherwise `Err(NoAttributableUsage)` — the log was read, and no
/// counter was decoded (see "Schema provenance"). Never `Ok`: until a capture
/// records the `result` event's shape there is no row this reader can stand
/// behind, and an unknown count is not `0`.
pub fn close(log_path: &Path) -> Result<Vec<ModelUsageTotals>, UsageMissing> {
    read_log(log_path).ok_or(UsageMissing::StoreUnreadable)?;
    Err(UsageMissing::NoAttributableUsage)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
