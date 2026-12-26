//! The ratification gate as Loom reads it (#15870, #16711): what must be
//! true, at a PR's **current head**, for the PR to count as ratified, so
//! `loom-daemon ratification-lane status` can tell an operator what the gate
//! says and why, and the Champion ratification hold can let a PR whose keys
//! pass proceed without a person's release.
//!
//! The gate passes when, both at the same head:
//!
//! 1. the ee key's effective marker carries an approving verdict (`approve`);
//! 2. the market key's does (`competitive` / `adequate-for-catalog`) — or
//!    says `not-applicable` (#17857), which clears the market key only beside
//!    that approving ee key, and never when the ee review classifies its own
//!    case `relax-after-fail`.
//!
//! `not-applicable` is the market key's word for a PR that changes nothing a
//! buyer or a connected device could observe. It is no approval, so it stands
//! on the ee key's alone: without an ee `approve` at the same head the gate
//! holds naming both keys. And it never clears a relax-after-measured-FAIL
//! finding: 2AMLogic/2am `ratification/protocol.md` §3 lets only an explicit
//! `competitive` release that case, and a market key that ruled nothing in
//! scope has not found the relaxed value competitive against anything. The
//! classification includes the ee marker's own comment and requires verified
//! continuations for a multipart review ([`MarkerLink::ee_classification`]).
//! The word also needs its evidence still to be there: the effective market
//! review, continuations included, must carry the row list
//! ([`MarkerLink::row_list`]).
//! (That §3 also bars `adequate-for-catalog` there is a separate,
//! existing gap of this gate, not changed here.)
//!
//! No operator sign-off is a gate fact (operator ruling 2026-12-03, #16708):
//! the operator's control is a **post-merge veto** — revert the merge or
//! reopen the decision within 24 hours of the forge's merge timestamp
//! (`defaults/docs/ratification-lane.md` § "The post-merge veto").
//!
//! # Fail closed
//!
//! - A marker is whatever [`super::ratification_lane::resolve_status`] found
//!   in the PR's *trusted* comment history; the caller applied the trust
//!   policy, so a marker from an untrusted account is never seen here.
//! - A marker binds to one head (`sha=`) and one PR (`block=`): a push makes
//!   every key stale, and the gate holds again until both are re-applied.
//! - A key with no marker, a legacy marker (it carries no verdict), or a
//!   non-approving verdict holds the gate.

use super::ratification_lane::{EeClassification, Key, LaneStatus, MarkerLink};

/// What the gate is still waiting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingOn {
    /// The key has no marker at this head, or its effective marker's verdict
    /// is not an approving one — the verdict, when a marker carries one.
    Key { key: Key, verdict: Option<String> },
    /// The market key says `not-applicable` beside an ee `approve` whose
    /// review classifies the case `relax-after-fail` (#17857): a verdict that
    /// nothing was in scope never clears a relaxed measured FAIL.
    RelaxAfterFail,
    /// The full EE review is unavailable or its parts cannot be verified.
    UnknownEeClassification,
    /// The market key says `not-applicable` and its review, as the comments
    /// stand now, shows no verifiable row list.
    MissingRowList,
}

/// The gate's answer at one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    /// Both keys clear this head.
    Pass,
    /// What is missing, in gate order: ee, then market.
    Hold(Vec<WaitingOn>),
}

impl GateVerdict {
    /// Whether the gate passes.
    #[must_use]
    pub fn passes(&self) -> bool {
        matches!(self, GateVerdict::Pass)
    }
}

/// Whether `key`'s effective marker carries one of the key's approving
/// verdicts.
fn approves(marker: Option<&MarkerLink>, key: Key) -> bool {
    marker
        .and_then(|m| m.verdict.as_deref())
        .is_some_and(|v| key.approving_tokens().contains(&v))
}

/// What the gate waits on for `key`, `None` when the key clears. `ee` is the
/// ee key's effective marker: a market `not-applicable` clears only when
/// that marker approves and its review does not relax a measured FAIL.
fn waiting_on(key: Key, status: &LaneStatus, ee: Option<&MarkerLink>) -> Option<WaitingOn> {
    let marker = status.key(key).effective.as_ref();
    let verdict = marker.and_then(|m| m.verdict.clone());
    if approves(marker, key) {
        return None;
    }
    if key == Key::Market && verdict.as_deref() == Some(Key::NOT_APPLICABLE) {
        return match ee
            .filter(|m| approves(Some(m), Key::Ee))
            .map(|m| m.ee_classification)
        {
            Some(EeClassification::Unflagged) => {
                (!marker.is_some_and(|m| m.row_list)).then_some(WaitingOn::MissingRowList)
            }
            Some(EeClassification::RelaxAfterFail) => Some(WaitingOn::RelaxAfterFail),
            Some(EeClassification::Unknown) => Some(WaitingOn::UnknownEeClassification),
            None => Some(WaitingOn::Key { key, verdict }),
        };
    }
    Some(WaitingOn::Key { key, verdict })
}

/// Evaluate the gate for the head [`LaneStatus`] resolved.
#[must_use]
pub fn evaluate_gate(status: &LaneStatus) -> GateVerdict {
    let ee = status.ee.effective.as_ref();
    let waiting: Vec<WaitingOn> = [Key::Ee, Key::Market]
        .into_iter()
        .filter_map(|key| waiting_on(key, status, ee))
        .collect();
    if waiting.is_empty() {
        GateVerdict::Pass
    } else {
        GateVerdict::Hold(waiting)
    }
}
