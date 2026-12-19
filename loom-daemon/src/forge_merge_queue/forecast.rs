//! `forge merge-queue forecast` (#16047): a read-only rehearsal of the live
//! merge queue.
//!
//! [`super::ops::status`] answers for one PR. Nothing showed which *queued*
//! commits will conflict with the entries ahead of them, so a PR could sit in
//! the queue for many hours and be removed for `merge_conflict` the moment its
//! predecessor landed. This verb reads the queue, replays it locally and reads
//! it again:
//!
//! 1. **Snapshot.** One GraphQL read gives the default branch, its head (the
//!    base) and every entry in position order with its head SHA and, when
//!    GitHub has already built a merge group for it, that group commit's
//!    parents.
//! 2. **Rehearsal.** The base is the starting tree. Each entry's head is merged
//!    onto the tree the entries before it produced with
//!    `git merge-tree --write-tree --name-only --no-messages` — the three-way
//!    merge [`crate::claim_reconciliation::merge_sequence::conflict`] runs on
//!    a pair of heads, asked of every head against its accumulated
//!    predecessors. A shared filename is not a conflict; the same line behind
//!    another entry is.
//! 3. **Recheck.** The queue is read again. An entry whose base or
//!    predecessors are not exactly what the second read shows is `stale`,
//!    never `clean`.
//!
//! # Results
//!
//! Every entry gets exactly one result:
//!
//! | Result | Meaning |
//! |---|---|
//! | `clean` | the head merges automatically onto everything ahead of it |
//! | `conflict` | textual conflicts; every path git named is listed |
//! | `unknown` | not determined; a reason token says why (git without `merge-tree --write-tree`, an unfetchable head, a git failure, a spent budget, no checkout of the target repository) |
//! | `stale` | the queue moved while it was read (base moved, a head replaced, the queue changed, the recheck failed), or the merge group GitHub built for the entry does not match the snapshot; what the rehearsal of the first read answered is kept as `replay=` |
//!
//! The first entry that is not `clean` is the **first obstruction** and is
//! printed first. The entries after it are still rehearsed, but only under one
//! stated assumption: the obstructing entry is deferred (GitHub would remove
//! or hold it), so the tree it would have produced is skipped and the next
//! entry merges onto the tree before it. Each later line carries the
//! assumptions it depends on (`assuming-conflicting-entry-deferred`,
//! `assuming-unknown-entry-deferred`). No other operator decision is assumed,
//! and the order GitHub actually uses may differ.
//!
//! # Read-only, and what it writes anyway
//!
//! Nothing here can reach a forge mutation: both reads are GraphQL queries
//! and no mutation document exists in this module. The working tree, the
//! index, `HEAD` and `FETCH_HEAD` are never written: every fetch runs with
//! `--no-write-fetch-head` and no refspec destination. A head is fetched
//! from `refs/pull/<n>/head`, which matches no configured refspec and so
//! moves no ref; the base is fetched from `refs/heads/<branch>`, which maps
//! through `remote.origin.fetch`, so like any fetch it may fast-forward
//! `refs/remotes/origin/<branch>`.
//! Two kinds of unreferenced object are written to the object store: the
//! result trees of `merge-tree` and, after each clean step, a commit wrapping
//! that tree with the two merged commits as parents (`git commit-tree`),
//! because `merge-tree` merges two *commits* and the next step needs
//! something to merge onto. Nothing references them and ordinary gc reclaims
//! them. Their author, committer and dates are fixed, so the same inputs
//! always yield the same objects and a repeated forecast adds nothing.
//!
//! Semantic interactions between clean merges are CI's domain and are not
//! predicted here.
//!
//! # Exit codes
//!
//! `0` when every entry answered `clean` or `conflict` (conflicts are the
//! answer, not a failure); `3` when any entry is `stale` or `unknown`, or the
//! queue could not be read; as for every other verb for a Gitea checkout, an
//! unresolved repository or an invalid `champion.mergeMode`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;

use super::github::GhQueueApi;
use super::ops::QueueError;
use super::{Env, Report, PREFIX};
use crate::claim_reconciliation::merge_sequence::conflict::Deadline;
use crate::git_merge_tree::supports_merge_tree;

/// One page of the queue as [`read_snapshot`] consumes it: the default branch
/// with its head, and the entries in page order with the group commit GitHub
/// built for each, when it has. A plain multi-line literal on purpose (see
/// [`super::github::STATUS_QUERY`]).
pub const FORECAST_QUERY: &str = "query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name target { oid } }
    mergeQueue {
      entries(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          position state
          baseCommit { oid }
          headCommit { oid parents(first: 100) { nodes { oid } } }
          pullRequest { number headRefOid }
        }
      }
    }
  }
}";

/// Upper bound on pages read (100 entries each). A queue this deep is
/// reported as an error rather than read forever.
const MAX_PAGES: usize = 10;

/// Wall-clock budget for the fetches and merge-trees of one forecast. Past it
/// every remaining entry is `unknown`.
const BUDGET: Duration = Duration::from_secs(120);

/// Bound on one `git fetch`.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on one `git merge-tree` / `git commit-tree`.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on one local `git cat-file` / `git config --get`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// PR heads per batched fetch. One missing ref fails a batch whole, which
/// then falls back to one fetch per head.
const FETCH_BATCH: usize = 50;

/// The identity and dates of the dangling commits the rehearsal writes, fixed
/// so that identical inputs produce identical objects.
const COMMIT_IDENT: (&str, &str) = ("loom merge-queue forecast", "loom-forecast@invalid");
const COMMIT_DATE: &str = "1970-01-01T00:00:00Z";
const COMMIT_MESSAGE: &str = "loom merge-queue forecast: unreferenced rehearsal commit";

/// The queue as one read saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The default branch the queue serves.
    pub branch: String,
    /// The branch's head commit: what the first entry merges onto.
    pub base: String,
    /// Every entry, in position order.
    pub entries: Vec<Entry>,
}

/// One queued PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub position: u32,
    pub pr: u32,
    /// The PR's head commit, as queued.
    pub head: String,
    /// GitHub's entry state (`QUEUED`, `AWAITING_CHECKS`, ...).
    pub state: String,
    /// The merge group GitHub built for this entry, when it has one.
    pub group: Option<Group>,
}

/// A merge group commit GitHub built for an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// The group commit.
    pub commit: String,
    /// The base commit the entry was queued against (`baseCommit`).
    pub base: Option<String>,
    /// The group commit's parents, first parent first.
    pub parents: Vec<String>,
}

/// Why an entry's snapshot can no longer be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// The default branch moved between the two reads.
    BaseMoved,
    /// The PR's head is not the head the first read saw.
    HeadReplaced,
    /// An entry was added, removed or reordered ahead of or at this one.
    QueueChanged,
    /// The queue could not be read a second time.
    RecheckFailed,
    /// GitHub built the entry's merge group on another base.
    GroupBaseMoved,
    /// GitHub built the entry's merge group from other heads.
    GroupParentsMismatch,
}

impl StaleReason {
    /// Stable, grep-able token.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::BaseMoved => "base-moved",
            Self::HeadReplaced => "head-replaced",
            Self::QueueChanged => "queue-changed",
            Self::RecheckFailed => "recheck-failed",
            Self::GroupBaseMoved => "merge-group-base-moved",
            Self::GroupParentsMismatch => "merge-group-parents-mismatch",
        }
    }
}

/// Why an entry could not be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReason {
    /// The working directory is not a git checkout.
    NoCheckout,
    /// The checkout's `origin` is not (or cannot be confirmed to be) the
    /// target repository, so its `refs/pull/<n>/head` would be other PRs'.
    CheckoutMismatch,
    /// git is older than 2.38 and has no `merge-tree --write-tree`.
    GitWithoutMergeTree,
    /// The observed base commit is not in the checkout and could not be fetched.
    BaseUnavailable,
    /// The entry's head commit could not be brought into the checkout.
    HeadUnfetchable,
    /// The wall-clock budget was spent before this step could run.
    DeadlineSpent,
    /// A git command failed, timed out or printed something unexpected.
    GitFailed,
}

impl UnknownReason {
    /// Stable, grep-able token.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::NoCheckout => "no-checkout",
            Self::CheckoutMismatch => "checkout-mismatch",
            Self::GitWithoutMergeTree => "git-without-merge-tree",
            Self::BaseUnavailable => "base-unavailable",
            Self::HeadUnfetchable => "head-unfetchable",
            Self::DeadlineSpent => "deadline-spent",
            Self::GitFailed => "git-failed",
        }
    }
}

/// Whether the merge group GitHub built for an entry was built from the
/// snapshot's base and heads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupCheck {
    /// The entry has no merge group yet.
    None,
    Verified,
    /// The group was built on a base other than the observed one.
    BaseMoved,
    /// The group's parents are not the observed base and the heads ahead.
    ParentsMismatch,
}

/// One step of the rehearsal: merging an entry's head onto the commit the
/// entries before it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Merged automatically; `commit` wraps the result tree with the two
    /// merged commits as parents, for the next step to merge onto.
    Clean {
        commit: String,
    },
    Conflict {
        paths: Vec<String>,
    },
    Unknown {
        reason: UnknownReason,
    },
}

impl Step {
    fn outcome(&self) -> Outcome {
        match self {
            Self::Clean { .. } => Outcome::Clean,
            Self::Conflict { paths } => Outcome::Conflict {
                paths: paths.clone(),
            },
            Self::Unknown { reason } => Outcome::Unknown { reason: *reason },
        }
    }
}

/// An entry's one result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Clean,
    Conflict {
        paths: Vec<String>,
    },
    Unknown {
        reason: UnknownReason,
    },
    /// Not answered from this snapshot. `replay` is what the rehearsal of the
    /// first read said, when it ran.
    Stale {
        reason: StaleReason,
        replay: Option<Box<Outcome>>,
    },
}

impl Outcome {
    /// The result token: `clean`, `conflict`, `unknown` or `stale`.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Conflict { .. } => "conflict",
            Self::Unknown { .. } => "unknown",
            Self::Stale { .. } => "stale",
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Clean => String::new(),
            Self::Conflict { paths } => format!(" paths={}", paths.join(",")),
            Self::Unknown { reason } => format!(" reason={}", reason.token()),
            Self::Stale { reason, replay } => {
                let mut s = format!(" reason={}", reason.token());
                if let Some(r) = replay {
                    s.push_str(&format!(" replay={}{}", r.token(), r.detail()));
                }
                s
            }
        }
    }

    fn answered(&self) -> bool {
        matches!(self, Self::Clean | Self::Conflict { .. })
    }
}

/// One entry's line of the forecast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryResult {
    pub position: u32,
    pub pr: u32,
    pub head: String,
    pub state: String,
    pub outcome: Outcome,
    /// The merge group GitHub built for this entry, when it has one.
    pub group: Option<String>,
    pub group_check: GroupCheck,
    /// What this entry's result is conditioned on, in the order met.
    pub assuming: Vec<&'static str>,
}

impl EntryResult {
    /// `key=value` fields, in print order.
    #[must_use]
    pub fn fields(&self) -> String {
        let mut s = format!(
            "position={} PR=#{} head={} state={} result={}{}",
            self.position,
            self.pr,
            self.head,
            self.state,
            self.outcome.token(),
            self.outcome.detail()
        );
        match self.group_check {
            GroupCheck::None => {}
            check => {
                s.push_str(&format!(
                    " group={} group-parents={}",
                    self.group.as_deref().unwrap_or("?"),
                    if check == GroupCheck::Verified {
                        "verified"
                    } else {
                        "mismatch"
                    }
                ));
            }
        }
        if !self.assuming.is_empty() {
            s.push_str(&format!(" assuming={}", self.assuming.join("+")));
        }
        s
    }
}

/// The whole forecast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forecast {
    pub branch: String,
    pub base: String,
    /// Every entry in position order, including any the recheck added.
    pub entries: Vec<EntryResult>,
    /// Index into `entries` of the first entry that is not `clean`.
    pub first_obstruction: Option<usize>,
}

impl Forecast {
    /// The report's stdout lines: the snapshot, the first obstruction, then
    /// every entry in position order.
    #[must_use]
    pub fn lines(&self, nwo: &str) -> Vec<String> {
        let mut out = vec![format!(
            "{PREFIX} forecast {nwo} branch={} base={} entries={}",
            self.branch,
            self.base,
            self.entries.len()
        )];
        out.push(match self.first_obstruction.and_then(|i| self.entries.get(i)) {
            Some(e) => format!("{PREFIX} forecast first-obstruction {}", e.fields()),
            None => format!("{PREFIX} forecast first-obstruction none"),
        });
        out.extend(
            self.entries
                .iter()
                .map(|e| format!("{PREFIX} forecast entry {}", e.fields())),
        );
        out
    }

    /// Whether every entry answered `clean` or `conflict`.
    #[must_use]
    pub fn answered(&self) -> bool {
        self.entries.iter().all(|e| e.outcome.answered())
    }
}

// --- Reading the queue ------------------------------------------------------

fn is_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn oid(v: &Value) -> Option<String> {
    v.as_str().filter(|s| is_oid(s)).map(str::to_string)
}

/// A nullable object field: `Ok(None)` for an absent or `null` field, its
/// value otherwise.
fn present(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

fn shape_error(what: &str) -> QueueError {
    QueueError::Forge {
        detail: format!("unexpected merge-queue shape: {what}"),
    }
}

/// Decode one page of [`FORECAST_QUERY`]'s `data`: `(branch, base, entries,
/// cursor of the next page)`.
///
/// # Errors
///
/// A shape it cannot read: no default branch or head, an entry without a
/// position, head or PR, a head or group commit that is not a full commit
/// id, or a `pageInfo` that does not say whether more entries follow.
fn parse_page(data: &Value) -> Result<(String, String, Vec<Entry>, Option<String>), QueueError> {
    let bad = |what: &str| shape_error(what);
    let repo = data
        .get("repository")
        .filter(|r| !r.is_null())
        .ok_or_else(|| bad("no repository"))?;
    let branch = repo
        .pointer("/defaultBranchRef/name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("no default branch"))?
        .to_string();
    let base = repo
        .pointer("/defaultBranchRef/target/oid")
        .and_then(oid)
        .ok_or_else(|| bad("default branch has no head commit"))?;
    let entries = match repo.pointer("/mergeQueue") {
        None => return Err(bad("no mergeQueue")),
        // No queue at all (GitHub answers `null` until a PR is first enqueued)
        // is an empty queue, not a shape it cannot read.
        Some(Value::Null) => return Ok((branch, base, Vec::new(), None)),
        Some(q) => q
            .get("entries")
            .ok_or_else(|| bad("mergeQueue without entries"))?,
    };
    let nodes = entries
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("entries without nodes"))?;
    let has_next = entries
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("page without pageInfo"))?;
    let next = if has_next {
        Some(
            entries
                .pointer("/pageInfo/endCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("more pages but no cursor"))?
                .to_string(),
        )
    } else {
        None
    };
    let out = nodes
        .iter()
        .map(|n| {
            let position = n
                .get("position")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| bad("entry without a position"))?;
            let pr = n
                .pointer("/pullRequest/number")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| bad("entry without a PR"))?;
            let head = n
                .pointer("/pullRequest/headRefOid")
                .and_then(oid)
                .ok_or_else(|| bad("entry head is not a commit id"))?;
            let state = n
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let group = match present(n.pointer("/headCommit")) {
                None => None,
                Some(c) => {
                    let commit = c
                        .get("oid")
                        .and_then(oid)
                        .ok_or_else(|| bad("group commit is not a commit id"))?;
                    let base = match present(n.pointer("/baseCommit")) {
                        None => None,
                        Some(b) => Some(
                            b.get("oid")
                                .and_then(oid)
                                .ok_or_else(|| bad("group base is not a commit id"))?,
                        ),
                    };
                    Some(Group {
                        commit,
                        base,
                        parents: c
                            .pointer("/parents/nodes")
                            .and_then(Value::as_array)
                            .map(|ps| {
                                ps.iter()
                                    .filter_map(|p| p.get("oid").and_then(oid))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                }
            };
            Ok(Entry {
                position,
                pr,
                head,
                state,
                group,
            })
        })
        .collect::<Result<Vec<_>, QueueError>>()?;
    Ok((branch, base, out, next))
}

/// Read the whole queue, every page, in position order.
///
/// # Errors
///
/// Any page that cannot be fetched or parsed, a cursor that repeats, a queue
/// deeper than `MAX_PAGES` pages, or two entries at one position.
pub fn read_snapshot(api: &GhQueueApi) -> Result<Snapshot, QueueError> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut first: Option<(String, String)> = None;
    let mut complete = false;
    for _ in 0..MAX_PAGES {
        let (branch, base, page, next) = parse_page(&api.forecast_page(cursor.as_deref())?)?;
        first.get_or_insert((branch, base));
        entries.extend(page);
        match next {
            None => {
                complete = true;
                break;
            }
            Some(c) if cursor.as_deref() == Some(c.as_str()) => {
                return Err(shape_error("cursor did not advance"));
            }
            Some(c) => cursor = Some(c),
        }
    }
    if !complete {
        return Err(shape_error(&format!("merge queue deeper than {MAX_PAGES} pages")));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(dup) = entries.iter().find(|e| !seen.insert(e.position)) {
        return Err(shape_error(&format!("two queue entries at position {}", dup.position)));
    }
    entries.sort_by_key(|e| e.position);
    let (branch, base) = first.unwrap_or_default();
    Ok(Snapshot {
        branch,
        base,
        entries,
    })
}

// --- The pure core ----------------------------------------------------------

/// How many leading entries of `first` are exactly what `second` shows, and
/// if not all, what moved at the first entry that is not: the base, a head,
/// or the queue itself.
#[must_use]
pub fn stable_prefix(first: &Snapshot, second: &Snapshot) -> (usize, Option<StaleReason>) {
    if first.base != second.base || first.branch != second.branch {
        return (0, Some(StaleReason::BaseMoved));
    }
    let same = |a: &Entry, b: &Entry| a.pr == b.pr && a.head == b.head;
    let k = first
        .entries
        .iter()
        .zip(&second.entries)
        .take_while(|(a, b)| same(a, b))
        .count();
    if k == first.entries.len() {
        return (k, None);
    }
    let reason = match second.entries.get(k) {
        Some(b) if b.pr == first.entries[k].pr => StaleReason::HeadReplaced,
        _ => StaleReason::QueueChanged,
    };
    (k, Some(reason))
}

/// Was the merge group GitHub built for `entry` built from the snapshot?
///
/// The group commit's first parent is the base it was built on (or, for a
/// group GitHub built as a chain, the previous entry's group commit); every
/// other parent is the head of this entry or of one ahead of it, and this
/// entry's own head is among them. Anything else is a mismatch: a group
/// built from a base or heads the queue no longer shows.
#[must_use]
pub fn verify_group(entry: &Entry, snapshot: &Snapshot) -> GroupCheck {
    let Some(group) = &entry.group else {
        return GroupCheck::None;
    };
    if let Some(base) = &group.base {
        if *base != snapshot.base {
            return GroupCheck::BaseMoved;
        }
    }
    let base = group.base.as_deref().unwrap_or(snapshot.base.as_str());
    let previous_group = snapshot
        .entries
        .iter()
        .find(|e| e.position + 1 == entry.position)
        .and_then(|e| e.group.as_ref())
        .map(|g| g.commit.as_str());
    let mut parents = group.parents.iter().map(String::as_str);
    let Some(first) = parents.next() else {
        return GroupCheck::ParentsMismatch;
    };
    if first != base && Some(first) != previous_group {
        return GroupCheck::ParentsMismatch;
    }
    let heads: Vec<&str> = parents.collect();
    let ahead: Vec<&str> = snapshot
        .entries
        .iter()
        .filter(|e| e.position < entry.position)
        .map(|e| e.head.as_str())
        .collect();
    if heads.is_empty()
        || !heads.contains(&entry.head.as_str())
        || !heads.iter().all(|h| *h == entry.head || ahead.contains(h))
    {
        return GroupCheck::ParentsMismatch;
    }
    GroupCheck::Verified
}

fn rehearse(snapshot: &Snapshot, merge: &mut dyn FnMut(&str, &Entry) -> Step) -> Vec<Step> {
    let mut onto = snapshot.base.clone();
    snapshot
        .entries
        .iter()
        .map(|entry| {
            let step = merge(&onto, entry);
            if let Step::Clean { commit } = &step {
                onto = commit.clone();
            }
            step
        })
        .collect()
}

/// The forecast over `snapshot`: rehearse it through `merge` (given the
/// commit to merge onto and the entry), then ask `recheck` for the queue as it
/// stands now (`None` when it cannot be read) and mark every entry the two
/// reads disagree about `stale`. Pure; the IO lives in [`run`].
#[must_use]
pub fn forecast(
    snapshot: &Snapshot,
    merge: &mut dyn FnMut(&str, &Entry) -> Step,
    recheck: &dyn Fn() -> Option<Snapshot>,
) -> Forecast {
    let replayed = rehearse(snapshot, merge);
    let second = recheck();
    let (stable, drift) = match &second {
        Some(s) => stable_prefix(snapshot, s),
        None => (0, Some(StaleReason::RecheckFailed)),
    };
    let mut assuming: Vec<&'static str> = Vec::new();
    let mut entries: Vec<EntryResult> = snapshot
        .entries
        .iter()
        .zip(&replayed)
        .enumerate()
        .map(|(i, (entry, step))| {
            let group_check = verify_group(entry, snapshot);
            // What this entry's result is conditioned on: the obstructions
            // *before* it, never its own.
            let so_far = assuming.clone();
            let outcome = if i >= stable {
                Outcome::Stale {
                    reason: drift.unwrap_or(StaleReason::QueueChanged),
                    replay: None,
                }
            } else {
                match step {
                    Step::Conflict { .. } => {
                        push_once(&mut assuming, "conflicting-entry-deferred");
                    }
                    Step::Unknown { .. } => push_once(&mut assuming, "unknown-entry-deferred"),
                    Step::Clean { .. } => {}
                }
                match group_check {
                    GroupCheck::BaseMoved => Outcome::Stale {
                        reason: StaleReason::GroupBaseMoved,
                        replay: Some(Box::new(step.outcome())),
                    },
                    GroupCheck::ParentsMismatch => Outcome::Stale {
                        reason: StaleReason::GroupParentsMismatch,
                        replay: Some(Box::new(step.outcome())),
                    },
                    _ => step.outcome(),
                }
            };
            EntryResult {
                position: entry.position,
                pr: entry.pr,
                head: entry.head.clone(),
                state: entry.state.clone(),
                outcome,
                group: entry.group.as_ref().map(|g| g.commit.clone()),
                group_check,
                assuming: so_far,
            }
        })
        .collect();
    if let Some(s) = &second {
        for e in &s.entries {
            if !snapshot.entries.iter().any(|f| f.pr == e.pr) {
                entries.push(EntryResult {
                    position: e.position,
                    pr: e.pr,
                    head: e.head.clone(),
                    state: e.state.clone(),
                    outcome: Outcome::Stale {
                        reason: StaleReason::QueueChanged,
                        replay: None,
                    },
                    group: e.group.as_ref().map(|g| g.commit.clone()),
                    group_check: GroupCheck::None,
                    assuming: Vec::new(),
                });
            }
        }
    }
    entries.sort_by_key(|e| e.position);
    let first_obstruction = entries
        .iter()
        .position(|e| !matches!(e.outcome, Outcome::Clean));
    Forecast {
        branch: snapshot.branch.clone(),
        base: snapshot.base.clone(),
        entries,
        first_obstruction,
    }
}

fn push_once(v: &mut Vec<&'static str>, item: &'static str) {
    if !v.contains(&item) {
        v.push(item);
    }
}

// --- The git rehearsal ------------------------------------------------------

/// The git-backed [`Step`] producer for one snapshot: fetches what the
/// checkout lacks, then merges each head onto the chain with `merge-tree`.
struct Replayer {
    root: PathBuf,
    deadline: Rc<Deadline>,
}

impl Replayer {
    /// Check the checkout and bring in the base and the heads the snapshot
    /// names, or say why the rehearsal cannot run at all.
    fn prepare(
        root: &Path,
        nwo: &str,
        snapshot: &Snapshot,
        deadline: Rc<Deadline>,
    ) -> Result<Self, UnknownReason> {
        let r = Self {
            root: root.to_path_buf(),
            deadline,
        };
        if !crate::git_utils::is_git_repo(root) {
            return Err(UnknownReason::NoCheckout);
        }
        if !supports_merge_tree(Some(root)) {
            return Err(UnknownReason::GitWithoutMergeTree);
        }
        if !r.origin_is(nwo) {
            return Err(UnknownReason::CheckoutMismatch);
        }
        if !r.ensure_commit(&format!("refs/heads/{}", snapshot.branch), &snapshot.base) {
            return Err(UnknownReason::BaseUnavailable);
        }
        r.ensure_heads(&snapshot.entries);
        Ok(r)
    }

    /// Whether the checkout's `origin` is the repository `nwo` names. Read
    /// from the configuration rather than `git remote get-url`, so a URL
    /// rewritten for transport (`url.<base>.insteadOf`) still names the
    /// repository the operator configured.
    fn origin_is(&self, nwo: &str) -> bool {
        let Ok((code, url)) =
            self.git(&["config", "--get", "remote.origin.url"], PROBE_TIMEOUT, false)
        else {
            return false;
        };
        code == 0
            && crate::forge_cmd::parse_nwo_from_remote_url(url.trim())
                .is_some_and(|origin| origin.eq_ignore_ascii_case(nwo))
    }

    /// Run `git args…` in the checkout, bounded by `timeout` clamped to what
    /// remains of the budget. The exit code (a signalled git has none, and
    /// reads as `-1`) and stdout; `Err` names why nothing can be concluded.
    fn git(
        &self,
        args: &[&str],
        timeout: Duration,
        ident: bool,
    ) -> Result<(i32, String), UnknownReason> {
        let timeout = timeout.min(self.deadline.remaining());
        if timeout.is_zero() {
            return Err(UnknownReason::DeadlineSpent);
        }
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        if ident {
            cmd.env("GIT_AUTHOR_NAME", COMMIT_IDENT.0)
                .env("GIT_AUTHOR_EMAIL", COMMIT_IDENT.1)
                .env("GIT_COMMITTER_NAME", COMMIT_IDENT.0)
                .env("GIT_COMMITTER_EMAIL", COMMIT_IDENT.1)
                .env("GIT_AUTHOR_DATE", COMMIT_DATE)
                .env("GIT_COMMITTER_DATE", COMMIT_DATE);
        }
        match crate::cmd_out::run_command(cmd, timeout) {
            crate::cmd_out::CmdOutcome::Ran(out) => Ok((
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )),
            crate::cmd_out::CmdOutcome::Unavailable(_) => Err(UnknownReason::GitFailed),
        }
    }

    /// Is `sha` present as a commit?
    fn has_commit(&self, sha: &str) -> Result<bool, UnknownReason> {
        Ok(self
            .git(&["cat-file", "-e", &format!("{sha}^{{commit}}")], PROBE_TIMEOUT, false)?
            .0
            == 0)
    }

    /// Fetch `spec` from `origin` and confirm `sha` is then present: no
    /// refspec destination, no `FETCH_HEAD`, no tags, no auto-maintenance,
    /// no write to the worktree, the index or `HEAD`. The caller's `spec`
    /// is the base, `refs/heads/<branch>`, which maps through
    /// `remote.origin.fetch` — so like any fetch it may fast-forward
    /// `refs/remotes/origin/<branch>`.
    fn ensure_commit(&self, spec: &str, sha: &str) -> bool {
        self.has_commit(sha).unwrap_or(false)
            || (self.fetch(&[spec]).is_ok() && self.has_commit(sha).unwrap_or(false))
    }

    /// Fetch `specs` from `origin` with no refspec destination and no
    /// `FETCH_HEAD`: the worktree, the index and `HEAD` stay untouched. A
    /// spec that maps through `remote.origin.fetch` — the base's
    /// `refs/heads/<branch>`, unlike a head's `refs/pull/<n>/head` — may
    /// fast-forward `refs/remotes/origin/<branch>`, as any fetch would.
    /// `Ok` only for a zero exit: git aborts a fetch with one unknown ref
    /// whole.
    fn fetch(&self, specs: &[&str]) -> Result<(), UnknownReason> {
        let mut args: Vec<&str> = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "origin",
            "--",
        ];
        args.extend(specs.iter().copied());
        match self.git(&args, FETCH_TIMEOUT, false) {
            Ok((0, _)) => Ok(()),
            Ok(_) => Err(UnknownReason::GitFailed),
            Err(reason) => Err(reason),
        }
    }

    /// Bring in every head the checkout lacks, one batched fetch per
    /// [`FETCH_BATCH`]. A batch with one missing ref fails whole, so a failed
    /// batch is retried one head at a time; a head still absent afterwards is
    /// `unknown` when its step runs, never assumed.
    fn ensure_heads(&self, entries: &[Entry]) {
        let missing: Vec<&Entry> = entries
            .iter()
            .filter(|e| !self.has_commit(&e.head).unwrap_or(false))
            .collect();
        for batch in missing.chunks(FETCH_BATCH) {
            let specs: Vec<String> = batch
                .iter()
                .map(|e| format!("refs/pull/{}/head", e.pr))
                .collect();
            let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
            if self.fetch(&specs).is_ok() {
                continue;
            }
            for e in batch {
                let _ = self.fetch(&[&format!("refs/pull/{}/head", e.pr)]);
            }
        }
    }

    /// Merge `entry`'s head onto `onto`.
    fn step(&self, onto: &str, entry: &Entry) -> Step {
        let unknown = |reason| Step::Unknown { reason };
        match self.has_commit(&entry.head) {
            Ok(true) => {}
            Ok(false) => return unknown(UnknownReason::HeadUnfetchable),
            Err(reason) => return unknown(reason),
        }
        let (code, out) = match self.git(
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                onto,
                &entry.head,
            ],
            GIT_TIMEOUT,
            false,
        ) {
            Ok(ok) => ok,
            Err(reason) => return unknown(reason),
        };
        let mut lines = out.lines();
        let Some(tree) = lines.next().filter(|l| is_oid(l)) else {
            return unknown(UnknownReason::GitFailed);
        };
        match code {
            0 => {
                if lines.any(|l| !l.trim().is_empty()) {
                    return unknown(UnknownReason::GitFailed);
                }
            }
            1 => {
                let paths: Vec<String> = lines
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect();
                return if paths.is_empty() {
                    unknown(UnknownReason::GitFailed)
                } else {
                    Step::Conflict { paths }
                };
            }
            _ => return unknown(UnknownReason::GitFailed),
        }
        let (code, commit) = match self.git(
            &[
                "commit-tree",
                tree,
                "-p",
                onto,
                "-p",
                &entry.head,
                "-m",
                COMMIT_MESSAGE,
            ],
            GIT_TIMEOUT,
            true,
        ) {
            Ok(ok) => ok,
            Err(reason) => return unknown(reason),
        };
        let commit = commit.trim();
        if code != 0 || !is_oid(commit) {
            return unknown(UnknownReason::GitFailed);
        }
        Step::Clean {
            commit: commit.to_string(),
        }
    }
}

// --- The verb ---------------------------------------------------------------

/// Run `forge merge-queue forecast` against `env`.
#[must_use]
pub fn run(env: &Env, repo: Option<&String>) -> Report {
    let Some(nwo) = env.nwo(repo) else {
        return super::unresolved_repo();
    };
    let api = match GhQueueApi::new(&env.gh, &nwo) {
        Ok(api) => api,
        Err(e) => return Report::queue(&e),
    };
    let snapshot = match read_snapshot(&api) {
        Ok(s) => s,
        Err(e) => return Report::queue(&e),
    };
    // An empty queue needs no rehearsal, and nothing in it can go stale.
    let prepared = if snapshot.entries.is_empty() {
        Ok(None)
    } else {
        Replayer::prepare(&env.root, &nwo, &snapshot, Deadline::new(BUDGET)).map(Some)
    };
    let (replayer, unavailable) = match prepared {
        Ok(Some(r)) => (Some(r), None),
        Ok(None) => (None, None),
        Err(reason) => (None, Some(reason)),
    };
    let mut merge = |onto: &str, entry: &Entry| match &replayer {
        Some(r) => r.step(onto, entry),
        None => Step::Unknown {
            reason: unavailable.unwrap_or(UnknownReason::GitFailed),
        },
    };
    // Only a checkout that can rehearse has anything to go stale; an empty
    // queue or an unavailable one skips the second forge read.
    let recheck = || {
        if replayer.is_some() {
            read_snapshot(&api).ok()
        } else {
            Some(snapshot.clone())
        }
    };
    let forecast = forecast(&snapshot, &mut merge, &recheck);
    Report {
        stdout: forecast.lines(&nwo),
        stderr: Vec::new(),
        code: if forecast.answered() { 0 } else { 3 },
    }
}

#[cfg(test)]
#[path = "forecast_tests.rs"]
mod tests;
