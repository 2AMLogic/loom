//! Doctor's projection (#12921): what a Doctor step did to one PR
//! (`doctor_step_v1`), a closed, versioned reason set. A new reason is a new
//! version, never a silent addition.
//!
//! Evidence, strongest first: the writes the run journaled (an
//! `operator-decision apply`, a `park-record apply`), then the step's
//! `LOOM_STEP_OUTCOME role=doctor` `class=` / `reason=`. The head is the one
//! `forge doctor-handback` confirmed the PR is at after the push (#16102),
//! whether that hand-back then held or answered `FAILED` (#17555), else the
//! last journaled comment marker that named one, else it is absent — never a
//! forge read, so a later push cannot stand in for the repaired commit.
//! `doctor_cycles` has no journaled signal today, so the record omits it.
//!
//! A `verdict` rests on a write that landed (`wrote`, the record's
//! `applied`) only when the run journaled a hand-back that held (#17555).
//! That is what separates the two `fixed_pushed` rows with no head: a
//! same-SHA hand-back held and pushed nothing (`applied=true`), while a step
//! whose journal holds no held hand-back has nothing behind its `fixed` but
//! the session's own line (`applied=false`).
//!
//! | class     | reasons                  |
//! |-----------|--------------------------|
//! | `verdict` | `fixed_pushed`           |
//! | `noop`    | `no_change`              |
//! | `refused` | `escalated`, `gave_up`   |
//! | `failed`  | `failed`                 |

use super::{Event, Evidence, Projection, Projector};

/// The Doctor step's reason set.
pub const REASON_SET: &str = "doctor_step_v1";

/// Every reason of [`REASON_SET`].
pub const REASONS: [&str; 5] = [
    "fixed_pushed",
    "no_change",
    "escalated",
    "gave_up",
    "failed",
];

const ROLE: &str = "doctor";

/// The `by` of the hand-back write `forge doctor-handback` journals (#16102).
pub const HANDBACK_BY: &str = super::super::pick_journal::DOCTOR_HANDBACK_BY;

/// The `action` of the hand-back write `forge doctor-handback` journals
/// (#16102).
pub const HANDBACK_ACTION: &str = super::super::pick_journal::HANDED_BACK_ACTION;

/// The `action` `forge doctor-handback` journals for a hand-back that
/// confirmed the pushed head and then answered `FAILED` (#17555).
pub const HANDBACK_FAILED_ACTION: &str = super::super::pick_journal::HANDBACK_FAILED_ACTION;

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

/// The head of the newest hand-back line that named one (#16102), the write
/// that confirmed the PR is at the pushed SHA; else the newest marker's. A
/// hand-back that confirmed the head and then answered `FAILED` names it
/// too (#17555): the commit was pushed whether or not the labels held.
fn head_sha(e: &Evidence) -> Option<String> {
    let handback = e.events.iter().rev().find_map(|event| match event {
        Event::Applied {
            by,
            action,
            head_sha,
            ..
        } if by == HANDBACK_BY
            && (action == HANDBACK_ACTION || action == HANDBACK_FAILED_ACTION) =>
        {
            head_sha.clone()
        }
        _ => None,
    });
    handback.or_else(|| {
        e.events.iter().rev().find_map(|event| match event {
            Event::Marker { head_sha, .. } => head_sha.clone(),
            _ => None,
        })
    })
}

/// Whether the run journaled a hand-back that held (#17555): a
/// `handed_back` line, with or without a head. A `handback_failed` line is
/// not one.
fn handed_back(e: &Evidence) -> bool {
    e.events.iter().any(|event| {
        matches!(
            event,
            Event::Applied { by, action, .. } if by == HANDBACK_BY && action == HANDBACK_ACTION
        )
    })
}

fn project(e: &Evidence) -> Option<Projection> {
    if !e.step_path {
        return None;
    }
    let head_sha = head_sha(e);
    let with_head = |p: Projection| Projection {
        head_sha: head_sha.clone(),
        ..p
    };
    // A journaled hand-off to a human is the step's own write: it wins.
    let handed_off = e.events.iter().rev().find_map(|event| match event {
        Event::Applied { at, action, by, .. }
            if matches!(
                (action.as_str(), by.as_str()),
                ("escalated", "operator_decision") | ("blocked", "park_record")
            ) =>
        {
            Some(*at)
        }
        _ => None,
    });
    if let Some(at) = handed_off {
        return Some(with_head(Projection {
            wrote: true,
            at: Some(at),
            ..super::projection("refused", "escalated", REASON_SET)
        }));
    }
    let token = e.reason.as_deref().map(|r| r.replace('-', "_"));
    let p = match e.outcome.as_deref() {
        Some("verdict") => Projection {
            wrote: handed_back(e),
            ..super::projection("verdict", "fixed_pushed", REASON_SET)
        },
        Some("noop") => super::projection("noop", "no_change", REASON_SET),
        Some("refused") if token.as_deref() == Some("gave_up") => {
            super::projection("refused", "gave_up", REASON_SET)
        }
        Some("refused") => super::projection("refused", "escalated", REASON_SET),
        _ => super::projection("failed", "failed", REASON_SET),
    };
    Some(with_head(Projection {
        detail: e.reason.as_deref().map(super::sanitize_detail),
        ..p
    }))
}
