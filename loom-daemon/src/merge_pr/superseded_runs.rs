//! Drop a superseded TWIN workflow run's check-runs from a head's rollup
//! (#11097).
//!
//! # The incident
//!
//! One push to a PR branch sometimes creates two runs of the same workflow
//! for the same head SHA in the same second. `GET commits/{sha}/check-runs`
//! returns the check-runs of BOTH runs' check suites, and a completed job
//! keeps its conclusion even after its run is cancelled. So the twin's red or
//! cancelled jobs sat in the rollup next to the surviving run's green ones,
//! and [`super::check_runs_rollup::classify`] (which de-duplicates by name
//! only) reported them as failing: a green tree refused as red.
//!
//! # The rule
//!
//! Workflow runs on the head are grouped by `(workflow_id, event, PR
//! numbers)` — a twin shares all three. Collapsing by check NAME alone would
//! be wrong: two different workflows may share a job name, and hiding one of
//! them would hide a real failure. Within a group of two or more runs:
//!
//! - a **replacement** run is one that is `completed` and concluded neither
//!   `cancelled` nor `skipped` — neither conclusion is a verdict about the
//!   commit;
//! - a `completed` run X is **superseded** when some replacement run exists
//!   that is newer (`created_at`, tie-break `id`) than X, or when X itself
//!   concluded `cancelled` (then any replacement run counts, whatever its
//!   age), or when X failed after starting no job (then any replacement run
//!   that owns a verdict row on the head counts, whatever its age — see
//!   "#17279" below);
//! - a run that is not `completed` is never superseded and never a
//!   replacement, so a still-running twin keeps the wait pending rather than
//!   letting an older verdict settle it.
//!
//! Replacement is resolved **per check NAME** (#14571). A check-run whose
//! check suite belongs to a superseded run X is dropped ONLY when some
//! replacement run for X reported a check of the SAME NAME with a **verdict
//! row** (see below): that run's row replaces it. A check no replacement
//! reported (a red job unique to the older run) is kept, because nothing
//! newer vouches for that commit on it. A newer run that reports only OTHER
//! job names (for example a skipped run fired by a later `labeled` event)
//! therefore changes nothing for a name an earlier replacement already
//! covered: choosing one authority for the whole group let such a run hide
//! the real replacement and resurrect the cancelled row. A check-run whose
//! suite maps to no run (a third-party app, or a payload without suite ids)
//! is always kept.
//!
//! # A `skipped` row stands in for nothing (#17354)
//!
//! A **verdict row** is a check-run that is settled
//! ([`super::check_runs_rollup::is_settled`]) and carries a conclusion that
//! is neither `skipped` nor `cancelled`: only such a row reports something
//! about the commit on its name, so only such a row replaces an earlier one.
//!
//! A job whose `if` is false still gets a check run, `skipped`, under its
//! name, and every classifier reads `skipped` as success. GitHub Actions has
//! no trigger-level label filter, so each unrelated label write on a PR
//! (Loom's own `loom:review-requested`, `loom:reviewing`, `loom:pr`, …) can
//! fire a `pull_request: labeled` workflow again and add a newer `skipped`
//! row under the name of an earlier real result. Read as a replacement, that
//! row hid a failed run and `forge wait-checks` reported GREEN for a red head
//! (2AMLogic/sky130-ldo#982). Hence the rule, by earlier row:
//!
//! | earlier row, same name | later `skipped` row | `forge wait-checks` reads |
//! |---|---|---|
//! | `failure`, `timed_out`, any other failure verdict | earlier row kept | RED |
//! | `cancelled` | earlier row kept | held, ending `TIMEOUT` — never GREEN, never RED |
//! | `success`, `neutral` | both kept | GREEN, on the earlier verdict |
//!
//! The `cancelled` row is the case #17354 left open. A cancellation is no
//! verdict either, and a skipped run is not the re-run that would settle it,
//! so the row stays exactly as if nothing followed it: the wait holds on it
//! (#14571) until a run actually reports the job, and
//! [`super::check_runs_rollup::classify`], which lists a `cancelled` row
//! among the failing names, lists it again. A `skipped` RUN is likewise no
//! replacement run at all — it has no verdict row — so a failed run it
//! follows remains this commit's verdict for
//! [`super::check_runs_rollup::failed_runs`] too.
//!
//! What #14571 fixed is unchanged: a successful replacement still covers a
//! `cancelled` or failed twin, and a later skipped run changes nothing for a
//! name an earlier replacement already covered.
//!
//! # A failed run that started no job (#17279)
//!
//! A GitHub re-run keeps `created_at` and only advances `run_started_at`, so
//! a run created BEFORE a twin can never out-order it by age, however often
//! it is re-run. When the later-created twin is a `startup_failure` that
//! registered no job, age alone made it the group's authority for good: it
//! was never superseded, and the vanished-run fold (#13940) kept injecting it
//! as a failing check beside the live run's green rows — a head pinned RED
//! with every real check green. A run that started no job is not a verdict
//! about the commit when a twin in its group ran to completion, exactly like
//! a cancelled run: so a failed run that owns no check-run row on the head is
//! superseded by any replacement run that owns a **verdict row** (see
//! "#17354" above) on the head, whatever its age. The head's check-run rows
//! say who owns a row (the runs payload carries no job count); a row without
//! a resolvable suite id could be the failed run's own, so that doubt
//! disables this rule.
//!
//! The replacement side is held to the same test. A failed run that owns no
//! row is never a replacement for any run, of any age: it reported nothing,
//! so it can vouch for nothing. And the age rule is waived only for a
//! replacement that owns a verdict row on the head, and one that is not
//! `neutral` (a non-decisive result; stricter than the #17354 definition
//! because any doubt here must resolve to RED): a twin whose only rows are
//! `skipped`, `cancelled`, `neutral` or not yet settled reported nothing
//! decisive about the commit either, so beside it the jobless failure stays this commit's
//! verdict (the fold reports it RED) instead of a head on which no run of the
//! workflow reported anything reading GREEN. So two jobless failures in one
//! group never supersede each other (each stays this commit's verdict and the
//! fold keeps it RED), a jobless failure beside a twin that FAILED with jobs
//! leaves that failure standing, and the verdict is whatever the job-bearing
//! twin reported: the rule only stops a run that reported nothing from
//! overriding a twin that reported something.
//!
//! # Fail direction
//!
//! Dropping rows, and withholding a run that owns none from the vanished-run
//! fold, are the only ways this module can make a rollup look better, so
//! every doubt drops nothing: an unreadable or truncated runs payload, or a
//! run record missing any field the rule reads, is an `Err`, and the caller
//! classifies the rollup exactly as before. A replacement run's row that is
//! not a verdict row is the same kind of doubt. Nothing here cancels a run
//! (`ci-principles.md`: a started run is never cancelled; this only reads).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// Conclusions that count as success for a `completed` check-run.
const GOOD: [&str; 3] = ["success", "neutral", "skipped"];

/// Conclusions that say nothing about the commit on a check-run's name.
const NO_VERDICT: [&str; 2] = ["skipped", "cancelled"];

/// Whether a check-run row is a verdict about the commit on its name: settled,
/// with a conclusion that is neither `skipped` nor `cancelled` (see the
/// module docs).
fn is_verdict(row: &Value) -> bool {
    super::check_runs_rollup::is_settled(row)
        && row
            .get("conclusion")
            .and_then(Value::as_str)
            .is_some_and(|c| !NO_VERDICT.contains(&c))
}

/// The check-suite id a check-run row belongs to: GitHub's raw
/// `check_suite.id`, or the flat `check_suite_id` `forge_get_check_runs`
/// projects.
fn suite_of(row: &Value) -> Option<u64> {
    row.pointer("/check_suite/id")
        .and_then(Value::as_u64)
        .or_else(|| row.get("check_suite_id").and_then(Value::as_u64))
}

/// Whether `rows` (a `check_runs` array) could contain twin residue worth a
/// workflow-runs read: some check NAME appears under two or more check
/// suites, and one of those rows is not terminal-success. Everything else
/// (the common case) needs no extra read, because dropping rows could not
/// change the failing set.
#[must_use]
pub fn needs_runs(rows: &[Value]) -> bool {
    let mut suites: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
    let mut bad: BTreeSet<&str> = BTreeSet::new();
    for row in rows {
        let (Some(name), Some(suite)) = (row.get("name").and_then(Value::as_str), suite_of(row))
        else {
            continue;
        };
        suites.entry(name).or_default().insert(suite);
        let done = row.get("status").and_then(Value::as_str) == Some("completed");
        let conclusion = row.get("conclusion").and_then(Value::as_str);
        if done && !conclusion.is_some_and(|c| GOOD.contains(&c)) {
            bad.insert(name);
        }
    }
    bad.iter()
        .any(|n| suites.get(n).is_some_and(|s| s.len() > 1))
}

/// One workflow run, as the rule reads it.
struct Run {
    suite: u64,
    key: (u64, String, Vec<u64>),
    order: (String, u64),
    completed: bool,
    cancelled: bool,
    skipped: bool,
    /// A completed failure verdict about the head, by
    /// [`super::check_runs_rollup::run_failed`].
    failed: bool,
}

fn run_of(i: usize, v: &Value) -> Result<Run, String> {
    let u = |k: &str| {
        v.get(k)
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("workflow run {i} has no integer `{k}`"))
    };
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| format!("workflow run {i} has no string `{k}`"))
    };
    let mut prs: Vec<u64> = match v.get("pull_requests") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|p| p.get("number").and_then(Value::as_u64))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("workflow run {i} has an unreadable `pull_requests`"))?,
        Some(_) => return Err(format!("workflow run {i} has an unreadable `pull_requests`")),
    };
    prs.sort_unstable();
    prs.dedup();
    let status = s("status")?;
    let conclusion = v.get("conclusion").and_then(Value::as_str);
    Ok(Run {
        suite: u("check_suite_id")?,
        key: (u("workflow_id")?, s("event")?, prs),
        order: (s("created_at")?, u("id")?),
        completed: status == "completed",
        cancelled: conclusion == Some("cancelled"),
        skipped: conclusion == Some("skipped"),
        failed: super::check_runs_rollup::run_failed(v),
    })
}

/// Superseded check-suite id -> the check-suite ids of its replacement runs
/// (see the module docs), for a `GET actions/runs?head_sha=` payload,
/// considering only runs whose `head_sha` is exactly `sha`.
///
/// `rows` are the head's check-run rows (before any twin drop): they say
/// which run owns a row, so a failed run that owns none — it started no job
/// — is superseded by any replacement run that owns a verdict row, whatever
/// its age (#17279).
///
/// # Errors
///
/// When the payload is unreadable or truncated, or any run on `sha` lacks a
/// field the rule reads — the caller then drops nothing.
pub fn superseded_suites(
    payload: &Value,
    sha: &str,
    rows: &[Value],
) -> Result<BTreeMap<u64, Vec<u64>>, String> {
    let arr = payload
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or("workflow runs payload has no `workflow_runs` array")?;
    match payload.get("total_count").and_then(Value::as_u64) {
        Some(n) if n as usize <= arr.len() => {}
        Some(n) => return Err(format!("workflow runs read truncated ({} of {n})", arr.len())),
        None => return Err("workflow runs payload has no `total_count`".into()),
    }
    let mut groups: BTreeMap<(u64, String, Vec<u64>), Vec<Run>> = BTreeMap::new();
    for (i, v) in arr.iter().enumerate() {
        if sha.is_empty() || v.get("head_sha").and_then(Value::as_str) != Some(sha) {
            continue;
        }
        let run = run_of(i, v)?;
        groups.entry(run.key.clone()).or_default().push(run);
    }
    let owned: BTreeSet<u64> = rows.iter().filter_map(suite_of).collect();
    // The suites that reported a VERDICT row (#17354's `is_verdict`) other
    // than `neutral`: only such a run reported a decisive result about the
    // commit, so only such a run may stand in for a jobless twin regardless
    // of age. A run whose rows are all `skipped`, `cancelled`, `neutral` or
    // still unsettled vouches for nothing. (Stricter than `is_verdict` on
    // purpose: this waiver is merge gating, so a doubtful vouch is none.)
    let vouched: BTreeSet<u64> = rows
        .iter()
        .filter(|r| is_verdict(r) && r.get("conclusion").and_then(Value::as_str) != Some("neutral"))
        .filter_map(suite_of)
        .collect();
    let jobless_doubt = rows.iter().any(|r| suite_of(r).is_none());
    // A failed run that owns no check-run row on the head started no job.
    // Under doubt (a row with no suite id) no run is jobless.
    let jobless = |r: &Run| r.failed && !jobless_doubt && !owned.contains(&r.suite);
    let mut out = BTreeMap::new();
    for runs in groups.values().filter(|g| g.len() > 1) {
        for run in runs.iter().filter(|r| r.completed) {
            let replacements: Vec<u64> = runs
                .iter()
                .filter(|r| r.completed && !r.cancelled && !r.skipped && r.suite != run.suite)
                // A failed run that reported nothing is never a replacement:
                // it cannot vouch for the commit, so it supersedes no run —
                // not even one older than itself (#17279).
                .filter(|r| !jobless(r))
                .filter(|r| {
                    run.cancelled
                        || r.order > run.order
                        || (jobless(run) && vouched.contains(&r.suite))
                })
                .map(|r| r.suite)
                .collect();
            if !replacements.is_empty() {
                out.insert(run.suite, replacements);
            }
        }
    }
    Ok(out)
}

/// Remove the rows of `doc["check_runs"]` that a replacement run's verdict row
/// replaces: a row whose suite is a key of `superseded` AND whose name at
/// least one of the mapped replacement suites also reported with a verdict
/// row. Other rows stay (a check only the older run ran, or one the
/// replacement merely skipped, still counts). Lowers `total_count` by the
/// number removed and returns it.
pub fn drop_superseded(doc: &mut Value, superseded: &BTreeMap<u64, Vec<u64>>) -> usize {
    if superseded.is_empty() {
        return 0;
    }
    let Some(Value::Array(rows)) = doc.get_mut("check_runs") else {
        return 0;
    };
    let reported: BTreeSet<(u64, String)> = rows
        .iter()
        .filter_map(|r| {
            let name = r.get("name").and_then(Value::as_str)?;
            is_verdict(r).then_some((suite_of(r)?, name.to_string()))
        })
        .collect();
    let before = rows.len();
    rows.retain(|r| {
        let (Some(suite), Some(name)) = (suite_of(r), r.get("name").and_then(Value::as_str)) else {
            return true;
        };
        !superseded.get(&suite).is_some_and(|replacements| {
            replacements
                .iter()
                .any(|rep| reported.contains(&(*rep, name.to_string())))
        })
    });
    let removed = before - rows.len();
    if let Some(n) = doc.get("total_count").and_then(Value::as_u64) {
        doc["total_count"] = Value::from(n.saturating_sub(removed as u64));
    }
    removed
}

#[cfg(test)]
mod tests;
