//! Aged bare sequencing holds, for Champion's operator digest (#17035).
//!
//! # The gap
//!
//! `loom:sequenced` with no trusted `<!-- loom:sequence … -->` marker is a
//! human hold: the merge-sequencing pass logs it as a manual hold and never
//! releases it, and the work finder passes the PR over as `sequenced` before
//! it reaches Judge. Both are by design. What was missing is a signal when
//! such a hold had outlived its subject. On one consumer repository a stacked
//! PR stayed held for 33 hours after the parent it named had merged, labelled
//! `loom:review-requested` the whole time, until someone read the labels by
//! hand.
//!
//! # What the scan does
//!
//! [`scan`] visits every open PR carrying the label and asks, in the cheapest
//! order, stopping at the first "no":
//!
//! - **Aged?** The newest `labeled loom:sequenced` event on the PR's timeline
//!   is older than the sequencing stall window ([`super::stall_hours`], 12 h
//!   by default), measured from that latest application.
//! - **Bare?** The trusted comments carry no sequence marker. A hold with one
//!   is the pass's to evaluate, and `merge-pr sequence-plan` says why it is
//!   kept.
//! - **Outlived?** Either reason, each on positive evidence:
//!   - **Predecessor gone.** The PR body names its parent — `Stacked on #N`,
//!     the phrase `builder-pr.md` tells a conflict-stacked Builder to write —
//!     and that PR has merged or closed.
//!   - **Base rewritten.** The PR's base branch was force-pushed after the
//!     hold was applied (the repository activity feed's `force_push`), and
//!     the push is not an ordinary fast-forward: a compare of its two tips
//!     says `behind` or `diverged`. A force push whose compare cannot be read
//!     still counts, as evidence that could not be verified.
//!
//! A follower that qualifies appears once, with every reason that holds.
//!
//! # What it never does
//!
//! Writes. Every read is a `GET`, so the label and the review state stay the
//! human's to change, and once the hold is lifted the PR is simply no longer
//! visited: the next digest refresh drops its row. An unknown is never a row
//! either — a fresh hold, an unrelated PR mention, a predecessor still open, a
//! push that merely advanced the base. A read that fails where it decides
//! whether the hold is in scope (age, bareness) is reported under
//! [`Report::unreadable`]; a failed evidence read under
//! [`Report::evidence_unreadable`]. Neither is guessed past.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{stall_hours, SEQUENCE_LABEL};
use crate::claim_reconciliation::gh_call;
use crate::forge_pull_listing::RestPull;
use crate::merge_pr::sequence::{self, is_full_sha};

/// The scan's answer: what the digest renders.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Report {
    /// The stall window the ages were judged against, in hours.
    pub stall_hours: f64,
    /// Open PRs carrying the label.
    pub checked: usize,
    /// Aged bare holds with at least one reason, by PR number.
    pub holds: Vec<AgedHold>,
    /// Holds whose age or bareness could not be read.
    pub unreadable: Vec<u32>,
    /// Aged bare holds for which an evidence read failed.
    pub evidence_unreadable: Vec<u32>,
}

/// One aged bare hold that outlived its subject.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgedHold {
    pub pr: u32,
    /// The branch the PR targets.
    pub base: String,
    /// When the label was last applied.
    pub since: DateTime<Utc>,
    /// How long ago, in hours, to one decimal.
    pub age_hours: f64,
    /// The PR's other labels: its review state.
    pub labels: Vec<String>,
    /// Why the hold is reported, every reason that holds.
    pub reasons: Vec<Reason>,
}

/// One reason an aged bare hold is reported.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reason {
    pub kind: ReasonKind,
    /// What was read, in one sentence.
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonKind {
    /// The predecessor the PR body names has merged or closed.
    PredecessorGone,
    /// The base branch was force-pushed during the hold.
    BaseRewritten,
}

/// What became of the predecessor a PR body names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredecessorOutcome {
    Merged,
    ClosedUnmerged,
}

/// One force push the repository activity feed reports on a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcePush {
    pub at: DateTime<Utc>,
    /// The branch's tip before the push.
    pub before: String,
    /// Its tip after.
    pub after: String,
}

/// What a compare says a force push did to the branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ancestry {
    /// The old tip is an ancestor of the new one: an ordinary fast-forward.
    FastForward,
    /// The old tip is not an ancestor of the new one.
    NonFastForward,
    /// The two tips are the same commit: nothing was rewritten.
    Unchanged,
    /// No answer: the compare was unreadable or named an unknown status.
    Unverified,
}

const STACK_PHRASE: &str = "stacked on";

/// The predecessor a PR body names: `Stacked on #N`, wherever the phrase
/// stands on its own (a sentence, a bold line, a list item), case-insensitively.
/// A bare `#N` mention is not a stack reference, nor is a phrase glued to a
/// longer word; with several, the first.
#[must_use]
pub fn named_predecessor(body: &str) -> Option<u32> {
    // ASCII lowercasing keeps every byte index valid.
    let lower = body.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(at) = rest.find(STACK_PHRASE) {
        let (before, after) = rest.split_at(at);
        rest = &after[STACK_PHRASE.len()..];
        let standalone = before
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let number = rest.trim_start().strip_prefix('#').and_then(|digits| {
            let end = digits
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(digits.len());
            digits[..end].parse::<u32>().ok().filter(|n| *n > 0)
        });
        if standalone {
            if let Some(number) = number {
                return Some(number);
            }
        }
    }
    None
}

/// When `events` (an issue timeline, every `--paginate` page) last applied
/// [`SEQUENCE_LABEL`]. `None` when the newest event for the label is a
/// removal, when none names it, or when the timeline does not parse: an
/// unknown age is never aged.
#[must_use]
pub fn label_applied_at(events: &[u8]) -> Option<DateTime<Utc>> {
    let str_at =
        |v: &serde_json::Value, p: &str| v.pointer(p).and_then(|s| s.as_str()).map(str::to_string);
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for page in serde_json::Deserializer::from_slice(events).into_iter::<serde_json::Value>() {
        match page.ok()? {
            serde_json::Value::Array(items) => rows.extend(items),
            _ => return None,
        }
    }
    let mut label_events: Vec<&serde_json::Value> = rows
        .iter()
        .filter(|e| {
            matches!(str_at(e, "/event").as_deref(), Some("labeled" | "unlabeled"))
                && str_at(e, "/label/name").as_deref() == Some(SEQUENCE_LABEL)
        })
        .collect();
    // Stable: same-second events keep the timeline's (chronological) order.
    label_events.sort_by_key(|e| str_at(e, "/created_at").unwrap_or_default());
    let newest = label_events.last()?;
    if str_at(newest, "/event").as_deref() != Some("labeled") {
        return None;
    }
    DateTime::parse_from_rfc3339(&str_at(newest, "/created_at")?)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Hours from `from` to `to`; negative when `from` is later.
#[must_use]
pub fn hours_between(from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
    to.signed_duration_since(from).num_milliseconds() as f64 / 3_600_000.0
}

/// A bare hold: no *live* trusted sequence marker on the PR. A plan that a
/// `released` / `replanned` tombstone ended no longer holds anything, so a
/// human who reapplied the label afterwards is a bare hold again;
/// `sequence::parse` would still return the ended plan and hide it.
#[must_use]
pub fn is_bare(trusted_bodies: &[String]) -> bool {
    sequence::parse_live(trusted_bodies).is_none()
}

/// Whether the PR `pull` (a REST document) has merged or closed, with the
/// time of that outcome when the forge supplies it. `None` for an open PR and
/// for a document that does not say.
#[must_use]
pub fn predecessor_gone(pull: &[u8]) -> Option<(PredecessorOutcome, Option<String>)> {
    let v: serde_json::Value = serde_json::from_slice(pull).ok()?;
    if v.get("state").and_then(|s| s.as_str()) != Some("closed") {
        return None;
    }
    let at = |key: &str| {
        v.get(key)
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    match v.get("merged") {
        Some(serde_json::Value::Bool(true)) => Some((PredecessorOutcome::Merged, at("merged_at"))),
        Some(serde_json::Value::Bool(false)) => {
            Some((PredecessorOutcome::ClosedUnmerged, at("closed_at")))
        }
        _ => None,
    }
}

/// The `force_push` rows of a repository activity feed (every `--paginate`
/// page), oldest first. An ordinary `push`, and a row whose tips are not full
/// SHAs or whose time does not parse, is not evidence and drops.
#[must_use]
pub fn parse_force_pushes(activity: &[u8]) -> Vec<ForcePush> {
    let mut pushes = Vec::new();
    for page in serde_json::Deserializer::from_slice(activity).into_iter::<serde_json::Value>() {
        let Ok(serde_json::Value::Array(rows)) = page else {
            continue;
        };
        for row in rows {
            if row.get("activity_type").and_then(|t| t.as_str()) != Some("force_push") {
                continue;
            }
            let (Some(before), Some(after)) = (
                row.get("before").and_then(|s| s.as_str()),
                row.get("after").and_then(|s| s.as_str()),
            ) else {
                continue;
            };
            if !is_full_sha(before) || !is_full_sha(after) {
                continue;
            }
            let Some(at) = row
                .get("timestamp")
                .and_then(|t| t.as_str())
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|at| at.with_timezone(&Utc))
            else {
                continue;
            };
            pushes.push(ForcePush {
                at,
                before: before.to_string(),
                after: after.to_string(),
            });
        }
    }
    pushes.sort_by_key(|p| p.at);
    pushes
}

/// What the compare of a force push's two tips says, from its `status`.
/// Unreadable is [`Ancestry::Unverified`], never a guess.
#[must_use]
pub fn ancestry(compare: Option<&[u8]>) -> Ancestry {
    match compare_status(compare).as_deref() {
        Some("ahead") => Ancestry::FastForward,
        Some("behind" | "diverged") => Ancestry::NonFastForward,
        Some("identical") => Ancestry::Unchanged,
        _ => Ancestry::Unverified,
    }
}

fn compare_status(compare: Option<&[u8]>) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(compare?).ok()?;
    v.get("status")?.as_str().map(str::to_string)
}

/// Is the force push evidence that the branch was rewritten? Yes unless it is
/// proven to be an ordinary fast-forward or a no-op; an unverified push is
/// still a force push.
#[must_use]
pub fn is_rewrite(ancestry: Ancestry) -> bool {
    !matches!(ancestry, Ancestry::FastForward | Ancestry::Unchanged)
}

/// The activity feed's fixed window to ask for: the smallest of GitHub's
/// periods that is sure to cover a hold `age_hours` old. The feed is then
/// filtered to the hold itself.
#[must_use]
pub fn activity_period(age_hours: f64) -> &'static str {
    if age_hours < 24.0 {
        "day"
    } else if age_hours < 168.0 {
        "week"
    } else if age_hours < 720.0 {
        "month"
    } else if age_hours < 2_160.0 {
        "quarter"
    } else {
        "year"
    }
}

fn predecessor_evidence(after: u32, outcome: PredecessorOutcome, at: Option<&str>) -> String {
    let named = format!("predecessor #{after} named in the PR body (\"Stacked on #{after}\")");
    let verb = match outcome {
        PredecessorOutcome::Merged => "merged",
        PredecessorOutcome::ClosedUnmerged => "closed without merging",
    };
    match at {
        Some(at) => format!("{named} {verb} at {at}"),
        None => format!("{named} {verb}"),
    }
}

fn rewrite_evidence(
    base_ref: &str,
    push: &ForcePush,
    ancestry: Ancestry,
    status: Option<&str>,
) -> String {
    let head = format!(
        "base `{base_ref}` was force-pushed at {} ({} → {})",
        push.at.format("%Y-%m-%dT%H:%M:%SZ"),
        &push.before[..7],
        &push.after[..7]
    );
    match (ancestry, status) {
        (Ancestry::NonFastForward, Some(status)) => {
            format!("{head}, a verified non-fast-forward (compare: {status})")
        }
        _ => format!("{head}; the push could not be verified as a fast-forward"),
    }
}

/// The reads the scan needs. `GhAgedForge` is the forge; tests answer them
/// from memory.
pub trait AgedForge {
    /// Every open PR.
    fn open_prs(&self) -> Result<Vec<RestPull>>;
    /// The PR's issue timeline, every page.
    fn timeline(&mut self, pr: u32) -> Option<Vec<u8>>;
    /// The PR's trusted comment bodies, oldest first.
    fn trusted_bodies(&mut self, pr: u32) -> Option<Vec<String>>;
    /// One PR's REST document.
    fn pull(&mut self, number: u32) -> Option<Vec<u8>>;
    /// Every force push on branch `base_ref` after `since`, oldest first.
    fn force_pushes(&mut self, base_ref: &str, since: DateTime<Utc>) -> Option<Vec<ForcePush>>;
    /// The compare of two commits.
    fn compare(&mut self, before: &str, after: &str) -> Option<Vec<u8>>;
}

/// [`scan`] over any [`AgedForge`], at `now`, with a stall window of
/// `bound_hours`.
///
/// # Errors
/// The open-PR listing.
pub fn scan_with(
    forge: &mut dyn AgedForge,
    now: DateTime<Utc>,
    bound_hours: f64,
) -> Result<Report> {
    let open = forge.open_prs()?;
    let mut report = Report {
        stall_hours: bound_hours,
        ..Report::default()
    };
    for pull in open.iter().filter(|p| p.has_label(SEQUENCE_LABEL)) {
        report.checked += 1;
        let number = pull.number;
        let applied = forge.timeline(number).and_then(|e| label_applied_at(&e));
        let Some(applied) = applied else {
            report.unreadable.push(number);
            continue;
        };
        let age = hours_between(applied, now);
        if age <= bound_hours {
            continue;
        }
        let Some(bodies) = forge.trusted_bodies(number) else {
            report.unreadable.push(number);
            continue;
        };
        if !is_bare(&bodies) {
            continue;
        }
        let mut evidence_unreadable = false;
        let mut reasons = Vec::new();
        if let Some(after) = pull.body.as_deref().and_then(named_predecessor) {
            match forge.pull(after) {
                // A failed read is "could not tell", never "still open".
                None => evidence_unreadable = true,
                Some(doc) => {
                    if let Some((outcome, at)) = predecessor_gone(&doc) {
                        reasons.push(Reason {
                            kind: ReasonKind::PredecessorGone,
                            evidence: predecessor_evidence(after, outcome, at.as_deref()),
                        });
                    }
                }
            }
        }
        let base = pull.base_ref.as_deref().filter(|b| !b.is_empty());
        if let Some(base) = base {
            match forge.force_pushes(base, applied) {
                None => evidence_unreadable = true,
                Some(pushes) => {
                    // Newest first: the most recent rewrite is the evidence,
                    // and a push that qualifies ends the compares.
                    for push in pushes.iter().rev().filter(|p| p.at > applied) {
                        let compare = forge.compare(&push.before, &push.after);
                        evidence_unreadable |= compare.is_none();
                        let update = ancestry(compare.as_deref());
                        if is_rewrite(update) {
                            reasons.push(Reason {
                                kind: ReasonKind::BaseRewritten,
                                evidence: rewrite_evidence(
                                    base,
                                    push,
                                    update,
                                    compare_status(compare.as_deref()).as_deref(),
                                ),
                            });
                            break;
                        }
                    }
                }
            }
        }
        if evidence_unreadable {
            report.evidence_unreadable.push(number);
        }
        if !reasons.is_empty() {
            report.holds.push(AgedHold {
                pr: number,
                base: base.unwrap_or_default().to_string(),
                since: applied,
                age_hours: (age * 10.0).round() / 10.0,
                labels: pull
                    .labels
                    .iter()
                    .filter(|l| *l != SEQUENCE_LABEL)
                    .cloned()
                    .collect(),
                reasons,
            });
        }
    }
    Ok(report)
}

// --- The forge ---------------------------------------------------------------

struct GhAgedForge<'a> {
    gh_bin: &'a Path,
    root: &'a Path,
    bin: String,
}

impl AgedForge for GhAgedForge<'_> {
    fn open_prs(&self) -> Result<Vec<RestPull>> {
        crate::claim_reconciliation::open_pr_listing::list_open_prs(self.gh_bin, self.root)
    }

    fn timeline(&mut self, pr: u32) -> Option<Vec<u8>> {
        let path = format!("repos/{{owner}}/{{repo}}/issues/{pr}/timeline?per_page=100");
        gh_call::ok_stdout(
            gh_call::read("aged_hold.label_timeline", self.gh_bin, self.root).args([
                "api",
                &path,
                "--paginate",
            ]),
        )
    }

    fn trusted_bodies(&mut self, pr: u32) -> Option<Vec<String>> {
        sequence::fetch_trusted_bodies_as(
            "aged_hold.trusted_bodies",
            &self.bin,
            self.root,
            "{owner}/{repo}",
            pr,
        )
    }

    fn pull(&mut self, number: u32) -> Option<Vec<u8>> {
        let path = format!("repos/{{owner}}/{{repo}}/pulls/{number}");
        gh_call::ok_stdout(
            gh_call::read("aged_hold.pull", self.gh_bin, self.root).args(["api", &path]),
        )
    }

    fn force_pushes(&mut self, base_ref: &str, since: DateTime<Utc>) -> Option<Vec<ForcePush>> {
        let path = format!(
            "repos/{{owner}}/{{repo}}/activity?activity_type=force_push&ref=refs/heads/{}&time_period={}&per_page=100",
            crate::cli::pr_lease::activity::query_escape(base_ref),
            activity_period(hours_between(since, Utc::now()).max(0.0))
        );
        let body = gh_call::ok_stdout(
            gh_call::read("aged_hold.activity", self.gh_bin, self.root).args([
                "api",
                &path,
                "--paginate",
            ]),
        )?;
        Some(
            parse_force_pushes(&body)
                .into_iter()
                .filter(|p| p.at > since)
                .collect(),
        )
    }

    fn compare(&mut self, before: &str, after: &str) -> Option<Vec<u8>> {
        let path = format!("repos/{{owner}}/{{repo}}/compare/{before}...{after}");
        gh_call::ok_stdout(
            gh_call::read("aged_hold.compare", self.gh_bin, self.root).args(["api", &path]),
        )
    }
}

/// Every aged bare `loom:sequenced` hold in `root`'s repository whose subject
/// is gone. Read-only: nothing is written to the forge.
///
/// # Errors
/// The open-PR listing — a failed read, never an empty report.
pub fn scan(gh_bin: &Path, root: &Path) -> Result<Report> {
    let bin = gh_bin.to_string_lossy().to_string();
    let mut forge = GhAgedForge { gh_bin, root, bin };
    scan_with(&mut forge, Utc::now(), stall_hours())
}

#[cfg(test)]
#[path = "merge_sequence_aged_tests.rs"]
mod tests;
