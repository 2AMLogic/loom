//! One merge-batch candidate per repository: publication, reservation,
//! recovery and abort (#17954; ADR-0029 §§2-3, 5-8).
//!
//! [`run`] is one step of the lifecycle, called from the Champion merge pass.
//! It keeps nothing between calls: every call reads the forge, decides from
//! what it read, and does one thing. Any host can therefore take over from any
//! other, and a step that was interrupted is finished by the next one.
//!
//! # The claim
//!
//! The candidate branch has one fixed name and is created with a push that
//! succeeds only if the ref does not exist ([`Forge::create_candidate_ref`]).
//! That is the lock. Merge concurrency settings and peer counts are not
//! consulted. The ref is deleted last, and only while it is still at the SHA
//! this step observed, so a stale cleanup cannot remove a newer attempt.
//!
//! # What this slice never does
//!
//! Nothing here lands a candidate or authorizes one to land. The candidate
//! gets an ordinary PR, ordinary CI and a Judge review of its own; landing and
//! reconciliation are #17955. Until then the ordinary direct merge and the
//! queue handoff both refuse a candidate, approved and green or not
//! ([`crate::merge_pr::pre_merge_guards`], [`crate::forge_merge_queue::authz`]).
//!
//! # Who vouches for the Champion criteria
//!
//! Merge-risk, critical-file, ratification and the other Champion criteria
//! are judged by a Champion pass, not read from the forge. A PR is offered as
//! a member only by a pass that found every criterion passing at a named head
//! ([`Pass::passed`]). The candidate's trusted record then carries that
//! finding for the pinned head, and later steps re-read everything the forge
//! can say fresh: the head, the labels (a Champion hold is a label), the
//! approval, the checks, the files and the reservation.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};

use super::config::{Route, Settings};
use super::eligibility::{self, Criteria, PrFacts};
use super::git::Isolated;
use super::ledger;
use super::remote::Claim;
use super::verify::{self, Live, Refusal};
use super::{
    batch_id, prepare, BatchRecord, Bounds, Identity, Member, Outcome, Request, SkipReason,
    Skipped, MAX_MEMBERS_CEILING,
};
use crate::claim_reconciliation::VERDICT_HOLD_LABELS;
use crate::merge_pr::labels;
use crate::merge_pr::sequence;

/// A candidate ref that still has no PR after this long is deleted (§8).
pub const ORPHAN_MINUTES: i64 = 30;

/// A candidate ref with no PR is left to whoever pushed it for this long
/// before another step may finish the attempt: a live publisher opens its PR
/// seconds after the push.
pub const RECOVER_AFTER_MINUTES: i64 = 5;

/// The first line of every construction merge commit, before the PR number.
const MERGE_SUBJECT_PREFIX: &str = "Merge PR #";
const MERGE_SUBJECT_SUFFIX: &str = " into a merge batch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateState {
    Open,
    /// Closed without merging.
    Closed,
    Merged,
}

/// A PR whose head is the candidate branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub number: u32,
    pub state: CandidateState,
    /// The PR's head commit.
    pub head: String,
    /// The PR's author is trusted ([`crate::comment_trust::TrustPolicy`]).
    /// Only then is its body a record.
    pub trusted: bool,
    /// The head branch lives in the repository itself.
    pub same_repository: bool,
    pub base_ref: String,
    pub labels: Vec<String>,
    pub body: String,
    pub created_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
}

impl Candidate {
    /// Its body may be read as a record, and it may be closed as ours.
    fn ours(&self) -> bool {
        self.trusted && self.same_repository
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l.trim() == label)
    }

    /// A hold on the candidate itself: a human owns what happens next (§6).
    fn held(&self) -> bool {
        self.labels.iter().any(|l| {
            VERDICT_HOLD_LABELS.contains(&l.trim()) || l.trim() == crate::work_finder::FROZEN_LABEL
        })
    }
}

/// The forge and the remote, as the lifecycle needs them. Every method answers
/// or fails; none returns a permissive default on failure, and no error text
/// carries a credential.
pub trait Forge {
    /// The default branch's tip, read now.
    ///
    /// # Errors
    ///
    /// The tip could not be read.
    fn default_tip(&self) -> Result<String, String>;
    /// The candidate branch's head; `None` when the branch does not exist.
    ///
    /// # Errors
    ///
    /// The remote could not be read.
    fn candidate_ref(&self) -> Result<Option<String>, String>;
    /// Create the candidate branch at `sha` only if it does not exist. Only
    /// [`Claim::Created`] makes this step the owner of the slot.
    ///
    /// # Errors
    ///
    /// The branch was not created and is not held by anyone.
    fn create_candidate_ref(&self, sha: &str) -> Result<Claim, String>;
    /// Delete the candidate branch only while it is at `observed`.
    /// `Ok(false)`: it moved, and was left alone.
    ///
    /// # Errors
    ///
    /// The branch is still at `observed`.
    fn delete_candidate_ref(&self, observed: &str) -> Result<bool, String>;
    /// Every PR whose head is the candidate branch, open or not, newest first.
    ///
    /// # Errors
    ///
    /// The listing could not be read.
    fn candidates(&self) -> Result<Vec<Candidate>, String>;
    /// Open the candidate PR from the candidate branch onto the default
    /// branch, asking for review.
    ///
    /// # Errors
    ///
    /// The PR was not confirmed opened. It may exist all the same.
    fn open_candidate(&self, title: &str, body: &str) -> Result<u32, String>;
    /// # Errors
    ///
    /// The PR was not confirmed closed.
    fn close_candidate(&self, pr: u32) -> Result<(), String>;
    /// One PR's facts, each read now. A fact that could not be read is `None`.
    /// `criteria` carries only what the forge can answer by itself.
    fn facts(&self, pr: u32) -> PrFacts;
    /// Make the default-branch tip, the candidate branch's head and these PRs'
    /// heads readable in the local object store.
    ///
    /// # Errors
    ///
    /// Something could not be fetched.
    fn fetch(&self, prs: &[u32]) -> Result<(), String>;
    /// Bodies of comments by trusted authors on `pr`, oldest first.
    ///
    /// # Errors
    ///
    /// The listing could not be read or filtered.
    fn trusted_comments(&self, pr: u32) -> Result<Vec<String>, String>;
    /// # Errors
    ///
    /// The comment was not confirmed posted.
    fn comment(&self, pr: u32, body: &str) -> Result<(), String>;
    /// # Errors
    ///
    /// A label write failed.
    fn edit_labels(&self, pr: u32, add: &[&str], remove: &[&str]) -> Result<(), String>;
    /// Send an approved PR whose `head` conflicts with `base` to the existing
    /// approved-PR repair route
    /// ([`crate::claim_reconciliation::review_conflict`]).
    ///
    /// # Errors
    ///
    /// The transition was not written.
    fn route_base_conflict(&self, pr: u32, head: &str, base: &str) -> Result<(), String>;
    /// Open, approved, unreserved PRs that a trusted comment offers at their
    /// current head ([`ledger::offered_at`]), oldest first.
    ///
    /// # Errors
    ///
    /// The open PRs or one of their threads could not be read.
    fn offers(&self) -> Result<Vec<(u32, String)>, String>;
}

/// One Champion merge pass, as the lifecycle sees it.
#[derive(Debug, Clone)]
pub struct Pass<'a> {
    pub git_bin: &'a str,
    /// The checkout whose object store is used.
    pub root: &'a Path,
    pub default_branch: &'a str,
    /// Who authors the construction merge commits.
    pub identity: Identity,
    /// The resolved `champion.mergeBatch`; `Err` when it is invalid.
    pub settings: Result<Settings, String>,
    /// The §3 route; `Err` carries why batching is refused here.
    pub route: Result<Route, String>,
    /// The PRs this pass found passing every Champion merge criterion, with
    /// the head each was judged at.
    pub passed: &'a [(u32, String)],
    pub now: DateTime<Utc>,
}

/// What one step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// Batching is off and nothing was read or written.
    Disabled,
    /// Batching may not run here. No ref, PR or reservation was created, and
    /// ordinary per-PR merging continues.
    Refused(String),
    /// Something could not be read, or an attempt is mid-flight elsewhere.
    /// Nothing is concluded from it.
    Waiting(String),
    /// Too many aborts in a row: no new batch until `until`.
    Paused { until: DateTime<Utc> },
    /// Fewer than `minMembers` fit. `conflicts` were sent to the repair route.
    NoBatch {
        accepted: Vec<u32>,
        conflicts: Vec<u32>,
    },
    /// Another attempt created the candidate branch first.
    Taken,
    /// This step opened the candidate and reserved its members.
    Published {
        candidate: u32,
        id: String,
        members: Vec<u32>,
        conflicts: Vec<u32>,
        /// The branch was pushed by an earlier step and finished by this one.
        recovered: bool,
    },
    /// A candidate is open and stands. `reserved` members were reserved now.
    InFlight {
        candidate: u32,
        id: String,
        reserved: usize,
    },
    /// The candidate carries a hold: a human decides, and nothing is cleaned.
    CandidateHeld { candidate: u32 },
    /// A merged candidate is not reconciled yet: the slot stays taken.
    AwaitingReconciliation { candidate: u32 },
    /// The attempt was withdrawn. `pending` is what a later step still has to
    /// finish.
    Aborted {
        candidate: u32,
        id: String,
        cause: &'static str,
        pending: Option<String>,
    },
    /// A candidate branch with no PR was deleted.
    OrphanRemoved { head: String },
}

impl Report {
    /// The one stdout line of `merge-pr batch-publish`.
    #[must_use]
    pub fn line(&self) -> String {
        let list = |prs: &[u32]| {
            let all: Vec<String> = prs.iter().map(u32::to_string).collect();
            if all.is_empty() {
                "-".to_string()
            } else {
                all.join(",")
            }
        };
        let body = match self {
            Report::Disabled => "DISABLED".to_string(),
            Report::Refused(why) => format!("REFUSED {why}"),
            Report::Waiting(why) => format!("WAITING {why}"),
            Report::Paused { until } => format!("PAUSED until={}", until.to_rfc3339()),
            Report::NoBatch {
                accepted,
                conflicts,
            } => format!("NONE accepted={} conflicts={}", list(accepted), list(conflicts)),
            Report::Taken => "TAKEN another attempt holds the candidate branch".to_string(),
            Report::Published {
                candidate,
                id,
                members,
                conflicts,
                recovered,
            } => format!(
                "PUBLISHED candidate={candidate} id={id} members={} conflicts={} recovered={recovered}",
                list(members),
                list(conflicts)
            ),
            Report::InFlight {
                candidate,
                id,
                reserved,
            } => format!("IN-FLIGHT candidate={candidate} id={id} reserved={reserved}"),
            Report::CandidateHeld { candidate } => format!("HELD candidate={candidate}"),
            Report::AwaitingReconciliation { candidate } => {
                format!("AWAITING-RECONCILIATION candidate={candidate}")
            }
            Report::Aborted {
                candidate,
                id,
                cause,
                pending,
            } => format!(
                "ABORTED candidate={candidate} id={id} cause={cause} pending={}",
                pending.as_deref().unwrap_or("-")
            ),
            Report::OrphanRemoved { head } => format!("ORPHAN-REMOVED head={head}"),
        };
        format!("{SENTINEL} {}", body.replace(['\n', '\r'], " "))
    }
}

/// Leads the stdout line of `merge-pr batch-publish`.
pub const SENTINEL: &str = "LOOM-MERGE-BATCH";

/// Why an attempt ends before landing (§6).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cause {
    Disabled,
    Age,
    CandidateMoved(String),
    CandidateRejected,
    /// The candidate was closed by someone else; this finishes the cleanup.
    Closed,
    BaseMoved(String),
    Member(String),
    ReservationLost(u32),
}

impl Cause {
    fn token(&self) -> &'static str {
        match self {
            Cause::Disabled => "disabled",
            Cause::Age => "age",
            Cause::CandidateMoved(_) => "candidate-moved",
            Cause::CandidateRejected => ledger::REJECTED_CAUSE,
            Cause::Closed => "closed",
            Cause::BaseMoved(_) => "base-moved",
            Cause::Member(_) => "member-changed",
            Cause::ReservationLost(_) => "reservation-lost",
        }
    }

    fn detail(&self) -> String {
        match self {
            Cause::Disabled => "batching was turned off for this repository".to_string(),
            Cause::Age => "the candidate is older than `maxAgeHours`".to_string(),
            Cause::CandidateRejected => "the candidate's review requested changes".to_string(),
            Cause::Closed => "the candidate was closed without landing".to_string(),
            Cause::CandidateMoved(why) | Cause::BaseMoved(why) | Cause::Member(why) => why.clone(),
            Cause::ReservationLost(n) => format!("#{n}'s reservation is no longer in force"),
        }
    }
}

/// What the forge says about the batch slot.
enum Slot {
    /// No ref and nothing unfinished. Carries the candidate history.
    Free(Vec<Candidate>),
    Open {
        candidate: Candidate,
        ref_head: Option<String>,
    },
    /// An open PR on the candidate branch that is not ours to read or close.
    Foreign(u32),
    Merged(u32),
    /// The ref outlived a closed candidate: an abort to finish.
    Unfinished {
        candidate: Candidate,
        ref_head: String,
    },
    /// The ref has no PR at all. Carries the candidate history.
    Orphan {
        head: String,
        history: Vec<Candidate>,
    },
}

fn read_slot(forge: &dyn Forge) -> Result<Slot, String> {
    let ref_head = forge
        .candidate_ref()
        .map_err(|e| format!("the candidate branch could not be read: {e}"))?;
    let candidates = forge
        .candidates()
        .map_err(|e| format!("the candidate PRs could not be read: {e}"))?;
    // The ref and the listing are two reads, and another host may publish or
    // clean up between them. Combined, they would describe a state that never
    // existed (an open candidate with no branch), so the ref is read again.
    let again = forge
        .candidate_ref()
        .map_err(|e| format!("the candidate branch could not be read again: {e}"))?;
    if again != ref_head {
        return Err("the candidate branch changed while it was being read".to_string());
    }
    let is_open = |c: &&Candidate| c.state == CandidateState::Open;
    let open = candidates
        .iter()
        .filter(is_open)
        .find(|c| c.ours())
        .or_else(|| candidates.iter().find(is_open));
    if let Some(open) = open {
        return Ok(if open.ours() {
            Slot::Open {
                candidate: open.clone(),
                ref_head,
            }
        } else {
            Slot::Foreign(open.number)
        });
    }
    // An unreconciled merged batch blocks the next one, so only the newest
    // merged candidate can still be waiting.
    if let Some(merged) = candidates
        .iter()
        .find(|c| c.ours() && c.state == CandidateState::Merged)
    {
        let trusted = forge.trusted_comments(merged.number).map_err(|e| {
            format!("merged candidate #{}'s comments could not be read: {e}", merged.number)
        })?;
        let done =
            ledger::parse_record(&merged.body).is_some_and(|r| ledger::reconciled(&trusted, &r.id));
        if !done {
            return Ok(Slot::Merged(merged.number));
        }
    }
    Ok(match ref_head {
        None => Slot::Free(candidates),
        Some(head) => match candidates
            .iter()
            .find(|c| c.ours() && c.state == CandidateState::Closed && c.head == head)
        {
            Some(candidate) => Slot::Unfinished {
                candidate: candidate.clone(),
                ref_head: head,
            },
            None => Slot::Orphan {
                head,
                history: candidates,
            },
        },
    })
}

/// One step of the batch lifecycle. See the module docs.
pub fn run(forge: &dyn Forge, pass: &Pass<'_>) -> Report {
    let settings = match &pass.settings {
        Ok(settings) => *settings,
        Err(e) => return Report::Refused(format!("`champion.mergeBatch` is invalid: {e}")),
    };
    if !settings.enabled && !settings.configured {
        return Report::Disabled;
    }
    match read_slot(forge) {
        Err(e) => Report::Waiting(e),
        Ok(Slot::Free(history)) => publish(forge, pass, &settings, &history),
        Ok(Slot::Open {
            candidate,
            ref_head,
        }) => maintain(forge, pass, &settings, &candidate, ref_head.as_deref()),
        Ok(Slot::Foreign(number)) => Report::Waiting(format!(
            "#{number} is open on the candidate branch but was not opened by a trusted author: \
             it is not read as a batch and not closed"
        )),
        Ok(Slot::Merged(candidate)) => Report::AwaitingReconciliation { candidate },
        Ok(Slot::Unfinished {
            candidate,
            ref_head,
        }) => {
            let record = ledger::parse_record(&candidate.body);
            abort(forge, &candidate, record.as_ref(), Some(&ref_head), &Cause::Closed)
        }
        Ok(Slot::Orphan { head, history }) => orphan(forge, pass, &settings, &head, &history),
    }
}

/// Fill the two criteria that are a Champion pass's judgement (merge-risk and
/// critical-file), for a PR that a pass (or the trusted record it wrote)
/// vouches for at `head`. Every other criterion has an evaluator of its own
/// and is re-read each time: one that gave no answer stays unknown here, and
/// unknown is not permission (§6).
fn vouched(mut facts: PrFacts, head: &str) -> PrFacts {
    let mut c = facts
        .criteria
        .take()
        .filter(|c| c.head == head)
        .unwrap_or_else(|| Criteria {
            head: head.to_string(),
            ..Criteria::default()
        });
    for slot in [&mut c.merge_risk, &mut c.critical_files] {
        slot.get_or_insert(true);
    }
    facts.criteria = Some(c);
    facts
}

/// Facts for the PRs this pass offers. Only a PR still at the head the pass
/// judged gets the pass's word for its criteria.
fn offered(forge: &dyn Forge, passed: &[(u32, String)]) -> Vec<PrFacts> {
    passed
        .iter()
        .map(|(number, head)| {
            let facts = forge.facts(*number);
            if facts.pull.as_ref().is_some_and(|p| &p.head == head) {
                vouched(facts, head)
            } else {
                facts
            }
        })
        .collect()
}

fn trusted_bodies(facts: &PrFacts) -> Option<Vec<String>> {
    facts.comments.as_ref().map(|all| {
        all.iter()
            .filter(|c| c.trusted)
            .map(|c| c.body.clone())
            .collect()
    })
}

/// The PRs this step may batch: the ones its own pass judged, and the ones
/// earlier passes offered at the head they still have.
fn all_offered(forge: &dyn Forge, pass: &Pass<'_>) -> Result<Vec<(u32, String)>, String> {
    let mut all = pass.passed.to_vec();
    for (number, head) in forge
        .offers()
        .map_err(|e| format!("the offered PRs could not be read: {e}"))?
    {
        if !all.iter().any(|(n, _)| *n == number) {
            all.push((number, head));
        }
    }
    Ok(all)
}

/// Keep this pass's judgement for a later step, once per head. Best effort: a
/// lost offer is made again the next time a pass judges the PR.
fn record_offers(forge: &dyn Forge, passed: &[(u32, String)]) {
    for (number, head) in passed {
        let recorded = forge.trusted_comments(*number).and_then(|trusted| {
            if ledger::offered_at(&trusted, head) {
                Ok(())
            } else {
                forge.comment(*number, &ledger::offer_comment(head))
            }
        });
        if let Err(e) = recorded {
            log::warn!("merge batch: the offer on #{number} was not recorded: {e}");
        }
    }
}

/// The offered pins a Judge already rejected as part of a candidate (§8). They
/// stay ordinary PRs; only batching them again at the same head is refused.
/// The evidence is the closed candidate itself, so it outlives every host.
fn rejected_pins(
    forge: &dyn Forge,
    history: &[Candidate],
    offered: &[(u32, String)],
) -> Result<Vec<(u32, String)>, String> {
    let mut rejected = Vec::new();
    for candidate in history
        .iter()
        .filter(|c| c.ours() && c.state == CandidateState::Closed)
    {
        let Some(record) = ledger::parse_record(&candidate.body) else {
            continue;
        };
        let pins: Vec<(u32, String)> = record
            .members
            .iter()
            .map(|m| (m.number, m.head.clone()))
            .filter(|pin| offered.contains(pin) && !rejected.contains(pin))
            .collect();
        if pins.is_empty() {
            continue;
        }
        let said = candidate.has("loom:changes-requested")
            || ledger::rejection_recorded(
                &forge.trusted_comments(candidate.number).map_err(|e| {
                    format!(
                        "closed candidate #{}'s comments could not be read: {e}",
                        candidate.number
                    )
                })?,
                &record.id,
            );
        if said {
            rejected.extend(pins);
        }
    }
    Ok(rejected)
}

/// The configured size bounds, applied to an attempt another step built. They
/// may have been lowered since.
fn check_bounds(repo: &Isolated, bounds: &Bounds, record: &BatchRecord) -> Result<(), String> {
    let members = record.members.len();
    if !(bounds.min_members..=bounds.max_members).contains(&members) {
        return Err(format!("it has {members} members, outside the configured bounds"));
    }
    let lines = repo.changed_lines(&record.base, &record.candidate_head)?;
    if lines > bounds.max_diff_lines {
        return Err(format!(
            "its diff is {lines} lines, over the configured {}",
            bounds.max_diff_lines
        ));
    }
    Ok(())
}

/// The pause after `maxConsecutiveAborts` aborted candidates in a row, said
/// once on the newest of them (§8).
fn paused(
    forge: &dyn Forge,
    pass: &Pass<'_>,
    settings: &Settings,
    history: &[Candidate],
) -> Result<Option<DateTime<Utc>>, String> {
    let aborted: Vec<&Candidate> = history
        .iter()
        .filter(|c| c.ours())
        .take_while(|c| c.state == CandidateState::Closed)
        .collect();
    let Some(newest) = aborted.first() else {
        return Ok(None);
    };
    if aborted.len() < settings.max_consecutive_aborts as usize {
        return Ok(None);
    }
    let closed_at = newest
        .closed_at
        .ok_or_else(|| format!("aborted candidate #{} has no close time", newest.number))?;
    let until = closed_at + Duration::hours(i64::from(settings.max_age_hours));
    if pass.now >= until {
        return Ok(None);
    }
    if let Ok(trusted) = forge.trusted_comments(newest.number) {
        if !ledger::pause_noticed(&trusted) {
            let notice = ledger::paused_comment(aborted.len(), &until.to_rfc3339());
            if let Err(e) = forge.comment(newest.number, &notice) {
                log::warn!("merge batch: the pause notice on #{} failed: {e}", newest.number);
            }
        }
    }
    Ok(Some(until))
}

/// Build and publish a new candidate. Reached only with the slot free.
fn publish(
    forge: &dyn Forge,
    pass: &Pass<'_>,
    settings: &Settings,
    history: &[Candidate],
) -> Report {
    if !settings.enabled {
        return Report::Disabled;
    }
    if let Err(why) = &pass.route {
        return Report::Refused(why.clone());
    }
    match paused(forge, pass, settings, history) {
        Ok(None) => {}
        Ok(Some(until)) => return Report::Paused { until },
        Err(e) => return Report::Waiting(e),
    }
    let mut passed = match all_offered(forge, pass) {
        Ok(passed) => passed,
        Err(e) => return Report::Waiting(e),
    };
    match rejected_pins(forge, history, &passed) {
        Ok(rejected) => passed.retain(|pin| !rejected.contains(pin)),
        Err(e) => return Report::Waiting(e),
    }
    if passed.len() < settings.bounds.min_members {
        record_offers(forge, pass.passed);
        return Report::NoBatch {
            accepted: Vec::new(),
            conflicts: Vec::new(),
        };
    }
    let tip = match forge.default_tip() {
        Ok(tip) => tip,
        Err(e) => return Report::Waiting(format!("the default branch could not be read: {e}")),
    };
    let numbers: Vec<u32> = passed.iter().map(|(n, _)| *n).collect();
    // A failed fetch is not decided here: preparation reports each object it
    // cannot read as unavailable, which is never a conflict.
    if let Err(e) = forge.fetch(&numbers) {
        log::warn!("merge batch: fetch before preparation failed: {e}");
    }
    let facts = offered(forge, &passed);
    let request = Request {
        base: &tip,
        default_branch: pass.default_branch,
        bounds: settings.bounds,
        identity: pass.identity.clone(),
        candidates: &facts,
    };
    let preparation = match prepare(pass.git_bin, pass.root, &request) {
        Ok(p) => p,
        Err(e) => return Report::Waiting(format!("no batch could be prepared: {e}")),
    };
    let conflicts = hand_off_conflicts(forge, pass, &preparation.skipped);
    let record = match preparation.outcome {
        Outcome::Prepared(record) => record,
        Outcome::BelowMinimum { accepted } => {
            let kept: Vec<(u32, String)> = pass
                .passed
                .iter()
                .filter(|(n, _)| accepted.contains(n))
                .cloned()
                .collect();
            record_offers(forge, &kept);
            return Report::NoBatch {
                accepted,
                conflicts,
            };
        }
    };
    match forge.create_candidate_ref(&record.candidate_head) {
        Ok(Claim::Created) => {}
        Ok(Claim::Held) => return Report::Taken,
        Ok(Claim::Unconfirmed) => {
            return Report::Waiting(
                "the candidate branch is at this attempt's commit, but the push that created it \
                 is not confirmed; a later step recovers it"
                    .to_string(),
            )
        }
        Err(e) => {
            return Report::Waiting(format!("the candidate branch could not be created: {e}"))
        }
    }
    open_and_reserve(forge, pass, settings, &record, conflicts, false)
}

/// Open the candidate PR for a pushed `record` and reserve its members. Each
/// part is safe to repeat: an existing PR is adopted, and an existing
/// reservation is left as it is.
fn open_and_reserve(
    forge: &dyn Forge,
    pass: &Pass<'_>,
    settings: &Settings,
    record: &BatchRecord,
    conflicts: Vec<u32>,
    recovered: bool,
) -> Report {
    let body = ledger::candidate_body(record, pass.default_branch);
    let opened = forge.open_candidate(&ledger::candidate_title(record), &body);
    // The answer can be lost after the PR was created, and another step may
    // have opened it first. What the forge lists decides, not the answer.
    let listed = match forge.candidates() {
        Ok(all) => all,
        Err(e) => {
            return Report::Waiting(format!(
                "the candidate PR could not be confirmed ({e}); the branch stays for recovery"
            ))
        }
    };
    let Some(candidate) = listed
        .into_iter()
        .find(|c| c.state == CandidateState::Open && c.head == record.candidate_head)
    else {
        return Report::Waiting(format!(
            "the candidate PR was not opened ({}); the branch stays for recovery",
            opened
                .err()
                .unwrap_or_else(|| "it is not listed".to_string())
        ));
    };
    if !candidate.ours() {
        return Report::Waiting(format!(
            "#{} is open on the candidate branch but was not opened by a trusted author",
            candidate.number
        ));
    }
    match maintain(forge, pass, settings, &candidate, Some(&record.candidate_head)) {
        Report::InFlight { candidate, id, .. } => Report::Published {
            candidate,
            id,
            members: record.members.iter().map(|m| m.number).collect(),
            conflicts,
            recovered,
        },
        other => other,
    }
}

/// The base a standing batch must still sit on (§6). `Rejected` is a confirmed
/// move.
fn live_base(forge: &dyn Forge, pass: &Pass<'_>, record: &BatchRecord) -> Result<String, Refusal> {
    let route = pass.route.clone().map_err(|why| {
        Refusal::Unavailable(format!("the base cannot be checked without a route: {why}"))
    })?;
    let tip = forge
        .default_tip()
        .map_err(|e| Refusal::Unavailable(format!("the default branch could not be read: {e}")))?;
    match route {
        Route::Direct if tip == record.base => Ok(tip),
        Route::Direct => Err(Refusal::Rejected(format!(
            "the default branch moved from {} to {tip}",
            record.base
        ))),
        Route::Queue => {
            let ancestor = Isolated::open(pass.git_bin, pass.root)
                .and_then(|repo| repo.is_ancestor(&record.base, &tip))
                .map_err(Refusal::Unavailable)?;
            if ancestor {
                Ok(record.base.clone())
            } else {
                Err(Refusal::Rejected(format!(
                    "the recorded base {} is no longer an ancestor of the default branch",
                    record.base
                )))
            }
        }
    }
}

/// Check a standing candidate against fresh evidence, reserve any member not
/// reserved yet, and abort on a confirmed change. Unknown evidence waits.
fn maintain(
    forge: &dyn Forge,
    pass: &Pass<'_>,
    settings: &Settings,
    candidate: &Candidate,
    ref_head: Option<&str>,
) -> Report {
    // A hold on the candidate itself: nothing lands, nothing is cleaned up,
    // and the age bound does not apply.
    if candidate.held() {
        return Report::CandidateHeld {
            candidate: candidate.number,
        };
    }
    let record = ledger::parse_record(&candidate.body);
    let too_old = candidate
        .created_at
        .is_some_and(|at| pass.now - at > Duration::hours(i64::from(settings.max_age_hours)));
    let Some(record) = record else {
        // Nothing to verify, reserve or release from. It waits, up to the bound.
        if !settings.enabled {
            return abort(forge, candidate, None, ref_head, &Cause::Disabled);
        }
        if too_old {
            return abort(forge, candidate, None, ref_head, &Cause::Age);
        }
        return Report::Waiting(format!(
            "candidate #{} carries no readable batch record",
            candidate.number
        ));
    };
    let end = |cause: Cause| abort(forge, candidate, Some(&record), ref_head, &cause);
    if !settings.enabled {
        return end(Cause::Disabled);
    }
    let moved = match ref_head {
        None => Some("the candidate branch is gone".to_string()),
        Some(head) if head != record.candidate_head || candidate.head != record.candidate_head => {
            Some(format!(
                "the candidate head is {head}, not the recorded {}",
                record.candidate_head
            ))
        }
        Some(_) if candidate.base_ref != pass.default_branch => {
            Some(format!("the candidate now targets `{}`", candidate.base_ref))
        }
        Some(_) => None,
    };
    if let Some(why) = moved {
        return end(Cause::CandidateMoved(why));
    }
    if candidate.has("loom:changes-requested") {
        return end(Cause::CandidateRejected);
    }
    if too_old {
        return end(Cause::Age);
    }

    let numbers: Vec<u32> = record.members.iter().map(|m| m.number).collect();
    let mut reserved: Vec<u32> = Vec::new();
    // Round one verifies and reserves. If it reserved anything, round two
    // re-reads every member: a push or a claim that landed between the read
    // and the reservation must end the attempt (ADR-0023 §3, same here).
    for round in 0..2 {
        if let Err(e) = forge.fetch(&numbers) {
            log::warn!("merge batch: fetch before verification failed: {e}");
        }
        let base = match live_base(forge, pass, &record) {
            Ok(base) => base,
            Err(Refusal::Rejected(why)) => return end(Cause::BaseMoved(why)),
            Err(Refusal::Unavailable(why)) => return Report::Waiting(why),
        };
        let facts: Vec<PrFacts> = record
            .members
            .iter()
            .map(|m| vouched(forge.facts(m.number), &m.head))
            .collect();
        let live = Live {
            base: &base,
            candidate_head: &candidate.head,
            default_branch: pass.default_branch,
        };
        // Whose hold each member carries is read first, so a reservation that
        // stopped being this batch's ends the attempt under its own name.
        let mut unknown = None;
        let mut missing: Vec<&Member> = Vec::new();
        let mut bare = None;
        for (member, facts) in record.members.iter().zip(&facts) {
            let (Some(pull), Some(trusted)) = (&facts.pull, trusted_bodies(facts)) else {
                unknown.get_or_insert(format!("#{} could not be read", member.number));
                continue;
            };
            let expected = ledger::reservation(candidate.number, &record, member);
            // An individual merge claims the PR first and reads its labels
            // last, and this writes the reservation first and reads the claim
            // last. So whichever came second sees the other: the merge gate
            // refuses a reserved member, and a claim seen here, before or
            // right after the write, ends the attempt. A claim taken later on
            // a standing member is the merge gate's to refuse.
            let unprotected = reserved.contains(&member.number)
                || !pull.labels.iter().any(|l| l.trim() == labels::SEQUENCED);
            if unprotected {
                match facts.merge_claimed {
                    Some(false) => {}
                    Some(true) => {
                        return end(Cause::Member(format!(
                            "another merge step holds #{}'s claim",
                            member.number
                        )))
                    }
                    None => {
                        unknown.get_or_insert(format!(
                            "#{}'s merge claim could not be read",
                            member.number
                        ));
                    }
                }
            }
            match ledger::reservation_state(&pull.labels, &trusted, &expected) {
                ledger::Reservation::Live => {}
                ledger::Reservation::Missing => {
                    let held = pull.labels.iter().any(|l| l.trim() == labels::SEQUENCED);
                    if held && sequence::parse_live(&trusted).is_none() {
                        bare.get_or_insert(member.number);
                    }
                    missing.push(member);
                }
                ledger::Reservation::Lost => return end(Cause::ReservationLost(member.number)),
            }
        }
        match verify::verify(pass.git_bin, pass.root, &record, &live, &facts) {
            Ok(()) => {}
            Err(Refusal::Rejected(why)) => {
                // A label with no marker cannot be proven to be this batch's,
                // so it is left in place, and said, rather than removed.
                let why = match bare {
                    Some(n) => format!(
                        "{why}. #{n} carries `{}` with no marker saying whose hold it is. This \
                         batch writes its marker before the label, so the label is not its own \
                         and was left in place",
                        labels::SEQUENCED
                    ),
                    None => why,
                };
                return end(Cause::Member(why));
            }
            Err(Refusal::Unavailable(why)) => {
                unknown.get_or_insert(why);
            }
        }
        // Unknown is not permission: nothing is written on partial evidence.
        if let Some(why) = unknown {
            return Report::Waiting(format!(
                "candidate #{} stands, but its evidence is incomplete: {why}",
                candidate.number
            ));
        }
        if missing.is_empty() {
            break;
        }
        if round == 1 {
            return Report::Waiting(format!(
                "candidate #{}: a reservation written by this step is not readable yet",
                candidate.number
            ));
        }
        for member in missing {
            if let Err(e) = reserve(forge, candidate.number, &record, member) {
                return Report::Waiting(format!(
                    "candidate #{}: reserving #{} failed ({e}); the next step continues",
                    candidate.number, member.number
                ));
            }
            reserved.push(member.number);
        }
    }
    Report::InFlight {
        candidate: candidate.number,
        id: record.id.clone(),
        reserved: reserved.len(),
    }
}

/// Reserve one member: the marker that says whose hold it is, then the label,
/// which is the hold. The caller has just read the member without the label.
///
/// In this order nothing ever has to be taken back. A label is added only
/// while the live plan on the thread is this batch's, so a label with no
/// marker, or under another plan's marker, was put there by somebody else and
/// is never removed here. A marker whose label did not follow holds nothing:
/// the next step reads it as a lost reservation and ends the attempt, which
/// writes its tombstone.
fn reserve(
    forge: &dyn Forge,
    candidate: u32,
    record: &BatchRecord,
    member: &Member,
) -> Result<(), String> {
    let marker = ledger::reservation(candidate, record, member);
    let posted = forge.comment(member.number, &ledger::reservation_comment(&marker));
    // The marker's answer can be lost after it was posted, and another plan
    // may have been written since the caller read the thread.
    let trusted = forge.trusted_comments(member.number)?;
    match (sequence::parse_live(&trusted), posted) {
        (Some(live), _) if live == marker => {}
        (Some(live), _) => {
            return Err(format!("the plan `{}` was written there first", live.plan));
        }
        // Posted, and not listed yet.
        (None, Ok(())) => {}
        (None, Err(e)) => return Err(e),
    }
    let add = || forge.edit_labels(member.number, &[labels::SEQUENCED], &[]);
    // Adding a label that is already there changes nothing, so one lost or
    // failed answer is asked again.
    add().or_else(|_| add())
}

/// Withdraw an attempt, in §8's order: close the candidate, release only this
/// batch's reservations, then delete the branch if it is still at `ref_head`.
/// Safe to repeat: each part first reads whether it is still needed, and the
/// branch goes last so a repeat can find what is left.
fn abort(
    forge: &dyn Forge,
    candidate: &Candidate,
    record: Option<&BatchRecord>,
    ref_head: Option<&str>,
    cause: &Cause,
) -> Report {
    let id = record.map_or_else(|| "unknown".to_string(), |r| r.id.clone());
    let report = |pending: Option<String>| Report::Aborted {
        candidate: candidate.number,
        id: id.clone(),
        cause: cause.token(),
        pending,
    };
    if candidate.state == CandidateState::Open {
        let closed = forge
            .trusted_comments(candidate.number)
            .and_then(|trusted| {
                if ledger::abort_recorded(&trusted, &id) {
                    Ok(())
                } else {
                    let note = ledger::abort_comment(&id, cause.token(), &cause.detail());
                    forge.comment(candidate.number, &note)
                }
            })
            .and_then(|()| forge.close_candidate(candidate.number));
        if let Err(e) = closed {
            // Nothing is released while the candidate may still be open.
            return report(Some(format!("closing the candidate failed: {e}")));
        }
    }
    let mut pending = None;
    for member in record.map_or(&[][..], |r| &r.members[..]) {
        let Some(record) = record else { break };
        if let Err(e) = release(forge, candidate.number, record, member, cause) {
            pending.get_or_insert(format!("releasing #{} failed: {e}", member.number));
        }
    }
    if pending.is_none() {
        if let Some(head) = ref_head {
            match forge.delete_candidate_ref(head) {
                Ok(true) => {}
                Ok(false) => {
                    pending = Some(
                        "the candidate branch moved during cleanup and was left in place"
                            .to_string(),
                    );
                }
                Err(e) => pending = Some(format!("deleting the candidate branch failed: {e}")),
            }
        }
    }
    report(pending)
}

/// Release one member's reservation if it is still this batch's own. Another
/// attempt's hold, a human's hold and a reservation that already ended are
/// left exactly as they are, and so are the member's approval and labels.
fn release(
    forge: &dyn Forge,
    candidate: u32,
    record: &BatchRecord,
    member: &Member,
    cause: &Cause,
) -> Result<bool, String> {
    let facts = forge.facts(member.number);
    let (Some(pull), Some(trusted)) = (&facts.pull, trusted_bodies(&facts)) else {
        return Err("its labels or comments could not be read".to_string());
    };
    let expected = ledger::reservation(candidate, record, member);
    if sequence::parse_live(&trusted).as_ref() != Some(&expected) {
        return Ok(false);
    }
    // The label is the hold, so it comes off first. If it cannot, the
    // reservation is still live and no tombstone says otherwise.
    if pull.labels.iter().any(|l| l.trim() == labels::SEQUENCED) {
        forge.edit_labels(member.number, &[], &[labels::SEQUENCED])?;
    }
    forge.comment(member.number, &ledger::release_comment(&record.id, cause.token()))?;
    Ok(true)
}

/// Read a record back from the candidate chain itself: from `head`, one
/// construction merge commit per member along first parents, down to the
/// first commit that is not one. Only a shape to verify, never a claim.
fn record_from_chain(repo: &Isolated, head: &str) -> Option<BatchRecord> {
    let mut members = Vec::new();
    let mut at = head.to_string();
    while members.len() <= MAX_MEMBERS_CEILING {
        let commit = repo.read_commit(&at).ok()?;
        let number = commit
            .message
            .lines()
            .next()
            .and_then(|subject| subject.strip_prefix(MERGE_SUBJECT_PREFIX))
            .and_then(|rest| rest.strip_suffix(MERGE_SUBJECT_SUFFIX))
            .and_then(|n| n.parse::<u32>().ok());
        let (Some(number), Ok([first, second])) = (number, <[String; 2]>::try_from(commit.parents))
        else {
            break;
        };
        members.push(Member {
            number,
            head: second,
            merge_commit: at,
            tree: commit.tree,
        });
        at = first;
    }
    members.reverse();
    (members.len() >= 2).then(|| BatchRecord {
        id: batch_id(&at, members.iter().map(|m| (m.number, m.head.as_str()))),
        base: at,
        candidate_head: head.to_string(),
        members,
    })
}

/// A candidate branch with no PR: an attempt that stopped between the push and
/// the PR. This pass finishes it if it can verify the very same attempt;
/// otherwise the branch waits, and is deleted once it is 30 minutes old.
fn orphan(
    forge: &dyn Forge,
    pass: &Pass<'_>,
    settings: &Settings,
    head: &str,
    history: &[Candidate],
) -> Report {
    let passed = match all_offered(forge, pass) {
        Ok(passed) => passed,
        Err(e) => return Report::Waiting(e),
    };
    let numbers: Vec<u32> = passed.iter().map(|(n, _)| *n).collect();
    if let Err(e) = forge.fetch(&numbers) {
        log::warn!("merge batch: fetch before orphan recovery failed: {e}");
    }
    let repo = match Isolated::open(pass.git_bin, pass.root) {
        Ok(repo) => repo,
        Err(e) => return Report::Waiting(format!("the object store could not be opened: {e}")),
    };
    let commit = match repo.read_commit(head) {
        Ok(commit) => commit,
        Err(e) => {
            return Report::Waiting(format!(
                "the candidate branch has no PR and its head is not readable: {e}"
            ))
        }
    };
    let Some(age) = commit.committed_at.map(|at| pass.now.timestamp() - at) else {
        return Report::Waiting("the candidate branch has no PR and no readable age".to_string());
    };
    // Its publisher may be about to open the PR: two steps must not finish the
    // same attempt at once.
    if age < RECOVER_AFTER_MINUTES * 60 {
        return Report::Waiting(format!(
            "the candidate branch has no PR yet; another step may finish it once it is \
             {RECOVER_AFTER_MINUTES} minutes old"
        ));
    }
    let rejected = match rejected_pins(forge, history, &passed) {
        Ok(rejected) => rejected,
        Err(e) => return Report::Waiting(e),
    };
    if settings.enabled && pass.route.is_ok() {
        let adoptable = record_from_chain(&repo, head).filter(|record| {
            let again = record
                .members
                .iter()
                .any(|m| rejected.contains(&(m.number, m.head.clone())));
            let bounds = check_bounds(&repo, &settings.bounds, record);
            if let Err(why) = &bounds {
                log::info!("merge batch: the unpublished attempt is not adopted: {why}");
            }
            !again && bounds.is_ok()
        });
        if let Some(record) = adoptable {
            let facts = offered(forge, &passed);
            let verified = live_base(forge, pass, &record).and_then(|base| {
                let live = Live {
                    base: &base,
                    candidate_head: head,
                    default_branch: pass.default_branch,
                };
                verify::verify(pass.git_bin, pass.root, &record, &live, &facts)
            });
            if verified.is_ok() {
                return open_and_reserve(forge, pass, settings, &record, Vec::new(), true);
            }
        }
    }
    if age < ORPHAN_MINUTES * 60 {
        return Report::Waiting(format!(
            "the candidate branch has no PR yet; it is deleted once it is {ORPHAN_MINUTES} \
             minutes old"
        ));
    }
    // Confirm with a second read that it is still the same PR-less branch.
    match read_slot(forge) {
        Ok(Slot::Orphan { head: again, .. }) if again == head => {}
        Ok(_) => return Report::Waiting("the candidate branch changed during cleanup".to_string()),
        Err(e) => return Report::Waiting(e),
    }
    match forge.delete_candidate_ref(head) {
        Ok(true) => Report::OrphanRemoved {
            head: head.to_string(),
        },
        Ok(false) => Report::Waiting(
            "the candidate branch moved during cleanup and was left in place".to_string(),
        ),
        Err(e) => Report::Waiting(format!("deleting the orphaned candidate branch failed: {e}")),
    }
}

/// Send each member that conflicts with the base on its own to the approved-PR
/// repair route (§5), after re-reading that it still stands approved at the
/// head the conflict was computed for. A PR whose head moved, whose approval
/// changed or that could not be read is left untouched. Conflicts with earlier
/// members and unavailable objects never reach here.
fn hand_off_conflicts(forge: &dyn Forge, pass: &Pass<'_>, skipped: &[Skipped]) -> Vec<u32> {
    let mut routed = Vec::new();
    for skip in skipped {
        let (SkipReason::BaseConflict { base }, Some(head)) = (&skip.reason, &skip.head) else {
            continue;
        };
        let mut fresh = vouched(forge.facts(skip.number), head);
        // The conflict was computed here from the two commits; the forge's own
        // lazily computed flag may already agree, and must not veto the route.
        if let Some(criteria) = fresh.criteria.as_mut() {
            criteria.mergeable = Some(true);
        }
        if eligibility::check(&fresh, pass.default_branch, None).as_deref() != Ok(head.as_str()) {
            continue;
        }
        match forge.route_base_conflict(skip.number, head, base) {
            Ok(()) => routed.push(skip.number),
            Err(e) => log::warn!(
                "merge batch: routing #{}'s base conflict to repair failed: {e}",
                skip.number
            ),
        }
    }
    routed
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
