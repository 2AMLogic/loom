//! Runtime-attributed approvals and the two-runtime proof (#16709, ruling
//! #16708).
//!
//! The operator ruled that a protected merge (kept-set, ratification,
//! critical-file) stops routing through the operator and instead needs two
//! independent Judge approvals of the same PR head from two different
//! runtimes. This module is the evidence half of that: which runtime, in which
//! session, approved which head, read back from the verdict comments
//! themselves. Which PRs are protected, and the merge decision that consumes
//! the proof, are #16712's.
//!
//! **The record.** `post-verdict.sh` appends one line beside the verdict
//! marker on every verdict comment it posts:
//!
//! ```text
//! <!-- loom:verdict-runtime runtime=<LOOM_RUNTIME> session=<LOOM_SWEEP_ID> -->
//! ```
//!
//! It is a separate marker, not a field on `loom:verdict-sha`, because that
//! marker's exact shape is matched byte-for-byte by a dozen readers
//! (`verdict-staleness-guard.sh`'s `MARKER_TEST`, `check-review-feedback.sh`,
//! [`super::latest_marker_for`], `doctor_handback`, `hold_release`, …); a new
//! field would silently turn every new verdict into "no marker" for all of
//! them. The runtime is the one the daemon pinned on the dispatched session
//! (`launch_env::apply_launch_env` sets `LOOM_RUNTIME`), the session its
//! dispatch id. A value the script could not read is written as `unknown`,
//! which, like a verdict comment with no runtime line at all (every comment
//! from before this change), counts as **zero** toward the proof.
//!
//! **Trust.** Only comments that passed the comment-trust filter
//! (`.loom/docs/comment-trust.md`) are read, and within a comment only the
//! **last** runtime line counts: the script appends its own after the
//! caller's body, and refuses a body that already carries one.
//! With a daemon that supports approval confirmation, the writer first posts
//! `loom:verdict-runtime-pending`. Arbitration can read that line, but the
//! proof waits for the writer to promote it after verifying labels and
//! arbitration. The existing `loom:pr` from a first review is therefore
//! insufficient evidence for a second approval.
//!
//! **Binding (the Judge's round-1 finding on PR #16723).** The runtime line
//! is written from the reviewing session's own environment, so on its own it
//! is two requested names: one process could post two approvals under two
//! invented `(runtime, session)` pairs. So an approval counts only when its
//! `(runtime, session)` matches a **dispatch record** the session did not
//! write: the Judge step lease the daemon's step engine pre-claims *before*
//! it spawns the session ([`dispatch_records`]),
//!
//! ```text
//! <!-- loom:pr-lease role=judge host=<h> sweep=step-judge-<pr>-<epoch> step=judge runtime=<R> -->
//! ```
//!
//! (live or released; a release rewrites the marker from the parsed row and
//! keeps `runtime=`), authored by an App (`user.type == "Bot"`), posted
//! before the approval, and the only such record naming that session. The
//! runtime is the one the step engine admitted for the launch, and only the
//! pre-claim (and the renewer it starts) passes the hidden `lease pr
//! --runtime` flag. An attended or in-session Judge, whose writes carry a
//! human login and whose sweep is not a daemon step id, has no such record and
//! counts for nothing; so does any session id with none, with two, or with
//! one naming a different runtime. The residual: a fleet session shares the
//! fleet App credential with its daemon, so it could still hand-run the
//! hidden flag to fabricate a record; that is a deliberate forgery of a
//! daemon record, not the env override or raw comment this closes.
//!
//! **The proof** ([`prove`]): at the PR's live head, the approvals posted
//! after the newest same-head changes-requested verdict, one per session
//! (a retry in the same session is the same review), must name at least
//! [`REQUIRED_RUNTIMES`] distinct runtimes. Anything less is
//! [`Proof::Incomplete`], naming what is missing; a read that failed is
//! [`Proof::Unread`], never incomplete-and-therefore-fine and never complete.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{parse_verdict, same_sha};
use crate::claim_reconciliation::VerdictKind;

/// How many distinct runtimes must have approved the head.
pub const REQUIRED_RUNTIMES: usize = 2;

/// The first token of every proof answer.
pub const PROOF_SENTINEL: &str = "LOOM-VERDICT-PROOF";

/// Exit code for an incomplete proof (the PR keeps waiting for review).
pub const EXIT_INCOMPLETE: i32 = 10;

/// The value `post-verdict.sh` writes for a runtime or session it could not
/// read. Never attributable.
pub const UNKNOWN: &str = "unknown";

const RUNTIME_MARKER: &str = "<!-- loom:verdict-runtime runtime=";
const PENDING_RUNTIME_MARKER: &str = "<!-- loom:verdict-runtime-pending runtime=";

/// A posted approval whose labels and arbitration have yet to succeed.
pub(crate) fn approval_pending(body: &str) -> bool {
    body.lines()
        .any(|line| line.starts_with(PENDING_RUNTIME_MARKER))
}

/// Promote the pending runtime line once the writer has verified the verdict.
pub(crate) fn confirm_approval(body: &str) -> Option<String> {
    approval_pending(body).then(|| body.replacen(PENDING_RUNTIME_MARKER, RUNTIME_MARKER, 1))
}

/// The sweep-id prefix of a daemon-dispatched Judge step
/// (`step-judge-<pr>-<epoch>`, `sweep_registry::generate_sweep_id`).
pub const JUDGE_STEP_PREFIX: &str = "step-judge-";

/// One daemon dispatch record: the runtime a Judge step lease records and
/// the id of the comment that carries it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DispatchRecord {
    pub runtime: String,
    pub comment: u64,
}

/// The session and runtime on a lease that could bind a verdict. The proof
/// also requires a trusted App author and an earlier comment id. Pruning
/// uses the same marker grammar to retain potential bindings.
pub(crate) fn dispatch_identity(body: &str) -> Option<(&str, String)> {
    use crate::sweep_registry::step_lease_owner::{role_lease_fields, RoleLeaseKind};

    let mut fields = role_lease_fields(body)?;
    if fields.kind == RoleLeaseKind::Yield
        || fields.role != "judge"
        || !fields.sweep.starts_with(JUDGE_STEP_PREFIX)
        || fields.rest.next() != Some("step=judge")
    {
        return None;
    }
    let runtime = token(fields.rest.next()?.strip_prefix("runtime="))?;
    Some((fields.sweep, runtime))
}

/// The daemon's Judge dispatch records among `comments`, by session (sweep)
/// id: every App-authored `loom:pr-lease` / `loom:pr-lease-released` comment
/// of role `judge`, `step=judge` and a `runtime=` token, whose sweep is a
/// daemon Judge step id. A yield (a pre-claim that lost, so no session ran),
/// a human-authored record, a record with no id and a session-chosen sweep id
/// are not records. Pure.
#[must_use]
pub fn dispatch_records(comments: &[Value]) -> BTreeMap<String, BTreeSet<DispatchRecord>> {
    let mut out: BTreeMap<String, BTreeSet<DispatchRecord>> = BTreeMap::new();
    for c in comments {
        let by_app = c
            .pointer("/user/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "Bot");
        let (Some(id), Some(body)) =
            (c.get("id").and_then(Value::as_u64), c.get("body").and_then(Value::as_str))
        else {
            continue;
        };
        if !by_app {
            continue;
        }
        let Some((session, runtime)) = dispatch_identity(body) else {
            continue;
        };
        out.entry(session.to_string())
            .or_default()
            .insert(DispatchRecord {
                runtime,
                comment: id,
            });
    }
    out
}

/// Whether an approval attributed `a`, in comment `approval`, is bound to a
/// daemon dispatch record: exactly one record names its session, that record
/// names the same runtime, and it was posted before the approval. Pure.
pub(super) fn bound(
    a: &Attribution,
    approval: Option<u64>,
    records: &BTreeMap<String, BTreeSet<DispatchRecord>>,
) -> bool {
    let Some(approval) = approval else {
        return false;
    };
    matching_dispatch(records, &a.session, &a.runtime)
        .is_some_and(|record| record.comment < approval)
}

fn matching_dispatch<'a>(
    records: &'a BTreeMap<String, BTreeSet<DispatchRecord>>,
    session: &str,
    runtime: &str,
) -> Option<&'a DispatchRecord> {
    let records = records.get(session)?;
    let record = records.first()?;
    (records.len() == 1 && record.runtime == runtime).then_some(record)
}

fn waiting_protected_head(bodies: &[String]) -> Option<String> {
    use crate::champion_hold::{protected_hold, standing_hold, ProtectedHold};
    match protected_hold(bodies, standing_hold(bodies)?) {
        ProtectedHold::Waiting(head) => Some(head),
        _ => None,
    }
}

/// The verdict writer only needs protected-review evidence while the PR is
/// approved and held. Champion may have released the hold between reads.
pub(crate) fn approved_hold_labels(labels: &[String]) -> bool {
    let has = |want: &str| labels.iter().any(|label| label == want);
    has("loom:pr")
        && crate::work_finder::is_blocked_hold(labels)
        && !has("loom:sequenced")
        && !has("loom:review-requested")
        && !has("loom:changes-requested")
        && !labels.iter().any(|label| {
            crate::work_finder::PARK_LABELS.contains(&label.as_str())
                && !crate::work_finder::BLOCKED_HOLD_NAMES.contains(&label.as_str())
        })
}

/// For a dispatched Judge on a waiting protected hold, test its runtime
/// against the approvals the merge proof counts. Other reviews keep the
/// ordinary verdict deduplication rules.
pub(super) fn bound_review_adds_evidence(
    comments: &[Value],
    head: &str,
    session: &str,
    runtime: &str,
    posted_id: Option<u64>,
) -> Option<bool> {
    let bodies = crate::comment_trust::records::bodies(comments);
    if !same_sha(&waiting_protected_head(&bodies)?, head) {
        return None;
    }
    let records = dispatch_records(comments);
    let dispatch = matching_dispatch(&records, session, runtime)?;
    let earlier;
    let prior = if let Some(id) = posted_id {
        if dispatch.comment >= id {
            return None;
        }
        // At reconciliation the caller's approval is already visible. Arbitrate
        // in forge order against the evidence before it, using the current hold.
        earlier = comments
            .iter()
            .filter(|c| c["id"].as_u64().is_some_and(|n| n < id))
            .cloned()
            .collect::<Vec<_>>();
        &earlier[..]
    } else {
        comments
    };
    Some(second_review_wanted(prior, head).is_some_and(|wanted| {
        !wanted
            .exclude_runtimes
            .iter()
            .any(|counted| counted == runtime)
    }))
}

/// Who performed one review, as its verdict comment records it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Attribution {
    /// The runtime (`claude`, `codex`, `opencode`, …).
    pub runtime: String,
    /// The dispatch / sweep id of the session that posted the verdict.
    pub session: String,
}

/// A runtime or session token as the record allows it: 1-128 chars of
/// `[A-Za-z0-9._:-]`, and not [`UNKNOWN`]. Anything else is no attribution.
#[must_use]
pub fn token(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim();
    let ok = !t.is_empty()
        && t.len() <= 128
        && t != UNKNOWN
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
    ok.then(|| t.to_string())
}

/// This process's runtime, as `post-verdict.sh` records it (`LOOM_RUNTIME`).
#[must_use]
pub fn own_runtime() -> Option<String> {
    token(std::env::var("LOOM_RUNTIME").ok().as_deref())
}

/// The attribution a comment body records: its **last** runtime line, or
/// `None` when there is none or either field is unknown or malformed.
#[must_use]
pub fn attribution(body: &str) -> Option<Attribution> {
    if !body.contains(RUNTIME_MARKER) {
        return None;
    }
    let re = regex::Regex::new(
        r"<!-- loom:verdict-runtime runtime=([A-Za-z0-9._:-]+) session=([A-Za-z0-9._:-]+) -->",
    )
    .ok()?;
    let cap = re.captures_iter(body).last()?;
    Some(Attribution {
        runtime: token(Some(&cap[1]))?,
        session: token(Some(&cap[2]))?,
    })
}

/// The runtime and session a comment's attribution names, if any.
#[must_use]
pub(crate) fn comment_attribution(record: &Value) -> Option<Attribution> {
    let body = record.get("body")?.as_str()?;
    match confirm_approval(body) {
        Some(pending) => attribution(&pending),
        None => attribution(body),
    }
}

/// Only the releasing Judge's pending approval at this head needs a fresh
/// comment body. Other sessions and older heads have their own accounting.
pub(crate) fn pending_approval_by(record: &Value, head: &str, reviewer: &Reviewer<'_>) -> bool {
    record["body"].as_str().is_some_and(approval_pending)
        && comment_attribution(record).is_some_and(|a| {
            a.session == reviewer.session && Some(a.runtime.as_str()) == reviewer.runtime
        })
        && super::latest_marker_for(std::slice::from_ref(record), head)
            .is_some_and(|m| m.verdict == VerdictKind::Approved)
}

/// Whether two runtimes are both known and differ: the only case in which a
/// same-head approval is a second, independent review rather than a repeat.
#[must_use]
pub fn independent(own: Option<&str>, other: Option<&str>) -> bool {
    matches!((own, other), (Some(a), Some(b)) if a != b)
}

/// One approval counted toward a complete proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountedReview {
    pub runtime: String,
    pub session: String,
    /// The verdict comment's id, when the listing carried one.
    pub comment: Option<u64>,
}

/// The proof's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proof {
    /// Approvals from at least [`REQUIRED_RUNTIMES`] runtimes stand at `head`.
    Complete {
        head: String,
        /// The first approving session of each runtime, by runtime name.
        reviews: Vec<CountedReview>,
    },
    /// Not (yet) two independent approvals at the live head.
    Incomplete {
        head: String,
        /// The runtimes that have approved this head so far (maybe none).
        runtimes: Vec<String>,
        reason: String,
    },
    /// A read failed: no answer.
    Unread(String),
}

impl Proof {
    /// The one-line answer and the exit code.
    #[must_use]
    pub fn render(&self, repo: &str, pr: u64) -> (String, i32) {
        match self {
            Self::Complete { head, reviews } => {
                let runtimes: Vec<&str> = reviews.iter().map(|r| r.runtime.as_str()).collect();
                let detail: Vec<String> = reviews
                    .iter()
                    .map(|r| {
                        let id = r.comment.map_or_else(String::new, |c| format!("@{c}"));
                        format!("{}:{}{id}", r.runtime, r.session)
                    })
                    .collect();
                (
                    format!(
                        "{PROOF_SENTINEL} COMPLETE repo={repo} pr={pr} head={head} runtimes={} \
                         reviews={}",
                        runtimes.join(","),
                        detail.join(",")
                    ),
                    0,
                )
            }
            Self::Incomplete {
                head,
                runtimes,
                reason,
            } => (
                format!(
                    "{PROOF_SENTINEL} INCOMPLETE repo={repo} pr={pr} head={head} runtimes={} \
                     {reason}",
                    if runtimes.is_empty() {
                        "none".to_string()
                    } else {
                        runtimes.join(",")
                    }
                ),
                EXIT_INCOMPLETE,
            ),
            Self::Unread(why) => (format!("{PROOF_SENTINEL} UNREAD repo={repo} pr={pr} {why}"), 1),
        }
    }
}

const VERDICT_RE: &str =
    r"<!-- loom:verdict-sha sha=([0-9a-f]{7,40}) verdict=(approved|changes-requested) -->";

/// Which verdicts a comment records for `head` (both, when it carries both).
fn verdicts_at(body: &str, head: &str, re: &regex::Regex) -> (bool, bool) {
    let mut approved = false;
    let mut rejected = false;
    for cap in re.captures_iter(body) {
        if !same_sha(&cap[1], head) {
            continue;
        }
        match parse_verdict(&cap[2]) {
            Some(VerdictKind::Approved) => approved = true,
            Some(VerdictKind::ChangesRequested) => rejected = true,
            None => {}
        }
    }
    (approved, rejected)
}

/// Is there a two-runtime approval of the PR's live head?
///
/// `comments` is the trusted comment listing (oldest first; `None` when the
/// read failed), `live_head` the PR's head now (`None` when unread) and
/// `reviewed` the head the caller means, when it names one: a caller whose
/// head has since moved gets an incomplete proof, never one for a tree it did
/// not ask about.
#[must_use]
pub fn prove(comments: Option<&[Value]>, live_head: Option<&str>, reviewed: Option<&str>) -> Proof {
    let Some(head) = live_head.map(str::trim).filter(|h| !h.is_empty()) else {
        return Proof::Unread("the PR's head could not be read".into());
    };
    let Some(comments) = comments else {
        return Proof::Unread("the PR's trusted comments could not be read".into());
    };
    let head = head.to_string();
    if let Some(r) = reviewed.map(str::trim).filter(|r| !r.is_empty()) {
        if !same_sha(r, &head) {
            return Proof::Incomplete {
                head: head.clone(),
                runtimes: Vec::new(),
                reason: format!(
                    "stale-head: the approvals asked about are for {r}, but the PR head is now \
                     {head}; approvals of another tree never count"
                ),
            };
        }
    }
    let Some(evidence) = accepted_approvals(comments, &head) else {
        return Proof::Unread("the verdict marker pattern did not compile".into());
    };
    proof_from_approvals(head, evidence)
}

/// The proof's accepted, dispatch-bound sessions before collapsing them by
/// runtime. A pass can deliver an accepted approval on an already-counted
/// runtime while the overall proof still needs another runtime.
struct ApprovalEvidence {
    sessions: BTreeMap<String, (String, Option<u64>)>,
    approvals: usize,
    superseded_by: Option<String>,
    unattributed: usize,
    retries: usize,
    conflicted: usize,
    unbound: BTreeSet<String>,
}

fn accepted_approvals(comments: &[Value], head: &str) -> Option<ApprovalEvidence> {
    let re = regex::Regex::new(VERDICT_RE).ok()?;
    // Oldest first. A listing with ids is ordered by them (forge order, no
    // clock); one without keeps the listing's own order.
    let mut ordered: Vec<&Value> = comments.iter().collect();
    if ordered
        .iter()
        .all(|c| c.get("id").and_then(Value::as_u64).is_some())
    {
        ordered.sort_by_key(|c| c.get("id").and_then(Value::as_u64));
    }
    let mut approvals: Vec<(Option<Attribution>, Option<u64>)> = Vec::new();
    let mut superseded_by: Option<String> = None;
    for c in ordered {
        let Some(body) = c.get("body").and_then(Value::as_str) else {
            continue;
        };
        let (approved, rejected) = verdicts_at(body, head, &re);
        let id = c.get("id").and_then(Value::as_u64);
        if rejected {
            // A same-head changes-requested supersedes every approval before
            // it; only an approval posted after it (an explicit overrule)
            // can count again.
            approvals.clear();
            superseded_by = Some(id.map_or_else(|| "a comment".to_string(), |i| i.to_string()));
            continue;
        }
        if approved && !approval_pending(body) {
            approvals.push((attribution(body), id));
        }
    }
    let unattributed = approvals.iter().filter(|(a, _)| a.is_none()).count();
    let records = dispatch_records(comments);
    // One review per session: a retry in the same session is the same review.
    // A session that recorded two different runtimes is self-contradictory
    // and counts for nothing, whichever of them a record binds.
    let mut sessions: BTreeMap<String, (String, Option<u64>)> = BTreeMap::new();
    let mut conflicted: BTreeSet<String> = BTreeSet::new();
    let mut retries = 0usize;
    let mut unbound: BTreeSet<String> = BTreeSet::new();
    for (a, id) in approvals
        .iter()
        .filter_map(|(a, id)| a.as_ref().map(|a| (a, *id)))
    {
        match sessions.get(&a.session) {
            Some((rt, _)) if *rt == a.runtime => retries += 1,
            Some(_) => {
                conflicted.insert(a.session.clone());
            }
            None => {
                sessions.insert(a.session.clone(), (a.runtime.clone(), id));
            }
        }
    }
    for s in &conflicted {
        sessions.remove(s);
    }
    // Binding: only a session the daemon dispatched on that runtime counts
    // (module docs). The session's first approval is the one checked.
    sessions.retain(|session, (runtime, id)| {
        let a = Attribution {
            runtime: runtime.clone(),
            session: session.clone(),
        };
        let ok = bound(&a, *id, &records);
        if !ok {
            unbound.insert(session.clone());
        }
        ok
    });
    Some(ApprovalEvidence {
        sessions,
        approvals: approvals.len(),
        superseded_by,
        unattributed,
        retries,
        conflicted: conflicted.len(),
        unbound,
    })
}

fn proof_from_approvals(head: String, evidence: ApprovalEvidence) -> Proof {
    let ApprovalEvidence {
        sessions,
        approvals,
        superseded_by,
        unattributed,
        retries,
        conflicted,
        unbound,
    } = evidence;
    // The first approving session of each runtime (lowest comment id).
    let mut by_runtime: BTreeMap<String, CountedReview> = BTreeMap::new();
    for (session, (runtime, id)) in &sessions {
        let candidate = CountedReview {
            runtime: runtime.clone(),
            session: session.clone(),
            comment: *id,
        };
        by_runtime
            .entry(runtime.clone())
            .and_modify(|cur| {
                if candidate.comment.unwrap_or(u64::MAX) < cur.comment.unwrap_or(u64::MAX) {
                    *cur = candidate.clone();
                }
            })
            .or_insert_with(|| candidate.clone());
    }
    let runtimes: Vec<String> = by_runtime.keys().cloned().collect();
    if by_runtime.len() >= REQUIRED_RUNTIMES {
        return Proof::Complete {
            head,
            reviews: by_runtime.into_values().collect(),
        };
    }
    let mut notes: Vec<String> = Vec::new();
    if unattributed > 0 {
        notes.push(format!(
            "{unattributed} approval(s) with no runtime record (legacy or unknown) count for nothing"
        ));
    }
    if retries > 0 {
        notes.push(format!("{retries} same-session retr(y/ies) collapsed into one review"));
    }
    if conflicted > 0 {
        notes.push(format!("{conflicted} session(s) recorded two runtimes and count for nothing"));
    }
    if !unbound.is_empty() {
        notes.push(format!(
            "{} session(s) with no matching daemon dispatch record count for nothing: {}",
            unbound.len(),
            unbound.iter().cloned().collect::<Vec<_>>().join(",")
        ));
    }
    let same_runtime_sessions = sessions.len().saturating_sub(by_runtime.len());
    if same_runtime_sessions > 0 {
        notes.push(format!(
            "{same_runtime_sessions} further session(s) on an already-counted runtime add nothing"
        ));
    }
    let lead = match (runtimes.as_slice(), &superseded_by) {
        ([], Some(id)) if approvals == 0 => format!(
            "superseded: the changes-requested verdict in comment {id} at {head} supersedes \
             every earlier approval; awaiting-review"
        ),
        ([], _) => format!(
            "no-attributed-approval: no runtime-attributed approval bound to a daemon dispatch \
             record at {head}; awaiting-review"
        ),
        (have, _) => format!(
            "awaiting-second-runtime: approved at {head} by {} only; awaiting-review by a runtime \
             other than {}",
            have.join(","),
            have.join(",")
        ),
    };
    let reason = if notes.is_empty() {
        lead
    } else {
        format!("{lead} ({})", notes.join("; "))
    };
    Proof::Incomplete {
        head,
        runtimes,
        reason,
    }
}

/// A complete proof the PR's labels do not back is incomplete: the counted
/// approvals' label transition never held (`post-verdict.sh` exit 8, no
/// `loom:pr`), or a later verdict label stands (`loom:changes-requested`).
/// Labels that could not be read (`None`) leave no answer. Pure.
#[must_use]
pub fn with_labels(proof: Proof, labels: Option<&[String]>) -> Proof {
    let Proof::Complete { head, reviews } = proof else {
        return proof;
    };
    let Some(labels) = labels else {
        return Proof::Unread("the PR's labels could not be read".into());
    };
    let has = |l: &str| labels.iter().any(|x| x == l);
    if has("loom:pr") && !has("loom:changes-requested") && !has("loom:review-requested") {
        return Proof::Complete { head, reviews };
    }
    let runtimes = reviews.iter().map(|r| r.runtime.clone()).collect();
    Proof::Incomplete {
        reason: format!(
            "labels-not-approved: approvals from two runtimes stand at {head}, but the PR \
             does not carry an exclusive approval; awaiting-review"
        ),
        head,
        runtimes,
    }
}

/// The independent second review a PR still needs (#16709): the head its
/// newest verdict approved and the runtimes that already approved it there.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecondReview {
    pub head: String,
    /// The runtimes a second Judge must not run on.
    pub exclude_runtimes: Vec<String>,
}

/// Which review a protected hold needs at its recorded head. A legacy approval
/// (including a label with no verdict marker) needs a first bound review. A
/// superseding rejection never requests one. Dispatch rechecks the live head.
#[must_use]
pub fn second_review_wanted(comments: &[Value], hold_head: &str) -> Option<SecondReview> {
    wanted_review(prove(Some(comments), Some(hold_head), None))
}

fn wanted_review(proof: Proof) -> Option<SecondReview> {
    match proof {
        Proof::Incomplete {
            head,
            runtimes,
            reason,
        } if reason.starts_with("no-attributed-approval:")
            || reason.starts_with("awaiting-second-runtime:") =>
        {
            Some(SecondReview {
                head,
                exclude_runtimes: runtimes,
            })
        }
        _ => None,
    }
}

/// What a Judge pass on a held approval owes the protected second review at
/// its end (#17488). The dispatcher's question
/// ([`second_review_wanted`]) is asked of the same trusted comments, with
/// one answer added for the pass itself: its own bound approval of the head
/// is a pass that delivered, whatever the proof still lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondReviewDebt {
    /// The review is still owed at this head: a pass that ran and ended here
    /// reached no second verdict.
    Wanted,
    /// Nothing is owed: this pass's own bound approval stands, the proof is
    /// complete, or the hold no longer waits at this head.
    Settled,
    /// The evidence could not be read: neither a miss nor a delivery.
    Unread(String),
}

/// The session whose Judge pass is ending, as its lease records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reviewer<'a> {
    /// The dispatch id (`sweep=`): `step-judge-<pr>-<epoch>` for a daemon
    /// step, anything else for an attended session.
    pub session: &'a str,
    /// The runtime the daemon admitted for the session (`runtime=` on its
    /// pre-claimed lease); `None` for an attended session, whose approval
    /// nothing binds.
    pub runtime: Option<&'a str>,
}

/// What the Judge pass of `reviewer` still owes the protected second review
/// at `head` (#17488), from the PR's trusted comments (`None` when they
/// could not be read). Nothing is owed unless Champion's hold waits at that
/// very head: a head that moved, or a hold reassessed since, follows its own
/// path. Pure.
#[must_use]
pub fn second_review_debt(
    comments: Option<&[Value]>,
    head: &str,
    reviewer: &Reviewer<'_>,
) -> SecondReviewDebt {
    let Some(comments) = comments else {
        return SecondReviewDebt::Unread("the PR's trusted comments could not be read".into());
    };
    let bodies = crate::comment_trust::records::bodies(comments);
    let Some(waiting) = waiting_protected_head(&bodies) else {
        return SecondReviewDebt::Settled;
    };
    if !same_sha(&waiting, head) {
        return SecondReviewDebt::Settled;
    }
    let Some(evidence) = accepted_approvals(comments, head) else {
        return SecondReviewDebt::Unread("the verdict marker pattern did not compile".into());
    };
    if evidence
        .sessions
        .get(reviewer.session)
        .is_some_and(|(runtime, _)| Some(runtime.as_str()) == reviewer.runtime)
    {
        return SecondReviewDebt::Settled;
    }
    match wanted_review(proof_from_approvals(head.to_string(), evidence)) {
        Some(_) => SecondReviewDebt::Wanted,
        None => SecondReviewDebt::Settled,
    }
}

/// Inputs to [`protected_second_review`] (`forge verdict-proof --protected-second-review`).
pub(crate) struct ProtectedSecondReview<'a> {
    /// `owner/name`.
    pub repo: &'a str,
    /// PR number.
    pub pr: u64,
    /// Live state from the REST pull object (`open` or `closed`, including merged PRs).
    pub pr_state: Option<&'a str>,
    /// Trusted comments on the PR, oldest first (`None` when the read failed).
    pub comments: Option<&'a [Value]>,
    /// Live head SHA of the PR (`None` when the read failed).
    pub live_head: Option<&'a str>,
    /// Optional `--sha` pin expected by the caller.
    pub expected_sha: Option<&'a str>,
    /// Live labels on the PR (`None` when the read failed).
    pub labels: Option<&'a [String]>,
    /// The dispatcher's resolved host/repo skip labels.
    pub extra_skip_labels: &'a [String],
    /// Whether the caller holds the winning live Judge lease.
    pub owns_judge_lease: bool,
    /// Whether the forge can record the dispatch-bound lease a review requires.
    pub supports_independent_review: bool,
    /// Live PR body text (for superseding park checks).
    pub pr_body: Option<&'a str>,
    /// Optional `--for-runtime` override (`None` falls back to `LOOM_RUNTIME`).
    pub for_runtime: Option<&'a str>,
    /// Configured `rework.reviewThrashHeads` cap (`0` disables thrash stop).
    pub thrash_heads: usize,
    /// What the Doctor-stop check reads when App reviews count
    /// ([`crate::role_runner::ratification_policy::stop_history`]); `None`
    /// reads the comments.
    pub stop_history: Option<&'a [Value]>,
}

/// Cheap pre-check from live labels alone (no head, comment or pull reads): an
/// ordinary approval (`loom:pr` without the protected `loom:blocked` hold stage,
/// or any other non-hold label set) can never need a protected second review.
/// `Some` is the `NOOP` line and exit code; `None` means the full check must run.
#[must_use]
pub(crate) fn ordinary_approval_noop(
    repo: &str,
    pr: u64,
    labels: &[String],
) -> Option<(String, i32)> {
    let labels = crate::work_finder::step_item::canonical_labels(labels);
    (!approved_hold_labels(&labels)).then(|| {
        (
            format!(
                "{PROOF_SENTINEL} NOOP repo={repo} pr={pr} not-protected-hold-stage: requires loom:pr + loom:blocked without loom:sequenced, contradicting verdict, or operator/frozen labels"
            ),
            0,
        )
    })
}

/// Composite targeted-Judge admission check: is `pr` currently in an uncapped
/// waiting protected hold at `live_head` that needs `for_runtime`'s review right
/// now (`forge verdict-proof --protected-second-review`, #16709).
///
/// Mirrors the dispatcher's protected-second-review path
/// ([`crate::work_finder::step_item::decide_pr`],
/// [`crate::work_finder::step_item::PullMarkers::from_trusted`] and
/// `step_dispatch::gather`) by composing the same shared leaf helpers:
/// - the PR is open and passes dispatch's label checks together with its
///   linked open issues (a Judge may reattach to its own PR claim);
/// - the forge can record a dispatch-bound Judge lease;
/// - `loom:pr` and `loom:blocked` stand, with no `loom:sequenced`,
///   `loom:review-requested`, `loom:changes-requested`, `loom:frozen` or
///   `loom:operator*` park label;
/// - no superseding park record in `pr_body` (`superseding_park_since`) since
///   Champion's last release (`blocked_release_at`);
/// - Champion's standing hold (`waiting_protected_head`) is
///   waiting at `live_head`, and
///   `!doctor_stopped(bodies, thrash_heads)`;
/// - [`second_review_wanted`] asks for a review at `live_head` and the resolved
///   runtime token (`for_runtime`, else `LOOM_RUNTIME` via [`own_runtime`]) is
///   not in `exclude_runtimes`.
///
/// Exit codes match `forge verdict-proof`'s Targeted-Judge contract:
/// - `10` (`INCOMPLETE`): admitted — this runtime should claim and review;
/// - `0` (`NOOP`): not a waiting protected hold needing this runtime;
/// - `1` (`UNREAD`): a required forge read failed.
#[must_use]
pub(crate) fn protected_second_review(
    req: &ProtectedSecondReview<'_>,
    read_linked: impl FnOnce() -> Result<crate::work_finder::step_item::LinkedIssueLabels, String>,
    in_merge_queue: impl FnOnce() -> bool,
) -> (String, i32) {
    use crate::champion_hold::{blocked_release_at, doctor_stopped, superseding_park_since};
    use crate::work_finder::step_item::{canonical_labels, LinkedIssueLabels};

    let repo = req.repo;
    let pr = req.pr;
    let Some(head) = req.live_head.map(str::trim).filter(|h| !h.is_empty()) else {
        return Proof::Unread("the PR's head could not be read".into()).render(repo, pr);
    };
    let noop =
        |why: &str| (format!("{PROOF_SENTINEL} NOOP repo={repo} pr={pr} head={head} {why}"), 0);
    match req.pr_state {
        Some("open") => {}
        Some("closed") => return noop("closed-pr: the PR is closed"),
        _ => return Proof::Unread("the PR's state could not be read".into()).render(repo, pr),
    }
    let Some(comments) = req.comments else {
        return Proof::Unread("the PR's trusted comments could not be read".into())
            .render(repo, pr);
    };
    let Some(labels) = req.labels else {
        return Proof::Unread("the PR's labels could not be read".into()).render(repo, pr);
    };
    if let Some(exp) = req.expected_sha.map(str::trim).filter(|s| !s.is_empty()) {
        if !same_sha(exp, head) {
            return noop("stale-head: PR head moved from the expected SHA");
        }
    }
    let runtime = match req.for_runtime {
        Some(raw) => token(Some(raw)),
        None => own_runtime(),
    };
    let Some(runtime) = runtime else {
        return noop("missing-runtime: no valid runtime token supplied");
    };
    let labels = canonical_labels(labels);
    if let Some((_, reason)) = LinkedIssueLabels::default().label_pass(
        &labels,
        crate::work_finder::is_operator_hold(&labels),
        true,
        req.extra_skip_labels,
        req.owns_judge_lease.then_some("loom:reviewing"),
    ) {
        return noop(&format!(
            "{}: the PR carries a dispatch-blocking label",
            reason.as_str().replace('_', "-")
        ));
    }
    if !approved_hold_labels(&labels) {
        return noop("not-protected-hold-stage: requires loom:pr + loom:blocked without loom:sequenced, contradicting verdict, or operator/frozen labels");
    }
    if superseding_park_since(req.pr_body.unwrap_or_default(), blocked_release_at(comments)) {
        return noop("superseded-park: a non-Champion park record supersedes the hold");
    }
    let bodies = crate::comment_trust::records::bodies(comments);
    let Some(waiting_head) = waiting_protected_head(&bodies) else {
        return noop("not-waiting-protected-hold: no standing protected hold in state=waiting");
    };
    if !same_sha(&waiting_head, head) {
        return noop("stale-hold-head: the waiting protected hold recorded another head");
    }
    let stop_bodies = req.stop_history.map(crate::comment_trust::records::bodies);
    if doctor_stopped(stop_bodies.as_ref().unwrap_or(&bodies), req.thrash_heads) {
        return noop("doctor-stopped: hold is doctor-cycle-capped or review-thrash-stopped");
    }
    let Some(wanted) = second_review_wanted(comments, head) else {
        return noop("no-second-review-wanted: proof is complete or superseded at live head");
    };
    if wanted.exclude_runtimes.iter().any(|r| r == &runtime) {
        return noop("runtime-already-counted: this runtime has already approved the live head");
    }
    if !req.supports_independent_review {
        return noop("label-only-lease: this forge cannot record dispatch-bound Judge approvals");
    }
    // The dispatcher skips a PR with a confirmed merge-queue entry; a PR that
    // entered the queue between dispatch and claim must not take a Judge lease.
    // Only a confirmed entry stops the review (unknown membership proceeds, as
    // in dispatch, where only a Champion merge waits for proof of absence).
    if in_merge_queue() {
        return noop("queued: the PR is in the merge queue");
    }
    // Only a review that could otherwise be admitted needs issue reads. Use
    // the dispatcher's label gates on the fresh PR and all its linked open issues.
    let linked = match read_linked() {
        Ok(linked) => linked,
        Err(why) => return Proof::Unread(why).render(repo, pr),
    };
    if let Some((_, reason)) = linked.label_pass(&[], false, true, req.extra_skip_labels, None) {
        return noop(&format!(
            "{}: a linked open issue blocks dispatch",
            reason.as_str().replace('_', "-")
        ));
    }
    with_labels(prove(Some(comments), Some(head), req.expected_sha), Some(&labels)).render(repo, pr)
}

#[cfg(test)]
mod tests;
