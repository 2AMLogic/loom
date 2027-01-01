//! Merge-batch preparation and graph verification (#17953; contract ADR-0029
//! §§1-6, 8 and 11).
//!
//! A batch merges several individually approved PRs into one **candidate**
//! commit chain, one mechanical merge commit per member. This module chooses the
//! members and builds the chain ([`prepare`]), and checks a recorded chain
//! against git objects and current member evidence ([`verify::verify`]).
//!
//! Neither of those publishes anything, writes a label, ref or comment, or
//! grants **authority to land**: the candidate needs its own Judge verdict on
//! its exact head and its own CI (ADR-0029 §1). Publication, reservation,
//! recovery and abort are [`publish`] (#17954), behind the
//! `champion.mergeBatch` settings in [`config`]. Landing is #17955, and
//! batching stays off until an operator rules otherwise (§7).
//!
//! It is separate from [`super::consolidate`] (ADR-0023), which combines a
//! related group on purpose and aborts it on any conflict. A batch needs no
//! overlap or rationale, and skips the member that conflicts.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::priority_pick::Level;

pub mod config;
pub mod eligibility;
pub mod gh_forge;
mod git;
pub mod ledger;
pub mod live_criteria;
pub mod publish;
pub mod remote;
pub mod verify;

pub use eligibility::{Ineligible, PrFacts};
use git::{Isolated, Merge};

/// The candidate branch namespace; the one candidate per repository is
/// `loom/batch/<default-branch>` (§8).
pub const BRANCH_NAMESPACE: &str = "loom/batch";

/// The one candidate branch of a repository whose default branch is
/// `default_branch` (§8). Its atomic creation is the cross-host claim.
#[must_use]
pub fn candidate_branch(default_branch: &str) -> String {
    format!("{BRANCH_NAMESPACE}/{default_branch}")
}

/// Whether `head_ref` is a batch candidate branch. Every merge path and every
/// pass that must leave candidates alone asks this, so the answer is durable:
/// it comes from the PR's head branch, not from anything a daemon remembers.
#[must_use]
pub fn is_candidate_branch(head_ref: &str) -> bool {
    head_ref
        .strip_prefix(BRANCH_NAMESPACE)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|branch| !branch.is_empty())
}

/// The most members any configuration may ask for (§3).
pub const MAX_MEMBERS_CEILING: usize = 50;

/// The resolved `champion.mergeBatch` size bounds (§3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub min_members: usize,
    pub max_members: usize,
    /// Added plus deleted lines of the combined diff.
    pub max_diff_lines: u64,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            min_members: 3,
            max_members: 8,
            max_diff_lines: 1500,
        }
    }
}

impl Bounds {
    /// # Errors
    ///
    /// A batch of fewer than two, a minimum above the maximum, a maximum above
    /// [`MAX_MEMBERS_CEILING`], or no diff lines at all. Nothing is clamped.
    pub fn validate(&self) -> Result<(), String> {
        let ok = 2 <= self.min_members
            && self.min_members <= self.max_members
            && self.max_members <= MAX_MEMBERS_CEILING
            && self.max_diff_lines > 0;
        ok.then_some(()).ok_or_else(|| {
            format!(
                "invalid merge-batch bounds: need 2 <= minMembers ({}) <= maxMembers ({}) <= \
                 {MAX_MEMBERS_CEILING} and maxDiffLines ({}) > 0",
                self.min_members, self.max_members, self.max_diff_lines
            )
        })
    }
}

/// Who authors the construction merge commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

/// What [`prepare`] works from.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    /// The default branch tip, read fresh.
    pub base: &'a str,
    pub default_branch: &'a str,
    pub bounds: Bounds,
    pub identity: Identity,
    /// Current facts for every PR that might be a member, in any order.
    pub candidates: &'a [PrFacts],
}

/// One accepted member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub number: u32,
    /// The pinned head: the merge commit's second parent.
    pub head: String,
    pub merge_commit: String,
    /// The mechanical merge of `merge_commit`'s two parents.
    pub tree: String,
}

/// The §6 record of a batch. A reader treats it as a claim and checks it with
/// [`verify::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchRecord {
    /// [`batch_id`] of the base and the members' pins.
    pub id: String,
    pub base: String,
    pub candidate_head: String,
    /// In construction order.
    pub members: Vec<Member>,
}

/// Why a PR is not in the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Ineligible(Ineligible),
    /// The batch already has `maxMembers`.
    MemberBound,
    /// Adding it would make the combined diff this long.
    DiffBound {
        lines: u64,
    },
    /// The combined diff would change this workflow.
    WorkflowInDiff(String),
    /// The head is already in the base or in an earlier member, so it cannot
    /// have a merge commit of its own.
    AlreadyContained,
    /// The member alone conflicts with `base`: it goes to the approved-PR
    /// conflict route ([`crate::claim_reconciliation::review_conflict`]).
    BaseConflict {
        base: String,
    },
    /// Clean against the base, conflicting with earlier members: left for a
    /// later batch, with no label or verdict change.
    BatchConflict,
    /// A missing object or a failed git command. Not a conflict.
    Unavailable(String),
}

/// One PR left out, with the head it was judged at when there was one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub number: u32,
    pub head: Option<String>,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Prepared(BatchRecord),
    /// Fewer than `minMembers` fit: there is no candidate.
    BelowMinimum {
        accepted: Vec<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preparation {
    pub outcome: Outcome,
    /// In selection order. Base conflicts are reported even with no batch.
    pub skipped: Vec<Skipped>,
}

/// `batch-` + 8 hex of SHA-256 over the base SHA and the ordered `number:head`
/// pins (§6). Order matters: it is part of what was built.
#[must_use]
pub fn batch_id<'a>(base: &str, pins: impl IntoIterator<Item = (u32, &'a str)>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{base}\n").as_bytes());
    for (number, head) in pins {
        hasher.update(format!("{number}:{head}\n").as_bytes());
    }
    format!("batch-{}", &hex::encode(hasher.finalize())[..8])
}

/// §4 order: `loom:very-important`, `loom:important`, neither, then PR number.
fn selection_order(candidates: &[PrFacts]) -> Vec<&PrFacts> {
    let mut ordered: Vec<&PrFacts> = candidates.iter().collect();
    ordered.sort_by_key(|p| {
        let level = p
            .pull
            .as_ref()
            .map_or(Level::Default, |pull| Level::of(&pull.labels));
        (Reverse(level), p.number)
    });
    ordered
}

/// Select members and build the candidate chain off `req.base`, writing objects
/// (never refs) into the repository at `root`.
///
/// # Errors
///
/// Nothing was prepared: invalid bounds, a PR listed twice, or a base or
/// repository that cannot be read.
pub fn prepare(git_bin: &str, root: &Path, req: &Request<'_>) -> Result<Preparation, String> {
    req.bounds.validate()?;
    let mut numbers = BTreeSet::new();
    if let Some(twice) = req.candidates.iter().find(|p| !numbers.insert(p.number)) {
        return Err(format!("PR #{} is listed twice", twice.number));
    }
    let repo = Isolated::open(git_bin, root)?;
    repo.require_commit(req.base)
        .map_err(|e| format!("the base cannot be read: {e}"))?;

    let mut members: Vec<Member> = Vec::new();
    let mut skipped = Vec::new();
    for facts in selection_order(req.candidates) {
        let number = facts.number;
        let head = match eligibility::check(facts, req.default_branch, None) {
            Ok(head) => head,
            Err(why) => {
                skipped.push(Skipped {
                    number,
                    head: facts.pull.as_ref().map(|p| p.head.clone()),
                    reason: SkipReason::Ineligible(why),
                });
                continue;
            }
        };
        match admit(&repo, req, &members, number, &head) {
            Ok(member) => members.push(member),
            Err(reason) => skipped.push(Skipped {
                number,
                head: Some(head),
                reason,
            }),
        }
    }

    let outcome = match members.last() {
        Some(last) if members.len() >= req.bounds.min_members => Outcome::Prepared(BatchRecord {
            id: batch_id(req.base, members.iter().map(|m| (m.number, m.head.as_str()))),
            base: req.base.to_string(),
            candidate_head: last.merge_commit.clone(),
            members,
        }),
        _ => Outcome::BelowMinimum {
            accepted: members.iter().map(|m| m.number).collect(),
        },
    };
    Ok(Preparation { outcome, skipped })
}

/// Try to add one eligible head on top of `members`. A refusal leaves the chain
/// exactly as it was: the commit is written only once everything passed.
fn admit(
    repo: &Isolated,
    req: &Request<'_>,
    members: &[Member],
    number: u32,
    head: &str,
) -> Result<Member, SkipReason> {
    let unavailable = SkipReason::Unavailable;
    repo.require_commit(head).map_err(unavailable)?;
    // The member alone first: only this makes a conflict the member's own (§5).
    match repo.merge(req.base, head) {
        Merge::Clean(_) => {}
        Merge::Conflict => {
            return Err(SkipReason::BaseConflict {
                base: req.base.to_string(),
            })
        }
        Merge::Unavailable(e) => return Err(unavailable(e)),
    }
    if members.len() >= req.bounds.max_members {
        return Err(SkipReason::MemberBound);
    }
    let tip = members.last().map_or(req.base, |m| &m.merge_commit);
    if repo.is_ancestor(head, tip).map_err(unavailable)? {
        return Err(SkipReason::AlreadyContained);
    }
    let tree = match repo.merge(tip, head) {
        Merge::Clean(tree) => tree,
        Merge::Conflict => return Err(SkipReason::BatchConflict),
        Merge::Unavailable(e) => return Err(unavailable(e)),
    };
    let paths = repo.changed_paths(req.base, &tree).map_err(unavailable)?;
    if let Some(path) = paths.into_iter().find(|p| eligibility::is_workflow_path(p)) {
        return Err(SkipReason::WorkflowInDiff(path));
    }
    let lines = repo.changed_lines(req.base, &tree).map_err(unavailable)?;
    if lines > req.bounds.max_diff_lines {
        return Err(SkipReason::DiffBound { lines });
    }
    // No closing keywords: issues are reconciled after landing (§9).
    let message = format!("Merge PR #{number} into a merge batch\n\nMember head {head}.");
    let merge_commit = repo
        .commit_tree(&tree, [tip, head], &message, &req.identity)
        .map_err(unavailable)?;
    Ok(Member {
        number,
        head: head.to_string(),
        merge_commit,
        tree,
    })
}

#[cfg(test)]
mod tests;
