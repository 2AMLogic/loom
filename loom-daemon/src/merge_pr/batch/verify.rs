//! Independent verification of a recorded batch (ADR-0029 §§5-6), for the
//! candidate's review and its landing.
//!
//! The record is a claim. Everything it says is recomputed from git objects and
//! checked against facts read now. Success is **not** permission to land: the
//! candidate's Judge verdict, its CI, the reservations and the rest of §6 are
//! the landing gate's (#17955).

use std::collections::BTreeSet;
use std::path::Path;

use super::eligibility::{self, Ineligible, PrFacts};
use super::git::{is_oid, Isolated, Merge};
use super::{batch_id, BatchRecord, MAX_MEMBERS_CEILING};

/// Why a batch did not verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A confirmed change or a wrong claim: the batch is to be aborted.
    Rejected(String),
    /// A fact or object is missing: nothing lands, and nothing is concluded.
    Unavailable(String),
}

use Refusal::{Rejected, Unavailable};

/// What the caller read now, to hold the record against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Live<'a> {
    /// The base the batch must sit on: the live tip on the direct route, or
    /// the recorded base on the queue route once it is confirmed to still be an
    /// ancestor of the tip.
    pub base: &'a str,
    /// The candidate branch's head.
    pub candidate_head: &'a str,
    pub default_branch: &'a str,
}

/// Verify `claim` against the objects in `root` and the members' current facts.
/// A confirmed rejection is reported ahead of anything merely unavailable.
///
/// # Errors
///
/// See [`Refusal`].
pub fn verify(
    git_bin: &str,
    root: &Path,
    claim: &BatchRecord,
    live: &Live<'_>,
    facts: &[PrFacts],
) -> Result<(), Refusal> {
    check_claim(claim, live)?;
    let graph = Isolated::open(git_bin, root)
        .map_err(Unavailable)
        .and_then(|repo| check_graph(&repo, claim));
    let members = check_members(claim, live, facts);
    match (graph, members) {
        (Err(e @ Rejected(_)), _) | (_, Err(e @ Rejected(_))) => Err(e),
        (graph, members) => graph.and(members),
    }
}

/// The record is well formed, is its own identity, and is about what is live.
fn check_claim(claim: &BatchRecord, live: &Live<'_>) -> Result<(), Refusal> {
    let reject = |why: &str| Err(Rejected(why.to_string()));
    if !(2..=MAX_MEMBERS_CEILING).contains(&claim.members.len()) {
        return reject("the record's member count is out of range");
    }
    let oids = [&claim.base, &claim.candidate_head].into_iter().chain(
        claim
            .members
            .iter()
            .flat_map(|m| [&m.head, &m.merge_commit, &m.tree]),
    );
    if !oids.into_iter().all(|o| is_oid(o)) {
        return reject("the record holds something that is not an object name");
    }
    let mut numbers = BTreeSet::new();
    if !claim.members.iter().all(|m| numbers.insert(m.number)) {
        return reject("the record lists a PR twice");
    }
    let pins = claim.members.iter().map(|m| (m.number, m.head.as_str()));
    if claim.id != batch_id(&claim.base, pins) {
        return reject("the batch id does not match the base and pins");
    }
    if claim.base != live.base {
        return reject("the batch was built on another base");
    }
    if claim.candidate_head != live.candidate_head {
        return reject("the candidate head moved");
    }
    Ok(())
}

/// From the candidate head, the first-parent chain back to the base is exactly
/// one merge commit per member, each the mechanical merge of its parents.
fn check_graph(repo: &Isolated, claim: &BatchRecord) -> Result<(), Refusal> {
    let mut at = claim.candidate_head.clone();
    let mut parents = Vec::with_capacity(claim.members.len());
    for member in claim.members.iter().rev() {
        let number = member.number;
        if at != member.merge_commit {
            return Err(Rejected(format!(
                "the chain holds {at} where #{number}'s merge commit belongs"
            )));
        }
        let commit = repo.read_commit(&at).map_err(Unavailable)?;
        let [first, second] = <[String; 2]>::try_from(commit.parents).map_err(|p| {
            Rejected(format!("#{number}'s merge commit has {} parents, not 2", p.len()))
        })?;
        if second != member.head {
            return Err(Rejected(format!("#{number}'s second parent is not its recorded head")));
        }
        if commit.tree != member.tree {
            return Err(Rejected(format!("#{number}'s tree is not the recorded tree")));
        }
        at.clone_from(&first);
        parents.push(first);
    }
    if at != claim.base {
        return Err(Rejected("the chain does not end at the base".to_string()));
    }

    for (member, previous) in claim.members.iter().zip(parents.iter().rev()) {
        let number = member.number;
        if repo
            .is_ancestor(&member.head, previous)
            .map_err(Unavailable)?
        {
            return Err(Rejected(format!("#{number}'s head was already in the chain")));
        }
        match repo.merge(previous, &member.head) {
            Merge::Clean(tree) if tree == member.tree => {}
            Merge::Clean(_) => {
                return Err(Rejected(format!(
                    "#{number}'s tree is not the mechanical merge of its parents"
                )))
            }
            Merge::Conflict => {
                return Err(Rejected(format!(
                    "#{number}'s parents conflict: its tree was made by hand"
                )))
            }
            Merge::Unavailable(e) => return Err(Unavailable(e)),
        }
    }

    let paths = repo
        .changed_paths(&claim.base, &claim.candidate_head)
        .map_err(Unavailable)?;
    match paths.iter().find(|p| eligibility::is_workflow_path(p)) {
        Some(path) => Err(Rejected(format!("the candidate changes a workflow: `{path}`"))),
        None => Ok(()),
    }
}

/// Every member still stands at its pin, approved and passing every §4 rule.
fn check_members(claim: &BatchRecord, live: &Live<'_>, facts: &[PrFacts]) -> Result<(), Refusal> {
    let mut unavailable = None;
    for member in &claim.members {
        let number = member.number;
        let mut found = facts.iter().filter(|f| f.number == number);
        let (Some(current), None) = (found.next(), found.next()) else {
            unavailable.get_or_insert(format!("no single set of current facts for #{number}"));
            continue;
        };
        if current.pull.as_ref().is_some_and(|p| p.head != member.head) {
            return Err(Rejected(format!("#{number}'s head moved")));
        }
        match eligibility::check(current, live.default_branch, Some(&claim.id)) {
            Ok(_) => {}
            Err(Ineligible::Excluded(why)) => return Err(Rejected(format!("#{number}: {why}"))),
            Err(Ineligible::Unknown(why)) => {
                unavailable.get_or_insert(format!("#{number}: {why}"));
            }
        }
    }
    unavailable.map_or(Ok(()), |why| Err(Unavailable(why)))
}
