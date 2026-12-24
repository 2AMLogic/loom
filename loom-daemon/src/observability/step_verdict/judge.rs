//! Judge's projection: what a Judge step did to one PR (`judge_step_v2`,
//! #13274), a closed, versioned reason set; a new reason is a new version,
//! never a silent addition. Plus the review verdict itself (`judge_v1`,
//! #12362) when the run made one. Telemetry only: nothing here is read back by
//! routing, claims or the outcome ledger.
//!
//! Evidence, strongest first: the newest of a verdict write on the PR
//! (`post-verdict.sh` through `forge verdict-labels`, journaled as
//! `JournalEntry::Applied { by: "verdict-labels" }`, #12362) and a CI refusal
//! the run journaled (`post-verdict.sh` exit 5 / 6 through
//! `forge journal-ci-refusal`, #10486); then, on a step, its
//! `LOOM_STEP_OUTCOME role=judge` `class=` / `reason=`. A role-runner tick that
//! wrote no verdict projects nothing (change-only, like Champion); an idle tick
//! is counted by `role_tick.outcome.found_work` instead. The head is the one
//! the write or refusal named, else the one the evaluation named
//! (`forge verdict-gate --sha`, journaled as `JournalEntry::Reviewed`,
//! #14898); absent without either — a fresh read of the PR tip is never
//! taken, so a head that moved after the evaluation cannot misattribute
//! the reviewed commit.
//!
//! `judge_step_v2`:
//!
//! | class     | reasons                      |
//! |-----------|------------------------------|
//! | `verdict` | `reviewed`                   |
//! | `noop`    | `no_change`                  |
//! | `refused` | `ci_red`, `ci_incomplete`, `declined` |
//! | `failed`  | `failed`, `no_outcome_line`, `log_unreadable`, `timeout`, `exit_nonzero`, `cancelled`, `exit_unobserved` |
//!
//! `failed` is the session's own word (`class=failed`). The other six are
//! ends with no line at all, named from how the step ended (`unlined_reason`,
//! #17686); `judge_step_v1` recorded every one of them as `failed`.
//!
//! `judge_v1` (a verdict write): class `verdict`, reason `approved` or
//! `changes_requested`.

use super::{Event, Evidence, Projection, Projector, StepEnd};

/// The Judge step's reason set.
pub const REASON_SET: &str = "judge_step_v2";

/// The reason set of a verdict the run wrote (#12362).
pub const VERDICT_REASON_SET: &str = "judge_v1";

/// Every reason of [`REASON_SET`].
pub const REASONS: [&str; 12] = [
    "reviewed",
    "no_change",
    "ci_red",
    "ci_incomplete",
    "declined",
    "failed",
    "no_outcome_line",
    "log_unreadable",
    "timeout",
    "exit_nonzero",
    "cancelled",
    "exit_unobserved",
];

/// The marker `forge journal-ci-refusal` journals; the class follows the
/// final colon.
pub const REFUSAL_MARKER_PREFIX: &str = "<!-- judge:ci-refused:";

/// The journal `by` of a verdict write.
pub const VERDICT_BY: &str = super::super::pick_journal::VERDICT_LABELS_BY;

/// The two verdicts a review writes.
pub const VERDICT_REASONS: [&str; 2] = ["approved", "changes_requested"];

const ROLE: &str = "judge";

pub(super) const PROJECTOR: Projector = Projector {
    step_name,
    project,
    outcome_word,
    reason_word,
};

fn step_name(_is_pr: bool) -> &'static str {
    ROLE
}

fn outcome_word(text: &str, _is_pr: bool, item: u32) -> Option<String> {
    super::outcome_field(text, ROLE, item, "class")
}

fn reason_word(text: &str, _is_pr: bool, item: u32) -> Option<String> {
    super::outcome_field(text, ROLE, item, "reason")
}

/// The verdict a journal entry states: `(action, head_sha, at)`.
fn verdict_of(event: &Event) -> Option<(&str, Option<&str>, chrono::DateTime<chrono::Utc>)> {
    match event {
        Event::Applied {
            at,
            action,
            by,
            head_sha,
        } if by == VERDICT_BY && VERDICT_REASONS.contains(&action.as_str()) => {
            Some((action.as_str(), head_sha.as_deref(), *at))
        }
        _ => None,
    }
}

/// Why a step that left no outcome line failed (#17686): how its process
/// ended, and for a clean exit whether its log section was there to read. An
/// end that explains itself (a timeout, a cancel, a non-zero exit) needs no
/// log, so an unreadable one changes only the clean exit's reason.
fn unlined_reason(e: &Evidence) -> &'static str {
    match e.end {
        Some(StepEnd::TimedOut) => "timeout",
        Some(StepEnd::Cancelled) => "cancelled",
        Some(StepEnd::Exited(Some(0))) if e.section_read => "no_outcome_line",
        Some(StepEnd::Exited(Some(0))) => "log_unreadable",
        Some(StepEnd::Exited(Some(_))) => "exit_nonzero",
        Some(StepEnd::Exited(None)) | None => "exit_unobserved",
    }
}

fn project(e: &Evidence) -> Option<Projection> {
    let written = e.events.iter().rev().find_map(verdict_of);
    // The latest refusal wins: a later approval on the same head posts, and
    // its own step end has no refusal.
    let refusal = e.events.iter().rev().find_map(|event| match event {
        Event::Marker {
            at,
            marker,
            head_sha,
        } => {
            let class = marker
                .strip_prefix(REFUSAL_MARKER_PREFIX)?
                .split_whitespace()
                .next()?;
            let reason = REASONS
                .iter()
                .find(|r| **r == class && r.starts_with("ci_"))?;
            Some((*at, *reason, head_sha.clone()))
        }
        _ => None,
    });
    // A verdict written after the last refusal is the newest evidence.
    if let Some((action, head_sha, at)) = written {
        if refusal.as_ref().is_none_or(|(r_at, ..)| at >= *r_at) {
            return Some(Projection {
                head_sha: head_sha.map(str::to_string),
                at: Some(at),
                wrote: true,
                ..super::projection("verdict", action, VERDICT_REASON_SET)
            });
        }
    }
    if !e.step_path {
        return None;
    }
    if let Some((at, reason, head_sha)) = refusal {
        return Some(Projection {
            head_sha,
            at: Some(at),
            ..super::projection("refused", reason, REASON_SET)
        });
    }
    let p = match e.outcome.as_deref() {
        // #14898: the line-only fallback carries the head the evaluation
        // named (`forge verdict-gate --sha`, journaled as `Reviewed`): a
        // fresh PR tip read here would misattribute a force-push, so the
        // head is the captured one or absent — never the item's current tip.
        Some("verdict") => Projection {
            head_sha: e.reviewed_head.clone(),
            ..super::projection("verdict", "reviewed", REASON_SET)
        },
        Some("noop") => super::projection("noop", "no_change", REASON_SET),
        Some("refused") => super::projection("refused", "declined", REASON_SET),
        Some(_) => super::projection("failed", "failed", REASON_SET),
        None => super::projection("failed", unlined_reason(e), REASON_SET),
    };
    Some(Projection {
        detail: e.reason.as_deref().map(super::sanitize_detail),
        ..p
    })
}
