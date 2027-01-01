//! The required-context conclusion gate for the SYNCHRONOUS merge path
//! (#10688): refuse a merge whose head has a required status-check context
//! that concluded red, and hold one whose required context is missing or
//! still pending.
//!
//! # The gap
//!
//! The overlap classification in the parent module only runs inside
//! `--auto`'s settle-wait. A plain `merge-pr.sh N` reached the merge API call
//! without ever looking at the required contexts' conclusions, so the forge's
//! branch protection was the only guard — and a token that can bypass
//! rulesets (an admin) walks straight through it. The CI-run conclusion gate
//! (`ci_result`, #10444) covers a red check produced by the `CI` workflow;
//! this covers every OTHER required context: another workflow, a third-party
//! app's check run, or a legacy commit status (2am#3112's `GitHub Bypass
//! Check` was exactly that kind).
//!
//! # Contract (`loom-daemon merge-pr required-checks`)
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | every required context green (or none required) | [`CLEAN`] | 0 |
//! | every non-green context was named by `--allow-red-required` (red) / `--allow-missing-required` (missing/pending) | [`BYPASSED`] + names (audit comment posted) | 0 |
//! | a required context concluded red | the refusal naming it | 1 |
//! | a required context is missing or pending (nothing unallowed red) | [`HOLD`] + reason | 3 |
//! | the forge could not be read | [`UNREADABLE`] + reason | 2 |
//!
//! Red outranks waiting: a context that is already red can never turn green on
//! this head, so the refusal is reported even while other contexts are still
//! running. `--allow-red-required <ctx>` lifts the refusal for exactly the
//! named red contexts and nothing else — it never turns a missing or pending
//! context into a pass, and naming one context never admits a different red
//! one. `--allow-missing-required <ctx>` (#17273) lifts the hold for exactly
//! the named missing/pending contexts and nothing else — it never overrides a
//! red context, and naming one context never admits a different missing or
//! pending one. Both flags compose cleanly when supplied together.
//!
//! # Per-context state
//!
//! A context's evidence is every check run AND every commit status bearing its
//! name (a required context may be either). Check runs of one name: any run
//! not yet settled per [`crate::merge_pr::check_runs_rollup::is_settled`]
//! (#13758 / #15371: `status == "completed"`, or a string `conclusion` plus a
//! non-null `completed_at`) makes the context pending (a re-run in flight
//! supersedes the run it replaces); otherwise the latest run by `started_at`
//! decides, with `success`/`neutral`/`skipped` green — the conclusions GitHub's
//! branch protection accepts — and every other conclusion red (an unrecognised
//! one is not evidence of success). Statuses: `success` green, `pending`
//! pending, anything else red. Across sources the worst state wins.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::merge_pr::stale_checks::CheckRun;

/// Stdout when every required context is green.
pub const CLEAN: &str = "LOOM-REQUIRED-CHECKS-CLEAN";
/// Stdout prefix when non-green required contexts were all overridden (exit 0).
pub const BYPASSED: &str = "LOOM-REQUIRED-CHECKS-BYPASSED";
/// Stdout prefix when a required context is missing or pending (exit 3).
pub const HOLD: &str = "LOOM-REQUIRED-CHECKS-HOLD";
/// Stdout prefix when the forge could not be read (exit 2).
pub const UNREADABLE: &str = "LOOM-REQUIRED-CHECKS-UNREADABLE";

/// Check-run conclusions branch protection accepts for a required check.
pub(crate) const GREEN_CONCLUSIONS: &[&str] = &["success", "neutral", "skipped"];

/// One required context's state on the head being merged.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Green,
    /// Not reported at all on this head.
    Missing,
    /// Reported but not concluded; carries the status (`queued`, `pending`, …).
    Pending(String),
    /// Concluded anything but green; carries the conclusion.
    Red(String),
}

/// A commit status from the combined-status endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub context: String,
    pub state: String,
    /// When the status was reported; `None` when the payload omitted it. The
    /// `--release-hold` stale-check guard (#16144) compares it against the
    /// base tip's commit time for a required context only a status proves.
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// `(context, detail)` pairs, sorted by context.
pub type Named = Vec<(String, String)>;

/// Contexts whose non-green state was overridden by operator flags, kept
/// separate by override class so the stdout notice and audit comment name the
/// exact flag(s) exercised (`--allow-red-required` vs
/// `--allow-missing-required`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bypassed {
    /// Red required contexts overridden by `--allow-red-required`.
    pub red: Named,
    /// Missing or pending required contexts overridden by `--allow-missing-required`.
    pub missing: Named,
}

impl Bypassed {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.red.is_empty() && self.missing.is_empty()
    }
}

/// The gate's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    /// Non-green contexts existed, but every red one was named by
    /// `--allow-red-required` and every missing/pending one was named by
    /// `--allow-missing-required`.
    Bypassed(Bypassed),
    /// Unallowed red contexts (the refusal), plus any that were overridden.
    Refuse {
        red: Named,
        bypassed: Bypassed,
    },
    /// Unallowed missing/pending contexts, with nothing unallowed red.
    Hold {
        waiting: Named,
        bypassed: Bypassed,
    },
}

fn from_check_runs(runs: &[&CheckRun]) -> Option<State> {
    if runs.is_empty() {
        return None;
    }
    if let Some(r) = runs.iter().find(|r| !r.settled) {
        return Some(State::Pending(r.status.clone()));
    }
    let latest = runs.iter().max_by_key(|r| r.started_at)?;
    let c = latest.conclusion.as_deref().unwrap_or("");
    Some(if GREEN_CONCLUSIONS.contains(&c) {
        State::Green
    } else {
        State::Red(if c.is_empty() {
            "no conclusion".into()
        } else {
            c.into()
        })
    })
}

pub(crate) fn app_check_state(context: &str, app: u64, runs: &[CheckRun]) -> State {
    let named = runs
        .iter()
        .filter(|r| r.name == context && r.app_id == Some(app))
        .collect::<Vec<_>>();
    from_check_runs(&named).unwrap_or(State::Missing)
}

fn from_status(s: &Status) -> State {
    match s.state.as_str() {
        "success" => State::Green,
        "pending" => State::Pending("pending".into()),
        other => State::Red(other.into()),
    }
}

/// The state of `context` on the head: the worst of its check runs and
/// statuses, or [`State::Missing`] when neither reports it.
#[must_use]
pub fn context_state(context: &str, runs: &[CheckRun], statuses: &[Status]) -> State {
    let named: Vec<&CheckRun> = runs.iter().filter(|r| r.name == context).collect();
    from_check_runs(&named)
        .into_iter()
        .chain(
            statuses
                .iter()
                .filter(|s| s.context == context)
                .map(from_status),
        )
        .max()
        .unwrap_or(State::Missing)
}

/// Classify every required context.
///
/// - `allow_red` names contexts whose red conclusion the operator overrides
///   (`--allow-red-required`). It never overrides missing or pending contexts.
/// - `allow_missing` names contexts whose missing/pending state the operator
///   overrides (`--allow-missing-required`, #17273). It never overrides red
///   contexts.
#[must_use]
pub fn assess(
    required: &[String],
    runs: &[CheckRun],
    statuses: &[Status],
    allow_red: &[String],
    allow_missing: &[String],
) -> Verdict {
    let allow_red: BTreeSet<&str> = allow_red.iter().map(String::as_str).collect();
    let allow_missing: BTreeSet<&str> = allow_missing.iter().map(String::as_str).collect();
    let (mut red, mut waiting) = (Named::new(), Named::new());
    let mut bypassed = Bypassed::default();
    let required: BTreeSet<&str> = required.iter().map(String::as_str).collect();
    for ctx in required {
        match context_state(ctx, runs, statuses) {
            State::Green => {}
            State::Red(c) if allow_red.contains(ctx) => bypassed.red.push((ctx.into(), c)),
            State::Red(c) => red.push((ctx.into(), c)),
            State::Pending(s) if allow_missing.contains(ctx) => {
                bypassed.missing.push((ctx.into(), s))
            }
            State::Pending(s) => waiting.push((ctx.into(), s)),
            State::Missing if allow_missing.contains(ctx) => {
                bypassed.missing.push((ctx.into(), "not reported".into()))
            }
            State::Missing => waiting.push((ctx.into(), "not reported".into())),
        }
    }
    if !red.is_empty() {
        Verdict::Refuse { red, bypassed }
    } else if !waiting.is_empty() {
        Verdict::Hold { waiting, bypassed }
    } else if !bypassed.is_empty() {
        Verdict::Bypassed(bypassed)
    } else {
        Verdict::Clean
    }
}

/// `` `ctx` (detail), … ``
#[must_use]
pub fn list(named: &Named) -> String {
    named
        .iter()
        .map(|(c, d)| format!("`{c}` ({d})"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The refusal printed on exit 1.
#[must_use]
pub fn refusal(pr: &str, sha: &str, red: &Named) -> String {
    format!(
        "Merge blocked: PR #{pr}'s head {sha} has required status-check context(s) that concluded red: {} (#10688). \
A red required check cannot turn green on this head, and a token able to bypass the branch rules would otherwise merge straight over it. \
Fix or re-run the check (never cancel a run), or — operator asserting responsibility — re-run with `--allow-red-required <context>` once per context.",
        list(red)
    )
}

/// The hold reason printed (after [`HOLD`]) on exit 3.
#[must_use]
pub fn hold_reason(sha: &str, waiting: &Named) -> String {
    format!(
        "required status-check context(s) not concluded green on head {sha}: {} (#10688). \
Unknown is not success: nothing was merged; re-attempt once they report, or — operator asserting responsibility (e.g. during a CI outage) — re-run with `--allow-missing-required <context>` once per context.",
        list(waiting)
    )
}

/// Stderr diagnostics for required check-run rows that settled via a string
/// `conclusion` and `completed_at` while GitHub left `status` at something
/// other than `"completed"` (#15371).
#[must_use]
pub fn status_disagreements(
    pr: &str,
    sha: &str,
    required: &[String],
    runs: &[CheckRun],
) -> Vec<String> {
    let required: BTreeSet<&str> = required.iter().map(String::as_str).collect();
    runs.iter()
        .filter(|r| required.contains(r.name.as_str()) && r.settled && r.status != "completed")
        .map(|r| {
            let status = if r.status.is_empty() {
                "<missing>"
            } else {
                r.status.as_str()
            };
            let conclusion = r.conclusion.as_deref().unwrap_or("<none>");
            format!(
                "required-checks: PR #{pr} head {sha}: required check `{}` reported status `{status}` with conclusion `{conclusion}` and completed_at set; treating as settled (#15371).",
                r.name
            )
        })
        .collect()
}

/// The summary printed (after [`BYPASSED`]) on exit 0 when one or more
/// required contexts were overridden by `--allow-red-required` and/or
/// `--allow-missing-required`.
#[must_use]
pub fn bypass_summary(pr: &str, bypassed: &Bypassed) -> String {
    match (bypassed.red.is_empty(), bypassed.missing.is_empty()) {
        (false, true) => format!(
            "PR #{pr}: red required context(s) {} overridden by --allow-red-required (#10688).",
            list(&bypassed.red)
        ),
        (true, false) => format!(
            "PR #{pr}: missing/pending required context(s) {} overridden by --allow-missing-required (#17273).",
            list(&bypassed.missing)
        ),
        (false, false) => format!(
            "PR #{pr}: red required context(s) {} overridden by --allow-red-required (#10688); \
missing/pending required context(s) {} overridden by --allow-missing-required (#17273).",
            list(&bypassed.red),
            list(&bypassed.missing)
        ),
        (true, true) => format!("PR #{pr}: required context(s) overridden."),
    }
}

/// The flag label(s) exercised by `bypassed`, for diagnostic warnings.
#[must_use]
pub fn bypass_flags(bypassed: &Bypassed) -> &'static str {
    match (bypassed.red.is_empty(), bypassed.missing.is_empty()) {
        (false, true) => "--allow-red-required",
        (true, false) => "--allow-missing-required",
        (false, false) => "--allow-red-required/--allow-missing-required",
        (true, true) => "required-checks override",
    }
}

/// The audit comment a real merge posts for `--allow-red-required` and/or
/// `--allow-missing-required` overrides.
#[must_use]
pub fn bypass_comment(pr: &str, sha: &str, bypassed: &Bypassed) -> String {
    match (bypassed.red.is_empty(), bypassed.missing.is_empty()) {
        (false, true) => format!(
            "## Merge Proceeded Over Red Required Check(s)\n\n\
`merge-pr.sh` merged PR #{pr} (head `{sha}`) with `--allow-red-required`, overriding the required-context conclusion gate (#10688) for: {}.\n\n\
The operator asserted responsibility for these contexts only; any other red required context still refuses the merge.",
            list(&bypassed.red)
        ),
        (true, false) => format!(
            "## Merge Proceeded Over Missing/Pending Required Check(s)\n\n\
`merge-pr.sh` merged PR #{pr} (head `{sha}`) with `--allow-missing-required`, overriding the required-context hold gate (#17273) for: {}.\n\n\
The operator asserted responsibility for these contexts only; any other missing/pending required context still holds and any red required context still refuses the merge.",
            list(&bypassed.missing)
        ),
        (false, false) => format!(
            "## Merge Proceeded Over Overridden Required Check(s)\n\n\
`merge-pr.sh` merged PR #{pr} (head `{sha}`) with required-context overrides:\n\
- `--allow-red-required` (#10688): {}\n\
- `--allow-missing-required` (#17273): {}\n\n\
The operator asserted responsibility for these contexts only; any other red required context still refuses and any other missing/pending required context still holds the merge.",
            list(&bypassed.red),
            list(&bypassed.missing)
        ),
        (true, true) => format!(
            "## Merge Proceeded Over Overridden Required Check(s)\n\n\
`merge-pr.sh` merged PR #{pr} (head `{sha}`) with required-context overrides."
        ),
    }
}

/// The `statuses` of a `GET commits/{sha}/status` payload. `Err` when the
/// payload is unreadable or truncated: a partial list cannot prove a required
/// status is absent or green.
pub fn parse_statuses(combined: &Value) -> Result<Vec<Status>, String> {
    let arr = combined
        .get("statuses")
        .and_then(Value::as_array)
        .ok_or("combined status has no `statuses` array")?;
    if let Some(n) = combined.get("total_count").and_then(Value::as_u64) {
        if n as usize > arr.len() {
            return Err(format!("combined status truncated ({} of {n} read)", arr.len()));
        }
    }
    arr.iter()
        .map(|s| {
            let f = |k: &str| s.get(k).and_then(Value::as_str).map(String::from);
            let created_at = match s.get("created_at").and_then(Value::as_str) {
                Some(t) if !t.is_empty() => Some(
                    chrono::DateTime::parse_from_rfc3339(t)
                        .map_err(|e| format!("bad created_at {t:?}: {e}"))?
                        .with_timezone(&chrono::Utc),
                ),
                _ => None,
            };
            Ok(Status {
                context: f("context").ok_or("a status has no string `context`")?,
                state: f("state").ok_or("a status has no string `state`")?,
                created_at,
            })
        })
        .collect()
}

/// `[{name, status, conclusion, started_at, completed_at?}]` rows (the
/// `--from-stdin` shape) as [`CheckRun`]s, evaluating settlement via
/// [`crate::merge_pr::check_runs_rollup::is_settled`] (#15371).
pub fn parse_check_runs(rows: &Value) -> Result<Vec<CheckRun>, String> {
    rows.as_array()
        .ok_or("`check_runs` is not an array")?
        .iter()
        .map(|v| {
            let s = |k: &str| v.get(k).and_then(Value::as_str);
            let time = |k: &str| -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
                match s(k) {
                    Some(t) if !t.is_empty() => Ok(Some(
                        chrono::DateTime::parse_from_rfc3339(t)
                            .map_err(|e| format!("bad {k} {t:?}: {e}"))?
                            .with_timezone(&chrono::Utc),
                    )),
                    _ => Ok(None),
                }
            };
            Ok(CheckRun {
                app_id: v.pointer("/app/id").and_then(serde_json::Value::as_u64),
                name: s("name").ok_or("a check run has no string `name`")?.into(),
                status: s("status").unwrap_or_default().into(),
                settled: crate::merge_pr::check_runs_rollup::is_settled(v),
                conclusion: s("conclusion").map(String::from),
                started_at: time("started_at")?,
                completed_at: time("completed_at")?,
            })
        })
        .collect()
}

/// `(required contexts, check runs, commit statuses)`.
pub type Inputs = (Vec<String>, Vec<CheckRun>, Vec<Status>);

/// The live forge reads: required contexts for `base_ref` (rulesets + classic
/// protection, the same lookup the freshness guard uses), the head's check
/// runs (paginated, short reads refused) and its combined commit status.
pub fn live_inputs(nwo: &str, base_ref: &str, sha: &str) -> Result<Inputs, String> {
    live_inputs_with(&crate::gh_invocation::gh_bin(), nwo, base_ref, sha)
}

/// [`live_inputs`], parameterized on the `gh` binary so a caller's tests can
/// inject a stub without a process-global `LOOM_GH_BIN` (which races across
/// parallel test threads). The `--release-hold` stale-check guard
/// ([`crate::merge_pr::hold_release`]) reads through here (#16144).
pub fn live_inputs_with(gh: &str, nwo: &str, base_ref: &str, sha: &str) -> Result<Inputs, String> {
    let (required, notices) =
        crate::merge_pr::stale_checks::fetch::required_contexts_with(gh, nwo, base_ref)?;
    for n in notices {
        eprintln!("{n}");
    }
    if required.is_empty() {
        return Ok((required, Vec::new(), Vec::new()));
    }
    let runs = crate::merge_pr::stale_checks::fetch::fetch_check_runs(gh, nwo, sha)?;
    let raw = gh_get(gh, &format!("repos/{nwo}/commits/{sha}/status?per_page=100"))?;
    let combined: Value =
        serde_json::from_str(&raw).map_err(|e| format!("unparseable combined status: {e}"))?;
    Ok((required, runs, parse_statuses(&combined)?))
}

/// `gh api <path>` (REST, read-only) through the counted `gh` facade. It
/// lived in the deleted `ci_result` gate (#10444, #12063 slice 1) and keeps its
/// ledger caller name so the operation inventory does not move.
fn gh_get(gh: &str, path: &str) -> Result<String, String> {
    let out = crate::gh_invocation::GhInvocation::new(
        crate::gh_invocation::Operation::new("merge_guard.ci_result"),
        crate::gh_invocation::AccessIntent::Read,
        crate::gh_invocation::GhTarget::None,
        std::time::Duration::from_secs(60),
    )
    .program(gh)
    .arg("api")
    .arg(path)
    .run();
    match out {
        crate::cmd_out::CmdOutcome::Ran(o) if o.status.success() => {
            Ok(String::from_utf8_lossy(&o.stdout).into_owned())
        }
        crate::cmd_out::CmdOutcome::Ran(o) => {
            Err(format!("gh api {path} failed: {}", String::from_utf8_lossy(&o.stderr).trim()))
        }
        crate::cmd_out::CmdOutcome::Unavailable(u) => Err(format!("could not exec gh api: {u}")),
    }
}

#[cfg(test)]
mod tests;
