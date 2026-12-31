//! `merge-pr.sh <N> --release-hold`: the operator's structured release of a
//! Champion human-merge hold (#13517), with the stale-check guard #16144 added
//! to that path alone.
//!
//! Champion's merge-risk / critical-file hold leaves a Judge-approved PR with
//! `loom:pr` AND `loom:blocked`. [`super::labels::contradiction`] refuses that
//! shape, by design (#8112). Releasing it used to be a hand
//! `gh pr edit --remove-label loom:blocked`, which records nothing and checks
//! nothing. This module decides whether a release is allowed; it releases
//! only when ALL of these hold, and otherwise writes nothing:
//!
//! 1. labels are exactly the hold shape ([`super::labels::hold_shape`]): no
//!    other contradicting label, no `loom:frozen`;
//! 2. a trusted `champion:hold-state head=<sha>` marker exists, and its head
//!    is the current head or the current head was reached from it only by
//!    merging the base branch ([`Lineage`]);
//! 3. the newest trusted `loom:verdict-sha` marker is an `approved` verdict,
//!    and its head is the current head or the current head was reached from
//!    it only by merging the base branch;
//! 4. the newest successful required check at the head did not complete
//!    before the base branch's tip commit ([`staleness`], #16144).
//!
//! Every input is forge text, so a missing or unparseable input is a refusal,
//! never a pass. `comments` must already be filtered to trusted authors
//! (#9548) by the caller.
//!
//! # The head checks across a base merge (#16907)
//!
//! Guard 4's remedy is `gh pr update-branch`, and it moves the head: it mints
//! a two-parent merge whose first parent is the approved head and whose second
//! parent is the base tip. Checks 2 and 3 then refused it — "the head moved
//! since Champion's hold", "since the Judge approval" — so every released hold
//! went round a loop: `--allow-stale-checks`, or a second Judge pass that
//! could itself trip guard 4 again.
//!
//! A recorded head that differs from the current head is therefore handed to
//! the caller's lineage reader. Only [`Lineage::BaseMerge`] releases: the
//! current head is the recorded head plus nothing but clean automatic merges
//! of the base branch, which [`crate::verdict_equivalence::clean_merge`]
//! proves from git objects and the forge — every merge has the recorded head
//! on its first-parent side, a commit on the base branch as its second parent,
//! and exactly the tree `git merge-tree --write-tree` gives for the two. That
//! tree comparison is what refuses a hand-resolved or edited merge, whose
//! parent shape is identical. A new commit, a rebase, a merge of any other
//! branch, or an ancestry that cannot be read refuses exactly as before.
//! Nothing here is read from a marker, and `--allow-stale-checks` stays the
//! stale-check guard's override alone.
//!
//! # The stale-check guard (#16144)
//!
//! A held PR can wait days. Its checks stay green at its head while `main`
//! moves past them — a checker and its baseline land, a tool pin moves — and
//! `mergeable_state` stays `clean` because nothing conflicts textually. On
//! 2026-11-30 that turned two consumer mains red out of ~45 releases in one
//! session. The operator ruling (2026-12-01, option `a`) made this the one
//! narrow exception to #12063: `--release-hold` REFUSES when the newest
//! successful required check completed before the base tip, prints the
//! refresh command and stops. It never refreshes, waits or retries — #12063
//! otherwise stands, and the normal merge flow gains no guard here.
//!
//! `--allow-stale-checks` skips the guard for a release the operator has
//! judged safe, and the audit comment records that it was used. A base
//! branch gated by a merge queue skips it too: the queue re-tests the merged
//! result, so the guard would only get in the queue's way. Anything the guard
//! cannot read refuses — the forge, the rows, a missing timestamp — because
//! "could not tell" is never "fresh".

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_pr::checks_failure::required::{context_state, State, Status, GREEN_CONCLUSIONS};
use crate::merge_pr::stale_checks::CheckRun;
use crate::verdict_equivalence::{clean_merge, Evidence, VERDICT_EQUIVALENCE_ENABLED_ENV};

/// First stdout line of an eligible release; the audit-comment body follows.
pub const OK: &str = "LOOM-HOLD-RELEASE-OK";

/// The marker the audit comment carries.
pub const RELEASED_MARKER: &str = "champion:hold-released-by-operator";

/// The `merge-pr.sh` flag that skips [`staleness`] (#16144).
pub const ALLOW_STALE_CHECKS: &str = "--allow-stale-checks";

/// The rule every unreadable-ancestry refusal states (#16907).
const UNREADABLE_LINEAGE: &str = "An unreadable ancestry is not permission to release.";

/// How the current head relates to a head a trusted marker recorded (#16907).
///
/// `evaluate` asks its caller for this only about a recorded head that
/// differs from the current head, so an unmoved head costs no git or forge
/// read. Of the four, only [`Lineage::BaseMerge`] lets a record that names
/// another head still stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lineage {
    /// The recorded head is the current head.
    Same,
    /// The current head is the recorded head plus only clean automatic merges
    /// of the base branch and tree-identical commits ([`clean_merge`]).
    BaseMerge,
    /// The current head carries something else: a commit, a rebase, a merge
    /// that is not the clean automatic one, a merge of another branch.
    Other,
    /// The question could not be answered. It refuses exactly like
    /// [`Lineage::Other`], naming the cause: "could not tell" is never "only
    /// the base branch moved".
    Unreadable(String),
}

/// The outcome of [`evaluate`].
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Release and merge; the string is the audit comment body.
    Release(String),
    /// Refuse, with the reason. Nothing is written.
    Refuse(String),
}

/// The base branch's tip, as the stale-check guard reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseTip {
    /// The tip's full commit SHA.
    pub sha: String,
    /// The tip commit's committer time: when it landed on the base.
    pub committed_at: DateTime<Utc>,
}

/// The stale-check guard's inputs (#16144): the head's required-check rows
/// and the base tip they are compared against. Built by [`read_freshness`]
/// from the forge, or by `merge-pr release-hold --from-stdin` from a fixture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Freshness {
    /// The base branch's required status-check contexts.
    pub required: Vec<String>,
    /// The head's check runs.
    pub runs: Vec<CheckRun>,
    /// The head's combined commit status rows.
    pub statuses: Vec<Status>,
    /// The base branch's tip. `None` when it was not read: with a required
    /// check to compare, that is a refusal, never a pass.
    pub base_tip: Option<BaseTip>,
    /// The base branch's name, for the refusal text.
    pub base_ref: String,
    /// Whether a merge queue gates the base branch.
    pub merge_queue: bool,
}

/// The newest successful required check at the head, with the base tip it was
/// compared against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compared {
    /// The check's name.
    pub check: String,
    /// When it completed.
    pub completed_at: DateTime<Utc>,
    /// The base tip.
    pub base: BaseTip,
}

/// What [`staleness`] concluded about the head's checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staleness {
    /// Nothing to refuse. `Some` carries the newest success and the base tip
    /// it postdates; `None` means there was nothing to compare — the base
    /// requires no context, or no required context is green yet (the
    /// required-context gate owns that).
    Fresh(Option<Compared>),
    /// A merge queue gates the base; it re-tests the merged result.
    Queued,
    /// The newest successful required check completed before the base tip.
    Stale(Compared),
    /// An input could not be read; the string says which.
    Unreadable(String),
}

/// How [`evaluate`] acts on a [`Staleness`], given `--allow-stale-checks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    /// Release; the string is the audit paragraph recording what the guard saw.
    Release(String),
    /// Refuse; the string is the reason.
    Refuse(String),
}

/// The SHA of the newest `loom:verdict-sha` marker and whether it approved.
fn last_verdict(comments: &str) -> Option<(String, bool)> {
    let re = Regex::new(
        r"<!-- loom:verdict-sha sha=([0-9a-f]{7,40}) verdict=(approved|changes-requested) -->",
    )
    .ok()?;
    re.captures_iter(comments)
        .last()
        .map(|c| (c[1].to_string(), &c[2] == "approved"))
}

/// `2026-11-22T10:00:00Z` — the forge's own timestamp shape.
fn stamp(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn is_green(conclusion: Option<&str>) -> bool {
    conclusion.is_some_and(|c| GREEN_CONCLUSIONS.contains(&c))
}

/// Keep the latest-dated success seen so far.
fn note_newest(newest: &mut Option<(String, DateTime<Utc>)>, name: &str, at: DateTime<Utc>) {
    if newest.as_ref().is_none_or(|(_, n)| *n < at) {
        *newest = Some((name.to_string(), at));
    }
}

/// The pure stale-check predicate over already-read rows (#16144).
///
/// Order matters: a merge queue answers first (the guard does not apply), then
/// the rows. A required context counts only while it is GREEN — a red one is
/// the required-context gate's to refuse, not this guard's — and every green
/// piece of evidence, check run or commit status, must carry its timestamp:
/// a success the forge did not date cannot be placed against the base tip, so
/// it is [`Staleness::Unreadable`] rather than silently skipped.
#[must_use]
pub fn staleness(f: &Freshness) -> Staleness {
    if f.required.is_empty() {
        return Staleness::Fresh(None);
    }
    if f.merge_queue {
        return Staleness::Queued;
    }
    let mut newest: Option<(String, DateTime<Utc>)> = None;
    for ctx in &f.required {
        if context_state(ctx, &f.runs, &f.statuses) != State::Green {
            continue;
        }
        for r in f
            .runs
            .iter()
            .filter(|r| &r.name == ctx && r.settled && is_green(r.conclusion.as_deref()))
        {
            match r.completed_at {
                Some(t) => note_newest(&mut newest, &r.name, t),
                None => {
                    return Staleness::Unreadable(format!(
                        "required check `{ctx}` succeeded but reported no completed_at"
                    ))
                }
            }
        }
        for s in f
            .statuses
            .iter()
            .filter(|s| &s.context == ctx && s.state == "success")
        {
            match s.created_at {
                Some(t) => note_newest(&mut newest, &s.context, t),
                None => {
                    return Staleness::Unreadable(format!(
                        "required status `{ctx}` succeeded but reported no created_at"
                    ))
                }
            }
        }
    }
    let Some((check, completed_at)) = newest else {
        return Staleness::Fresh(None);
    };
    let Some(base) = f.base_tip.clone() else {
        return Staleness::Unreadable(format!("the `{}` branch tip could not be read", f.base_ref));
    };
    let compared = Compared {
        check,
        completed_at,
        base,
    };
    if compared.completed_at < compared.base.committed_at {
        Staleness::Stale(compared)
    } else {
        Staleness::Fresh(Some(compared))
    }
}

/// The guard's decision: release, with an audit paragraph saying what it saw,
/// or refuse, with the reason.
///
/// `--allow-stale-checks` turns every refusal into a release whose paragraph
/// says the override was used and what it covered. A fresh head releases with
/// the same paragraph either way, so the audit trail shows the flag whenever
/// it was passed, needed or not.
#[must_use]
pub fn guard(pr: &str, freshness: Result<&Freshness, &str>, allow_stale_checks: bool) -> Guard {
    const LEAD: &str = "**Stale-check guard (#16144):**";
    let overridden = format!("**OVERRIDDEN with `{ALLOW_STALE_CHECKS}`**");
    let judged_safe = "the operator judged the release safe anyway.";
    let unreadable = format!(
        "An unreadable guard is not permission to merge; re-run once the forge API answers, or, \
         operator asserting responsibility, re-run with `{ALLOW_STALE_CHECKS}`."
    );
    let base_ref = freshness.map_or("main", |f| f.base_ref.as_str());
    let verdict = match freshness {
        Ok(f) => staleness(f),
        Err(why) => Staleness::Unreadable(format!("the forge could not be read: {why}")),
    };
    match (verdict, allow_stale_checks) {
        (Staleness::Fresh(None), false) => Guard::Release(format!(
            "{LEAD} nothing to compare — the base requires no status-check context, or none is \
             green yet (the required-context gate owns that)."
        )),
        (Staleness::Fresh(None), true) => Guard::Release(format!(
            "{LEAD} nothing to compare — the base requires no status-check context, or none is \
             green yet (the required-context gate owns that). {overridden} was passed; the \
             override was not needed."
        )),
        (Staleness::Fresh(Some(c)), false) => Guard::Release(format!(
            "{LEAD} required check `{}` completed {}, after `{base_ref}` tip {} was committed \
             at {}.",
            c.check,
            stamp(&c.completed_at),
            c.base.sha,
            stamp(&c.base.committed_at)
        )),
        (Staleness::Fresh(Some(c)), true) => Guard::Release(format!(
            "{LEAD} required check `{}` completed {}, after `{base_ref}` tip {} was committed \
             at {}. {overridden} was passed; the override was not needed.",
            c.check,
            stamp(&c.completed_at),
            c.base.sha,
            stamp(&c.base.committed_at)
        )),
        (Staleness::Queued, false) => Guard::Release(format!(
            "{LEAD} skipped — a merge queue re-tests the merged result on `{base_ref}`."
        )),
        (Staleness::Queued, true) => Guard::Release(format!(
            "{LEAD} skipped — a merge queue re-tests the merged result on `{base_ref}`. \
             {overridden} was passed; the guard did not apply."
        )),
        (Staleness::Stale(c), false) => Guard::Refuse(format!(
            "the newest successful required check predates the base branch's tip: `{}` \
             completed {}, but `{base_ref}` tip {} was committed at {}, so this head was never \
             built against the current base (#16144). Nothing was refreshed, waited for or \
             retried: run `gh pr update-branch {pr}` (or re-run CI), let the checks conclude, \
             then retry `merge-pr.sh {pr} --release-hold`; or, operator asserting \
             responsibility for a release judged safe, re-run with `{ALLOW_STALE_CHECKS}`.",
            c.check,
            stamp(&c.completed_at),
            c.base.sha,
            stamp(&c.base.committed_at)
        )),
        (Staleness::Stale(c), true) => Guard::Release(format!(
            "{LEAD} {overridden}: `{}` completed {}, before `{base_ref}` tip {} was committed \
             at {} — this head was never built against the current base, and {judged_safe}",
            c.check,
            stamp(&c.completed_at),
            c.base.sha,
            stamp(&c.base.committed_at)
        )),
        (Staleness::Unreadable(why), false) => Guard::Refuse(format!(
            "the stale-check guard could not be completed: {why}. {unreadable}"
        )),
        (Staleness::Unreadable(why), true) => Guard::Release(format!(
            "{LEAD} {overridden}: the guard could not be completed ({why}); {judged_safe}"
        )),
    }
}

/// Whether `op` looks like a forge user login: 1-39 ASCII chars from
/// `[A-Za-z0-9_-]`, starting alphanumeric and not ending in `-` (#16486).
///
/// The caller reads the operator from `gh api user`, and a `gh` flavour that
/// prints an HTTP error body to stdout (the fleet facade on a 403) would
/// otherwise hand a JSON blob to the audit comment as the releasing operator.
/// Anything that is not a plausible login, bot spellings included, is "could
/// not be read".
fn valid_operator_login(op: &str) -> bool {
    op.len() <= 39
        && op
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && op.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && !op.ends_with('-')
}

/// Decide whether `operator` may release the hold on PR `pr` at `head_sha`.
///
/// `freshness` is the stale-check guard's inputs, or the reason they could not
/// be read; `allow_stale_checks` is `merge-pr.sh --allow-stale-checks`, which
/// only ever turns a guard refusal into a release that says so in the audit
/// comment. `lineage` answers, for a head a marker recorded, how the current
/// head relates to it (#16907); it is consulted only when the recorded head
/// is not the current one. The marker checks run first, so an obviously
/// unreleasable PR is refused for that, not for whatever the forge reads
/// happened to return.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn evaluate(
    pr: &str,
    base_ref: &str,
    labels: &str,
    comments: &str,
    head_sha: &str,
    operator: &str,
    freshness: Result<&Freshness, &str>,
    allow_stale_checks: bool,
    lineage: &dyn Fn(&str) -> Lineage,
) -> Decision {
    let refuse = |why: &str| {
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #{pr}: {why} Nothing was written."
        ))
    };
    if base_ref.is_empty()
        || base_ref
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return refuse("the target branch could not be read.");
    }
    if !valid_operator_login(operator) {
        return refuse("the releasing operator's forge login could not be read.");
    }
    if head_sha.len() < 7 || !head_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return refuse("the current head SHA is unknown.");
    }
    if !super::labels::hold_shape(labels) {
        return refuse(
            "the PR is not in the Champion hold shape (`loom:pr` + `loom:blocked` and no other \
             contradicting label). Any other contradiction is not releasable by this path.",
        );
    }
    let Some(hold) = super::hold_state::recorded_head(comments) else {
        return refuse("no trusted `champion:hold-state` marker records a Champion hold.");
    };
    let mut hold_carried = false;
    if hold != head_sha {
        match lineage(&hold) {
            Lineage::Same => {}
            Lineage::BaseMerge => hold_carried = true,
            Lineage::Other => {
                return refuse(&format!(
                    "the head moved since Champion's hold (hold-state head={hold}, current \
                     head={head_sha}). Rerun Champion on this PR so it records its hold notice at \
                     the current head, then retry `merge-pr.sh {pr} --release-hold`.",
                ));
            }
            Lineage::Unreadable(why) => {
                return refuse(&format!(
                    "the head moved since Champion's hold (hold-state head={hold}, current \
                     head={head_sha}), and whether the current head is only the base branch merged \
                     into it could not be determined: {why}. {UNREADABLE_LINEAGE}"
                ));
            }
        }
    }
    let approved = match last_verdict(comments) {
        Some((sha, true)) => sha,
        _ => {
            return refuse(
                "the newest trusted Judge verdict is not an approval (or none exists) for the \
                 current head.",
            );
        }
    };
    let mut approved_carried = false;
    if !crate::verdict_gate::same_sha(&approved, head_sha) {
        match lineage(&approved) {
            Lineage::Same => {}
            Lineage::BaseMerge => approved_carried = true,
            Lineage::Other => {
                return refuse(&format!(
                    "the head moved since the Judge approval (approved head={approved}, current \
                     head={head_sha})."
                ));
            }
            Lineage::Unreadable(why) => {
                return refuse(&format!(
                    "the head moved since the Judge approval (approved head={approved}, current \
                     head={head_sha}), and whether the current head is only the base branch merged \
                     into the approved head could not be determined: {why}. {UNREADABLE_LINEAGE}"
                ));
            }
        }
    }
    let guard_note = match guard(pr, freshness, allow_stale_checks) {
        Guard::Release(note) => note,
        Guard::Refuse(why) => return refuse(&why),
    };
    let audit = release_body(
        operator,
        head_sha,
        &hold,
        hold_carried,
        &approved,
        approved_carried,
        &guard_note,
    );
    let base = crate::forge_cmd::url_encode(base_ref);
    Decision::Release(format!("{audit}\n\n<!-- {RELEASED_MARKER} head={head_sha} base={base} -->"))
}

/// The audit comment for a release (#13517): who released what, what was
/// verified, and what the stale-check guard saw. When the head being merged
/// was reached from a recorded head by merging the base branch, it names the
/// recorded head, the current head and the proof between them (#16907).
fn release_body(
    operator: &str,
    head_sha: &str,
    hold: &str,
    hold_carried: bool,
    approved: &str,
    approved_carried: bool,
    guard_note: &str,
) -> String {
    let merges = "plus only clean automatic merges of the base branch and tree-identical commits";
    let lead = if approved_carried {
        format!(
            "is merging it at current head `{head_sha}`, which is the Judge-approved head \
             `{approved}` {merges} (#16907)."
        )
    } else if hold_carried {
        format!(
            "is merging it at approved head `{head_sha}`, which is Champion's hold-state head \
             `{hold}` {merges} (#16907)."
        )
    } else {
        format!("is merging it at approved head `{head_sha}`.")
    };
    let verified = if hold_carried || approved_carried {
        let reach = |recorded: &str| {
            format!(
                "`{recorded}` reaches the current head only through clean automatic merges of the \
                 base branch"
            )
        };
        let hold_fact = if hold_carried {
            format!("Champion's hold-state head {}", reach(hold))
        } else {
            format!("Champion's hold-state head is the current head `{head_sha}`")
        };
        let approved_fact = if approved_carried {
            format!("the Judge-approved head {}", reach(approved))
        } else {
            format!("the Judge-approved head is the current head `{head_sha}`")
        };
        format!(
            "labels were only `loom:pr` + `loom:blocked`; the current head is `{head_sha}`; \
             {hold_fact}; {approved_fact} — re-derived from git objects and the forge, never from \
             a marker: each merge has the recorded head on its first-parent side, a commit on the \
             base branch as its second parent, and exactly the tree `git merge-tree --write-tree` \
             produces for the two, so no extra commit, rebase or conflict resolution is on the way"
        )
    } else {
        format!(
            "labels were only `loom:pr` + `loom:blocked`, the Champion hold-state head and the \
             Judge-approved head both equal `{head_sha}`"
        )
    };
    format!(
        "**Champion hold released by operator** @{operator} released the human-merge hold on \
         this PR and {lead}\n\n\
         `merge-pr.sh --release-hold` verified: {verified}.\n\n\
         {guard_note}"
    )
}

/// The `--from-stdin` document: `{"comments": <trusted bodies>, "required":
/// [...], "check_runs": [...], "statuses"?: <combined-status payload>,
/// "base_tip"?: {"sha", "committed_at"}, "merge_queue"?: bool}`. Rows use the
/// `merge-pr required-checks --from-stdin` shape. A missing `required` or
/// `check_runs` is unreadable, never "none". The document's `head_lineage` row
/// is not the guard's; [`parse_lineage_doc`] reads it.
pub fn parse_freshness_doc(doc: &Value) -> Result<Freshness, String> {
    let required: Vec<String> = doc
        .get("required")
        .and_then(Value::as_array)
        .ok_or("`required` is missing or not an array")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(String::from)
                .ok_or_else(|| "`required` holds a non-string context".to_string())
        })
        .collect::<Result<_, String>>()?;
    let runs = crate::merge_pr::checks_failure::required::parse_check_runs(
        doc.get("check_runs").unwrap_or(&Value::Null),
    )?;
    let statuses = match doc.get("statuses") {
        Some(Value::Null) | None => Vec::new(),
        Some(s) => crate::merge_pr::checks_failure::required::parse_statuses(s)?,
    };
    let base_tip = match doc.get("base_tip") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_base_tip_row(v).map_err(|e| format!("`base_tip`: {e}"))?),
    };
    Ok(Freshness {
        required,
        runs,
        statuses,
        base_tip,
        base_ref: doc
            .get("base_ref")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string(),
        merge_queue: doc
            .get("merge_queue")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// The `head_lineage` row of a `--from-stdin` document (#16907): the fixture's
/// answer to the question the live path reads from git and the forge
/// ([`head_lineage`]). Absent, a recorded head that differs from the current
/// head is [`Lineage::Other`] — the ordinary moved head the refusals describe.
///
/// ```json
/// "head_lineage": {"base_merge_from": ["<recorded head>", ...]}
/// "head_lineage": {"unreadable": "<why>"}
/// ```
///
/// The two are exclusive, and anything else about the row is an error: a
/// malformed answer is an unreadable input, never a silent default.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LineageDoc {
    base_merge_from: Vec<String>,
    unreadable: Option<String>,
}

impl LineageDoc {
    /// The fixture's answer for a recorded head. A listed head matches by
    /// prefix, like [`crate::verdict_gate::same_sha`], so an abbreviated
    /// marker SHA still names the head on record.
    #[must_use]
    pub fn lineage(&self, recorded: &str) -> Lineage {
        if let Some(why) = &self.unreadable {
            return Lineage::Unreadable(why.clone());
        }
        if self
            .base_merge_from
            .iter()
            .any(|sha| crate::verdict_gate::same_sha(sha, recorded))
        {
            Lineage::BaseMerge
        } else {
            Lineage::Other
        }
    }
}

/// Parse the `head_lineage` row of a `--from-stdin` document; see
/// [`LineageDoc`].
pub fn parse_lineage_doc(doc: &Value) -> Result<LineageDoc, String> {
    let Some(row) = doc.get("head_lineage").filter(|v| !v.is_null()) else {
        return Ok(LineageDoc::default());
    };
    let row = row.as_object().ok_or("`head_lineage` is not an object")?;
    let mut out = LineageDoc::default();
    for (key, value) in row {
        match key.as_str() {
            "base_merge_from" => {
                let list = value
                    .as_array()
                    .ok_or("`head_lineage.base_merge_from` is not an array")?;
                for sha in list {
                    let sha = sha
                        .as_str()
                        .filter(|s| crate::verdict_equivalence::is_sha(s))
                        .ok_or("`head_lineage.base_merge_from` holds a non-SHA entry")?;
                    out.base_merge_from.push(sha.to_string());
                }
            }
            "unreadable" => {
                out.unreadable = Some(
                    value
                        .as_str()
                        .ok_or("`head_lineage.unreadable` is not a string")?
                        .to_string(),
                );
            }
            other => return Err(format!("`head_lineage.{other}` is not a known key")),
        }
    }
    if out.unreadable.is_some() && !out.base_merge_from.is_empty() {
        return Err("`head_lineage` cannot both carry a head and be unreadable".into());
    }
    Ok(out)
}

/// [`head_lineage`] with the two verdict-equivalence kill switches passed in,
/// so each arm is testable without the process environment.
///
/// An unmoved head answers before anything is read. A switched-off switch is
/// `Unreadable`, not `Other`: nothing was asked, so nothing was proven.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lineage_with(
    carveout_enabled: bool,
    equivalence_enabled: bool,
    gh: &str,
    repo_dir: &Path,
    pr: Option<u32>,
    recorded: &str,
    head_sha: &str,
    base_ref: &str,
) -> Lineage {
    classify_lineage(carveout_enabled, equivalence_enabled, recorded, head_sha, || {
        clean_merge::assess(
            Path::new(gh),
            Some(repo_dir),
            repo_dir,
            pr,
            recorded,
            head_sha,
            base_ref,
        )
    })
}

/// Classify a release against the base commit from the live PR, without
/// resolving the branch through a different forge.
pub(crate) fn lineage_at_base(
    dir: &Path,
    pr: u32,
    recorded: &str,
    head: &str,
    base_sha: &str,
) -> Lineage {
    classify_lineage(
        crate::forge_tree_unchanged::verdict_tree_carveout_enabled(),
        crate::verdict_equivalence::verdict_equivalence_enabled(),
        recorded,
        head,
        || clean_merge::assess_at_base(dir, Some(pr), recorded, head, base_sha),
    )
}

fn classify_lineage(
    carveout_enabled: bool,
    equivalence_enabled: bool,
    recorded: &str,
    head_sha: &str,
    assess: impl FnOnce() -> (Evidence, Option<String>),
) -> Lineage {
    if crate::verdict_gate::same_sha(recorded, head_sha) {
        return Lineage::Same;
    }
    if !carveout_enabled {
        return Lineage::Unreadable(format!(
            "verdict equivalence is switched off ({})",
            crate::forge_tree_unchanged::VERDICT_TREE_CARVEOUT_ENABLED_ENV
        ));
    }
    if !equivalence_enabled {
        return Lineage::Unreadable(format!(
            "the clean-merge equivalence kind is switched off ({VERDICT_EQUIVALENCE_ENABLED_ENV})"
        ));
    }
    match assess() {
        (Evidence::Proven, _) => Lineage::BaseMerge,
        (Evidence::Refuted, _) => Lineage::Other,
        (Evidence::Indeterminate, why) => {
            Lineage::Unreadable(why.unwrap_or_else(|| "no reason was recorded".into()))
        }
    }
}

/// How the current head `head_sha` relates to `recorded`, a head a trusted
/// marker named, read from the local clone `repo_dir` and the forge through
/// `gh` (#16907) — never from a marker.
///
/// This is the same evidence function that carries a verdict across a head
/// move on the daemon pass and the shell guard ([`clean_merge`], #9416), so
/// the three paths cannot drift: `git merge-tree --write-tree` against the
/// objects, and the forge's compare for "is the merged parent on the base
/// branch". `pr` adds the PR's `refs/pull/<n>/head` as a fetch fallback for a
/// head the clone has not seen yet (#10134). The repository's two equivalence
/// kill switches are honoured: switched off, this answers `Unreadable`.
pub(crate) fn head_lineage(
    gh: &str,
    repo_dir: &Path,
    pr: Option<u32>,
    recorded: &str,
    head_sha: &str,
    base_ref: &str,
) -> Lineage {
    lineage_with(
        crate::forge_tree_unchanged::verdict_tree_carveout_enabled(),
        crate::verdict_equivalence::verdict_equivalence_enabled(),
        gh,
        repo_dir,
        pr,
        recorded,
        head_sha,
        base_ref,
    )
}

/// [`head_lineage`] as `merge-pr release-hold` reads it (#16907): the git half
/// in `dir`, the clone the caller stands in; the forge half pointed at `repo`
/// by pinning `LOOM_REPO`, the way `forge verdict-equivalent` does.
///
/// Only a recorded head that moved reads anything or touches the environment,
/// so an unmoved head's answer is exactly what it was before #16907. A `repo`
/// that is not a plain `OWNER/REPO` is `Unreadable`: the ancestry compare
/// addresses `{owner}/{repo}` and must not be sent anywhere else.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lineage_for(
    gh: &str,
    dir: &Result<PathBuf, String>,
    repo: &str,
    pr: Option<u32>,
    recorded: &str,
    head_sha: &str,
    base_ref: &str,
) -> Lineage {
    if !crate::verdict_gate::same_sha(recorded, head_sha) {
        if !crate::forge_pr_diff::valid_repo(repo) {
            return Lineage::Unreadable(
                "--repo is not a plain OWNER/REPO, so the forge could not be asked whether the \
                 merged parent is on the base branch"
                    .into(),
            );
        }
        std::env::set_var("LOOM_REPO", repo);
    }
    match dir {
        Ok(dir) => head_lineage(gh, dir, pr, recorded, head_sha, base_ref),
        Err(why) => Lineage::Unreadable(format!("the working directory could not be read: {why}")),
    }
}

fn hex_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn rfc3339(field: &str, s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("`{field}` {s:?} is not RFC 3339: {e}"))
}

fn base_tip(sha: &str, at: DateTime<Utc>) -> BaseTip {
    BaseTip {
        sha: sha.to_ascii_lowercase(),
        committed_at: at,
    }
}

/// A `repos/{nwo}/branches/{ref}` answer as the base tip. The committer time
/// is the base's movement: a squash or rebase merge stamps it when the commit
/// lands, where the author time is the PR's.
pub fn parse_base_tip(v: &Value) -> Result<BaseTip, String> {
    let sha = v
        .pointer("/commit/sha")
        .and_then(Value::as_str)
        .filter(|s| hex_sha(s))
        .ok_or("no 40-hex `commit.sha`")?;
    let date = v
        .pointer("/commit/commit/committer/date")
        .and_then(Value::as_str)
        .ok_or("no `commit.committer.date`")?;
    Ok(base_tip(sha, rfc3339("commit.committer.date", date)?))
}

/// A fixture's `base_tip` row: `{"sha": <40-hex>, "committed_at": <RFC 3339>}`.
pub fn parse_base_tip_row(v: &Value) -> Result<BaseTip, String> {
    let sha = v
        .get("sha")
        .and_then(Value::as_str)
        .filter(|s| hex_sha(s))
        .ok_or("no 40-hex `sha`")?;
    let date = v
        .get("committed_at")
        .and_then(Value::as_str)
        .ok_or("no `committed_at`")?;
    Ok(base_tip(sha, rfc3339("committed_at", date)?))
}

/// The base branch's tip from the forge. Any answer but a parseable branch
/// summary is an `Err`.
pub(crate) fn read_base_tip(gh: &str, nwo: &str, base_ref: &str) -> Result<BaseTip, String> {
    let out = GhInvocation::new(
        Operation::new("merge_guard.hold_release"),
        AccessIntent::Read,
        GhTarget::repo(nwo).unwrap_or(GhTarget::None),
        Duration::from_secs(60),
    )
    .program(gh)
    .args(["api", &format!("repos/{nwo}/branches/{base_ref}")])
    .run();
    let what = format!("the `{base_ref}` branch tip");
    let v: Value = match crate::cmd_out::decode_json(out, |_| false) {
        crate::cmd_out::Query::Populated(v) => v,
        crate::cmd_out::Query::Empty => return Err(format!("{what}: empty response")),
        crate::cmd_out::Query::Malformed { error, .. } => {
            return Err(format!("{what}: unparseable response: {error}"))
        }
        crate::cmd_out::Query::Failed { status, stderr } => {
            return Err(format!("{what}: gh api failed ({status}): {stderr}"))
        }
        crate::cmd_out::Query::Unavailable(u) => {
            return Err(format!("{what}: could not exec gh: {u}"))
        }
    };
    parse_base_tip(&v).map_err(|e| format!("{what}: {e}"))
}

/// Whether a merge queue gates `base_ref` (#16144). Detection is
/// `forge_merge_queue::preflight`, which answers for a branch: a queue rule is
/// present when it reports capable, or reports the queue lacking required
/// checks; absent when it reports no queue rule, or a repository GitHub offers
/// no queue for at all. A read that cannot answer is an `Err`, never "no
/// queue" — except a plan-gated ruleset read (#8844): a repository whose plan
/// withholds rulesets cannot hold a `merge_queue` rule.
pub(crate) fn merge_queue_gates(gh: &str, nwo: &str, base_ref: &str) -> Result<bool, String> {
    use crate::forge_merge_queue::preflight::{github_preflight, CapabilityError};
    match github_preflight(gh, nwo, Some(base_ref)) {
        Ok(_) | Err(CapabilityError::MissingRequiredChecks { .. }) => Ok(true),
        Err(
            CapabilityError::MissingQueueRule { .. }
            | CapabilityError::UnsupportedRepository { .. },
        ) => Ok(false),
        Err(CapabilityError::UnsupportedForge { forge }) => {
            Err(format!("{forge} has no merge queue"))
        }
        Err(CapabilityError::ConfigInaccessible { what, detail }) => {
            if crate::merge_pr::stale_checks::fetch::is_plan_gated(&detail) {
                Ok(false)
            } else {
                Err(format!("could not read {what} ({detail})"))
            }
        }
        Err(e @ CapabilityError::RateLimited { .. }) => Err(e.to_string()),
    }
}

/// The guard's inputs from the forge (#16144), reusing the `required-checks`
/// reads rather than adding a forge read of their own. A base that requires no
/// context is read no further: there is nothing to compare, exactly as
/// `merge-pr required-checks` stops there.
pub(crate) fn read_freshness(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    head_sha: &str,
) -> Result<Freshness, String> {
    let (required, runs, statuses) =
        crate::merge_pr::checks_failure::required::live_inputs_with(gh, nwo, base_ref, head_sha)?;
    if required.is_empty() {
        return Ok(Freshness {
            required,
            base_ref: base_ref.to_string(),
            ..Freshness::default()
        });
    }
    let base_tip = read_base_tip(gh, nwo, base_ref)?;
    let merge_queue = merge_queue_gates(gh, nwo, base_ref)?;
    Ok(Freshness {
        required,
        runs,
        statuses,
        base_tip: Some(base_tip),
        base_ref: base_ref.to_string(),
        merge_queue,
    })
}

#[cfg(test)]
mod tests;
