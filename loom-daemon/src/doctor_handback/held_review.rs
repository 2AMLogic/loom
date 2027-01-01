//! Route a repaired Champion-held approval back to Judge. The trusted intent
//! makes the exact operation retryable while the hold remains in force.

use super::{same_sha, Snapshot, CHANGES, CLAIM, QUEUE};
use crate::champion_hold::{self, repairable_hold_head, standing_hold, standing_notice, HoldKind};
use crate::claim_reconciliation::{extract_latest_verdict_sha, VerdictKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) const APPROVED: &str = "loom:pr";
const BLOCKED: &str = "loom:blocked";
const REVIEWING: &str = "loom:reviewing";
const PREFIX: &str = "<!-- loom:held-doctor-review ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Intent {
    from: String,
    to: String,
    hold: u64,
}

impl Intent {
    fn marker(&self) -> String {
        format!("{PREFIX}from={} to={} hold={} -->", self.from, self.to, self.hold)
    }

    pub(crate) fn body(&self) -> String {
        format!("{}\n\nDoctor verified this held repair for independent review. The existing Champion hold remains in force.", self.marker())
    }

    pub(crate) fn from(&self) -> &str {
        &self.from
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// A live owner is required to record a new intent.
    Doctor,
    /// A prior intent is required. Recovery cannot act alongside a live role.
    Recover,
}

pub(crate) fn candidate(labels: &[String]) -> bool {
    labels.iter().any(|label| label == BLOCKED)
        && labels.iter().any(|label| label == APPROVED)
        && !labels.iter().any(|label| {
            (label != BLOCKED && crate::work_finder::PARK_LABELS.contains(&label.as_str()))
                || matches!(label.as_str(), CHANGES | REVIEWING)
        })
}

/// Reconstruct the currently admissible operation from fresh, trusted records.
/// A distinct hold episode, a release signal, and any newer verdict except
/// another approval of the same head invalidate an earlier intent. The hold's
/// recorded head must be the same head as the still-standing approval. A PR
/// Doctor must stop working — the cycle cap, or the thrash bound at
/// `thrash_heads` (#17167) — is not routed back to Judge: the PR is a person's.
fn classify(
    snapshot: &Snapshot,
    park_body: &str,
    comments: &[Value],
    expected: &str,
    thrash_heads: usize,
) -> Option<(Intent, bool)> {
    if !same_sha(&snapshot.head_sha, expected) || !candidate(&snapshot.labels) {
        return None;
    }
    let bodies = crate::comment_trust::records::bodies(comments);
    if champion_hold::doctor_stopped(&bodies, thrash_heads) {
        return None;
    }
    let (held, index, hold) = approved_notice(&bodies, comments)?;
    if same_sha(&held.head, expected) || !full_sha(expected) || !held.park_allows(park_body) {
        return None;
    }
    let intent = Intent {
        from: held.head,
        to: expected.to_ascii_lowercase(),
        hold,
    };
    let marker = intent.marker();
    let recorded = bodies[index + 1..]
        .iter()
        .any(|body| body.lines().next() == Some(marker.as_str()));
    Some((intent, recorded))
}

/// The standing Champion holds whose notices cover an approved head (#18136).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedHold {
    /// Strictest first. The first one binds the PR and anchors the repair.
    pub kinds: Vec<HoldKind>,
    pub head: String,
}

impl ApprovedHold {
    /// Only these holds' own reason-only records can accompany a held repair.
    /// Each hold appends its own record, so two holds leave two. A record
    /// whose hold has no standing notice at the approved head still refuses,
    /// as does anyone else's park. Dispatch and hand-back share this rule.
    pub(crate) fn park_allows(&self, park_body: &str) -> bool {
        crate::park_record::parse(park_body).iter().all(|park| {
            park.blocker.is_none()
                && park.by.as_deref() == Some(champion_hold::HOLD_BY)
                && self
                    .kinds
                    .iter()
                    .any(|kind| park.reason.as_deref() == Some(kind.reason()))
        })
    }
}

/// Locate the standing notice (thread position and forge id) that can anchor
/// a repair. Dispatch and hand-back both decide from this: the strictest
/// standing hold must still cover the latest approved head
/// ([`repairable_hold_head`]), including after a second approval of it or a
/// previous repair and re-approval. A release of that hold which Champion has
/// yet to record goes to Champion first. A release of a lesser hold beside it
/// changes nothing: the PR is still held.
pub(crate) fn approved_notice(
    bodies: &[String],
    comments: &[Value],
) -> Option<(ApprovedHold, usize, u64)> {
    let binding = standing_hold(bodies)?;
    let head = repairable_hold_head(bodies)?;
    if bodies.len() != comments.len() || !full_sha(&head) {
        return None;
    }
    let approved = extract_latest_verdict_sha(bodies, VerdictKind::Approved)?;
    if !same_sha(&head, &approved) {
        return None;
    }
    let kinds: Vec<_> = HoldKind::STRICTEST_FIRST
        .into_iter()
        .filter(|kind| {
            standing_notice(bodies, *kind)
                .and_then(|at| crate::merge_pr::hold_state::recorded_head(&bodies[at]))
                .is_some_and(|recorded| same_sha(&recorded, &head))
        })
        .collect();
    let index = standing_notice(bodies, binding)?;
    if !kinds.contains(&binding) || champion_hold::release_pending(comments, binding, index) {
        return None;
    }
    let id = comments[index].get("id")?.as_u64()?;
    Some((ApprovedHold { kinds, head }, index, id))
}

fn full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) struct Observation {
    pub(crate) snapshot: Snapshot,
    pub(crate) park_body: String,
    pub(crate) trusted: Vec<Value>,
    /// Doctor mode owns the live lease, or recovery mode sees no live role.
    pub(crate) can_act: bool,
    /// The thrash bound's streak length in force for the checkout (#17167).
    pub(crate) thrash_heads: usize,
}

pub(crate) trait Forge {
    fn observe(&mut self, mode: Mode) -> Option<Observation>;
    fn content_changed(&mut self, intent: &Intent, expected: &str) -> Option<bool>;
    fn record(&mut self, intent: &Intent) -> bool;
    fn ensure_idle(&mut self) -> bool;
    fn add(&mut self, label: &str) -> bool;
    fn remove(&mut self, label: &str) -> bool;
    fn snapshot(&mut self) -> Option<Snapshot>;
    /// The pushed SHA confirmed by the final read, in the forge's spelling.
    /// The label checks can still interrupt the hand-back.
    fn pushed_head(&mut self, _head: &str) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A successful recovery observation confirmed the absence of a repair record.
    NoIntent,
    Ineligible,
    Interrupted,
    Requeued,
}

fn eligible(obs: Observation, mode: Mode, expected: &str) -> Option<(Intent, bool, Snapshot)> {
    let (intent, recorded) =
        classify(&obs.snapshot, &obs.park_body, &obs.trusted, expected, obs.thrash_heads)?;
    if !obs.can_act || (mode == Mode::Doctor && !obs.snapshot.has(CLAIM)) {
        return None;
    }
    Some((intent, recorded, obs.snapshot))
}

fn read(forge: &mut impl Forge, mode: Mode, expected: &str) -> Option<(Intent, bool, Snapshot)> {
    eligible(forge.observe(mode)?, mode, expected)
}

/// Record the intent before touching labels. The old approval stays available
/// to the reconciliation listing until the queue label is safely added. The
/// blocked label is never written. Check the exact intent and current claims
/// again before each phase, including after the queue-label write.
pub(crate) fn route(forge: &mut impl Forge, mode: Mode, expected: &str) -> Outcome {
    let Some(obs) = forge.observe(mode) else {
        return if mode == Mode::Doctor {
            Outcome::Interrupted
        } else {
            Outcome::Ineligible
        };
    };
    // Most held approvals still name their approved head, so classify() cannot
    // construct a repair. A complete read with no intent marker proves absence
    // even in that case. A failed read or a different head must be retried.
    if mode == Mode::Recover
        && same_sha(&obs.snapshot.head_sha, expected)
        && obs.trusted.iter().all(|row| {
            row.get("body")
                .and_then(Value::as_str)
                .is_some_and(|body| !body.starts_with(PREFIX))
        })
    {
        return Outcome::NoIntent;
    }
    // A qualifying repair this caller does not own is retryable, not
    // ineligible: the ordinary path would release another Doctor's claim.
    let not_owner = mode == Mode::Doctor
        && !obs.can_act
        && obs.snapshot.has(CLAIM)
        && classify(&obs.snapshot, &obs.park_body, &obs.trusted, expected, obs.thrash_heads)
            .is_some();
    let Some((intent, recorded, _)) = eligible(obs, mode, expected) else {
        return if not_owner {
            Outcome::Interrupted
        } else {
            Outcome::Ineligible
        };
    };
    if !recorded {
        if mode == Mode::Recover {
            return Outcome::NoIntent;
        }
        match forge.content_changed(&intent, expected) {
            Some(true) => {}
            Some(false) => return Outcome::Ineligible,
            None => return Outcome::Interrupted,
        }
        if !matches!(read(forge, mode, expected), Some((current, _, _)) if current == intent)
            || !forge.record(&intent)
        {
            return Outcome::Interrupted;
        }
    }
    if !forge.ensure_idle() {
        return Outcome::Interrupted;
    }
    let Some((_, _, snapshot)) = read(forge, mode, expected)
        .filter(|(current, recorded, _)| current == &intent && *recorded)
    else {
        return Outcome::Interrupted;
    };
    if !snapshot.has(QUEUE) && !forge.add(QUEUE) {
        return Outcome::Interrupted;
    }
    if !forge.ensure_idle()
        || !matches!(read(forge, mode, expected), Some((current, true, live)) if current == intent && live.has(QUEUE))
        || !forge.remove(APPROVED)
    {
        return Outcome::Interrupted;
    }
    if mode == Mode::Doctor {
        // The originating Doctor owns this claim. The recovery runner must
        // leave any later claim for the ordinary lease/claim reconciliation.
        let _ = forge.remove(CLAIM);
    }
    let Some(snapshot) = forge
        .snapshot()
        .filter(|snap| same_sha(&snap.head_sha, expected))
    else {
        return Outcome::Interrupted;
    };
    forge.pushed_head(&snapshot.head_sha);
    if snapshot.has(BLOCKED)
        && (snapshot.has(QUEUE) || snapshot.has(REVIEWING))
        && !snapshot.has(APPROVED)
        && (mode == Mode::Recover || !snapshot.has(CLAIM))
    {
        Outcome::Requeued
    } else {
        Outcome::Interrupted
    }
}

#[cfg(test)]
mod tests;
