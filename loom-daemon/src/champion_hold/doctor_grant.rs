//! The operator's one-cycle Doctor grant (#17447): a human's authorization of
//! exactly one scoped Doctor pass on a Champion-held PR that a rework cap
//! parked — the Doctor-cycle cap ([`super::doctor_cycle_capped`]) or the
//! multi-reviewer thrash bound ([`super::review_thrash`]).
//!
//! # Why a grant
//!
//! Both caps stop Doctor on a held PR and leave the PR to a person
//! (`champion-pr-merge.md`'s Capped-PR Recovery Pass routes it to the
//! operator inbox). Before this, a person who wanted one more bounded pass
//! had to coordinate it by hand or release the hold outright. A grant is the
//! narrower instrument: it lifts **only the cap**, for **one pass**, at
//! **one head**, within **one scope**. The hold, the review requirements and
//! the merge authority are untouched.
//!
//! # The record
//!
//! The grant is one PR comment by an **operator** ([`TrustPolicy::is_operator`]:
//! a human account with authority over the repository — never an App or bot,
//! however trusted its markers are), whose first line is the marker and
//! whose remainder is the scope:
//!
//! ```text
//! <!-- loom:doctor-cycle-grant head=<sha> -->
//! Fix only the ee key's finding on the bias relay; do not touch the digital block.
//! ```
//!
//! The head is the PR's current head as the operator writes (`gh pr view
//! <N> --json headRefOid`). An empty scope is Doctor's ordinary scope for the
//! PR's outstanding findings.
//!
//! # Lifecycle (read off the trusted thread, never local state)
//!
//! - **Issued**: the grant comment stands and is the latest one. Nothing is
//!   written: the comment is the record.
//! - **Expired**: unconsumed, and the PR's head is no longer the granted
//!   head (a push, or a pass the cap did not need), or a newer grant stands.
//!   The cap and the hold stay exactly as they were.
//! - **Consumed**: the dispatcher, holding the Doctor lease, re-reads the
//!   thread and the live head, posts one record opening with
//!   [`CONSUMED_PREFIX`] and takes the recovery pass's `loom:operator`
//!   routing off (`crate::step_dispatch::doctor_grant`). The record is what
//!   makes the grant single-use across repeated ticks, competing hosts and a
//!   restart: a later read finds it and reads the grant as spent, whether or
//!   not the pass produced a new head.
//!
//! [`read`] is the one parser; the classifier's marker read
//! (`work_finder::step_item::PullMarkers`), the gather's telemetry and close
//! pass, and the spawn-time consumption all ask it, so they cannot disagree.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::DOCTOR_CYCLE_CAP_MARKER;

/// The grant marker's opening (`<!-- loom:doctor-cycle-grant head=`): a
/// trusted comment whose **first line** is `<!-- loom:doctor-cycle-grant
/// head=<sha> -->` is a grant; the rest of the comment is its scope.
pub const GRANT_MARKER: &str = "<!-- loom:doctor-cycle-grant head=";

/// The consumption record's opening line (`<!-- loom:doctor-cycle-grant
/// consumed head=<sha> routing=<removed|kept|restored> grant=<id> -->`).
/// `removed`: the consumption took the recovery pass's `loom:operator`
/// off, so the close puts it back; `restored`: it did, and the close put it
/// back; `kept`: there was none to take.
pub const CONSUMED_PREFIX: &str = "<!-- loom:doctor-cycle-grant consumed ";

/// The most scope a grant carries; the rest is dropped when read.
pub const SCOPE_MAX_CHARS: usize = 4_000;

/// An operator's grant: the head it names and the scope it allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The head the grant is bound to, lowercased.
    pub head: String,
    /// The operator's scope, trimmed.
    pub scope: String,
    /// The grant comment's id.
    #[serde(default)]
    pub id: u64,
    /// The operator's login.
    #[serde(default)]
    pub by: String,
    /// The grant comment's place among the PR's trusted comments.
    #[serde(default)]
    pub at: usize,
}

/// A reviewed head that drew a blocking verdict after a consumption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedHead {
    pub head: String,
    /// The trusted comment at which the block was completed.
    pub at: usize,
}

/// What the thread says about a consumed grant's cycle.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Consumed {
    /// The grant comment's id.
    #[serde(default)]
    pub grant: u64,
    /// The head the grant named.
    #[serde(default)]
    pub head: String,
    /// The consumption record's place among the trusted comments.
    #[serde(default)]
    pub at: usize,
    /// The consumption took the recovery pass's `loom:operator` off and the
    /// close has not put it back yet (`routing=removed` on the record).
    #[serde(default)]
    pub routing_removed: bool,
    /// Every head whose blocking verdict completed after the consumption.
    #[serde(default)]
    pub blocked_after: Vec<BlockedHead>,
    /// Every Doctor-cycle-cap record after the consumption, by place.
    #[serde(default)]
    pub caps_after: Vec<usize>,
    /// The consumption record's comment id and body, for the close to mark
    /// it `routing=restored`.
    #[serde(default)]
    pub comment: u64,
    #[serde(default)]
    pub body: String,
}

/// What one read of a PR's trusted comments says about the grant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reading {
    /// The latest grant, by an operator, that no consumption record follows:
    /// the one that can admit a Doctor pass while its head is the PR's.
    pub standing: Option<Grant>,
    /// The latest grant was consumed, and what its cycle looks like.
    pub consumed: Option<Consumed>,
}

/// The grant a trusted comment carries: `Some` only when its first line is
/// the marker with a well-formed head. The scope is the rest of the comment.
#[must_use]
pub fn parse(body: &str) -> Option<(String, String)> {
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let head = first
        .trim()
        .strip_prefix(GRANT_MARKER)?
        .strip_suffix(" -->")?;
    if !(7..=40).contains(&head.len()) || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let scope: String = rest.trim().chars().take(SCOPE_MAX_CHARS).collect();
    Some((head.to_ascii_lowercase(), scope))
}

/// The consumption record a trusted comment carries: the granted head,
/// whether the consumption took the operator routing off, and the grant id.
#[must_use]
pub fn parse_consumed(body: &str) -> Option<(String, bool, u64)> {
    let first = body.lines().next()?.trim();
    let rest = first.strip_prefix(CONSUMED_PREFIX)?.strip_suffix(" -->")?;
    let mut head = None;
    let mut routing_removed = false;
    let mut grant = None;
    for field in rest.split(' ') {
        if let Some(h) = field.strip_prefix("head=") {
            if (7..=40).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                head = Some(h.to_ascii_lowercase());
            }
        } else if let Some(r) = field.strip_prefix("routing=") {
            routing_removed = r == "removed";
        } else if let Some(g) = field.strip_prefix("grant=") {
            grant = g.parse().ok();
        }
    }
    Some((head?, routing_removed, grant?))
}

/// The consumption record's body: the marker first (the granted head in
/// full), then what happened.
#[must_use]
pub fn consumed_body(grant: &Grant, routing_removed: bool) -> String {
    let short: String = grant.head.chars().take(12).collect();
    let routing = if routing_removed { "removed" } else { "kept" };
    format!(
        "{CONSUMED_PREFIX}head={head} routing={routing} grant={id} -->\n\
         **Doctor cycle grant consumed**\n\n\
         One Doctor pass at `{short}` is dispatched under {by}'s grant (#17447). The grant is \
         spent: a further pass needs a fresh one. The Champion hold stays in force, and a \
         blocking review of the head this pass produces parks the PR again.\n\n\
         ---\n*Automated by loom-daemon*",
        head = grant.head,
        id = grant.id,
        by = grant.by,
    )
}

/// The consumption record's body with its marker line rewritten to
/// `routing=restored` (the close put the operator routing back); the text
/// below the line is kept. `None` when `body` is not a consumption record.
#[must_use]
pub fn restored_body(body: &str) -> Option<String> {
    let (head, _, grant) = parse_consumed(body)?;
    let rest = body
        .split_once('\n')
        .map_or(String::new(), |(_, r)| r.to_string());
    Some(format!(
        "{CONSUMED_PREFIX}head={head} routing=restored grant={grant} -->\n{rest}"
    ))
}

/// Read the grant off a PR's **trusted** comment records (`records`, oldest
/// first), under `policy`. Only the latest grant comment counts:
///
/// - its author must be an operator ([`TrustPolicy::is_operator_json`]):
///   anyone else's marker — an outsider's, or a trusted App's — is prose, and
///   reads as no grant at all;
/// - a consumption record after it means the grant is spent ([`Reading::consumed`]);
/// - otherwise it stands ([`Reading::standing`]). Whether its head is the
///   PR's current head is the caller's question ([`Grant::is_at`]), since the
///   listing, not the thread, answers it.
#[must_use]
pub fn read(records: &[Value], policy: &crate::comment_trust::TrustPolicy) -> Reading {
    let Some(at) = records.iter().rposition(|r| {
        r.get("body")
            .and_then(Value::as_str)
            .is_some_and(|b| parse(b).is_some())
    }) else {
        return Reading::default();
    };
    if !policy.is_operator_json(&records[at]) {
        return Reading::default();
    }
    let body = records[at]["body"].as_str().unwrap_or_default();
    let Some((head, scope)) = parse(body) else {
        return Reading::default();
    };
    let grant = Grant {
        head,
        scope,
        id: records[at]["id"].as_u64().unwrap_or_default(),
        by: records[at]
            .pointer("/user/login")
            .or_else(|| records[at].pointer("/author/login"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        at,
    };
    let consumed_at = records[at + 1..].iter().position(|r| {
        r.get("body")
            .and_then(Value::as_str)
            .is_some_and(|b| b.starts_with(CONSUMED_PREFIX))
    });
    let Some(offset) = consumed_at else {
        return Reading {
            standing: Some(grant),
            consumed: None,
        };
    };
    let consumed_at = at + 1 + offset;
    let (head, routing_removed, id) = records[consumed_at]["body"]
        .as_str()
        .and_then(parse_consumed)
        .unwrap_or((grant.head.clone(), false, grant.id));
    let bodies = super::review_thrash::per_head(&crate::comment_trust::records::bodies(
        &records[consumed_at..],
    ));
    let blocked_after = bodies
        .into_iter()
        .filter_map(|h| {
            h.blocked_at.filter(|b| *b > 0).map(|b| BlockedHead {
                head: h.findings.head,
                at: consumed_at + b,
            })
        })
        .collect();
    let caps_after = records[consumed_at + 1..]
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| b.starts_with(DOCTOR_CYCLE_CAP_MARKER))
        })
        .map(|(i, _)| consumed_at + 1 + i)
        .collect();
    Reading {
        standing: None,
        consumed: Some(Consumed {
            grant: id,
            head,
            at: consumed_at,
            routing_removed,
            blocked_after,
            caps_after,
            comment: records[consumed_at]["id"].as_u64().unwrap_or_default(),
            body: records[consumed_at]["body"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }),
    }
}

impl Grant {
    /// The grant names `head` (prefix comparison, as every verdict marker
    /// is matched). `None` (an unknown head) never matches: fail closed.
    #[must_use]
    pub fn is_at(&self, head: Option<&str>) -> bool {
        head.is_some_and(|h| crate::verdict_gate::same_sha(h, &self.head))
    }
}

impl Consumed {
    /// The blocking verdict after the consumption on a head other than the
    /// granted one — the head the pass produced — when it is the PR's
    /// current head. A block at the granted head is the verdict the pass
    /// answered (Doctor pushed nothing), not a produced head's.
    #[must_use]
    pub fn produced_block(&self, current: Option<&str>) -> Option<&BlockedHead> {
        let current = current?;
        if crate::verdict_gate::same_sha(current, &self.head) {
            return None;
        }
        self.blocked_after
            .iter()
            .find(|b| crate::verdict_gate::same_sha(&b.head, current))
    }

    /// The cycle ended in a blocking review of the PR's current head: a
    /// blocking verdict after the consumption there, on the produced head
    /// or on the granted one when Doctor pushed nothing.
    #[must_use]
    pub fn blocked_at_current(&self, current: Option<&str>) -> bool {
        current.is_some_and(|current| {
            self.blocked_after
                .iter()
                .any(|b| crate::verdict_gate::same_sha(&b.head, current))
        })
    }

    /// The cycle's close needs a cap record: the produced head drew a
    /// blocking verdict that no Doctor-cycle-cap record follows. The thrash
    /// bound's own record closes a streak it completes; this is the record
    /// for every other close (the Doctor-cycle cap's record predates it).
    #[must_use]
    pub fn close_due(&self, current: Option<&str>) -> Option<&BlockedHead> {
        self.produced_block(current)
            .filter(|b| self.caps_after.iter().all(|c| *c < b.at))
    }
}

/// The cap record that closes a granted cycle: the Doctor-cycle-cap marker
/// first (every cap reader keys on it), then what parked the PR.
#[must_use]
pub fn close_cap_comment(consumed: &Consumed) -> String {
    let head: String = consumed.head.chars().take(12).collect();
    format!(
        "{DOCTOR_CYCLE_CAP_MARKER}\n**Parked: the granted Doctor cycle ended in a blocking \
         review (#17447)**\n\n\
         The operator granted one Doctor pass at `{head}`. A reviewer blocked the head that \
         pass produced, so the PR is back at the rework cap: Doctor is not drawn for it again \
         until a person grants another cycle (a `<!-- loom:doctor-cycle-grant head=<sha> -->` \
         comment by a repository operator, followed by the scope) or releases the hold. The \
         Champion hold stands.\n\n\
         ---\n*Automated by loom-daemon*",
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
