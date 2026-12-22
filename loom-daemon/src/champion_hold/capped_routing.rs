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

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{
    doctor_grant, is_doctor_cap_record, ratification, CAPPED_HOLD_RECOMMENDATION_MARKER,
    CRITICAL_FILE_HOLD_MARKER, MERGE_RISK_HOLD_MARKER,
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

/// Where a routing stands among `records`. A recommendation stands where it
/// was posted. A restored receipt was posted before its cycle ran and edited
/// when the close put the label back, so it stands at the last record created
/// by the time of that edit (its own place when the edit time is unreadable).
fn routed_at(records: &[Value], at: usize) -> Option<usize> {
    let record = &records[at];
    if body(record).starts_with(CAPPED_HOLD_RECOMMENDATION_MARKER) {
        return Some(at);
    }
    if !doctor_grant::restored_routing(body(record)) {
        return None;
    }
    let restored = record["updated_at"]
        .as_str()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok());
    let seen = restored.and_then(|restored| {
        records.iter().rposition(|r| {
            crate::comment_trust::records::created_at(r).is_some_and(|t| t <= restored)
        })
    });
    Some(seen.map_or(at, |seen| seen.max(at)))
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
    let routed = (0..records.len())
        .filter_map(|at| routed_at(records, at))
        .max();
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
    let same_episode = routed.is_some_and(|routed| {
        !records[routed + 1..cap]
            .iter()
            .any(|r| admits_doctor(body(r)))
    });
    if same_episode {
        CappedRouting::Routed
    } else {
        CappedRouting::Route
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
