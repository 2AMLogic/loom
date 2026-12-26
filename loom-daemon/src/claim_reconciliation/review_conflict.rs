//! Proactive base-conflict signal for PRs waiting in the review queue
//! (issue #8922).
//!
//! Before this pass, `loom:merge-conflict` was only ever applied *beside* a
//! Judge verdict (judge-merge-conflicts.md's "If DIRTY" fallback) or stripped by
//! [`super::forge::reconcile_pr_verdicts`] as a per-tree companion of a stale
//! verdict. Nothing applied it to a `loom:review-requested` PR whose **base**
//! moved underneath it, so a PR that could not land looked exactly like one
//! that could (#8909 sat `CONFLICTING` for ~25 minutes carrying only
//! `loom:review-requested`). A Judge that claimed it reviewed a tree that could
//! not merge; the rebase that followed moved the head, the verdict went stale,
//! and the PR made a full lap for nothing.
//!
//! # What the pass does, per tick
//!
//! - **Flag.** An open `loom:review-requested` PR GitHub reports as
//!   `mergeable=CONFLICTING` gets the exact transition Judge applies by hand
//!   when it finds a DIRTY PR: `loom:review-requested` → `loom:changes-requested`
//!   + `loom:merge-conflict`. Doctor can repair it if the PR's gates allow it. Judge's
//!   find-work query is `--label loom:review-requested`, so Judge no longer
//!   claims it. The comment written first carries both [`BASE_CONFLICT_MARKER`] and a
//!   `loom:verdict-sha … verdict=changes-requested` marker for the current head,
//!   so the stale-verdict pass reads the new `loom:changes-requested` as
//!   `Fresh` (never anchors it) and clears it on its own the moment a Doctor
//!   rebase moves the head. Several hosts flag the same conflict at once; the
//!   thread keeps one notice ([`notice`], #17667).
//! - **Clear.** A PR carrying `loom:merge-conflict` (and not
//!   `loom:review-requested`) that GitHub now reports `MERGEABLE` is returned to
//!   `loom:review-requested` — but **only when this pass is the one that put it
//!   there**: the newest comment carrying any of [`BASE_CONFLICT_MARKER`],
//!   [`BASE_CONFLICT_CLEARED_MARKER`], or a verdict-sha marker must be our flag.
//!   A Judge's own DIRTY fallback (or any later real verdict) is never undone
//!   by this pass; Doctor owns those.
//!
//! - **Flag an approved PR (#12041).** A Judge-approved `loom:pr` PR that goes
//!   `CONFLICTING` is flagged the same way (its approval is set aside: the tree
//!   no longer merges), so Doctor sees it without waiting for Champion to
//!   attempt the merge. `loom:review-requested` **and** `loom:pr` are both
//!   removed when present. Clearing returns it to `loom:review-requested`,
//!   never to `loom:pr` — the rebase invalidated the approval.
//! - **Label only.** A `CONFLICTING` `loom:pr` PR carrying `loom:operator` (or
//!   its retired names) or `loom:sequenced` gets `loom:merge-conflict` and
//!   nothing else: no comment, no state swap. When such a PR turns
//!   `MERGEABLE`, that label alone is removed again.
//!
//! - **Stale label at re-review (#17035).** A Doctor hand-back restores
//!   `loom:review-requested` but leaves `loom:merge-conflict` beside it. On a
//!   positively `MERGEABLE` head that label alone is removed again — the same
//!   label-only cleanup the approved-PR path already does, reached from the
//!   review queue. It is never removed while the orphan-stack pass's
//!   current-head recovery signal stands ([`orphan_flag_at_head`]), and an
//!   `UNKNOWN` or still-`CONFLICTING` head keeps it.
//!
//! # What it never does
//!
//! - Act from the listing alone. The PR is re-read before each transition
//!   ([`still_due`]). Flagging also checks separately before posting and
//!   before relabeling, since the PR can move on between those writes.
//! - `mergeable=UNKNOWN` (GitHub computes mergeability lazily and reports
//!   `UNKNOWN` while recomputing) is **no information**: no label changes in
//!   either direction; the next tick re-reads it. Same rule as
//!   `champion-held-pr-staleness.md` (#8552).
//! - A PR carrying [`VERDICT_HOLD_LABELS`] is never touched — except the
//!   operator-hold label-only case above. `loom:blocked` and `loom:frozen`
//!   are never touched, not even label-only.
//! - A PR with an agent mid-flight on it (`loom:reviewing` / `loom:treating`)
//!   is left to that agent — Judge's own DIRTY path handles a conflict it
//!   discovers mid-review, and relabeling under it would race its verdict write.
//!
//! Kill switch: [`REVIEW_CONFLICT_ENABLED_ENV`] (default ON), nested inside the
//! master `LOOM_STALE_CLAIM_RECONCILE` switch like the verdict pass.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{anyhow, Result};

use super::open_pr_listing::{self, RestPull};
use super::{
    body_carries_verdict_marker, gh_call, VerdictKind, VERDICT_HOLD_LABELS, VERDICT_MARKER_PREFIX,
};
use crate::rate_limit_breaker::report::{BreakerHandle, ProbeMode};

// One notice per conflict across hosts (#17667).
#[path = "review_conflict_notice.rs"]
mod notice;

/// Kill switch for this pass (`0`/`false`/`no`/`off` disables). Defaults ON.
pub const REVIEW_CONFLICT_ENABLED_ENV: &str = "LOOM_REVIEW_CONFLICT_RECONCILE";

/// Stamped into the comment that flags a review-queue PR as base-conflicting.
pub const BASE_CONFLICT_MARKER: &str = "<!-- loom:base-conflict flagged -->";

/// Stamped into the comment that returns a formerly-conflicting PR to review.
pub const BASE_CONFLICT_CLEARED_MARKER: &str = "<!-- loom:base-conflict cleared -->";

const REVIEW_REQUESTED: &str = "loom:review-requested";
const APPROVED: &str = "loom:pr";
const CHANGES_REQUESTED: &str = "loom:changes-requested";
const MERGE_CONFLICT: &str = "loom:merge-conflict";

/// An agent is actively working the PR — leave it to them.
const IN_FLIGHT_LABELS: [&str; 2] = ["loom:reviewing", "loom:treating"];

/// Is this pass enabled? See [`REVIEW_CONFLICT_ENABLED_ENV`].
#[must_use]
pub fn review_conflict_enabled() -> bool {
    crate::env_flag::env_default_on(REVIEW_CONFLICT_ENABLED_ENV)
}

/// GitHub's `mergeable` field. Anything other than the two definite answers
/// (including a missing field) is [`Mergeable::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

impl Mergeable {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("MERGEABLE") => Self::Mergeable,
            Some("CONFLICTING") => Self::Conflicting,
            _ => Self::Unknown,
        }
    }

    /// REST `GET pulls/{n}`'s boolean form (#10349): `null` (still being
    /// computed) or absent is [`Self::Unknown`], exactly like GraphQL's
    /// `UNKNOWN`.
    #[must_use]
    pub fn from_rest(raw: Option<bool>) -> Self {
        match raw {
            Some(true) => Self::Mergeable,
            Some(false) => Self::Conflicting,
            None => Self::Unknown,
        }
    }
}

/// An open PR from either listing, trimmed to what [`decide_review_conflict`]
/// needs.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictPr {
    pub number: u32,
    pub head_sha: Option<String>,
    pub mergeable: Mergeable,
    pub labels: Vec<String>,
    /// The listing's `updatedAt` — the version stamp the `ClearIfOurs`
    /// comment scan is cached under (#10089).
    pub updated_at: Option<String>,
}

impl ConflictPr {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

/// Why [`decide_review_conflict`] left a PR alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKeepReason {
    /// `mergeable=UNKNOWN` — no information; re-read next tick.
    Unknown,
    /// Carries a [`VERDICT_HOLD_LABELS`] hold.
    Held,
    /// `loom:reviewing` / `loom:treating` — an agent owns it right now.
    InFlight,
    /// Conflicting, but no resolvable head SHA to record the verdict against.
    NoHeadSha,
    /// Nothing to change (clean review-queue PR, a conflict already flagged,
    /// or a PR outside this pass's label set).
    NoChange,
}

/// The decision for one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictAction {
    /// Move `loom:review-requested` → `loom:changes-requested` +
    /// `loom:merge-conflict`, recording `head_sha`.
    Flag {
        head_sha: String,
    },
    /// A conflicting `loom:pr` PR that is operator-held or sequenced: add
    /// `loom:merge-conflict` only (#12041) — no comment, no state change.
    LabelOnly,
    /// A mergeable `loom:pr` PR still carrying a label-only or stale
    /// `loom:merge-conflict`: remove that label and change nothing else.
    LabelClear,
    /// A mergeable `loom:review-requested` PR still carrying a stale
    /// `loom:merge-conflict` (a Doctor hand-back left it, #17035): remove that
    /// label and change nothing else — the review state is already right.
    RereviewLabelClear,
    /// Mergeable again and carrying `loom:merge-conflict`: return it to review
    /// **if** [`notice::our_flag`] confirms this pass flagged it.
    ClearIfOurs,
    Keep(ConflictKeepReason),
}

/// Pure decision function — no I/O.
#[must_use]
pub fn decide_review_conflict(pr: &ConflictPr) -> ConflictAction {
    // An operator-held `loom:pr` PR is read (label-only, #12041); any other
    // hold — `loom:blocked`, `loom:frozen` — is never touched.
    let operator_only = pr.has(APPROVED)
        && VERDICT_HOLD_LABELS.iter().any(|l| pr.has(l))
        && pr
            .labels
            .iter()
            .filter(|l| VERDICT_HOLD_LABELS.contains(&l.as_str()))
            .all(|l| crate::work_finder::OPERATOR_HOLD_NAMES.contains(&l.as_str()));
    if !operator_only && VERDICT_HOLD_LABELS.iter().any(|l| pr.has(l)) {
        return ConflictAction::Keep(ConflictKeepReason::Held);
    }
    if IN_FLIGHT_LABELS.iter().any(|l| pr.has(l)) {
        return ConflictAction::Keep(ConflictKeepReason::InFlight);
    }
    match pr.mergeable {
        Mergeable::Unknown => ConflictAction::Keep(ConflictKeepReason::Unknown),
        Mergeable::Conflicting if pr.has(REVIEW_REQUESTED) => match pr.head_sha.as_deref() {
            Some(sha) if !sha.is_empty() => ConflictAction::Flag {
                head_sha: sha.to_string(),
            },
            _ => ConflictAction::Keep(ConflictKeepReason::NoHeadSha),
        },
        Mergeable::Conflicting
            if pr.has(APPROVED)
                && (operator_only || pr.has(super::merge_sequence::SEQUENCE_LABEL)) =>
        {
            if pr.has(MERGE_CONFLICT) {
                ConflictAction::Keep(ConflictKeepReason::NoChange)
            } else {
                ConflictAction::LabelOnly
            }
        }
        Mergeable::Conflicting if pr.has(APPROVED) => match pr.head_sha.as_deref() {
            Some(sha) if !sha.is_empty() => ConflictAction::Flag {
                head_sha: sha.to_string(),
            },
            _ => ConflictAction::Keep(ConflictKeepReason::NoHeadSha),
        },
        // The label-only path writes no flag comment, so `ClearIfOurs` could
        // never recognise its label: drop it directly. The Flag path removes
        // `loom:pr`, so a mergeable `loom:pr` + `loom:merge-conflict` PR is
        // never our flag - whether label-only or a stale label a Doctor left
        // behind before the Judge approved. Leaving it would strand the PR:
        // `decide_pr` skips approved PRs carrying the label.
        Mergeable::Mergeable if pr.has(APPROVED) && pr.has(MERGE_CONFLICT) => {
            ConflictAction::LabelClear
        }
        // #17035: a hand-back left the conflict label beside the restored
        // review label, so neither the approved-PR cleanup above nor
        // `ClearIfOurs` below (which needs `loom:changes-requested`) reached
        // it. GitHub says this head merges: the label is stale.
        Mergeable::Mergeable if pr.has(REVIEW_REQUESTED) && pr.has(MERGE_CONFLICT) => {
            ConflictAction::RereviewLabelClear
        }
        // A held PR is never cleared otherwise.
        Mergeable::Mergeable if operator_only => ConflictAction::Keep(ConflictKeepReason::Held),
        Mergeable::Mergeable if pr.has(MERGE_CONFLICT) && !pr.has(REVIEW_REQUESTED) => {
            ConflictAction::ClearIfOurs
        }
        _ => ConflictAction::Keep(ConflictKeepReason::NoChange),
    }
}

enum ConflictComment<'a> {
    /// A flag without a usable head can still establish ownership for clearing.
    Flagged(Option<&'a str>),
    /// This pass cleared a conflict: the notice it resolved, when it says.
    Cleared(Option<u64>),
    /// A review verdict.
    Ended,
}

/// Second line of a cleared comment: the notice it resolved.
const RESOLVES_PREFIX: &str = "<!-- loom:base-conflict-resolves flag=";

fn flag_head(line: &str) -> Option<&str> {
    line.strip_prefix(VERDICT_MARKER_PREFIX)?
        .strip_suffix(" verdict=changes-requested -->")
        .filter(|head| crate::merge_pr::sequence::is_full_sha(head))
}

/// Read a state transition from a trusted comment. Conflict notices have a
/// leading marker. A later review verdict can also end the conflict, but a
/// quoted flag (including its paired verdict line) is ordinary discussion.
fn conflict_comment(body: &str) -> Option<ConflictComment<'_>> {
    let mut lines = body.trim_start_matches(['\r', '\n']).lines();
    match lines.next()?.trim_end() {
        BASE_CONFLICT_MARKER => {
            return Some(ConflictComment::Flagged(lines.next().and_then(flag_head)));
        }
        BASE_CONFLICT_CLEARED_MARKER => {
            let flag = lines.next().and_then(|line| {
                line.trim_end()
                    .strip_prefix(RESOLVES_PREFIX)?
                    .strip_suffix(" -->")?
                    .parse()
                    .ok()
            });
            return Some(ConflictComment::Cleared(flag));
        }
        _ => {}
    }
    if !body.contains(VERDICT_MARKER_PREFIX) {
        return None;
    }

    let visible = crate::park_record::blank_code_and_quotes(body);
    let mut previous_was_flag = false;
    for line in visible.lines() {
        let paired_verdict = previous_was_flag && flag_head(line.trim()).is_some();
        previous_was_flag = line.trim() == BASE_CONFLICT_MARKER;
        if !paired_verdict
            && line.contains(VERDICT_MARKER_PREFIX)
            && [VerdictKind::Approved, VerdictKind::ChangesRequested]
                .into_iter()
                .any(|kind| body_carries_verdict_marker(line, kind))
        {
            return Some(ConflictComment::Ended);
        }
    }
    None
}

/// Did THIS pass put the PR in its current conflict state? Scans `bodies`
/// (oldest first) newest-first for the first comment carrying any
/// state-changing marker; `true` only if that comment is our flag. A Judge
/// verdict (verdict-sha marker without our flag), or our own cleared marker,
/// means the current labels are not ours to undo.
#[cfg(test)]
fn flag_is_latest(bodies: &[String]) -> bool {
    let thread: Vec<_> = bodies
        .iter()
        .map(|body| crate::claim_reconciliation::merge_sequence::landing::ThreadComment {
            id: None,
            author: None,
            body: body.clone(),
        })
        .collect();
    notice::our_flag(&thread).is_some()
}

/// The flag comment. Carries a changes-requested verdict-sha marker so the
/// stale-verdict pass treats the new label as a fresh verdict on `head_sha`.
#[must_use]
pub fn flag_comment_body(head_sha: &str) -> String {
    flag_comment_body_removing(head_sha, &[REVIEW_REQUESTED])
}

/// [`flag_comment_body`] naming the label(s) the flag removes. When that
/// includes `loom:pr`, the approval is said to be set aside (#12041).
#[must_use]
pub fn flag_comment_body_removing(head_sha: &str, removed: &[&str]) -> String {
    let removed_list = removed
        .iter()
        .map(|l| format!("`{l}`"))
        .collect::<Vec<_>>()
        .join(" + ");
    let (heading, why) = if removed.contains(&APPROVED) {
        (
            "moved out of the merge queue",
            "the base branch moved, this tree no longer merges cleanly, and the rebase that must \
             follow will move the head — so the earlier approval is set aside rather than merged \
             on",
        )
    } else {
        (
            "moved out of the review queue",
            "the base branch moved and this tree no longer merges cleanly. Reviewing it now would \
             review a tree that cannot land, and the rebase that must follow would invalidate \
             that review anyway",
        )
    };
    format!(
        "{BASE_CONFLICT_MARKER}\n\
         {VERDICT_MARKER_PREFIX}{head_sha} verdict=changes-requested -->\n\
         **Merge conflict with the base branch — {heading}**\n\n\
         GitHub reports this PR as `mergeable=CONFLICTING` at head `{head_sha}`: {why}.\n\n\
         - Removed: {removed_list}\n\
         - Added: `{CHANGES_REQUESTED}` + `{MERGE_CONFLICT}`\n\n\
         Doctor can repair the conflict when the PR's holds and repair-cycle limit allow it. \
         Resolve against the PR's base branch. This implies no judgment about the code. \
         A head move re-queues it for review automatically, and if the conflict \
         clears without one (e.g. the conflicting change is reverted) this pass returns it to \
         `{REVIEW_REQUESTED}` itself.\n\n\
         ---\n\
         *Automated by loom-daemon claim reconciliation (#8922)*"
    )
}

/// Does a trusted comment flag THIS head as an orphaned stack child
/// (`<!-- loom:orphan-stack flagged parent=<N> head=<sha> -->`, #12760)? That
/// flag puts the same `loom:merge-conflict` on the PR as a recovery signal
/// for Doctor, so at the head it names the label is not stale. A flag naming
/// an earlier head is spent: the orphan pass re-evaluates once the head moves.
#[must_use]
pub fn orphan_flag_at_head(bodies: &[String], head_sha: &str) -> bool {
    super::orphan_stack::active_flag_at_head(bodies, head_sha).is_some()
}

/// The orphan-stack signal on `pr`, or `true` when it could not be read: an
/// unreadable thread is never "no signal", so the label stays for this tick.
/// #10089: the answer is reused until the PR's `updatedAt` moves (a later flag
/// is a new comment and bumps it).
fn orphan_signal_or_unknown(gh_bin: &Path, root: &Path, pr: &ConflictPr) -> bool {
    let key =
        super::read_cache::key(root, pr.number, "conflict-orphan-signal", pr.updated_at.as_deref());
    let bin = gh_bin.to_string_lossy();
    super::read_cache::CONFLICT_ORPHAN_SIGNAL
        .get_or(key, || {
            let head = pr.head_sha.as_deref().unwrap_or_default();
            let bodies = crate::merge_pr::sequence::fetch_trusted_bodies_as(
                "review_conflict.orphan_signal",
                &bin,
                root,
                "{owner}/{repo}",
                pr.number,
            )?;
            Some(orphan_flag_at_head(&bodies, head))
        })
        .unwrap_or(true)
}

/// Run `gh pr <args…>` in `root` with the per-root credential and `LOOM_REPO`
/// applied, returning stdout on success.
fn gh_pr(gh_bin: &Path, root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let inv = match args.first().copied() {
        Some("comment") => gh_call::write("review_conflict.pr_comment", gh_bin, root),
        _ => gh_call::write("review_conflict.pr_edit", gh_bin, root),
    };
    let out = gh_call::output(inv.args(["pr"]).args(args).args(gh_call::loom_repo_flag()))?;
    if !out.status.success() {
        return Err(anyhow!(
            "gh pr {} failed in {}: {}",
            args.first().copied().unwrap_or_default(),
            root.display(),
            gh_call::stderr(&out)
        ));
    }
    Ok(out.stdout)
}

/// [`gh_pr`], re-run once after a forced per-owner re-mint when the write is
/// refused as not accessible by the integration (#9247).
fn gh_pr_retrying<T>(root: &Path, verb: &str, attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let op = match verb {
        "comment" => "review_conflict.pr_comment",
        _ => "review_conflict.pr_edit",
    };
    crate::stale_token_retry::run(op, root, attempt)
}

/// The PRs this pass decides on: those carrying `loom:review-requested`,
/// `loom:pr` (#12041) or `loom:merge-conflict`, keyed by number (a PR carrying both appears once).
///
/// The REST listing has no `mergeable` (#10349), so `mergeable` is asked per
/// candidate — but only for one whose decision it can change: a held or
/// in-flight PR is kept whatever GitHub says, so it is never read and stays
/// [`Mergeable::Unknown`].
///
/// The per-PR read answers `(mergeable, head_sha)` from one response, and a
/// read PR's `head_sha` is that one, never the listing row's (#10382): the
/// flag comment must name the head GitHub computed `mergeable` for. A read
/// with no head is [`Mergeable::Unknown`].
pub fn conflict_candidates(
    rows: &[RestPull],
    mut mergeable: impl FnMut(u32) -> (Mergeable, Option<String>),
) -> BTreeMap<u32, ConflictPr> {
    rows.iter()
        .filter(|r| {
            r.has_label(REVIEW_REQUESTED) || r.has_label(APPROVED) || r.has_label(MERGE_CONFLICT)
        })
        .map(|r| {
            let mut pr = ConflictPr {
                number: r.number,
                head_sha: r.head_sha.clone(),
                mergeable: Mergeable::Unknown,
                labels: r.labels.clone(),
                updated_at: r.updated_at.clone(),
            };
            if !matches!(
                decide_review_conflict(&pr),
                ConflictAction::Keep(ConflictKeepReason::Held | ConflictKeepReason::InFlight)
            ) {
                let (m, head_sha) = mergeable(r.number);
                if head_sha.is_some() {
                    pr.mergeable = m;
                }
                pr.head_sha = head_sha;
            }
            (r.number, pr)
        })
        .collect()
}

/// Re-read `pr` right before acting on `action`, which was decided from the
/// pass's listing (#17667): the PR as it is now, or `None` when it could not be
/// read, its head is not the one listed (`listed_head`), or `action` is no
/// longer what it needs. Then nothing is written; a PR that still needs
/// something is met again by the next pass.
fn still_due(
    gh_bin: &Path,
    root: &Path,
    pr: &ConflictPr,
    listed_head: Option<&str>,
    action: &ConflictAction,
    breaker: Option<&BreakerHandle>,
) -> Option<ConflictPr> {
    let live = open_pr_listing::live_pull(gh_bin, root, pr.number, breaker)?;
    let same_pr = live.state.as_deref() == Some("open")
        && live.head_sha == pr.head_sha
        && (listed_head.is_none() || live.head_sha.as_deref() == listed_head);
    let now = ConflictPr {
        number: pr.number,
        head_sha: live.head_sha,
        mergeable: Mergeable::from_rest(live.mergeable),
        labels: live.labels,
        updated_at: pr.updated_at.clone(),
    };
    if same_pr && decide_review_conflict(&now) == *action {
        return Some(now);
    }
    log::info!(
        "claim_reconciliation: PR #{} in {} moved on since it was listed — {action:?} skipped \
         (#17667)",
        pr.number,
        root.display()
    );
    None
}

/// Comment first, then relabel — a failed comment aborts before any label is
/// touched, so the transition never happens without its audit trail. A notice
/// that already stands for this conflict is that audit trail, so only the
/// labels are written; an unreadable thread aborts, since it may hold one.
fn flag(
    gh_bin: &Path,
    root: &Path,
    number: u32,
    head_sha: &str,
    mut recheck: impl FnMut() -> Option<ConflictPr>,
    writable: impl FnMut() -> Option<bool>,
) -> Result<Option<Vec<&'static str>>> {
    let n = number.to_string();
    let thread = notice::read(gh_bin, root, number)
        .ok_or_else(|| anyhow!("its comments could not be read; nothing written"))?;
    let mut standing = notice::standing(&thread, head_sha);
    if !standing.notices.is_empty() {
        let spent = notice::spent_through(gh_bin, root, number, &standing.notices, None)
            .ok_or_else(|| anyhow!("its timeline could not be read; nothing written"))?;
        standing.notices.retain(|c| c.id > spent);
    }
    let posted = if standing.notices.is_empty() {
        let out = gh_pr_retrying(root, "comment", || {
            let Some(live) = recheck() else {
                return Ok(None);
            };
            let body = flag_comment_body_removing(head_sha, &queue_labels(&live));
            gh_pr(gh_bin, root, &["comment", &n, "--body", &body]).map(Some)
        })?;
        let Some(out) = out else { return Ok(None) };
        Some(out)
    } else {
        None
    };
    let own = posted.as_deref().and_then(notice::posted_id);
    let relied_on = own.or_else(|| standing.notices.last().and_then(|c| c.id));

    let relabelled = gh_pr_retrying(root, "edit", || {
        let Some(live) = recheck() else {
            return Ok(None);
        };
        // A verdict may have ended this conflict since the notice was read.
        let now = notice::read(gh_bin, root, number)
            .ok_or_else(|| anyhow!("its comments could not be re-read; labels left alone"))?;
        if relied_on.is_some_and(|id| notice::ended_after(&now, head_sha, id)) {
            return Ok(None);
        }
        let removed = queue_labels(&live);
        let mut args = vec!["edit", n.as_str()];
        for label in &removed {
            args.extend(["--remove-label", label]);
        }
        args.extend([
            "--add-label",
            CHANGES_REQUESTED,
            "--add-label",
            MERGE_CONFLICT,
        ]);
        gh_pr(gh_bin, root, &args)?;
        Ok(Some(removed))
    });
    // Settle concurrent posts even if another host relabeled first.
    if posted.is_some() {
        notice::settle(gh_bin, root, number, head_sha, standing.boundary, own, writable);
    }
    relabelled
}

fn queue_labels(pr: &ConflictPr) -> Vec<&'static str> {
    [REVIEW_REQUESTED, APPROVED]
        .into_iter()
        .filter(|label| pr.has(label))
        .collect()
}

/// Relabel first, then comment — the cleared marker must not land unless the
/// labels actually moved, or the next tick would read it as "not ours" and
/// strand the PR.
fn clear(gh_bin: &Path, root: &Path, number: u32) -> Result<()> {
    // Read before relabeling: the comment names this notice, so it cannot end
    // a conflict flagged while it was on its way.
    let thread = notice::read(gh_bin, root, number)
        .ok_or_else(|| anyhow!("its comments could not be read; nothing written"))?;
    let resolves = notice::our_flag(&thread)
        .and_then(|c| c.id)
        .map(|id| format!("{RESOLVES_PREFIX}{id} -->\n"))
        .unwrap_or_default();
    let n = number.to_string();
    gh_pr(
        gh_bin,
        root,
        &[
            "edit",
            &n,
            "--remove-label",
            MERGE_CONFLICT,
            "--remove-label",
            CHANGES_REQUESTED,
            "--add-label",
            REVIEW_REQUESTED,
        ],
    )?;
    let body = format!(
        "{BASE_CONFLICT_CLEARED_MARKER}\n\
         {resolves}\
         **Base conflict resolved — returned to the review queue**\n\n\
         GitHub now reports this PR as `mergeable=MERGEABLE`. The `{MERGE_CONFLICT}` / \
         `{CHANGES_REQUESTED}` labels this pass applied are removed and `{REVIEW_REQUESTED}` is \
         restored.\n\n\
         ---\n\
         *Automated by loom-daemon claim reconciliation (#8922)*"
    );
    gh_pr(gh_bin, root, &["comment", &n, "--body", &body])?;
    Ok(())
}

/// Counters for one workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewConflictStats {
    pub checked: usize,
    pub flagged: usize,
    /// Conflicting operator-held / sequenced `loom:pr` PRs that got
    /// `loom:merge-conflict` only (#12041).
    pub labeled: usize,
    /// Mergeable held/sequenced `loom:pr` PRs whose label-only
    /// `loom:merge-conflict` was removed.
    pub label_cleared: usize,
    pub cleared: usize,
    /// Mergeable `loom:review-requested` PRs whose stale `loom:merge-conflict`
    /// (left by a Doctor hand-back) was removed (#17035).
    pub rereview_cleared: usize,
    /// Base conflicts NOT flagged because the PR is sequenced behind an open
    /// predecessor (#9686): the repair would be redundant until it lands.
    pub deferred: usize,
}

/// Run the pass over one workspace `root`. Best effort: any `gh` failure is
/// logged at `warn` and contributes nothing.
pub fn reconcile_review_conflicts(gh_bin: &Path, root: &Path) -> ReviewConflictStats {
    reconcile_review_conflicts_sharing(gh_bin, root).0
}

/// [`reconcile_review_conflicts`], also handing back the open-PR listing
/// it read — but only when this pass **attempted no write** on the
/// workspace and met no PR that had moved on, so the listing still describes
/// the forge as it is now. The
/// caller passes it to [`super::merge_sequence::reconcile_merge_sequences_with`],
/// which runs next on the same root and would otherwise list every open PR
/// again. Any attempted flag / clear / deferral (successful or not — a
/// half-applied transition is still a change) returns `None`, and the
/// sequence pass lists for itself exactly as before.
pub(super) fn reconcile_review_conflicts_sharing(
    gh_bin: &Path,
    root: &Path,
) -> (ReviewConflictStats, Option<Vec<RestPull>>) {
    let mut stats = ReviewConflictStats::default();
    if !review_conflict_enabled() {
        return (stats, None);
    }
    let raw = match open_pr_listing::list_open_prs(gh_bin, root) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("claim_reconciliation (review conflicts): {}: {e}", root.display());
            crate::rate_limit_breaker::global_observe_failure(
                &e.to_string(),
                "claim_reconciliation",
            );
            return (stats, None);
        }
    };
    // One handle for the whole candidate loop: a rate-limit failure on one
    // per-PR read trips it, and the remaining reads short-circuit (AC5).
    let breaker = BreakerHandle::global(ProbeMode::Inline);
    let prs = conflict_candidates(&raw, |n| {
        open_pr_listing::mergeable_of(gh_bin, root, n, breaker.as_ref())
    });
    stats.checked = prs.len();
    let mut listing_spent = false;

    for pr in prs.values() {
        let action = decide_review_conflict(pr);
        // Revalidate each transition from the live PR. Whatever the read
        // finds, we no longer share the original listing with the next pass.
        let mut recheck = || {
            listing_spent = true;
            let listed = raw.iter().find(|r| r.number == pr.number);
            let listed_head = listed.and_then(|r| r.head_sha.as_deref());
            still_due(gh_bin, root, pr, listed_head, &action, breaker.as_ref())
        };
        match &action {
            ConflictAction::Flag { head_sha } => {
                let Some(pr) = recheck() else { continue };
                // #9686 deferral: a PR sequenced behind an OPEN predecessor
                // would have its base repaired redundantly — the predecessor
                // landing moves the base again. Skip the flag; record the
                // deferral on the PR (idempotently) instead. Only THIS
                // pass's automated routing defers: a Judge verdict never
                // reaches this branch, and once the predecessor lands (or
                // the hold voids/releases) the ordinary flag fires.
                let sequenced = pr.has(super::merge_sequence::SEQUENCE_LABEL);
                if sequenced {
                    match super::merge_sequence::defer_flag_decision(
                        gh_bin, root, pr.number, head_sha,
                    ) {
                        Ok(Some(marker)) => {
                            match super::merge_sequence::defer_repair(
                                gh_bin,
                                root,
                                pr.number,
                                &marker,
                                || recheck().is_some(),
                            ) {
                                Ok(()) => {
                                    stats.deferred += 1;
                                    log::info!(
                                        "claim_reconciliation: PR #{} in {} is CONFLICTING but \
                                         sequenced behind open #{} — base repair deferred (#9686)",
                                        pr.number,
                                        root.display(),
                                        marker.after
                                    );
                                }
                                Err(e) => log::warn!(
                                    "claim_reconciliation: failed to record deferral on PR #{} \
                                     in {}: {e}",
                                    pr.number,
                                    root.display()
                                ),
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!(
                                "claim_reconciliation: could not evaluate sequencing state for \
                                 PR #{} in {}: {e} — flagging the conflict anyway (fail open \
                                 toward repair, never toward suppression)",
                                pr.number,
                                root.display()
                            );
                        }
                    }
                }
                let current = || {
                    recheck()
                        .filter(|live| live.has(super::merge_sequence::SEQUENCE_LABEL) == sequenced)
                };
                let writable = || {
                    let live =
                        open_pr_listing::live_pull(gh_bin, root, pr.number, breaker.as_ref())?;
                    let held = live
                        .labels
                        .iter()
                        .any(|l| VERDICT_HOLD_LABELS.contains(&l.as_str()));
                    Some(live.state.as_deref() == Some("open") && !held)
                };
                match flag(gh_bin, root, pr.number, head_sha, current, writable) {
                    Ok(Some(removed)) => {
                        stats.flagged += 1;
                        log::warn!(
                            "claim_reconciliation: PR #{} in {} is CONFLICTING with its base at \
                             {head_sha} — moved from {} to loom:changes-requested + \
                             loom:merge-conflict (#8922, #12041)",
                            pr.number,
                            root.display(),
                            removed.join(" + ")
                        );
                    }
                    Ok(None) => {}
                    Err(e) => log::warn!(
                        "claim_reconciliation: failed to flag base conflict on PR #{} in {}: {e}",
                        pr.number,
                        root.display()
                    ),
                }
            }
            ConflictAction::LabelOnly => {
                match gh_pr_retrying(root, "edit", || {
                    if recheck().is_none() {
                        return Ok(None);
                    }
                    gh_pr(
                        gh_bin,
                        root,
                        &[
                            "edit",
                            &pr.number.to_string(),
                            "--add-label",
                            MERGE_CONFLICT,
                        ],
                    )
                    .map(Some)
                }) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        stats.labeled += 1;
                        log::info!(
                            "claim_reconciliation: PR #{} in {} is CONFLICTING and held/sequenced \
                             — labelled loom:merge-conflict only (#12041)",
                            pr.number,
                            root.display()
                        );
                    }
                    Err(e) => log::warn!(
                        "claim_reconciliation: failed to label base conflict on PR #{} in {}: {e}",
                        pr.number,
                        root.display()
                    ),
                }
            }
            ConflictAction::LabelClear => {
                match gh_pr_retrying(root, "edit", || {
                    if recheck().is_none() {
                        return Ok(None);
                    }
                    gh_pr(
                        gh_bin,
                        root,
                        &[
                            "edit",
                            &pr.number.to_string(),
                            "--remove-label",
                            MERGE_CONFLICT,
                        ],
                    )
                    .map(Some)
                }) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        stats.label_cleared += 1;
                        log::info!(
                            "claim_reconciliation: PR #{} in {} is MERGEABLE again and \
                             held/sequenced — removed loom:merge-conflict only",
                            pr.number,
                            root.display()
                        );
                    }
                    Err(e) => log::warn!(
                        "claim_reconciliation: failed to remove base conflict label on PR #{} in \
                         {}: {e}",
                        pr.number,
                        root.display()
                    ),
                }
            }
            ConflictAction::ClearIfOurs => {
                // A failed fetch is "unknown", never "ours". #10089: a
                // "not ours" answer is reused until `updatedAt` moves.
                let key = super::read_cache::key(
                    root,
                    pr.number,
                    "conflict-flag",
                    pr.updated_at.as_deref(),
                );
                let ours = super::read_cache::CONFLICT_FLAG_OURS
                    .get_or(key, || {
                        notice::read(gh_bin, root, pr.number)
                            .map(|thread| notice::our_flag(&thread).is_some())
                    })
                    .unwrap_or(false);
                if !ours || recheck().is_none() {
                    continue;
                }
                match clear(gh_bin, root, pr.number) {
                    Ok(()) => {
                        stats.cleared += 1;
                        log::info!(
                            "claim_reconciliation: PR #{} in {} is MERGEABLE again — returned to \
                             loom:review-requested (#8922)",
                            pr.number,
                            root.display()
                        );
                    }
                    Err(e) => log::warn!(
                        "claim_reconciliation: failed to clear base conflict on PR #{} in {}: {e}",
                        pr.number,
                        root.display()
                    ),
                }
            }
            ConflictAction::RereviewLabelClear => {
                if orphan_signal_or_unknown(gh_bin, root, pr) {
                    log::info!(
                        "claim_reconciliation: PR #{} in {} is MERGEABLE at {} but carries a \
                         current-head orphan-stack recovery signal — loom:merge-conflict kept \
                         (#12760)",
                        pr.number,
                        root.display(),
                        pr.head_sha.as_deref().unwrap_or_default()
                    );
                    continue;
                }
                let edit = [
                    "edit",
                    &pr.number.to_string(),
                    "--remove-label",
                    MERGE_CONFLICT,
                ];
                match gh_pr_retrying(root, "edit", || {
                    if recheck().is_none() {
                        return Ok(None);
                    }
                    gh_pr(gh_bin, root, &edit).map(Some)
                }) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        stats.rereview_cleared += 1;
                        log::info!(
                            "claim_reconciliation: PR #{} in {} is MERGEABLE at {} with \
                             loom:review-requested — removed the stale loom:merge-conflict a \
                             hand-back left behind (#17035)",
                            pr.number,
                            root.display(),
                            pr.head_sha.as_deref().unwrap_or_default()
                        );
                    }
                    Err(e) => log::warn!(
                        "claim_reconciliation: failed to remove the stale conflict label on \
                         PR #{} in {}: {e}",
                        pr.number,
                        root.display()
                    ),
                }
            }
            ConflictAction::Keep(_) => {}
        }
    }
    (stats, (!listing_spent).then_some(raw))
}

#[cfg(test)]
#[path = "review_conflict_rereview_tests.rs"]
mod rereview_tests;

#[cfg(test)]
#[path = "review_conflict_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "review_conflict_approved_tests.rs"]
mod approved_tests;

#[cfg(test)]
#[path = "review_conflict_stale_token_tests.rs"]
mod stale_token_tests;
