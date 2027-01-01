//! The forge reads/writes the queue lifecycle needs beyond the queue API
//! (#10256, Phase B2 of #9978), and the derivation of [`AuthzFacts`] from
//! them.
//!
//! [`LifecycleForge`] is the seam: [`super::gh_lifecycle::GhLifecycleForge`]
//! is the only implementation that talks to GitHub, and the lifecycle tests
//! drive a fake. Every method answers or fails; none returns a permissive
//! default on failure.

use super::authz::{AuthzFacts, Fact};
use super::group_authz::MemberFacts;
use super::ops::PrState;
use crate::claim_reconciliation::{
    extract_latest_verdict_sha, verdict_marker_regex, VerdictKind, VERDICT_HOLD_LABELS,
};
use chrono::{DateTime, Utc};

/// Judge's approval label.
pub const APPROVED_LABEL: &str = "loom:pr";
/// Rework routed to Doctor (the existing conflict / CI-failure handler).
pub const CHANGES_REQUESTED_LABEL: &str = "loom:changes-requested";
/// "A human is needed" — the existing hold for an unexplained removal.
pub const OPERATOR_LABEL: &str = crate::work_finder::OPERATOR_HOLD_LABEL;
/// A Judge review claim or a Doctor treating claim is in progress.
pub const CLAIM_LABELS: [&str; 2] = ["loom:reviewing", "loom:treating"];
/// Present next to `loom:pr`, these contradict the approval.
pub const CONTRADICTION_LABELS: [&str; 2] = ["loom:changes-requested", "loom:review-requested"];

/// The PR fields the lifecycle decides on, from one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    pub number: u32,
    pub state: PrState,
    pub head_sha: String,
    /// The head branch's name; empty when the forge gave none.
    pub head_ref: String,
    pub labels: Vec<String>,
    /// RFC 3339; `Some` only for a merged PR.
    pub merged_at: Option<String>,
}

/// One `RemovedFromMergeQueueEvent` from the PR timeline (schema verified by
/// read-only introspection on 2026-10-06: `reason` is a free `String`, not an
/// enum, so it is classified conservatively — see [`super::removal`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalEvent {
    /// GitHub's text, verbatim. `None` when GitHub gave none.
    pub reason: Option<String>,
    /// RFC 3339.
    pub created_at: String,
    /// The merge-group commit GitHub removed (`beforeCommit.oid`), which
    /// stays readable after the group ref is deleted. `None` when absent.
    pub before_commit: Option<String>,
}

/// One check run on a merge-group commit, reduced to what separates an
/// infrastructure failure from a real one (see [`super::removal::infra_only`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRun {
    pub name: String,
    /// GitHub's check-run conclusion, lower case; `None` while not finished.
    pub conclusion: Option<String>,
    /// Steps of the backing job that ended `failure` — a test or build step
    /// that actually ran and failed.
    pub failed_steps: u32,
}

/// One comment by a **trusted** author with the time the forge created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedComment {
    pub body: String,
    /// RFC 3339; `None` when the forge gave no creation time.
    pub created_at: Option<String>,
}

/// Why the protected-file gate stopped this queue handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptSetStop {
    /// The protected-file hold stands on this PR.
    Held(String),
    /// The PR comparison, evidence or required hold write was unavailable.
    Unavailable(String),
    /// The approved head no longer names the PR's head.
    HeadMoved(String),
}

impl std::fmt::Display for KeptSetStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held(why) | Self::Unavailable(why) => f.write_str(why),
            Self::HeadMoved(head) => write!(f, "the PR head moved to {head}"),
        }
    }
}

/// Forge operations outside the queue API. Implementations must not put a
/// credential in any error text.
pub trait LifecycleForge {
    /// # Errors
    ///
    /// The PR could not be read.
    fn snapshot(&self, pr: u32) -> Result<PrSnapshot, String>;
    /// Bodies of comments by **trusted** authors only, oldest first
    /// (`comment_trust`: an outsider's well-formed marker is prose).
    ///
    /// # Errors
    ///
    /// The listing could not be read or filtered.
    fn trusted_comments(&self, pr: u32) -> Result<Vec<String>, String>;
    /// [`Self::trusted_comments`] with each comment's creation time, for a
    /// reader that must compare a marker's age with another forge event
    /// (#17709). Oldest first.
    ///
    /// # Errors
    ///
    /// The listing could not be read or filtered.
    fn trusted_comments_dated(&self, pr: u32) -> Result<Vec<TrustedComment>, String>;
    /// # Errors
    ///
    /// The comment was not confirmed posted.
    fn post_comment(&self, pr: u32, body: &str) -> Result<(), String>;
    /// # Errors
    ///
    /// Any label write failed.
    fn edit_labels(&self, pr: u32, add: &[&str], remove: &[&str]) -> Result<(), String>;
    /// Best-effort claim cleanup for this confirmed queue merge.
    ///
    /// # Errors
    /// The closing-issue references could not be verified.
    fn confirmed_merge_issue_claims(&self, pr: u32) -> Result<(), String>;
    /// Queue removals on the PR timeline, oldest first.
    ///
    /// # Errors
    ///
    /// The timeline could not be read.
    fn removals(&self, pr: u32) -> Result<Vec<RemovalEvent>, String>;
    /// The check runs on a merge-group commit (#12573).
    ///
    /// # Errors
    ///
    /// The runs, or the job detail behind a failed one, could not be read.
    fn group_check_runs(&self, commit: &str) -> Result<Vec<GroupRun>, String>;
    /// Whether the protected-file gate holds the PR at `head` (#17672).
    /// Writes nothing.
    ///
    /// # Errors
    ///
    /// The gate could not decide.
    fn kept_set_held(&self, pr: u32, head: &str) -> Result<bool, String>;
    /// The same gate at the handoff, with its writes: a refusal records the
    /// hold on the PR, an admission ends the gate's own hold. `Ok` is the
    /// decision comment to post once the PR is queued.
    ///
    /// # Errors
    ///
    /// Why the PR may not be handed off.
    fn kept_set_handoff(&self, pr: u32, head: &str) -> Result<String, KeptSetStop>;
}

fn has(labels: &[String], wanted: &[&str]) -> bool {
    labels.iter().any(|l| wanted.contains(&l.trim()))
}

/// When the current head was approved: the creation time of the newest
/// trusted comment carrying an approved verdict marker (the same newest-wins
/// and 7–40 hex prefix rules as [`facts_from`]), when that marker names
/// `head`. `None` when no approval names `head` or the forge gave no readable
/// time for the one that does. Pure.
#[must_use]
pub fn latest_approval_at(comments: &[TrustedComment], head: &str) -> Option<DateTime<Utc>> {
    let re = verdict_marker_regex(VerdictKind::Approved)?;
    let head = head.to_ascii_lowercase();
    let (marker, at) = comments.iter().rev().find_map(|c| {
        let newest = re.captures_iter(&c.body).last()?;
        Some((newest[1].to_ascii_lowercase(), c.created_at.as_deref()))
    })?;
    if marker.len() < 7 || !head.starts_with(&marker) {
        return None;
    }
    let at = DateTime::parse_from_rfc3339(at?).ok()?;
    Some(at.with_timezone(&Utc))
}

/// Derive the live authorization facts from one snapshot and the trusted
/// comment bodies. Pure. `kept_set_held` needs more than these inputs, so it
/// stays unknown here, which denies.
///
/// `verdict_current` requires the newest trusted `verdict=approved` marker
/// to name the current head (a 7–40 hex prefix, as Judge and the equivalence
/// re-anchor write it). No marker is `Unknown`, which denies: the direct
/// path's "unverifiable approval stands" fallback (#9548) is deliberately
/// not inherited, because a queued merge happens without Loom present.
#[must_use]
pub fn facts_from(snap: &PrSnapshot, bodies: &[String]) -> AuthzFacts {
    let verdict_current = match extract_latest_verdict_sha(bodies, VerdictKind::Approved) {
        Some(marker) if marker.len() >= 7 => Fact::Known(
            snap.head_sha
                .to_ascii_lowercase()
                .starts_with(&marker.to_ascii_lowercase()),
        ),
        Some(_) | None => Fact::Unknown("no trusted approved verdict-sha marker".to_string()),
    };
    AuthzFacts {
        head_sha: if snap.head_sha.is_empty() {
            Fact::Unknown("empty head sha".to_string())
        } else {
            Fact::Known(snap.head_sha.clone())
        },
        approved_label: Fact::Known(has(&snap.labels, &[APPROVED_LABEL])),
        verdict_current,
        reviewing_claim: Fact::Known(has(&snap.labels, &CLAIM_LABELS)),
        human_hold: Fact::Known(has(&snap.labels, &VERDICT_HOLD_LABELS)),
        contradiction: Fact::Known(has(&snap.labels, &CONTRADICTION_LABELS)),
        kept_set_held: Fact::Unknown("not read".to_string()),
        sequenced: Fact::Known(has(&snap.labels, &[crate::merge_pr::labels::SEQUENCED])),
        batch_candidate: if snap.head_ref.is_empty() {
            Fact::Unknown("head branch not read".to_string())
        } else {
            Fact::Known(crate::merge_pr::batch::is_candidate_branch(&snap.head_ref))
        },
    }
}

/// [`facts_from`] plus the fact only the PR's file list can answer.
fn all_facts(forge: &dyn LifecycleForge, snap: &PrSnapshot, bodies: &[String]) -> AuthzFacts {
    AuthzFacts {
        kept_set_held: forge
            .kept_set_held(snap.number, &snap.head_sha)
            .map_or_else(Fact::Unknown, Fact::Known),
        ..facts_from(snap, bodies)
    }
}

/// Read the live facts for `pr`. Any read failure is an `Err` (an outage),
/// which every caller treats as a denial.
///
/// # Errors
///
/// The snapshot or the comment listing could not be read.
pub fn read_facts(forge: &dyn LifecycleForge, pr: u32) -> Result<AuthzFacts, String> {
    let snap = forge.snapshot(pr)?;
    if snap.state != PrState::Open {
        return Err(format!("PR #{pr} is {}", snap.state.as_str()));
    }
    let bodies = forge.trusted_comments(pr)?;
    Ok(all_facts(forge, &snap, &bodies))
}

/// [`read_facts`] for a merge-group member: a merged PR is reported as
/// [`MemberFacts::Merged`] (with its head) instead of an outage, so the group
/// check can tell a landed predecessor from an unreadable one. A PR closed
/// unmerged stays an `Err`.
///
/// # Errors
///
/// The snapshot or the comment listing could not be read, or the PR is
/// closed without merging.
pub fn read_member_facts(forge: &dyn LifecycleForge, pr: u32) -> Result<MemberFacts, String> {
    let snap = forge.snapshot(pr)?;
    match snap.state {
        PrState::Merged => Ok(MemberFacts::Merged {
            head: snap.head_sha,
        }),
        PrState::Open => {
            let bodies = forge.trusted_comments(pr)?;
            Ok(MemberFacts::Open(all_facts(forge, &snap, &bodies)))
        }
        other => Err(format!("PR #{pr} is {}", other.as_str())),
    }
}
