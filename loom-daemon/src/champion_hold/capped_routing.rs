//! When the Capped-PR Recovery Pass routes a Champion-held PR at the rework
//! cap to the operator inbox (#11905, #17616): once per **cap episode**.
//!
//! # Why an episode, not a PR
//!
//! The pass used to route a PR once, guarded by its own recommendation
//! comment ([`CAPPED_HOLD_RECOMMENDATION_MARKER`]). A held PR can be capped
//! more than once: an operator's one-cycle grant ([`doctor_grant`]) or a
//! fresh hold notice admits Doctor again, and the next blocking review parks
//! the PR under a new cap record. The grant close puts `loom:operator` back
//! only when the consumption took it off (`routing=removed`). A person who
//! cleared the inbox item and then granted the cycle (`routing=kept`) was
//! never told the cycle ended at the cap again (#17200, #17475).
//!
//! # The rule
//!
//! Read off the PR's **trusted** comment records, oldest first:
//!
//! - a **routing** is a recommendation comment, or a grant receipt the daemon
//!   marked `routing=restored` ([`doctor_grant::restored_routing`]), which
//!   counts from the moment of that edit;
//! - Doctor is **admitted again** by a hold notice or by a grant receipt;
//! - the newest cap record is a new episode, and is routed, when it follows
//!   the newest routing and every grant receipt, **and** Doctor was admitted
//!   again between that routing and it.
//!
//! So two cap records for one park are one episode, whether the routing
//! lands after both or between them; a person's removal of `loom:operator`
//! is not undone until the PR is capped again; and a cycle the operator has
//! granted since the cap is left to run. A PR with no routing and no grant
//! receipt is routed, as before.
//!
//! The pass never competes with the grant close. While the close owes the
//! label ([`doctor_grant::Consumed::routing_due_at`]) the answer is
//! [`CappedRouting::Restoring`], and afterwards the `routing=restored` receipt
//! is that episode's routing.

use serde_json::Value;

use super::{
    doctor_cycle_capped, doctor_grant, is_doctor_cap_record, ratification, standing_hold, Comment,
    Record, CAPPED_HOLD_RECOMMENDATION_MARKER, CRITICAL_FILE_HOLD_MARKER, MERGE_RISK_HOLD_MARKER,
};

/// What the Capped-PR Recovery Pass owes a held PR at the rework cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CappedRouting {
    /// A cap episode no routing answers: add `loom:operator` and post the
    /// recommendation.
    Route,
    /// The newest cap episode is routed already: write nothing.
    Routed,
    /// The grant close owes this episode's `loom:operator`: write nothing.
    Restoring,
    /// An operator's grant answers the newest cap (it stands at the PR's
    /// head, or its receipt follows that cap): write nothing.
    Granted,
    /// The live PR is not the pass's to route ([`in_scope`]): closed, frozen,
    /// released, already in the operator inbox, or no longer a Champion hold
    /// at the cap. Write nothing, whatever discovery saw earlier.
    Ineligible,
}

impl CappedRouting {
    /// The `champion-hold capped-routing` stdout token. The pass writes only
    /// on `route`.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            CappedRouting::Route => "route",
            CappedRouting::Routed => "routed",
            CappedRouting::Restoring => "restoring",
            CappedRouting::Granted => "granted",
            CappedRouting::Ineligible => "ineligible",
        }
    }
}

fn body(record: &Value) -> &str {
    record["body"].as_str().unwrap_or_default()
}

/// A hold notice or a grant receipt: what lets Doctor work a capped held PR
/// again. A cancelled receipt (the launch was refused) is neither.
fn admits_doctor(body: &str) -> bool {
    body.starts_with(MERGE_RISK_HOLD_MARKER)
        || body.starts_with(CRITICAL_FILE_HOLD_MARKER)
        || body.starts_with(ratification::HOLD_MARKER)
        || doctor_grant::parse_consumed(body).is_some()
}

/// What ends a granted cycle, the first of them after its receipt: the
/// blocking review of what the pass produced (the close can put the label
/// back before the cap record lands, or when writing it fails), the cap
/// record, or Doctor's no-fix completion.
fn ends_cycle(body: &str) -> bool {
    let blocking_review = body.lines().any(|line| {
        line.starts_with("<!-- loom:verdict-sha sha=")
            && line.contains(" verdict=changes-requested")
    });
    blocking_review || is_doctor_cap_record(body) || doctor_grant::no_fix_head(body).is_some()
}

/// Whether Doctor was admitted again anywhere in `thread`: the episode
/// boundary. A routing before it answers an earlier episode.
fn admitted<C: Comment>(thread: &[C]) -> bool {
    thread.iter().any(|c| admits_doctor(c.as_ref()))
}

/// Where a routing stands in `thread`. A recommendation stands where it was
/// posted. A restored receipt was posted before its cycle ran and edited when
/// the close put the label back, so it stands at the last comment created by
/// the time of that edit (its own place when the edit time is unreadable, or
/// the caller holds bodies only).
///
/// A restoration answers the episode its cycle closed and nothing later. The
/// close restores the label when the cycle ends ([`ends_cycle`]), so the
/// restoration is bounded by the next admission after that end: a grant
/// receipt **or a fresh hold notice**, which opens an episode with no grant at
/// all. `updated_at` moves on any edit, so without the bound a reworded old
/// receipt would acknowledge a newer episode's cap.
fn routed_at<C: Comment>(thread: &[C], at: usize) -> Option<usize> {
    let body = thread[at].as_ref();
    if body.starts_with(CAPPED_HOLD_RECOMMENDATION_MARKER) {
        return Some(at);
    }
    if !doctor_grant::restored_routing(body) {
        return None;
    }
    let seen = thread[at].edited().and_then(|restored| {
        thread
            .iter()
            .rposition(|c| c.created().is_some_and(|t| t <= restored))
    });
    // Where the cycle ended. A hold notice inside the cycle (an approval
    // Champion held again before the blocking review) precedes it, and is
    // part of the episode the restoration answers.
    let closed = thread[at + 1..]
        .iter()
        .position(|c| ends_cycle(c.as_ref()))
        .map_or(at, |end| at + 1 + end);
    let episode_end = thread[closed + 1..]
        .iter()
        .position(|c| admits_doctor(c.as_ref()))
        .map_or(thread.len() - 1, |next| closed + next);
    Some(seen.map_or(at, |seen| seen.clamp(at, episode_end)))
}

/// The newest routing in `thread`, wherever it stands ([`routed_at`]).
fn newest_routing<C: Comment>(thread: &[C]) -> Option<usize> {
    (0..thread.len())
        .filter_map(|at| routed_at(thread, at))
        .max()
}

/// Whether a routing answers the thread as it stands: the newest routing,
/// with Doctor not admitted again since. This is the one episode boundary
/// (#17616): [`capped_routing`] routes by it, and the classifier and the hold
/// migration read a `loom:operator` on a held PR as the inbox routing by it.
/// So a routing from an earlier episode settles nothing later: not a new cap
/// record, and not a label applied since with no record of its own (a routing
/// that stopped between its label and its comment).
#[must_use]
pub fn routing_stands<C: Comment>(thread: &[C]) -> bool {
    newest_routing(thread).is_some_and(|routed| !admitted(&thread[routed + 1..]))
}

/// Whether the live PR is still the pass's to route: open, parked by both
/// `loom:blocked` and `loom:changes-requested`, neither frozen nor already
/// under an operator label, and a standing Champion hold with a cap record
/// after its newest hold notice. These are the discovery query and the pass
/// text's own conditions, read again at the write boundary, so a release, a
/// freeze or another pass's label since discovery is honoured.
#[must_use]
pub fn in_scope<L: AsRef<str>>(open: bool, labels: &[L], records: &[Value]) -> bool {
    let has = |want: &str| labels.iter().any(|l| l.as_ref() == want);
    let parked = labels.iter().any(|l| {
        let l = l.as_ref();
        l == "loom:frozen" || l.starts_with(crate::work_finder::OPERATOR_HOLD_LABEL)
    });
    let bodies: Vec<&str> = records.iter().map(body).collect();
    open && !parked
        && has("loom:changes-requested")
        && crate::work_finder::is_blocked_hold(labels)
        && standing_hold(&bodies).is_some()
        && doctor_cycle_capped(&bodies)
}

/// [`capped_routing`] for the live PR: [`CappedRouting::Ineligible`] unless it
/// is [`in_scope`]. This is what `champion-hold capped-routing` prints.
#[must_use]
pub fn live_routing<L: AsRef<str>>(
    open: bool,
    labels: &[L],
    records: &[Value],
    grant: &doctor_grant::Reading,
    head: &str,
) -> CappedRouting {
    if in_scope(open, labels, records) {
        capped_routing(records, grant, head)
    } else {
        CappedRouting::Ineligible
    }
}

/// Decide the routing from the PR's trusted comment records (oldest first),
/// the grant read off the same records ([`doctor_grant::read`]) and the PR's
/// live head.
#[must_use]
pub fn capped_routing(
    records: &[Value],
    grant: &doctor_grant::Reading,
    head: &str,
) -> CappedRouting {
    if grant.standing.as_ref().is_some_and(|g| g.is_at(Some(head))) {
        return CappedRouting::Granted;
    }
    if grant
        .consumed
        .as_ref()
        .is_some_and(|cycle| cycle.routing_due_at(Some(head)))
    {
        return CappedRouting::Restoring;
    }
    let thread: Vec<Record> = records.iter().map(Record).collect();
    let routed = newest_routing(&thread);
    let spent = records
        .iter()
        .rposition(|r| doctor_grant::parse_consumed(body(r)).is_some());
    // The newest cap record, when neither a routing nor a grant follows it.
    let open = records
        .iter()
        .rposition(|r| is_doctor_cap_record(body(r)))
        .filter(|cap| routed.max(spent).is_none_or(|answered| *cap > answered));
    let Some(cap) = open else {
        return match (routed, spent) {
            // Never routed and never granted: the pass routes, as before.
            (None, None) => CappedRouting::Route,
            // `None < Some(_)`: a receipt with no routing at all is `Granted`.
            _ if spent > routed => CappedRouting::Granted,
            _ => CappedRouting::Routed,
        };
    };
    // One park's second cap record: Doctor was not admitted since the routing.
    let same_episode = routed.is_some_and(|routed| !admitted(&thread[routed + 1..cap]));
    if same_episode {
        CappedRouting::Routed
    } else {
        CappedRouting::Route
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
