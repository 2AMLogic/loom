//! The multi-reviewer thrash bound (#17167): the detector that parks a
//! Champion-held PR whose last N reviewed heads each drew a blocking verdict.
//!
//! # The loop this bounds
//!
//! The Doctor-cycle cap (`sweep.max_doctor_cycles`) is counted by a
//! `/loom:sweep` run, in its checkpoint's `attempt` field, and parks a PR
//! through [`super::DOCTOR_CYCLE_CAP_MARKER`]. A ratification PR is not
//! driven by a sweep: Champion's ratification hold routes an ee-key
//! rejection to Doctor (#16715), the daemon's step engine draws Doctor and
//! Judge in turn, and the two ratification keys review every head on their
//! own tick. Nothing on that path counts rounds or writes the cap marker —
//! [`super::doctor_cycle_capped`] only reads one — so on
//! gf180-current-adc#10 three reviewers each raising one new finding per
//! head kept Doctor pushing heads (15 by 2026-12-07; every reviewed head was
//! blocked by at least one of them) with no cap park.
//!
//! # What is read
//!
//! The loop is read off the PR's **trusted comments**, which every reviewer
//! already stamps:
//!
//! - a verdict comment: `<!-- loom:verdict-sha sha=<head> verdict=… -->`
//!   ([`crate::claim_reconciliation::verdict_marker_regex`]), rendered by
//!   the Judge or by the independent second review (#16709) — told apart by
//!   the runtime line beside the marker
//!   ([`crate::verdict_gate::independent::attribution`]), never by role;
//! - a key marker: `<!-- RATIFY-KEY: <k> verdict=… sha=<head> … -->`
//!   ([`crate::role_runner::ratification_lane::scan_markers`]).
//!
//! A head **drew a blocking verdict** when a reviewer's effective verdict
//! there is blocking: `changes-requested` for a Judge runtime, any token
//! outside a key's clearing set for a key. A market `not-applicable`
//! (#17857) is in that set: the market key ruled nothing was in scope and
//! raised no finding, so it blocks no head — not even where Loom's gate
//! still waits on a scored verdict beside an ee `relax-after-fail`.
//! Effective is the lane's own rule
//! (`ratification_lane::resolve_status`): the newest marker for that
//! reviewer at that head wins, so #16859's duplicate mints count once and a
//! retraction ends a block — and a restated verdict never moves the moment a
//! head's block was completed, so it asks for no second cap record. A
//! reviewer has at most one blocking verdict per head; the findings inside
//! one review are prose and are not counted. A legacy key marker carries no
//! verdict and blocks nothing. A key marker is read wherever it stands as a
//! trusted line, as every verdict-marker reader reads a verdict; the lane's
//! own `block=` check (#15870) needs the PR's identity, which not every
//! reader of this bound has.
//!
//! A `verdict-sha` marker whose comment names no runtime is
//! [`Reviewer::Unattributed`]: the ratification routing's mirror of the ee
//! key's verdict (#16715), a staleness-guard anchor, or a verdict from
//! before #16709. It blocks its head all the same — a `changes-requested`
//! state nobody can name is still one — but it is never booked to the
//! Judge, who may have approved that very head.
//!
//! # The bound
//!
//! [`detect`] fires when the last `threshold` **reviewed** heads each drew
//! a blocking verdict ([`DEFAULT_HEADS`], `rework.reviewThrashHeads`). A
//! head every reviewer approved ends the streak: the reviewers converged
//! there, which is what the loop ending looks like. A head nobody has
//! reviewed yet is not in the sequence at all, so the bound answers at the
//! Nth blocked head, before Doctor is drawn for it, and a merge commit
//! nobody reviews does not reset it. The read is not scoped to the current
//! hold episode: the ratification hold re-arms with a fresh notice on every
//! head, so a per-episode count would never reach two. [`super::doctor_stopped`]
//! folds the answer into the one question every Doctor reader asks.
//!
//! # The record
//!
//! [`Thrash::cap_comment`] is the cap record: it opens with
//! [`super::DOCTOR_CYCLE_CAP_MARKER`] and carries the per-reviewer, per-head
//! table, so the existing readers — the step classifier, Doctor's queue, the
//! held-review hand-back and Champion's Capped-PR Recovery Pass — treat the
//! PR as capped with no new label or hold. The gather posts it once per
//! completed streak (`crate::step_dispatch::review_thrash`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::claim_reconciliation::{verdict_marker_regex, VerdictKind};
use crate::role_runner::ratification_lane::{self, Key, MarkerFormat};
use crate::verdict_gate::{independent, same_sha};

/// The streak length that parks a PR when `rework.reviewThrashHeads` is
/// absent (`crate::hyperparams::review_thrash_heads`).
pub const DEFAULT_HEADS: usize = 5;

/// The reviewers whose verdict can block a head, in table-column order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reviewer {
    /// A verdict the Judge or the independent second review (#16709)
    /// rendered, attributed to its runtime.
    Judge,
    /// The EE ratification key.
    EeKey,
    /// The market ratification key.
    MarketKey,
    /// A verdict comment that names no runtime.
    Unattributed,
}

impl Reviewer {
    /// Every reviewer, in table-column order.
    pub const ALL: [Reviewer; 4] = [
        Reviewer::Judge,
        Reviewer::EeKey,
        Reviewer::MarketKey,
        Reviewer::Unattributed,
    ];

    /// The table's column heading.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Reviewer::Judge => "Judge / second review",
            Reviewer::EeKey => "EE key",
            Reviewer::MarketKey => "market key",
            Reviewer::Unattributed => "unattributed",
        }
    }

    /// The telemetry attribute's suffix (`loom.review_thrash.<wire>`).
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Reviewer::Judge => "judge",
            Reviewer::EeKey => "ee_key",
            Reviewer::MarketKey => "market_key",
            Reviewer::Unattributed => "unattributed",
        }
    }
}

/// One head's effective blocking verdicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadFindings {
    /// The head, as its longest verdict marker names it.
    pub head: String,
    /// Each reviewer whose effective verdict here is blocking, and how each
    /// of its blocking verdicts reads (`changes-requested (claude)`,
    /// `request-changes`, …).
    pub blocking: BTreeMap<Reviewer, BTreeSet<String>>,
}

impl HeadFindings {
    /// Whether any reviewer blocked this head.
    #[must_use]
    pub fn is_blocking(&self) -> bool {
        !self.blocking.is_empty()
    }

    /// How many blocking verdicts `reviewer` drew here.
    #[must_use]
    pub fn count(&self, reviewer: Reviewer) -> usize {
        self.blocking.get(&reviewer).map_or(0, BTreeSet::len)
    }

    /// The table cell: `reviewer`'s blocking verdicts, or a dash.
    #[must_use]
    pub fn cell(&self, reviewer: Reviewer) -> String {
        self.blocking.get(&reviewer).map_or_else(
            || "—".to_string(),
            |verdicts| {
                verdicts
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        )
    }
}

/// One reviewed head, as [`per_head`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub findings: HeadFindings,
    /// The trusted-comment index at which the head's blocking state, as it
    /// now reads, was last completed: the latest start among the blocking
    /// runs that stand on it.
    pub blocked_at: Option<usize>,
}

/// The streak that fired the bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thrash {
    /// The consecutive blocked heads, oldest first; its length is the
    /// threshold that fired.
    pub heads: Vec<HeadFindings>,
    /// The trusted-comment index at which the streak completed: the largest
    /// [`Head::blocked_at`] among its heads. A cap record after it has
    /// recorded this streak ([`record_stands`]).
    #[serde(default)]
    pub completed_at: usize,
}

impl Thrash {
    /// How many `(head, reviewer)` pairs of the streak are blocked: summed
    /// over its heads, the reviewers blocking each (two Judge runtimes on one
    /// head are one).
    #[must_use]
    pub fn blocking_total(&self) -> usize {
        self.heads.iter().map(|h| h.blocking.len()).sum()
    }

    /// How many heads of the streak each reviewer blocked (a head blocked by
    /// two Judge runtimes is one head).
    #[must_use]
    pub fn per_reviewer(&self) -> BTreeMap<Reviewer, usize> {
        Reviewer::ALL
            .into_iter()
            .map(|r| (r, self.heads.iter().filter(|h| h.count(r) > 0).count()))
            .collect()
    }

    /// The per-reviewer, per-head table: one row per head, a column per
    /// reviewer, a cell holding that reviewer's blocking verdicts at that
    /// head.
    #[must_use]
    pub fn table(&self) -> String {
        let heading: Vec<&str> = Reviewer::ALL.iter().map(|r| r.label()).collect();
        let mut out = format!(
            "| Head | {} |\n|---|{}|\n",
            heading.join(" | "),
            vec!["---"; Reviewer::ALL.len()].join("|")
        );
        for h in &self.heads {
            let cells: Vec<String> = Reviewer::ALL.iter().map(|r| h.cell(*r)).collect();
            out.push_str(&format!("| `{}` | {} |\n", h.head, cells.join(" | ")));
        }
        out
    }

    /// The cap record ([`super::DOCTOR_CYCLE_CAP_MARKER`] first, so every
    /// reader of the cap sees it) with the table and what parked the PR.
    #[must_use]
    pub fn cap_comment(&self) -> String {
        let n = self.heads.len();
        format!(
            "{marker}\n**Parked: {n} consecutive reviewed heads each drew a blocking verdict \
             (#17167)**\n\n\
             Doctor is not drawn for this PR again. Each of its last {n} reviewed heads drew \
             at least one blocking verdict (the Judge, the independent second review or a \
             ratification key), so a Doctor pass that answered one reviewer met the next \
             reviewer's finding on the following head.\n\n\
             {}\n\
             A person decides what happens next; Champion's Capped-PR Recovery Pass routes the \
             PR to the operator inbox. The bound holds until a reviewed head draws no blocking \
             verdict. Threshold: `rework.reviewThrashHeads` = {n}.\n\n\
             ---\n*Automated by loom-daemon*",
            self.table(),
            marker = super::DOCTOR_CYCLE_CAP_MARKER,
        )
    }
}

/// Who rendered a verdict: a Judge runtime (`None` when the comment names
/// no runtime line), or one of the two keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Judge(Option<String>),
    EeKey,
    MarketKey,
}

impl Source {
    fn reviewer(&self) -> Reviewer {
        match self {
            Source::Judge(Some(_)) => Reviewer::Judge,
            Source::Judge(None) => Reviewer::Unattributed,
            Source::EeKey => Reviewer::EeKey,
            Source::MarketKey => Reviewer::MarketKey,
        }
    }
}

/// One verdict marker: who rendered it, the head it names, how it reads, and
/// whether it blocks.
struct Verdict {
    source: Source,
    sha: String,
    reads: String,
    blocking: bool,
}

#[derive(Clone, Copy)]
pub(super) enum KeyScope<'a> {
    Pull(&'a str),
    Handback { head: &'a str, block: &'a str },
}

/// Every verdict marker in one trusted comment body, in position order. A
/// key marker stands after the verdict markers of the same comment: the
/// ratification routing quotes both. `patterns` are the two verdict-marker
/// regexes ([`verdict_marker_regex`]), approval first.
fn verdicts(
    body: &str,
    patterns: &[Option<regex::Regex>; 2],
    target: Option<KeyScope<'_>>,
) -> Vec<Verdict> {
    let mut found: Vec<(usize, Verdict)> = Vec::new();
    let runtime = independent::attribution(body).map(|a| a.runtime);
    for (re, kind) in patterns
        .iter()
        .zip([VerdictKind::Approved, VerdictKind::ChangesRequested])
    {
        let Some(re) = re else {
            continue;
        };
        for caps in re.captures_iter(body) {
            let at = caps.get(0).map_or(0, |m| m.start());
            let token = kind.marker_token();
            let reads = match &runtime {
                Some(r) => format!("{token} ({r})"),
                None => token.to_string(),
            };
            found.push((
                at,
                Verdict {
                    source: Source::Judge(runtime.clone()),
                    sha: caps[1].to_ascii_lowercase(),
                    reads,
                    blocking: kind == VerdictKind::ChangesRequested,
                },
            ));
        }
    }
    let keys = match target {
        Some(KeyScope::Handback { head, block }) => [Key::Ee, Key::Market]
            .into_iter()
            .filter_map(|key| ratification_lane::marker_for(body, key, head, block))
            .collect(),
        Some(KeyScope::Pull(block)) => ratification_lane::scan_markers(body)
            .into_iter()
            .filter(|marker| marker.on_pr(block))
            .collect(),
        None => ratification_lane::scan_markers(body),
    };
    for marker in keys {
        // A legacy marker records that a review happened, not what it said.
        if marker.format != MarkerFormat::RatifyKey {
            continue;
        }
        let Some(token) = marker.verdict else {
            continue;
        };
        let (source, approving) = match marker.key {
            Key::Ee => (Source::EeKey, Key::Ee.clearing_tokens()),
            Key::Market => (Source::MarketKey, Key::Market.clearing_tokens()),
        };
        found.push((
            body.len(),
            Verdict {
                source,
                sha: marker.sha.to_ascii_lowercase(),
                reads: token.clone(),
                blocking: !approving.contains(&token.as_str()),
            },
        ));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, v)| v).collect()
}

/// Every reviewed head, in first-verdict order, with each reviewer's
/// effective verdict there. `trusted` is the PR's trusted comment bodies,
/// oldest first; a reviewer's newest verdict at a head is its effective one.
#[must_use]
pub fn per_head<C: AsRef<str>>(trusted: &[C]) -> Vec<Head> {
    per_head_for(trusted, None)
}

/// At a known PR and head, admit only keys the ratification lane accepts there.
pub(super) fn per_head_for<C: AsRef<str>>(
    trusted: &[C],
    target: Option<KeyScope<'_>>,
) -> Vec<Head> {
    let patterns = [
        verdict_marker_regex(VerdictKind::Approved),
        verdict_marker_regex(VerdictKind::ChangesRequested),
    ];
    // A source's newest verdict at a head: whether it blocks, the trusted
    // comment that started its current run of blocking verdicts (a restated
    // verdict — #16859's duplicate mints — does not move it), and how its
    // newest verdict reads.
    let mut effective: BTreeMap<(Source, usize), (bool, usize, String)> = BTreeMap::new();
    let mut heads: Vec<Head> = Vec::new();
    for (at, body) in trusted.iter().enumerate() {
        for v in verdicts(body.as_ref(), &patterns, target) {
            let idx = match heads
                .iter()
                .position(|h| same_sha(&h.findings.head, &v.sha))
            {
                Some(i) => i,
                None => {
                    heads.push(Head {
                        findings: HeadFindings {
                            head: v.sha.clone(),
                            blocking: BTreeMap::new(),
                        },
                        blocked_at: None,
                    });
                    heads.len() - 1
                }
            };
            if v.sha.len() > heads[idx].findings.head.len() {
                heads[idx].findings.head = v.sha.clone();
            }
            let verdict = effective
                .entry((v.source, idx))
                .or_insert((false, at, String::new()));
            if v.blocking && !verdict.0 {
                verdict.1 = at;
            }
            verdict.0 = v.blocking;
            verdict.2 = v.reads;
        }
    }
    for ((source, idx), (blocking, at, reads)) in effective {
        if !blocking {
            continue;
        }
        let reviewer = source.reviewer();
        let head = &mut heads[idx];
        head.findings
            .blocking
            .entry(reviewer)
            .or_default()
            .insert(reads);
        head.blocked_at = Some(head.blocked_at.map_or(at, |prev| prev.max(at)));
    }
    heads
}

/// The streak of the last `threshold` reviewed heads, when each of them drew
/// a blocking verdict. `0` turns the bound off.
#[must_use]
pub fn detect(heads: &[Head], threshold: usize) -> Option<Thrash> {
    if threshold == 0 || heads.len() < threshold {
        return None;
    }
    let streak = &heads[heads.len() - threshold..];
    streak
        .iter()
        .all(|h| h.findings.is_blocking())
        .then(|| Thrash {
            heads: streak.iter().map(|h| h.findings.clone()).collect(),
            completed_at: streak
                .iter()
                .filter_map(|h| h.blocked_at)
                .max()
                .unwrap_or(0),
        })
}

/// Whether a cap record already stands for `thrash`: a trusted comment after
/// the streak completed opens with [`super::DOCTOR_CYCLE_CAP_MARKER`]. One
/// record per completion — a restated verdict or a hold notice does not ask
/// for another; a blocking verdict that newly completes a streak does.
#[must_use]
pub fn record_stands<C: AsRef<str>>(trusted: &[C], thrash: &Thrash) -> bool {
    trusted.iter().enumerate().any(|(i, c)| {
        i > thrash.completed_at && c.as_ref().starts_with(super::DOCTOR_CYCLE_CAP_MARKER)
    })
}

/// What one read of a PR's trusted comments says about the bound.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reading {
    /// The streak that fired: the bound holds Doctor. `None` when it did not.
    pub thrash: Option<Thrash>,
    /// The fired streak has no cap record after it, so the gather's park
    /// pass owes the PR one (`crate::step_dispatch::review_thrash`).
    pub record_due: bool,
}

/// Read the bound off a PR's trusted comment bodies (oldest first), at the
/// streak length `threshold` ([`DEFAULT_HEADS`] when none is configured).
#[must_use]
pub fn read<C: AsRef<str>>(trusted: &[C], threshold: usize) -> Reading {
    read_for_pr(trusted, threshold, None)
}

/// When the listing identifies the PR, its ordinary thrash park uses the
/// same PR identity as the grant close.
pub(crate) fn read_for_pr<C: AsRef<str>>(
    trusted: &[C],
    threshold: usize,
    block: Option<&str>,
) -> Reading {
    let heads = per_head_for(trusted, block.map(KeyScope::Pull));
    let Some(thrash) = detect(&heads, threshold) else {
        return Reading::default();
    };
    let record_due = !record_stands(trusted, &thrash);
    Reading {
        thrash: Some(thrash),
        record_due,
    }
}

/// The thread this bound reads when App reviews count (#17858): the trusted
/// comment bodies, oldest first, with the review Apps' effective reviews
/// ([`crate::role_runner::ratification_lane::app_review_bodies`]) spliced
/// in by when they were submitted — after every comment created at or before
/// that time, before the first created after it. In time order, so a cap
/// record posted after a review stands after it ([`record_stands`]), and a
/// review's verdict outranks an earlier comment's for the same key and head
/// exactly as the forge shows them. A comment whose creation time is
/// unknown keeps its place, and reviews wait behind it.
pub(crate) fn splice_by_time<C: AsRef<str>>(
    trusted: &[C],
    created: &[Option<chrono::DateTime<chrono::Utc>>],
    mut reviews: Vec<(chrono::DateTime<chrono::Utc>, String)>,
) -> Vec<String> {
    reviews.sort_by_key(|(at, _)| *at);
    let mut reviews = reviews.into_iter().peekable();
    let mut out = Vec::with_capacity(trusted.len() + reviews.len());
    for (body, created) in trusted.iter().zip(created) {
        while let Some((submitted, _)) = reviews.peek() {
            // A comment created at or before the review, or of unknown
            // time, keeps its place in front of it.
            if created.is_none_or(|c| c <= *submitted) {
                break;
            }
            out.push(reviews.next().map_or_else(String::new, |(_, body)| body));
        }
        out.push(body.as_ref().to_owned());
    }
    out.extend(reviews.map(|(_, body)| body));
    out
}

#[cfg(test)]
mod tests;
