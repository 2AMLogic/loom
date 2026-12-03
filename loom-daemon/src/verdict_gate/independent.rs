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

/// The runtime a comment's attribution names, if any.
#[must_use]
pub fn comment_runtime(record: &Value) -> Option<String> {
    record
        .get("body")
        .and_then(Value::as_str)
        .and_then(attribution)
        .map(|a| a.runtime)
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
    let Ok(re) = regex::Regex::new(VERDICT_RE) else {
        return Proof::Unread("the verdict marker pattern did not compile".into());
    };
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
        let (approved, rejected) = verdicts_at(body, &head, &re);
        let id = c.get("id").and_then(Value::as_u64);
        if rejected {
            // A same-head changes-requested supersedes every approval before
            // it; only an approval posted after it (an explicit overrule)
            // can count again.
            approvals.clear();
            superseded_by = Some(id.map_or_else(|| "a comment".to_string(), |i| i.to_string()));
            continue;
        }
        if approved {
            approvals.push((attribution(body), id));
        }
    }
    let unattributed = approvals.iter().filter(|(a, _)| a.is_none()).count();
    // One review per session: a retry in the same session is the same review.
    // A session that recorded two different runtimes is self-contradictory
    // and counts for nothing.
    let mut sessions: BTreeMap<String, (String, Option<u64>)> = BTreeMap::new();
    let mut conflicted: BTreeSet<String> = BTreeSet::new();
    let mut retries = 0usize;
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
    if !conflicted.is_empty() {
        notes.push(format!(
            "{} session(s) recorded two runtimes and count for nothing",
            conflicted.len()
        ));
    }
    let same_runtime_sessions = sessions.len().saturating_sub(by_runtime.len());
    if same_runtime_sessions > 0 {
        notes.push(format!(
            "{same_runtime_sessions} further session(s) on an already-counted runtime add nothing"
        ));
    }
    let lead = match (runtimes.as_slice(), &superseded_by) {
        ([], Some(id)) if approvals.is_empty() => format!(
            "superseded: the changes-requested verdict in comment {id} at {head} supersedes \
             every earlier approval; awaiting-review"
        ),
        ([], _) => format!(
            "no-attributed-approval: no runtime-attributed approval at {head}; awaiting-review"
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

#[cfg(test)]
mod tests;
