//! The ratification gate as Loom reads it (#15870, #16711): what must be
//! true, at a PR's **current head**, for the PR to count as ratified, so
//! `loom-daemon ratification-lane status` can tell an operator what the gate
//! says and why, and the Champion ratification hold can let a PR whose keys
//! pass proceed without a person's release.
//!
//! The gate passes when, both at the same head:
//!
//! 1. the ee key's effective marker carries an approving verdict (`approve`);
//! 2. the market key's does (`competitive` / `adequate-for-catalog`).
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

use super::ratification_lane::{Key, LaneStatus};

/// What the gate is still waiting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingOn {
    /// The key has no marker at this head, or its effective marker's verdict
    /// is not an approving one — the verdict, when a marker carries one.
    Key { key: Key, verdict: Option<String> },
}

/// The gate's answer at one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    /// Both keys approve this head.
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

/// Evaluate the gate for the head [`LaneStatus`] resolved.
#[must_use]
pub fn evaluate_gate(status: &LaneStatus) -> GateVerdict {
    let mut waiting = Vec::new();
    for key in [Key::Ee, Key::Market] {
        let verdict = status
            .key(key)
            .effective
            .as_ref()
            .and_then(|m| m.verdict.clone());
        if !verdict
            .as_deref()
            .is_some_and(|v| key.approving_tokens().contains(&v))
        {
            waiting.push(WaitingOn::Key { key, verdict });
        }
    }
    if waiting.is_empty() {
        GateVerdict::Pass
    } else {
        GateVerdict::Hold(waiting)
    }
}
