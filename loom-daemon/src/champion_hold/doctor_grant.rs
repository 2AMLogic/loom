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
//! The grant is one PR comment by an **operator** ([`crate::comment_trust::TrustPolicy::is_operator`]:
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
//! - **Reserved**: the dispatcher, holding the Doctor lease, checks the
//!   thread and live head, then posts a receipt and removes recovery routing.
//!   This receipt excludes other launches even if the dispatcher restarts
//!   during preflight. A confirmed refusal is retained locally until the
//!   forge can record it. Reconciliation restores routing and reopens the grant.
//! - **Consumed**: once the CLI starts, that same receipt spends the grant,
//!   whether or not the pass produces a new head. A confirmed roll stop at
//!   the unchanged head may refund one receipt per grant.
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

pub(crate) fn restored_routing(body: &str) -> bool {
    let first = body.lines().next().unwrap_or_default();
    (parse_consumed(first).is_some() || first.starts_with(CANCELLED))
        && first
            .split_whitespace()
            .any(|field| field == "routing=restored")
}

pub(crate) const CANCELLED: &str = "<!-- loom:doctor-cycle-grant cancelled ";
pub(crate) const ROLL_PREFIX: &str = "<!-- loom:doctor-grant-roll receipt=";

fn roll_refund(body: &str) -> Option<(u64, &str)> {
    let marker = body
        .lines()
        .next()?
        .strip_prefix(CANCELLED)?
        .strip_prefix("grant=")?;
    let (grant, rest) = marker.split_once(" roll=refunded head=")?;
    let (head, _) = rest.split_once(' ')?;
    full_head(head).then_some((grant.parse().ok()?, head))
}

pub(crate) fn dispatch_marker(sweep: &str) -> String {
    format!("<!-- loom:doctor-grant-dispatch sweep={sweep} -->")
}

/// The head observed at roll requeue, or `unconfirmed` if teardown could
/// not establish that it stopped this Doctor. Bind it to one reservation.
pub(crate) fn roll_head(body: &str, receipt: u64) -> Option<&str> {
    let (id, head) = body
        .lines()
        .next()?
        .strip_prefix(ROLL_PREFIX)?
        .strip_suffix(" -->")?
        .split_once(" head=")?;
    (id.parse() == Ok(receipt) && receipt != 0 && (full_head(head) || head == "unconfirmed"))
        .then_some(head)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RollInterruption {
    RefundAtGrantedHead,
    Spent,
}

/// A receipt at this stage has never authorized a launcher. The lease holder
/// must acknowledge its comment ID and remove this marker before spawning.
pub(crate) const PREPARING: &str = "<!-- loom:doctor-grant-preparing -->";
pub(crate) const CANCEL_PENDING: &str = "cancel=confirmed";

pub(crate) fn cancellation_proof(grant: u64, receipt: u64) -> String {
    format!("<!-- loom:doctor-grant-launch-refused grant={grant} receipt={receipt} -->")
}

pub(crate) fn no_fix_head(body: &str) -> Option<&str> {
    body.lines()
        .next()?
        .strip_prefix("<!-- loom:doctor-no-fix head=")?
        .strip_suffix(" -->")
        .filter(|head| full_head(head))
}

fn prelaunch_recoverable(body: &str) -> bool {
    body.lines()
        .next()
        .is_some_and(|line| line.split_whitespace().any(|field| field == CANCEL_PENDING))
        || body.lines().any(|line| line == PREPARING)
}

/// Maximum scope length. An overlong grant cannot authorize a partial scope.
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

/// What the thread says about a consumed grant's cycle.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Consumed {
    /// Pending settlement of this receipt after a daemon roll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll: Option<RollInterruption>,
    /// The grant comment's id.
    #[serde(default)]
    pub grant: u64,
    /// The head the grant named.
    #[serde(default)]
    pub head: String,
    /// Exact head Doctor submitted to handback under this grant.
    #[serde(default)]
    pub result: Option<String>,
    /// The consumption record's place among the trusted comments.
    #[serde(default)]
    pub at: usize,
    /// The consumption took the recovery pass's `loom:operator` off and the
    /// close has not put it back yet (`routing=removed` on the record).
    #[serde(default)]
    pub routing_removed: bool,
    /// A confirmed launch refusal awaiting restoration of the inbox.
    #[serde(default)]
    pub cancel_pending: bool,
    /// A trusted no-fix completion on the original head, after this receipt.
    #[serde(default)]
    pub no_fix: bool,
    /// Effective blocking review after the receipt, and the newest following cap record.
    #[serde(default)]
    pub blocked_at: Option<usize>,
    #[serde(default)]
    pub cap_at: Option<usize>,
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
    /// The latest operator grant, when no receipt names its ID:
    /// the one that can admit a Doctor pass while its head is the PR's.
    pub standing: Option<Grant>,
    /// Earlier operator grants superseded without ever being spent.
    pub superseded: Vec<Grant>,
    /// The most recently issued grant with a receipt, even if a new grant is pending.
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
    if !full_head(head) || rest.trim().chars().count() > SCOPE_MAX_CHARS {
        return None;
    }
    let scope: String = rest.trim().to_owned();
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
         **Doctor cycle grant reserved**\n\n\
         One Doctor pass at `{short}` is reserved under {by}'s grant (#17447). The receipt \
         prevents another launch under the same grant. The Champion hold stays in force, and a \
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
    parse_consumed(body)?;
    Some(body.replacen(" routing=removed ", " routing=restored ", 1))
}

pub(crate) fn full_head(head: &str) -> bool {
    head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit())
}

fn result_head(body: &str) -> Option<&str> {
    body.lines()
        .next()?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("result=").filter(|head| full_head(head)))
}

/// Pin the first handback. Repeating it is idempotent across process restarts.
pub(crate) fn handback_body(body: &str, grant: u64, head: &str) -> Option<String> {
    let (_, _, id) = parse_consumed(body)?;
    if id != grant || !full_head(head) || prelaunch_recoverable(body) {
        return None;
    }
    match result_head(body) {
        Some(previous) => previous.eq_ignore_ascii_case(head).then(|| body.to_owned()),
        None => Some(body.replacen(" -->", &format!(" result={head} -->"), 1)),
    }
}

/// Read the grant off a PR's **trusted** comment records (`records`, oldest
/// first), under `policy`. Only the latest grant comment counts:
///
/// - its author must be an operator ([`crate::comment_trust::TrustPolicy::is_operator_json`]):
///   anyone else's marker — an outsider's, or a trusted App's — is prose, and
///   reads as no grant at all;
/// - a receipt naming the grant ID spends it ([`Reading::consumed`]);
/// - otherwise it stands ([`Reading::standing`]). Whether its head is the
///   PR's current head is the caller's question ([`Grant::is_at`]), since the
///   listing, not the thread, answers it.
#[must_use]
pub fn read(
    records: &[Value],
    policy: &crate::comment_trust::TrustPolicy,
    block_id: &str,
) -> Reading {
    let mut latest = None;
    let mut unspent = std::collections::BTreeMap::new();
    let mut receipt: Option<Consumed> = None;
    for (at, record) in records.iter().enumerate() {
        let Some(body) = record["body"].as_str() else {
            continue;
        };
        if let Some((head, scope)) = parse(body) {
            let Some(id) = record["id"].as_u64().filter(|id| *id > 0) else {
                continue;
            };
            if policy.is_operator_json(record) {
                latest = Some(id);
                unspent.insert(
                    id,
                    Grant {
                        id,
                        head,
                        scope,
                        at,
                        by: record
                            .pointer("/user/login")
                            .or_else(|| record.pointer("/author/login"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    },
                );
            }
        } else if let Some((id, head)) = roll_refund(body) {
            // Editing the original comment cannot move its retry to a new head.
            if unspent
                .get(&id)
                .is_some_and(|grant| !grant.is_at(Some(head)))
            {
                unspent.remove(&id);
            }
        } else if let Some((head, routing_removed, id)) = parse_consumed(body) {
            // A completed pass, a roll, or an unsettled inbox obligation
            // survives removal of the operator comment. Without the last, a
            // replacement reservation could not inherit the routing.
            let known = unspent.remove(&id).is_some();
            let result = result_head(body);
            let comment = record["id"].as_u64().unwrap_or_default();
            let completed = !known
                && full_head(&head)
                && id > 0
                && comment > id
                && (routing_removed
                    || result.is_some()
                    || no_fix_after(records, at, &head)
                    || records[at + 1..].iter().any(|r| {
                        r["body"]
                            .as_str()
                            .and_then(|b| roll_head(b, comment))
                            .is_some()
                    }));
            // The grant ID preserves issuance order even when its comment is
            // gone or the receipt for an older grant was posted late.
            if (known || completed) && receipt.as_ref().is_none_or(|prior| id > prior.grant) {
                receipt = Some(Consumed {
                    grant: id,
                    head,
                    result: result.map(str::to_owned),
                    at,
                    routing_removed,
                    cancel_pending: prelaunch_recoverable(body),
                    comment,
                    body: body.to_owned(),
                    ..Consumed::default()
                });
            }
        }
    }
    let standing = latest
        .filter(|id| receipt.as_ref().is_none_or(|c| *id > c.grant))
        .and_then(|id| unspent.remove(&id));
    if let Some(cycle) = &mut receipt {
        let reviewed = cycle.result.as_deref().unwrap_or(&cycle.head);
        let start = cycle.at + 1;
        let after = crate::comment_trust::records::bodies(&records[start..]);
        let proof = cancellation_proof(cycle.grant, cycle.comment);
        cycle.cancel_pending |= cycle.result.is_none()
            && after
                .iter()
                .any(|body| body.lines().next() == Some(proof.as_str()));
        cycle.no_fix = cycle
            .result
            .as_deref()
            .is_none_or(|result| result.eq_ignore_ascii_case(&cycle.head))
            && no_fix_after(records, cycle.at, &cycle.head);
        cycle.blocked_at = super::review_thrash::per_head_for(
            &after,
            Some(super::review_thrash::KeyScope::Handback {
                head: reviewed,
                block: block_id,
            }),
        )
        .into_iter()
        .find(|h| crate::verdict_gate::same_sha(&h.findings.head, reviewed))
        .and_then(|h| h.blocked_at)
        .map(|i| start + i);
        cycle.cap_at = after
            .iter()
            .rposition(|b| b.starts_with(DOCTOR_CYCLE_CAP_MARKER))
            .map(|i| start + i);
        cycle.roll = cycle.pending_roll(&records[..cycle.at], &after, latest == Some(cycle.grant));
    }
    Reading {
        standing,
        superseded: unspent.into_values().collect(),
        consumed: receipt,
    }
}

/// Where the cycle a consumption receipt reserved ended, among the trusted
/// bodies that follow it, read as [`read`] reads it for the close pass: the
/// first blocking review of the head the cycle submitted (the granted head
/// when it submitted none), or a no-fix completion on the granted head. A
/// verdict on any other head ends nothing. `None` when no end is on the thread
/// before the next receipt, and for a refused launch, which ran no cycle and
/// must not borrow a later one's review.
pub(crate) fn cycle_end(receipt: &str, later: &[&str]) -> Option<usize> {
    let (head, _, grant) = parse_consumed(receipt)?;
    let result = result_head(receipt);
    let mut own = later
        .iter()
        .take_while(|body| parse_consumed(body).is_none());
    let refusal = format!("<!-- loom:doctor-grant-launch-refused grant={grant} receipt=");
    let refused = prelaunch_recoverable(receipt)
        || (result.is_none() && own.clone().any(|body| body.starts_with(&refusal)));
    if refused {
        return None;
    }
    let reviewed = result.unwrap_or(&head);
    let unchanged = reviewed.eq_ignore_ascii_case(&head);
    own.position(|body| {
        (unchanged && no_fix_head(body).is_some_and(|done| done.eq_ignore_ascii_case(&head)))
            || super::review_thrash::per_head(&[*body]).iter().any(|h| {
                h.findings.is_blocking()
                    && crate::verdict_gate::same_sha(&h.findings.head, reviewed)
            })
    })
}

/// The same-head proof belongs to the latest receipt on that head at the time
/// of the proof. A later reservation's completion cannot revive an old receipt.
fn no_fix_after(records: &[Value], receipt_at: usize, head: &str) -> bool {
    let mut later = records[receipt_at + 1..]
        .iter()
        .filter_map(|record| record["body"].as_str())
        .take_while(|body| {
            !parse_consumed(body)
                .is_some_and(|(later, _, _)| crate::verdict_gate::same_sha(&later, head))
        });
    later
        .any(|body| no_fix_head(body).is_some_and(|completed| completed.eq_ignore_ascii_case(head)))
}

/// The canonical key identity from a REST pull. An unknown repository admits no key.
pub(crate) fn block_id(pull: &Value, pr: u64) -> String {
    pull.pointer("/base/repo/full_name")
        .and_then(Value::as_str)
        .map_or_else(String::new, |repo| format!("{repo}#{pr}"))
}

impl Reading {
    /// Champion's automatic forward-progress exception cannot override the
    /// operator's single-use decision on either end of the granted pass.
    pub(crate) fn operator_cycle_at(&self, head: &str) -> bool {
        self.standing.as_ref().is_some_and(|g| g.is_at(Some(head)))
            || self
                .consumed
                .as_ref()
                .is_some_and(|c| c.stops_doctor_at(Some(head)) || c.handed_back_at(Some(head)))
    }
}

impl Grant {
    /// Only the full, exact live commit can exercise a grant.
    #[must_use]
    pub fn is_at(&self, head: Option<&str>) -> bool {
        head.is_some_and(|h| full_head(h) && h.eq_ignore_ascii_case(&self.head))
    }
}

impl Consumed {
    fn pending_roll(
        &self,
        before: &[Value],
        after: &[String],
        current_grant: bool,
    ) -> Option<RollInterruption> {
        let head = after
            .iter()
            .find_map(|body| roll_head(body, self.comment))?;
        let marker = self.body.lines().next()?;
        if self.cancel_pending || marker.split_whitespace().any(|f| f == "roll=spent") {
            return None;
        }
        let already_refunded = before
            .iter()
            .filter_map(|r| roll_refund(r["body"].as_str()?))
            .any(|(id, _)| id == self.grant);
        let unfinished = self.result.is_none() && !self.no_fix && self.blocked_at.is_none();
        if current_grant && !already_refunded && unfinished && head.eq_ignore_ascii_case(&self.head)
        {
            Some(RollInterruption::RefundAtGrantedHead)
        } else {
            Some(RollInterruption::Spent)
        }
    }

    /// Settlement is a single receipt edit after any owed inbox write. The
    /// refunded receipt no longer reserves the grant, and records its bound
    /// even if a later pre-launch cancellation is rewritten on another row.
    pub(crate) fn settled_roll_body(&self, current: &str) -> Option<String> {
        let roll = self.roll?;
        if roll == RollInterruption::RefundAtGrantedHead && self.head.eq_ignore_ascii_case(current)
        {
            let routing = if self.routing_removed {
                "restored"
            } else {
                "kept"
            };
            Some(format!(
                "{CANCELLED}grant={} roll=refunded head={} routing={routing} -->\nThe daemon roll stopped Doctor before \
                 a push. This grant is available for its one retry.",
                self.grant,
                self.head
            ))
        } else {
            let spent = restored_body(&self.body)?.replacen(" -->", " roll=spent -->", 1);
            Some(format!("{spent}\n\nThe roll requeue was reconciled. This grant remains spent."))
        }
    }

    pub(crate) fn handed_back_at(&self, current: Option<&str>) -> bool {
        self.result
            .as_deref()
            .zip(current)
            .is_some_and(|(result, current)| result.eq_ignore_ascii_case(current))
    }

    /// The Doctor queue and the classifier must agree while the cap write
    /// is pending, including a pass which produced no head.
    pub(crate) fn stops_doctor_at(&self, current: Option<&str>) -> bool {
        // A receipt with no result head only binds the granted head: a later
        // head is new work the spent grant must not suppress.
        current.is_none()
            || self.blocked_at_current(current)
            || current.is_some_and(|head| crate::verdict_gate::same_sha(&self.head, head))
    }

    pub(crate) fn review_at(&self, current: Option<&str>) -> bool {
        self.handed_back_at(current)
            && current.is_some_and(|head| !crate::verdict_gate::same_sha(head, &self.head))
    }

    /// The cycle ended in a blocking review of the PR's current head: a
    /// blocking verdict after the consumption there, on the produced head
    /// or on the granted one when Doctor pushed nothing.
    #[must_use]
    pub fn blocked_at_current(&self, current: Option<&str>) -> bool {
        let reviewed = self.result.as_deref().unwrap_or(&self.head);
        self.blocked_at.is_some()
            && current.is_some_and(|current| crate::verdict_gate::same_sha(reviewed, current))
    }

    /// When the original inbox obligation is due, either after review or
    /// after the same head completed without a fix or failed to launch.
    pub(crate) fn routing_due_at(&self, current: Option<&str>) -> bool {
        self.routing_removed
            && (self.roll.is_some()
                || self.blocked_at_current(current)
                || ((self.no_fix || self.cancel_pending)
                    && current.is_some_and(|head| head.eq_ignore_ascii_case(&self.head))))
    }

    /// The cycle's close needs a cap record: the produced head drew a
    /// blocking verdict that no Doctor-cycle-cap record follows. The thrash
    /// bound's own record closes a streak it completes; this is the record
    /// for every other close (the Doctor-cycle cap's record predates it).
    #[must_use]
    pub fn close_due(&self, current: Option<&str>) -> bool {
        !self.cancel_pending
            && self.review_at(current)
            && self
                .blocked_at
                .is_some_and(|b| self.cap_at.is_none_or(|c| c < b))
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
