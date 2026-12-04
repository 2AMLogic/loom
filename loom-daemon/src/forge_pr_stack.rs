//! `loom-daemon forge pr-stack <PR> [--repo OWNER/REPO]` and `forge pr-stack
//! --roots` (#15970): the read-only resolver for a stack of open PRs.
//!
//! # Why this exists
//!
//! A chain of stacked PRs — each targeting the previous member's branch — can
//! hold a repo's work off the default branch indefinitely when its ROOT cannot
//! progress. On 2026-11-29 two repos sat three days in that state (a 12-PR and
//! an 8-PR chain of drafts): Judge approved members whose parents had never
//! been reviewed, Champion held each approved member with a reason nobody
//! could act on (a released hold on a member whose parent is an unmerged
//! draft lands nothing), and nothing owned the root — a draft with no `loom:`
//! label, conflicting with `main`. The fleet reported it as unrelated per-PR
//! facts instead of one blocker with an owner.
//!
//! The landing mechanics already exist (`merge-pr.sh` retargets a child when
//! its parent merges); what was missing is detection and ownership. This verb
//! is the detection: given ANY member, it names the root, how many PRs stand
//! behind it, how far the tip is off the default branch, and what state the
//! root is in. Champion and Guide own the root from there
//! (`champion-pr-merge.md` → "Part 1c", `guide.md` → "Stack Roots").
//!
//! # What a stack is
//!
//! PR `c` is stacked on open PR `p` when `p`'s head branch is `c`'s base
//! branch and both live in this repository. The root is the top of that chain;
//! the members are the root plus every PR transitively stacked on it (a stack
//! may branch: two children of one parent); the tips are the members nothing is
//! stacked on. A PR based on the default branch is a root by definition — a
//! same-repo PR whose head happens to be named like the default branch must
//! not adopt every other PR in the repo. A base no open PR heads (a merged
//! parent, `develop`, `release/*`) also makes the PR a root, so a child whose
//! parent already merged is NOT a stack: it is waiting for a retarget, which
//! is `merge-pr.sh`'s stacked reconcile, not a stranded chain. Where two open
//! PRs head the same branch, the lowest number is the parent, so the answer
//! never depends on listing order.
//!
//! # Lines off the default branch
//!
//! The three-dot compare `<default>...<tip sha>` — what the tip adds that the
//! default branch lacks, the figure `gh pr diff` reports for a tip against
//! `main`. One compare per tip; the heaviest tip is reported (ties break on the
//! lowest number), so every member of a stack reports the same figure. The
//! compare lists at most [`COMPARE_FILE_CAP`] files; at that cap the figure is
//! a lower bound and `files_capped=1` says so.
//!
//! # Fail closed
//!
//! | Exit | stdout | Meaning |
//! |---|---|---|
//! | `0` | one `LOOM-PR-STACK` line per stack | answered: `state=stacked …`, or `state=no-stack` |
//! | [`crate::forge_cmd::EX_FORGE_DECLINED`] (3) | nothing | Gitea — the resolver is GitHub-only |
//! | [`EX_STACK_UNREADABLE`] (5) | nothing | no answer: a forge read failed, the PR is not open, a hop is unresolvable, a cycle, or a stack over [`MAX_MEMBERS`] |
//!
//! An unanswered question is never `no-stack`: a caller must not merge on a
//! `5`. `5` matches `forge pr-congestion`'s `EX_REPORT_FAILED` so the whole
//! `forge` read surface means the same thing.
//!
//! [`resolve`] and [`stacks`] are pure over a listing; [`read_live`] is the IO
//! shell around them, taking the `gh` binary so a test can answer it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::forge_cmd::{detect_forge, gh_bin, ForgeType, EX_FORGE_DECLINED};
use crate::forge_pull_listing::{list_open_pulls_cached_as, pull_state_cached_as, RestPull};
use crate::label_registry::LabelSet;
use crate::work_finder::FROZEN_LABEL;

/// Exit code for "the resolver could not answer" — fail CLOSED.
///
/// `5` so it matches [`crate::forge_pr_congestion::EX_REPORT_FAILED`] and
/// [`crate::forge_check_open_pr::EX_PROBE_FAILED`] on the same `forge`
/// surface: the question was not answered, and a caller must not read that as
/// "no stack". It also stays clear of `3` ([`EX_FORGE_DECLINED`]) and `4`
/// ([`crate::forge_cmd::EX_FORGE_HEAD_MISMATCH`]).
pub const EX_STACK_UNREADABLE: i32 = 5;

/// A stack larger than this is refused, not reported: the walk is bounded, so
/// a malformed graph can never spin, and a 51-member chain is an operator
/// problem either way.
pub const MAX_MEMBERS: usize = 50;

/// Open-PR listing page budget (10 x 100, as the claim-reconciliation passes).
const MAX_PAGES: usize = 10;

/// Every forge read here is recorded against this caller (#9251).
const CALLER: &str = "forge.pr_stack";

/// The first token of every stdout line.
pub const SENTINEL: &str = "LOOM-PR-STACK";

/// GitHub's compare response lists at most this many files.
const COMPARE_FILE_CAP: usize = 300;

const APPROVED_LABEL: &str = "loom:pr";
const CHANGES_REQUESTED_LABEL: &str = "loom:changes-requested";
const MERGE_CONFLICT_LABEL: &str = "loom:merge-conflict";
const REVIEW_REQUESTED_LABEL: &str = "loom:review-requested";
const CLAIM_LABELS: [&str; 3] = ["loom:reviewing", "loom:treating", "loom:ci-failure"];

// ---------------------------------------------------------------------------
// The pure resolver
// ---------------------------------------------------------------------------

/// One resolved stack: its root, every member, and the members nothing is
/// stacked on. Both vectors are ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stack {
    pub root: u32,
    pub members: Vec<u32>,
    pub tips: Vec<u32>,
}

/// Why no stack could be resolved. Each is an answer of "unreadable", never
/// "no stack" (see the module table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    /// The asked PR is not in the open listing.
    UnknownPr,
    /// The asked PR, or a parent on its chain, has no base branch to walk.
    UnknownBase,
    /// A chain loops back on itself.
    Cycle,
    /// A stack has more than [`MAX_MEMBERS`] members.
    LimitExceeded,
}

impl ResolveError {
    /// The `token()` a caller can log; the message is [`ResolveError::explain`].
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::UnknownPr => "unknown-pr",
            Self::UnknownBase => "unknown-base",
            Self::Cycle => "cycle",
            Self::LimitExceeded => "limit-exceeded",
        }
    }

    /// Why there is no answer, as one sentence a caller can print.
    #[must_use]
    pub fn explain(self) -> &'static str {
        match self {
            Self::UnknownPr => "is not an open PR of this repository",
            Self::UnknownBase => "or a parent on its chain has no base branch",
            Self::Cycle => "sits in a stack that loops back on itself",
            Self::LimitExceeded => "sits in a stack over the member limit",
        }
    }
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// The open PR `p` is stacked on: the lowest-numbered open PR in `repo` whose
/// head branch is `p`'s base. `Err` when `p` itself has no base to walk — a
/// PR whose base is unknown is never assumed unstacked. A row that could not
/// be a parent (itself, no head, a fork's head, a head named like the default
/// branch) is simply not one; a PR is never its own parent, so a loop always
/// runs through two PRs and [`walk_up`] reports it as a cycle.
fn parent<'a>(
    p: &'a RestPull,
    pulls: &'a [RestPull],
    default_branch: &str,
    repo: &str,
) -> Result<Option<&'a RestPull>, ResolveError> {
    let Some(base) = non_empty(p.base_ref.as_deref()) else {
        return Err(ResolveError::UnknownBase);
    };
    Ok(pulls
        .iter()
        .filter(|q| {
            q.number != p.number
                && q.state == "open"
                && non_empty(q.head_ref.as_deref()) == Some(base)
                && non_empty(q.head_ref.as_deref()) != Some(default_branch)
                && q.head_repo
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(repo))
        })
        .min_by_key(|q| q.number))
}

/// Open PRs from `start` up to the root, nearest first. A cycle, or a parent
/// with no base of its own, is `Err`: the top of such a chain is unknown.
fn walk_up<'a>(
    start: &'a RestPull,
    pulls: &'a [RestPull],
    default_branch: &str,
    repo: &str,
) -> Result<Vec<&'a RestPull>, ResolveError> {
    let mut path = vec![start];
    let mut seen = HashSet::from([start.number]);
    while let Some(p) = parent(path[path.len() - 1], pulls, default_branch, repo)? {
        if !seen.insert(p.number) {
            return Err(ResolveError::Cycle);
        }
        path.push(p);
    }
    Ok(path)
}

/// The stack rooted at `root`: the root plus every PR transitively stacked on
/// it, found by walking the inverse of [`parent`]. A row with no base of its
/// own cannot be anyone's child and is skipped; a stack over [`MAX_MEMBERS`]
/// members is `Err`.
fn members_of(
    root: &RestPull,
    pulls: &[RestPull],
    default_branch: &str,
    repo: &str,
) -> Result<Stack, ResolveError> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for q in pulls.iter().filter(|q| q.state == "open") {
        if non_empty(q.base_ref.as_deref()).is_none() {
            continue;
        }
        if let Some(p) = parent(q, pulls, default_branch, repo)? {
            children.entry(p.number).or_default().push(q.number);
        }
    }
    let mut members = vec![root.number];
    let mut seen = HashSet::from([root.number]);
    let mut i = 0;
    while i < members.len() {
        for child in children.get(&members[i]).into_iter().flatten() {
            if seen.insert(*child) {
                members.push(*child);
                if members.len() > MAX_MEMBERS {
                    return Err(ResolveError::LimitExceeded);
                }
            }
        }
        i += 1;
    }
    members.sort_unstable();
    let tips = members
        .iter()
        .filter(|m| children.get(m).is_none_or(|kids| kids.is_empty()))
        .copied()
        .collect();
    Ok(Stack {
        root: root.number,
        members,
        tips,
    })
}

/// The stack open PR `pr` belongs to, or `None` when it is a flat PR (nothing
/// stacked on it, it on nothing). Every member of a stack resolves to the
/// same [`Stack`].
pub fn resolve(
    pr: u32,
    pulls: &[RestPull],
    default_branch: &str,
    repo: &str,
) -> Result<Option<Stack>, ResolveError> {
    let Some(start) = pulls.iter().find(|p| p.number == pr && p.state == "open") else {
        return Err(ResolveError::UnknownPr);
    };
    let path = walk_up(start, pulls, default_branch, repo)?;
    let root = path[path.len() - 1];
    let stack = members_of(root, pulls, default_branch, repo)?;
    Ok((stack.members.len() >= 2).then_some(stack))
}

/// Every stack in the listing, ascending by root. A cycle anywhere, or a
/// parent with no base, is `Err` for the whole enumeration: an inventory that
/// may have lost a stack is not an inventory.
pub fn stacks(
    pulls: &[RestPull],
    default_branch: &str,
    repo: &str,
) -> Result<Vec<Stack>, ResolveError> {
    let mut out: BTreeMap<u32, Stack> = BTreeMap::new();
    for p in pulls.iter().filter(|p| p.state == "open") {
        if non_empty(p.base_ref.as_deref()).is_none() {
            continue;
        }
        let path = walk_up(p, pulls, default_branch, repo)?;
        let root = path[path.len() - 1];
        if out.contains_key(&root.number) {
            continue;
        }
        let stack = members_of(root, pulls, default_branch, repo)?;
        if stack.members.len() >= 2 {
            out.insert(root.number, stack);
        }
    }
    Ok(out.into_values().collect())
}

// ---------------------------------------------------------------------------
// The root's state
// ---------------------------------------------------------------------------

/// Who owns the root today. Read from its labels alone, in this precedence:
/// a hard exclusion outranks a hold, a hold outranks a lane, and among lanes
/// the one that moves the PR soonest is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lane {
    /// `loom:frozen`: not now, don't touch — no agent path comments on it.
    Frozen,
    /// Another hard-exclusion label (`external`): needs a maintainer first.
    External,
    /// A hold (`loom:blocked`, `loom:operator`, retired names): someone's
    /// decision is pending; the unblock sweep or the operator owns it.
    Held,
    /// `loom:pr`: approved, Champion merges it.
    Approved,
    /// `loom:changes-requested` (or `loom:merge-conflict`): Doctor's queue.
    ChangesRequested,
    /// `loom:review-requested`: Judge's queue.
    Review,
    /// `loom:reviewing` / `loom:treating` / `loom:ci-failure`: a role holds it.
    Claimed,
    /// No label gives the root an owner: nothing will ever move it.
    #[default]
    Unowned,
}

impl Lane {
    /// The `lane=` token.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::External => "external",
            Self::Held => "held",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes-requested",
            Self::Review => "review",
            Self::Claimed => "claimed",
            Self::Unowned => "unowned",
        }
    }

    /// Whether a role may act on a PR in this lane at all. Hard exclusions are
    /// the one "never": the frozen rule forbids even a comment.
    #[must_use]
    pub fn is_hard_excluded(self) -> bool {
        matches!(self, Self::Frozen | Self::External)
    }
}

fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

fn has_any(labels: &[String], set: &LabelSet) -> bool {
    labels.iter().any(|l| set.contains(&l.as_str()))
}

/// The lane of a PR carrying `labels`.
#[must_use]
pub fn lane(labels: &[String]) -> Lane {
    if has(labels, FROZEN_LABEL) {
        Lane::Frozen
    } else if has_any(labels, &crate::hard_exclusion::HARD_EXCLUSION_LABELS) {
        Lane::External
    } else if has_any(labels, &crate::work_finder::HOLD_NAMES) {
        Lane::Held
    } else if has(labels, APPROVED_LABEL) {
        Lane::Approved
    } else if has(labels, CHANGES_REQUESTED_LABEL) || has(labels, MERGE_CONFLICT_LABEL) {
        Lane::ChangesRequested
    } else if has(labels, REVIEW_REQUESTED_LABEL) {
        Lane::Review
    } else if CLAIM_LABELS.iter().any(|l| has(labels, l)) {
        Lane::Claimed
    } else {
        Lane::Unowned
    }
}

/// Why the root cannot progress, in a fixed order; empty is `ok`. `draft`: it
/// is a draft. `unlabelled`: no label gives it an owner ([`Lane::Unowned`]) —
/// a root carrying only `loom:important` is as unowned as one carrying
/// nothing, since no role's queue reads it. `conflicting`: GitHub reports it
/// unmergeable into its base. An unknown mergeability never reads
/// `conflicting`.
#[must_use]
pub fn cannot_progress(draft: bool, lane: Lane, mergeable: Option<bool>) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if draft {
        reasons.push("draft");
    }
    if lane == Lane::Unowned {
        reasons.push("unlabelled");
    }
    if mergeable == Some(false) {
        reasons.push("conflicting");
    }
    reasons
}

/// Whether a head repository names a fork of `repo`: anything but `repo`
/// itself, including a head GitHub no longer names.
#[must_use]
pub fn is_fork(head_repo: Option<&str>, repo: &str) -> bool {
    head_repo.is_none_or(|r| !r.eq_ignore_ascii_case(repo))
}

fn mergeable_token(mergeable: Option<bool>) -> &'static str {
    match mergeable {
        Some(true) => "MERGEABLE",
        Some(false) => "CONFLICTING",
        None => "UNKNOWN",
    }
}

// ---------------------------------------------------------------------------
// The report and its line
// ---------------------------------------------------------------------------

/// One answered stack (or the `no-stack` answer), everything the line carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// `None` is the `no-stack` answer: only [`Self::pr`] is set.
    pub stack: Option<Stack>,
    /// The PR that was asked about (`None` under `--roots`).
    pub pr: Option<u32>,
    /// The root's head commit — the second key of every once-per-chain marker.
    pub root_head: String,
    /// The root's base branch.
    pub root_base: String,
    /// The root's head branch.
    pub root_branch: String,
    pub draft: bool,
    /// The root's head lives outside this repository (a fork, or a head
    /// GitHub no longer names): no role un-drafts someone else's branch.
    pub fork: bool,
    /// `None` while GitHub is still computing it.
    pub mergeable: Option<bool>,
    pub lane: Lane,
    pub labels: Vec<String>,
    pub additions: u64,
    pub deletions: u64,
    pub files: usize,
    /// The compare hit GitHub's file-list cap: the figures are a lower bound.
    pub files_capped: bool,
    /// The tip the figures were measured at.
    pub tip: u32,
}

impl Report {
    /// `ok`, or the reasons joined with `+` in [`cannot_progress`]'s order.
    /// `no-stack` when there is no stack.
    #[must_use]
    pub fn root_state(&self) -> String {
        if self.stack.is_none() {
            return "no-stack".to_string();
        }
        let reasons = cannot_progress(self.draft, self.lane, self.mergeable);
        if reasons.is_empty() {
            "ok".to_string()
        } else {
            reasons.join("+")
        }
    }

    /// Whether the root cannot progress: the `--roots` filter and the roles'
    /// trigger. A flat PR is never stranded.
    #[must_use]
    pub fn is_stranded(&self) -> bool {
        self.stack.is_some() && self.root_state() != "ok"
    }

    /// The one stdout line: `LOOM-PR-STACK state=…` then space-separated
    /// `key=value` fields. Every value is a single token ([`token`]), so a
    /// shell splits the line on spaces and greps a key.
    #[must_use]
    pub fn line(&self) -> String {
        let Some(stack) = &self.stack else {
            let mut line = format!("{SENTINEL} state=no-stack");
            if let Some(pr) = self.pr {
                line.push_str(&format!(" pr={pr}"));
            }
            return line;
        };
        let labels = if self.labels.is_empty() {
            "-".to_string()
        } else {
            self.labels
                .iter()
                .map(|l| token(l))
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut line = format!("{SENTINEL} state=stacked");
        if let Some(pr) = self.pr {
            line.push_str(&format!(" pr={pr}"));
        }
        line.push_str(&format!(
            " root={} root_head={} root_base={} root_branch={} members={} tips={} tip={} \
             draft={} fork={} mergeable={} lane={} labels={} root_state={} lines=+{}/-{} \
             files={} files_capped={}",
            stack.root,
            token(&self.root_head),
            token(&self.root_base),
            token(&self.root_branch),
            stack.members.len(),
            stack.tips.len(),
            self.tip,
            u8::from(self.draft),
            u8::from(self.fork),
            mergeable_token(self.mergeable),
            self.lane.token(),
            labels,
            self.root_state(),
            self.additions,
            self.deletions,
            self.files,
            u8::from(self.files_capped),
        ));
        line
    }
}

/// One field value, with nothing a shell would split on: every character
/// outside `[A-Za-z0-9._:/+@-]` becomes `_`. Labels and branch names come from
/// the forge, so this is what keeps the line one record.
#[must_use]
pub fn token(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._:/+@-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The IO shell
// ---------------------------------------------------------------------------

/// What to resolve: one PR, or every stranded stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Pr(u32),
    Roots,
}

/// `forge pr-stack` flags. A separate `Args` struct (not inline variant
/// fields) so clap's derived `ForgeAction` parser keeps its stack frame small
/// (#10546).
#[derive(clap::Args, Debug)]
pub struct Args {
    /// The PR to resolve: any member of a stack, or its root.
    #[arg(value_name = "PR", required_unless_present = "roots")]
    pub pr: Option<u32>,

    /// List every stack whose root cannot progress, one line per stack,
    /// instead of resolving one PR.
    #[arg(long, conflicts_with = "pr")]
    pub roots: bool,

    /// `owner/repo` (default: the checkout's origin).
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: Option<String>,
}

#[derive(Deserialize)]
struct Compare {
    files: Vec<CompareFile>,
}

#[derive(Deserialize)]
struct CompareFile {
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
struct RepoView {
    default_branch: String,
}

/// The default branch: `git symbolic-ref refs/remotes/origin/HEAD` when the
/// question is about the checkout's own repo (free, no forge call), else the
/// forge's `default_branch` — an explicit `--repo` may name another repository
/// than the one the checkout is of.
fn default_branch(
    gh_bin: &Path,
    root: &Path,
    slug: &str,
    explicit_repo: bool,
) -> Result<String, String> {
    if !explicit_repo {
        if let Some(name) = crate::worktree_ops::clean::default_branch(root) {
            return Ok(name);
        }
    }
    let body = crate::verdict_equivalence::gh_api_checked(
        "forge.pr_stack_repo_view",
        gh_bin,
        Some(root),
        &format!("repos/{slug}"),
    )?;
    serde_json::from_slice::<RepoView>(&body)
        .map(|v| v.default_branch)
        .map_err(|e| format!("unparseable or incomplete repository response: {e}"))
}

/// `(additions, deletions, files)` of the three-dot compare `default...sha`,
/// or `Err` when it could not be read — never a guessed zero.
fn compare_off_default(
    gh_bin: &Path,
    root: &Path,
    slug: &str,
    default_branch: &str,
    sha: &str,
) -> Result<(u64, u64, usize), String> {
    let path = format!("repos/{slug}/compare/{default_branch}...{sha}");
    let body = crate::verdict_equivalence::gh_api_checked(
        "forge.pr_stack_compare",
        gh_bin,
        Some(root),
        &path,
    )
    .map_err(|e| format!("compare {default_branch}...{sha}: {e}"))?;
    let parsed: Compare = serde_json::from_slice(&body).map_err(|e| {
        format!("compare {default_branch}...{sha}: unparseable or incomplete response: {e}")
    })?;
    let additions = parsed.files.iter().map(|f| f.additions).sum();
    let deletions = parsed.files.iter().map(|f| f.deletions).sum();
    Ok((additions, deletions, parsed.files.len()))
}

fn row(pulls: &[RestPull], number: u32) -> Result<&RestPull, String> {
    pulls
        .iter()
        .find(|p| p.number == number && p.state == "open")
        .ok_or_else(|| format!("#{number} left the open listing between reads"))
}

fn head_sha(pull: &RestPull) -> Result<&str, String> {
    non_empty(pull.head_sha.as_deref())
        .ok_or_else(|| format!("#{} has no head commit", pull.number))
}

/// The root's state for one resolved stack: the listing's row plus one
/// per-PR read. A root that moved between the two is `Err`: its facts would
/// describe different commits. The lines off the default branch are left at
/// zero here ([`measure`]) — `--roots` asks them only of stranded stacks.
fn root_facts(
    gh_bin: &Path,
    root: &Path,
    slug: &str,
    pulls: &[RestPull],
    stack: &Stack,
) -> Result<Report, String> {
    let root_row = row(pulls, stack.root)?;
    let root_head = head_sha(root_row)?.to_string();
    let state = pull_state_cached_as(CALLER, gh_bin, Some(root), Some(slug), stack.root)
        .map_err(|e| format!("read #{} state: {e:#}", stack.root))?;
    if let Some(read_head) = non_empty(state.head_sha.as_deref()) {
        if read_head != root_head {
            return Err(format!(
                "#{} moved between reads ({} then {})",
                stack.root, root_head, read_head
            ));
        }
    }
    Ok(Report {
        stack: Some(stack.clone()),
        pr: None,
        root_head,
        root_base: root_row.base_ref.clone().unwrap_or_default(),
        root_branch: root_row.head_ref.clone().unwrap_or_default(),
        draft: root_row.draft,
        fork: is_fork(root_row.head_repo.as_deref(), slug),
        mergeable: state.mergeable,
        lane: lane(&root_row.labels),
        labels: root_row.labels.clone(),
        ..Report::default()
    })
}

/// Fill in the lines off the default branch: one compare per tip, the
/// heaviest tip reported (ties on the lowest number).
fn measure(
    gh_bin: &Path,
    root: &Path,
    slug: &str,
    default_branch: &str,
    pulls: &[RestPull],
    report: &mut Report,
) -> Result<(), String> {
    let stack = report.stack.clone().ok_or("measure needs a stack")?;
    let mut heaviest: Option<(u64, u64, usize, u32)> = None;
    for &tip in &stack.tips {
        let sha = head_sha(row(pulls, tip)?)?;
        let (additions, deletions, files) =
            compare_off_default(gh_bin, root, slug, default_branch, sha)?;
        if heaviest.is_none_or(|h| additions + deletions > h.0 + h.1) {
            heaviest = Some((additions, deletions, files, tip));
        }
    }
    let (additions, deletions, files, tip) =
        heaviest.ok_or_else(|| format!("#{} has no tip", stack.root))?;
    report.additions = additions;
    report.deletions = deletions;
    report.files = files;
    report.files_capped = files >= COMPARE_FILE_CAP;
    report.tip = tip;
    Ok(())
}

/// Resolve against the live forge: `gh_bin` run in `root`, for the repo
/// `repo` names (default: the checkout's origin). One [`Report`] for
/// [`Ask::Pr`] (`stack: None` is the `no-stack` answer), or every stranded
/// stack ascending by root for [`Ask::Roots`]. `Err` carries why there is no
/// answer.
pub fn read_live(
    gh_bin: &Path,
    root: &Path,
    repo: Option<&str>,
    ask: Ask,
) -> Result<Vec<Report>, String> {
    let slug = match repo {
        Some(r) => r.trim().to_string(),
        None => crate::worktree_ops::gh::resolve_owner_repo(root)
            .map(|(o, n)| format!("{o}/{n}"))
            .ok_or_else(|| "cannot resolve owner/repo from the git remotes".to_string())?,
    };
    let default_branch = default_branch(gh_bin, root, &slug, repo.is_some())?;
    let pulls = list_open_pulls_cached_as(CALLER, gh_bin, Some(root), Some(&slug), MAX_PAGES)
        .map_err(|e| format!("list open PRs: {e:#}"))?;
    match ask {
        Ask::Pr(pr) => {
            let stack = resolve(pr, &pulls, &default_branch, &slug)
                .map_err(|e| format!("#{pr} {}", e.explain()))?;
            let Some(stack) = stack else {
                return Ok(vec![Report {
                    pr: Some(pr),
                    ..Report::default()
                }]);
            };
            let mut report = root_facts(gh_bin, root, &slug, &pulls, &stack)?;
            measure(gh_bin, root, &slug, &default_branch, &pulls, &mut report)?;
            report.pr = Some(pr);
            Ok(vec![report])
        }
        Ask::Roots => {
            let all = stacks(&pulls, &default_branch, &slug).map_err(|e| {
                format!("the stack inventory is unreadable ({}): no stack is reported", e.token())
            })?;
            let mut out = Vec::new();
            for stack in all {
                let mut report = root_facts(gh_bin, root, &slug, &pulls, &stack)?;
                if !report.is_stranded() {
                    continue;
                }
                measure(gh_bin, root, &slug, &default_branch, &pulls, &mut report)?;
                out.push(report);
            }
            Ok(out)
        }
    }
}

/// Handle `loom-daemon forge pr-stack`. Never returns (exits); returns `Err`
/// only when the current directory cannot be resolved.
///
/// Resolution is cwd-scoped, exactly like
/// [`crate::forge_pr_congestion::handle`]: run it from anywhere inside the
/// repository and it answers about that repository unless `--repo` says
/// otherwise.
pub fn cli_entrypoint(args: &Args) -> Result<()> {
    let root: PathBuf = std::env::current_dir().context(
        "loom-daemon forge pr-stack: could not resolve the current directory; \
         run it from inside the repository whose PRs you are asking about",
    )?;

    // GitHub-only: the listing's `head.repo` is what tells a stack parent
    // from a fork's branch, and the compare is GitHub's. Declining on Gitea
    // mirrors `forge pr-congestion`; silently answering `no-stack` there
    // would be a false all-clear.
    if detect_forge(Some(&root)) == ForgeType::Gitea {
        eprintln!(
            "loom-daemon forge pr-stack: the stack resolver is GitHub-only; \
             inspect the chain by hand."
        );
        std::process::exit(EX_FORGE_DECLINED);
    }

    let ask = if args.roots {
        Ask::Roots
    } else {
        Ask::Pr(args.pr.unwrap_or_default())
    };
    let gh = PathBuf::from(gh_bin());
    match read_live(&gh, &root, args.repo.as_deref(), ask) {
        Ok(reports) => {
            for report in &reports {
                println!("{}", report.line());
            }
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("loom-daemon forge pr-stack: {e}");
            eprintln!(
                "No answer — this is NOT \"no stack\"; a caller must treat it as \
                 \"do not merge, ask again later\"."
            );
            std::process::exit(EX_STACK_UNREADABLE);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::cli::whole_cli_parse::{on_stack, MAIN_THREAD_STACK};

    const REPO: &str = "o/r";
    const ROOT_HEAD: &str = "0000000000000000000000000000000000000001";

    fn pr(n: u32, head: &str, base: &str) -> RestPull {
        RestPull {
            number: n,
            state: "open".into(),
            draft: false,
            title: None,
            created_at: Some(format!("2026-01-{n:02}")),
            updated_at: None,
            author: None,
            labels: vec![],
            head_ref: Some(head.into()),
            head_sha: Some(format!("{n:040x}")),
            base_ref: Some(base.into()),
            body: None,
            author_association: None,
            author_is_bot: false,
            head_repo: Some(REPO.into()),
        }
    }

    /// #1 → #2 → #3 → #4, each on the previous member's branch.
    fn chain() -> Vec<RestPull> {
        vec![
            pr(1, "feat/a", "main"),
            pr(2, "feat/b", "feat/a"),
            pr(3, "feat/c", "feat/b"),
            pr(4, "feat/d", "feat/c"),
        ]
    }

    // --- resolve ---------------------------------------------------------------

    #[test]
    fn every_member_resolves_to_the_same_stack() {
        let pulls = chain();
        for n in 1..=4 {
            assert_eq!(
                resolve(n, &pulls, "main", REPO).unwrap(),
                Some(Stack {
                    root: 1,
                    members: vec![1, 2, 3, 4],
                    tips: vec![4],
                }),
                "member #{n}"
            );
        }
    }

    #[test]
    fn a_flat_pr_is_no_stack() {
        let pulls = vec![pr(1, "feat/a", "main"), pr(2, "feat/b", "main")];
        assert_eq!(resolve(1, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(resolve(2, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![]);
    }

    #[test]
    fn a_base_no_open_pr_heads_is_a_root_not_a_stack() {
        // The parent merged: nothing open heads `feat/gone`, so this PR is a
        // lone root waiting for a retarget, not a stranded chain.
        let pulls = vec![
            pr(9, "feat/child", "feat/gone"),
            pr(8, "feat/other", "develop"),
        ];
        assert_eq!(resolve(9, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![]);
    }

    #[test]
    fn a_stack_may_branch_and_reports_every_tip() {
        let mut pulls = chain();
        pulls.push(pr(5, "feat/e", "feat/b"));
        pulls.push(pr(6, "feat/f", "feat/b"));
        let stack = Stack {
            root: 1,
            members: vec![1, 2, 3, 4, 5, 6],
            tips: vec![4, 5, 6],
        };
        assert_eq!(resolve(6, &pulls, "main", REPO).unwrap(), Some(stack.clone()));
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![stack]);
    }

    #[test]
    fn a_head_named_like_the_default_branch_adopts_nothing() {
        // A same-repo PR whose head happens to be `main`: every other PR in
        // the repo targets `main` and must not become its child.
        let pulls = vec![pr(7, "main", "main"), pr(1, "feat/a", "main")];
        assert_eq!(resolve(1, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(resolve(7, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![]);
    }

    #[test]
    fn a_fork_head_is_never_a_parent() {
        let mut fork = pr(1, "feat/a", "main");
        fork.head_repo = Some("someone-else/fork".into());
        let mut orphan = pr(2, "feat/b", "main");
        orphan.head_repo = None; // GitHub omits it for a deleted fork
        let pulls = vec![fork, orphan, pr(3, "feat/c", "feat/a")];
        assert_eq!(resolve(3, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![]);
    }

    #[test]
    fn two_open_prs_on_one_branch_pick_the_lowest_number_as_parent() {
        let mut pulls = chain();
        pulls.push(pr(10, "feat/a", "main"));
        pulls.reverse();
        let stack = resolve(2, &pulls, "main", REPO).unwrap().unwrap();
        assert_eq!(stack.root, 1, "the answer does not depend on listing order");
        assert_eq!(stack.members, vec![1, 2, 3, 4]);
    }

    #[test]
    fn a_cycle_is_an_error_not_a_stack() {
        let pulls = vec![pr(1, "feat/a", "feat/b"), pr(2, "feat/b", "feat/a")];
        assert_eq!(resolve(1, &pulls, "main", REPO), Err(ResolveError::Cycle));
        assert_eq!(resolve(2, &pulls, "main", REPO), Err(ResolveError::Cycle));
        assert_eq!(stacks(&pulls, "main", REPO), Err(ResolveError::Cycle));
    }

    #[test]
    fn a_stack_over_the_member_limit_is_an_error() {
        let mut pulls = vec![pr(1, "feat/a", "main")];
        for n in 2..=(MAX_MEMBERS as u32 + 1) {
            pulls.push(pr(n, &format!("feat/{n}"), "feat/a"));
        }
        assert_eq!(resolve(1, &pulls, "main", REPO), Err(ResolveError::LimitExceeded));
        assert_eq!(stacks(&pulls, "main", REPO), Err(ResolveError::LimitExceeded));
        // Exactly at the limit is a stack.
        pulls.pop();
        assert_eq!(
            resolve(1, &pulls, "main", REPO)
                .unwrap()
                .unwrap()
                .members
                .len(),
            MAX_MEMBERS
        );
    }

    #[test]
    fn an_unknown_pr_and_an_unknown_base_are_errors_not_no_stack() {
        let pulls = chain();
        assert_eq!(resolve(99, &pulls, "main", REPO), Err(ResolveError::UnknownPr));
        let mut baseless = pr(5, "feat/e", "");
        baseless.base_ref = None;
        let pulls = vec![baseless, pr(1, "feat/a", "main")];
        assert_eq!(resolve(5, &pulls, "main", REPO), Err(ResolveError::UnknownBase));
        // Another row with no base cannot be anyone's child; it does not
        // poison the inventory.
        assert_eq!(resolve(1, &pulls, "main", REPO).unwrap(), None);
        assert_eq!(stacks(&pulls, "main", REPO).unwrap(), vec![]);
        // A parent with no base of its own: the top of the chain is unknown.
        let mut orphan_root = pr(1, "feat/a", "");
        orphan_root.base_ref = None;
        let pulls = vec![orphan_root, pr(2, "feat/b", "feat/a")];
        assert_eq!(resolve(2, &pulls, "main", REPO), Err(ResolveError::UnknownBase));
        assert_eq!(stacks(&pulls, "main", REPO), Err(ResolveError::UnknownBase));
        assert_eq!(ResolveError::Cycle.explain(), "sits in a stack that loops back on itself");
    }

    #[test]
    fn a_closed_row_is_never_a_member() {
        let mut pulls = chain();
        pulls[0].state = "closed".into();
        assert_eq!(resolve(1, &pulls, "main", REPO), Err(ResolveError::UnknownPr));
        // #2 is now the root of a 3-PR stack.
        assert_eq!(resolve(4, &pulls, "main", REPO).unwrap().unwrap().root, 2);
    }

    // --- lane / cannot_progress ---------------------------------------------------

    fn lane_of(names: &[&str]) -> Lane {
        lane(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn lane_reads_labels_in_precedence_order() {
        assert_eq!(lane_of(&[]), Lane::Unowned);
        assert_eq!(lane_of(&["loom:important"]), Lane::Unowned, "priority gives no owner");
        assert_eq!(lane_of(&["loom:review-requested"]), Lane::Review);
        assert_eq!(lane_of(&["loom:reviewing"]), Lane::Claimed);
        assert_eq!(lane_of(&["loom:treating"]), Lane::Claimed);
        assert_eq!(lane_of(&["loom:ci-failure"]), Lane::Claimed);
        // Doctor's handback adds the review label before it drops its own:
        // the lane the PR is moving to is the one named.
        assert_eq!(lane_of(&["loom:treating", "loom:review-requested"]), Lane::Review);
        assert_eq!(lane_of(&["loom:changes-requested"]), Lane::ChangesRequested);
        assert_eq!(lane_of(&["loom:merge-conflict"]), Lane::ChangesRequested);
        assert_eq!(lane_of(&["loom:pr", "loom:review-requested"]), Lane::Approved);
        assert_eq!(lane_of(&["loom:blocked", "loom:pr"]), Lane::Held);
        assert_eq!(lane_of(&["loom:operator", "loom:pr"]), Lane::Held);
        assert_eq!(lane_of(&["external", "loom:operator"]), Lane::External);
        assert_eq!(lane_of(&["loom:frozen", "external"]), Lane::Frozen);
        assert!(Lane::Frozen.is_hard_excluded());
        assert!(Lane::External.is_hard_excluded());
        assert!(!Lane::Held.is_hard_excluded());
    }

    #[test]
    fn root_state_names_every_reason_in_order() {
        assert_eq!(cannot_progress(false, Lane::Review, Some(true)), Vec::<&str>::new());
        assert_eq!(
            cannot_progress(true, Lane::Unowned, Some(false)),
            vec!["draft", "unlabelled", "conflicting"]
        );
        assert_eq!(cannot_progress(false, Lane::Unowned, Some(true)), vec!["unlabelled"]);
        assert_eq!(cannot_progress(false, Lane::Held, Some(false)), vec!["conflicting"]);
        assert_eq!(
            cannot_progress(false, Lane::Unowned, None),
            vec!["unlabelled"],
            "an unknown mergeability is never `conflicting`"
        );
    }

    // --- the line -------------------------------------------------------------------

    fn report(stack: Option<Stack>) -> Report {
        Report {
            stack,
            pr: Some(4),
            root_head: ROOT_HEAD.into(),
            root_base: "main".into(),
            root_branch: "feat/a".into(),
            draft: true,
            fork: false,
            mergeable: Some(false),
            lane: Lane::Unowned,
            labels: vec!["loom:important".into(), "needs review!".into()],
            additions: 95_864,
            deletions: 19,
            files: 143,
            files_capped: false,
            tip: 4,
        }
    }

    fn four() -> Stack {
        Stack {
            root: 1,
            members: vec![1, 2, 3, 4],
            tips: vec![4],
        }
    }

    #[test]
    fn the_stacked_line_is_one_record_of_key_value_tokens() {
        let line = report(Some(four())).line();
        assert_eq!(
            line,
            "LOOM-PR-STACK state=stacked pr=4 root=1 \
             root_head=0000000000000000000000000000000000000001 root_base=main root_branch=feat/a \
             members=4 tips=1 tip=4 draft=1 fork=0 mergeable=CONFLICTING lane=unowned \
             labels=loom:important,needs_review_ root_state=draft+unlabelled+conflicting \
             lines=+95864/-19 files=143 files_capped=0"
        );
        let fields: Vec<&str> = line.split(' ').skip(1).collect();
        assert!(
            fields.iter().all(|f| f
                .split_once('=')
                .is_some_and(|(k, v)| !k.is_empty() && !v.is_empty())),
            "every token is key=value: {fields:?}"
        );
        assert!(report(Some(four())).is_stranded());
    }

    #[test]
    fn the_no_stack_line_and_the_roots_line_omit_what_they_do_not_know() {
        let mut flat = report(None);
        flat.pr = Some(42);
        assert_eq!(flat.line(), "LOOM-PR-STACK state=no-stack pr=42");
        assert!(!flat.is_stranded());
        assert_eq!(flat.root_state(), "no-stack");
        assert_eq!(
            Report {
                pr: None,
                ..Report::default()
            }
            .line(),
            "LOOM-PR-STACK state=no-stack"
        );

        let mut healthy = report(Some(Stack {
            root: 1,
            members: vec![1, 2],
            tips: vec![2],
        }));
        healthy.pr = None;
        healthy.draft = false;
        healthy.lane = Lane::Review;
        healthy.mergeable = Some(true);
        healthy.files = COMPARE_FILE_CAP;
        healthy.files_capped = true;
        let line = healthy.line();
        assert!(line.starts_with("LOOM-PR-STACK state=stacked root=1 "), "{line}");
        assert!(line.contains(" root_state=ok "), "{line}");
        assert!(line.contains(" files_capped=1"), "{line}");
        assert!(!healthy.is_stranded(), "a root that can progress is not stranded");
    }

    #[test]
    fn token_keeps_a_value_one_shell_word() {
        assert_eq!(token("loom:operator"), "loom:operator");
        assert_eq!(token("feature/issue-12"), "feature/issue-12");
        assert_eq!(token("a b;c$(d)"), "a_b_c__d_");
        assert_eq!(token("é"), "_", "one char, non-ASCII, one underscore");
    }

    #[test]
    fn a_fork_or_unnamed_head_is_never_this_repositorys_branch() {
        assert!(!is_fork(Some("o/r"), "o/r"));
        assert!(!is_fork(Some("O/R"), "o/r"), "the slug is case-insensitive");
        assert!(is_fork(Some("someone-else/fork"), "o/r"));
        assert!(is_fork(None, "o/r"), "a head GitHub no longer names");
    }

    /// The PR is required unless `--roots` is given, and the two conflict.
    /// Whole-`Cli` parses run on the 8 MiB main-thread stack (#10546, #10616).
    #[test]
    fn the_pr_flag_is_required_unless_roots_is_given() {
        let missing = on_stack("pr-stack-args-8MiB", MAIN_THREAD_STACK, || {
            crate::cli::whole_cli_parse::try_parse_cli(&["loom-daemon", "forge", "pr-stack"]).err()
        });
        assert!(missing.is_some(), "no PR and no --roots is a usage error");
        let both = on_stack("pr-stack-args-8MiB", MAIN_THREAD_STACK, || {
            crate::cli::whole_cli_parse::try_parse_cli(&[
                "loom-daemon",
                "forge",
                "pr-stack",
                "7",
                "--roots",
            ])
            .err()
        });
        assert!(both.is_some(), "a PR and --roots conflict");
        let parsed = on_stack("pr-stack-args-8MiB", MAIN_THREAD_STACK, || {
            crate::cli::whole_cli_parse::try_parse_cli(&[
                "loom-daemon",
                "forge",
                "pr-stack",
                "7",
                "--repo",
                "o/r",
            ])
            .ok()
        })
        .expect("parses");
        let Some(crate::cli::Commands::Forge {
            action: crate::cli::forge_action::ForgeAction::PrStack(args),
        }) = parsed.command
        else {
            panic!("expected `forge pr-stack`");
        };
        assert_eq!((args.pr, args.roots, args.repo.as_deref()), (Some(7), false, Some("o/r")));
    }

    // --- read_live against a fake gh ---------------------------------------------

    /// A fake `gh` answering, by URL: the open listing (with the `--include`
    /// headers the ETag store reads), one PR's state — its `head.sha` derived
    /// from the PR number in the URL so every root reads its own head — the
    /// repository view (`main`), and the compare. POSIX sh: it runs under
    /// whatever `/bin/sh` is. Knobs, all files in the directory: `FAIL` fails
    /// every read, `NOLIST` the listing, `NOSTATE` the per-PR read;
    /// `mergeable` is the value `/pulls/<n>` answers.
    #[cfg(unix)]
    fn fake_gh(dir: &Path, name: &str, listing: &str, compare: &str) -> PathBuf {
        let bin = dir.join(format!("{name}.sh"));
        let script = format!(
            r#"#!/bin/sh
d='{dir}'
printf '%s\n' "$*" >> "$d/gh.log"
if [ -e "$d/FAIL" ]; then echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1; fi
if [ -e "$d/NOLIST" ] && case "$*" in *'pulls?state=open'*) true ;; *) false ;; esac; then
  echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1
fi
case "$*" in
  *'If-None-Match'*)
    printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
    echo 'gh: Not Modified (HTTP 304)' 1>&2
    exit 1 ;;
  *'pulls?state=open'*)
    case "$*" in
      *'&page=1'*) printf 'HTTP/2.0 200 OK\r\nEtag: W/"p1"\r\n\r\n'; printf '%s' '{listing}' ;;
      *) printf 'HTTP/2.0 200 OK\r\nEtag: W/"p2"\r\n\r\n'; printf '[]' ;;
    esac ;;
  *'/pulls/'*)
    if [ -e "$d/NOSTATE" ]; then echo 'gh: Not Found (HTTP 404)' 1>&2; exit 1; fi
    n=${{*##*pulls/}}; n=${{n%% *}}
    sha=$(printf '%040x' "$n")
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"m"\r\n\r\n'
    printf '{{"mergeable":%s,"head":{{"sha":"%s"}}}}' "$(cat "$d/mergeable")" "$sha" ;;
  *'repos/o/r') printf '%s' '{{"default_branch":"main"}}' ;;
  *'compare/'*)
    printf '%s' '{compare}' ;;
  *)
    echo 'gh: Not Found (HTTP 404)' 1>&2
    exit 1 ;;
esac
"#,
            dir = dir.display(),
            listing = listing,
            compare = compare,
        );
        std::fs::write(&bin, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// `/pulls/<n>` answers this `mergeable` value (`true` / `false` / `null`).
    fn mergeable(dir: &Path, value: &str) {
        std::fs::write(dir.join("mergeable"), value).unwrap();
    }

    /// A repo with `origin/HEAD` → `refs/remotes/origin/main` so the default
    /// branch resolves from git, with no forge call.
    fn git_checkout(dir: &Path) {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main"
        ])
        .status
        .success());
    }

    /// One open-PR listing row; its head sha is its number in 40 hex digits.
    fn json_row(n: u32, head: &str, base: &str, draft: bool, labels: &[&str]) -> String {
        let labels = labels
            .iter()
            .map(|l| format!(r#"{{"name":"{l}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            r#"{{"number":{n},"state":"open","draft":{draft},"labels":[{labels}],"head":{{"ref":"{head}","sha":"{n:040x}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"{base}"}}}}"#
        )
    }

    /// The listing of [`chain`] plus a flat PR (#9), newest first as GitHub
    /// returns it.
    fn listing_json() -> String {
        format!(
            "[{}]",
            [
                json_row(9, "feat/i", "main", false, &[]),
                json_row(4, "feat/d", "feat/c", true, &[]),
                json_row(3, "feat/c", "feat/b", false, &[]),
                json_row(2, "feat/b", "feat/a", false, &[]),
                json_row(1, "feat/a", "main", true, &[]),
            ]
            .join(",")
        )
    }

    const COMPARE: &str = r#"{"status":"ahead","files":[{"filename":"a","additions":100,"deletions":4},{"filename":"b","additions":7,"deletions":0}]}"#;

    #[cfg(unix)]
    #[test]
    fn read_live_answers_the_same_for_every_member_and_no_stack_for_a_flat_pr() {
        let dir = tempfile::tempdir().unwrap();
        git_checkout(dir.path());
        mergeable(dir.path(), "false");
        let gh = fake_gh(dir.path(), "fake-gh", &listing_json(), COMPARE);
        let mut lines = Vec::new();
        for n in [4, 2, 1] {
            let reports = read_live(&gh, dir.path(), Some("o/r"), Ask::Pr(n)).unwrap();
            assert_eq!(reports.len(), 1);
            assert!(reports[0].is_stranded());
            let mut line = reports[0].line();
            assert!(
                line.starts_with(&format!("LOOM-PR-STACK state=stacked pr={n} ")),
                "the line names the PR asked about: {line}"
            );
            // Everything but that one field is the same for every member.
            let asked = format!("LOOM-PR-STACK state=stacked pr={n} ").len();
            lines.push(line.split_off(asked));
        }
        assert_eq!(lines[0], lines[1]);
        assert_eq!(lines[1], lines[2]);
        assert!(
            lines[0].contains(&format!(
                "root=1 root_head={ROOT_HEAD} root_base=main root_branch=feat/a members=4 \
                 tips=1 tip=4 draft=1 fork=0 mergeable=CONFLICTING lane=unowned labels=- \
                 root_state=draft+unlabelled+conflicting lines=+107/-4 files=2 files_capped=0"
            )),
            "{}",
            lines[0]
        );

        // A flat PR in the same repo, served from the same (now cached)
        // listing: the distinct no-stack answer.
        let reports = read_live(&gh, dir.path(), Some("o/r"), Ask::Pr(9)).unwrap();
        assert_eq!(reports[0].line(), "LOOM-PR-STACK state=no-stack pr=9");
    }

    #[cfg(unix)]
    #[test]
    fn roots_lists_only_stacks_whose_root_cannot_progress() {
        let dir = tempfile::tempdir().unwrap();
        git_checkout(dir.path());
        mergeable(dir.path(), "null");
        // The stranded chain, plus a healthy stack (#7 → #8) whose root is
        // in Judge's queue: not listed, and never compared.
        let healthy = [
            json_row(8, "ok/b", "ok/a", false, &[]),
            json_row(7, "ok/a", "main", false, &["loom:review-requested"]),
        ]
        .join(",");
        let listing = format!("{},{}]", listing_json().trim_end_matches(']'), healthy);
        let gh = fake_gh(dir.path(), "fake-gh", &listing, COMPARE);
        let reports = read_live(&gh, dir.path(), Some("o/r"), Ask::Roots).unwrap();
        assert_eq!(reports.len(), 1, "the healthy stack is not listed: {:?}", reports);
        let line = reports[0].line();
        assert!(line.starts_with("LOOM-PR-STACK state=stacked root=1 "), "{line}");
        assert!(!line.contains(" pr="), "no PR was asked about: {line}");
        assert!(line.contains(" mergeable=UNKNOWN "), "{line}");
        assert!(line.contains(" lines=+107/-4 "), "{line}");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_read_is_an_error_never_no_stack() {
        let dir = tempfile::tempdir().unwrap();
        git_checkout(dir.path());
        mergeable(dir.path(), "true");
        let gh = fake_gh(dir.path(), "fake-gh", &listing_json(), COMPARE);
        // The asked PR is not in the listing.
        let err = read_live(&gh, dir.path(), Some("o/r"), Ask::Pr(99)).unwrap_err();
        assert!(err.contains("not an open PR"), "{err}");
        // The listing fails — for a flat-looking PR too, never `no-stack`.
        std::fs::write(dir.path().join("NOLIST"), "").unwrap();
        for ask in [Ask::Pr(99), Ask::Pr(1), Ask::Roots] {
            let err = read_live(&gh, dir.path(), Some("o/r"), ask).unwrap_err();
            assert!(err.contains("list open PRs") && err.contains("502"), "{err}");
        }
        std::fs::remove_file(dir.path().join("NOLIST")).unwrap();
        // Every read fails: even the default branch is unreadable.
        std::fs::write(dir.path().join("FAIL"), "").unwrap();
        let err = read_live(&gh, dir.path(), Some("o/r"), Ask::Pr(1)).unwrap_err();
        assert!(err.contains("502"), "{err}");
        std::fs::remove_file(dir.path().join("FAIL")).unwrap();
        // The per-PR state read fails.
        std::fs::write(dir.path().join("NOSTATE"), "").unwrap();
        let err = read_live(&gh, dir.path(), Some("o/r"), Ask::Pr(2)).unwrap_err();
        assert!(err.contains("read #1 state"), "{err}");
        std::fs::remove_file(dir.path().join("NOSTATE")).unwrap();
        // The compare fails — the error names the compare it could not read.
        let broken = fake_gh(dir.path(), "broken", &listing_json(), "");
        for ask in [Ask::Pr(3), Ask::Roots] {
            let err = read_live(&broken, dir.path(), Some("o/r"), ask).unwrap_err();
            assert!(err.contains("compare main..."), "{err}");
        }
        // The per-PR read names a root that moved between reads: a fake that
        // answers every per-PR read at another head, asked from a fresh
        // checkout so no cached answer (the ETag store keys on the cwd) is
        // reused.
        let moved = fake_gh(dir.path(), "moved", &listing_json(), COMPARE);
        let script = std::fs::read_to_string(&moved).unwrap().replace(
            "sha=$(printf '%040x' \"$n\")",
            "sha=ffffffffffffffffffffffffffffffffffffffff",
        );
        std::fs::write(&moved, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&moved, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fresh = tempfile::tempdir().unwrap();
        git_checkout(fresh.path());
        let err = read_live(&moved, fresh.path(), Some("o/r"), Ask::Pr(3)).unwrap_err();
        assert!(err.contains("moved between reads"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn an_explicit_default_branch_comes_from_the_forge_when_git_cannot_answer() {
        let dir = tempfile::tempdir().unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(git.status.success());
        // A checkout whose `origin/HEAD` is unset: the branch comes from
        // `GET repos/o/r`, answered by a gh that also serves the listing.
        let bin = dir.path().join("fake-gh.sh");
        let script = r#"#!/bin/sh
case "$*" in
  *'If-None-Match'*) exit 1 ;;
  *'pulls?state=open'*) printf 'HTTP/2.0 200 OK\r\nEtag: W/"p"\r\n\r\n[]' ;;
  *'repos/o/r') printf '%s' '{"default_branch":"trunk"}' ;;
  *) echo 'gh: Not Found (HTTP 404)' 1>&2; exit 1 ;;
esac
"#;
        std::fs::write(&bin, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // With git unanswered the branch is asked of the forge.
        assert_eq!(default_branch(&bin, dir.path(), "o/r", false).unwrap(), "trunk");
        // An explicit repo is asked of the forge even when git could answer.
        git_checkout(dir.path());
        assert_eq!(default_branch(&bin, dir.path(), "o/r", true).unwrap(), "trunk");
        assert_eq!(default_branch(&bin, dir.path(), "o/r", false).unwrap(), "main");
        let err = read_live(&bin, dir.path(), Some("o/r"), Ask::Pr(5)).unwrap_err();
        assert!(err.contains("not an open PR"), "{err}");
    }
}
