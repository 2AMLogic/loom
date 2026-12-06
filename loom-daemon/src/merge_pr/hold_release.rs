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
//! 2. a trusted `champion:hold-state head=<sha>` marker exists and names the
//!    current head;
//! 3. the newest trusted `loom:verdict-sha` marker is an `approved` verdict
//!    on the current head;
//! 4. the newest successful required check at the head did not complete
//!    before the base branch's tip commit ([`staleness`], #16144).
//!
//! Every input is forge text, so a missing or unparseable input is a refusal,
//! never a pass. `comments` must already be filtered to trusted authors
//! (#9548) by the caller.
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
use std::time::Duration;

use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_pr::checks_failure::required::{context_state, State, Status, GREEN_CONCLUSIONS};
use crate::merge_pr::stale_checks::CheckRun;

/// First stdout line of an eligible release; the audit-comment body follows.
pub const OK: &str = "LOOM-HOLD-RELEASE-OK";

/// The marker the audit comment carries.
pub const RELEASED_MARKER: &str = "champion:hold-released-by-operator";

/// The `merge-pr.sh` flag that skips [`staleness`] (#16144).
pub const ALLOW_STALE_CHECKS: &str = "--allow-stale-checks";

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
/// comment. The marker checks run first, so an obviously unreleasable PR is
/// refused for that, not for whatever the forge reads happened to return.
#[must_use]
pub fn evaluate(
    pr: &str,
    labels: &str,
    comments: &str,
    head_sha: &str,
    operator: &str,
    freshness: Result<&Freshness, &str>,
    allow_stale_checks: bool,
) -> Decision {
    let refuse = |why: &str| {
        Decision::Refuse(format!(
            "Merge blocked: --release-hold refused for PR #{pr}: {why} Nothing was written."
        ))
    };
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
    match super::hold_state::recorded_head(comments) {
        None => {
            return refuse("no trusted `champion:hold-state` marker records a Champion hold.");
        }
        Some(h) if h != head_sha => {
            return refuse(&format!(
                "the head moved since Champion's hold (hold-state head={h}, current head={head_sha}). \
                 Rerun Champion on this PR so it records its hold notice at the current head, then \
                 retry `merge-pr.sh {pr} --release-hold`.",
            ));
        }
        Some(_) => {}
    }
    match last_verdict(comments) {
        Some((sha, true)) if crate::verdict_gate::same_sha(&sha, head_sha) => {}
        Some((sha, true)) => {
            return refuse(&format!(
                "the head moved since the Judge approval (approved head={sha}, current \
                 head={head_sha})."
            ));
        }
        _ => {
            return refuse(
                "the newest trusted Judge verdict is not an approval (or none exists) for the \
                 current head.",
            );
        }
    }
    let guard_note = match guard(pr, freshness, allow_stale_checks) {
        Guard::Release(note) => note,
        Guard::Refuse(why) => return refuse(&why),
    };
    Decision::Release(format!(
        "**Champion hold released by operator** @{operator} released the human-merge hold on \
         this PR and is merging it at approved head `{head_sha}`.\n\n\
         `merge-pr.sh --release-hold` verified: labels were only `loom:pr` + `loom:blocked`, the \
         Champion hold-state head and the Judge-approved head both equal `{head_sha}`.\n\n\
         {guard_note}\n\n\
         <!-- {RELEASED_MARKER} head={head_sha} -->"
    ))
}

/// The `--from-stdin` document: `{"comments": <trusted bodies>, "required":
/// [...], "check_runs": [...], "statuses"?: <combined-status payload>,
/// "base_tip"?: {"sha", "committed_at"}, "merge_queue"?: bool}`. Rows use the
/// `merge-pr required-checks --from-stdin` shape. A missing `required` or
/// `check_runs` is unreadable, never "none".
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
