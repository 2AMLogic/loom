//! The forge reads the surviving merge-pr verbs share: a base branch's
//! required contexts and a head's check runs / workflow runs.
//!
//! These used to be the live inputs of the #8248 required-check freshness
//! guard, which #12063 slice 1 deleted along with the re-date remedy (#8508)
//! and the CI-run conclusion gate (#10444): required checks at the head are
//! GitHub's to enforce. What stays is what `required-checks` and
//! `forge wait-checks` still read (the other `merge-pr` verbs that shared
//! these reads went in slice 2).
//!
//! 1. **required contexts** — the TWO-source union of #8103: rulesets
//!    (`GET /repos/{nwo}/rules/branches/{branch}`) and classic branch
//!    protection (GraphQL `branchProtectionRule.requiredStatusCheckContexts`,
//!    or the REST branch summary when GraphQL is refused, #11855). A failure
//!    on EITHER source fails the whole lookup closed, except the plan gate of
//!    [`is_plan_gated`].
//! 2. **check runs** — `GET /repos/{nwo}/commits/{sha}/check-runs`, fully
//!    paginated, failing closed on a short read (#8987).
//!
//! Cost (#11418): the rulesets read and the check runs are conditional reads
//! through the shared ETag store, every request is spaced, and a
//! secondary-limit answer holds every later request on that credential until
//! it clears ([`budget`]).

use super::CheckRun;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::forge_call_stats::ForgeOp;
use crate::forge_wait_checks::reads::{GhReads, ReadError};
use crate::gh_invocation::gh_bin;
use crate::merge_group_ci::eligibility::Source;
use std::path::{Path, PathBuf};

mod budget;

/// The facade operation and ledger caller of every read here.
pub const CALLER: &str = "merge_guard.stale_checks";

/// The rulesets read has no inventoried operation of its own.
const RULES_OP: ForgeOp = ForgeOp::uninventoried("branch rules read by the freshness guard");

/// Where conditional entries and memos live: the shared ETag store (none in
/// a test build that did not opt in).
fn default_store() -> Option<PathBuf> {
    crate::forge_etag_store::daemon_store_dir()
}

/// One conditional REST read through [`GhReads`] (#11418): `If-None-Match`
/// when `store` holds an entry, so an unchanged answer is a free `304`. Paced
/// and held like [`gh_api`].
fn conditional<T>(
    gh: &str,
    nwo: &str,
    store: Option<&Path>,
    read: impl FnOnce(&mut GhReads) -> Result<T, ReadError>,
) -> Result<T, String> {
    let scope = budget::scope(nwo);
    budget::before_request(&scope)?;
    let reads = GhReads::new(
        PathBuf::from(gh),
        None,
        store.map_or_else(PathBuf::new, Path::to_path_buf),
        Some(nwo),
    )?
    .with_caller(CALLER)
    .with_page_pacing(budget::pace);
    let mut reads = if store.is_some() {
        reads
    } else {
        reads.ephemeral()
    };
    let out = read(&mut reads);
    match (&out, reads.secondary_retry_at()) {
        (_, Some(at)) => budget::note_secondary(&scope, Some(at)),
        (Err(e), None) if crate::forge_call_stats::is_secondary_limit(None, e.reason()) => {
            budget::note_secondary(&scope, None);
        }
        _ => {}
    }
    out.map_err(|e| e.reason().to_string())
}

/// Run `gh api …` with the given args, returning stdout on success. `gh` is
/// the binary — a plain argument so a caller's tests can inject a stub without
/// a process-global `LOOM_GH_BIN` (which races across parallel test threads).
///
/// Paced, and refused without a request while a secondary-limit hold is in
/// force ([`budget`], #11418).
fn gh_api(gh: &str, nwo: &str, args: &[&str]) -> Result<String, String> {
    let scope = budget::scope(nwo);
    budget::before_request(&scope)?;
    let out = crate::gh_invocation::GhInvocation::new(
        crate::gh_invocation::Operation::new(CALLER),
        crate::gh_invocation::AccessIntent::Read,
        crate::gh_invocation::GhTarget::None,
        std::time::Duration::from_secs(60),
    )
    // Its one caller reads the classic `branchProtectionRule` over GraphQL:
    // branch protection is asker-dependent (the REST twin,
    // `branches/<b>/protection`, is never routed to a reader:
    // `cwd_route::asker_dependent_path`), and a reader that may not see it
    // would answer "no required contexts", failing this merge guard open.
    // The merging writer reads it itself (#12584).
    .writer_identity()
    .program(gh)
    .arg("api")
    .args(args)
    .run();
    let out = match out {
        crate::cmd_out::CmdOutcome::Ran(o) => o,
        crate::cmd_out::CmdOutcome::Unavailable(u) => {
            return Err(format!("could not exec gh api: {u}"));
        }
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if crate::forge_call_stats::is_secondary_limit(None, &stderr) {
            budget::note_secondary(&scope, None);
        }
        let trimmed = stderr.trim();
        let hint = if trimmed.is_empty() {
            format!("exit {}", out.status)
        } else {
            trimmed.to_string()
        };
        return Err(format!("gh api {} failed: {hint}", args.first().unwrap_or(&"")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Is this `gh` failure GitHub declining to serve a branch-protection source
/// because the repository's PLAN does not include it (#8844)?
///
/// On a **private** repository owned by a Free account or org, rulesets and
/// classic branch protection are paid features, and
/// `GET /repos/{nwo}/rules/branches/{branch}` answers:
///
/// ```text
/// HTTP 403: Upgrade to GitHub Pro or make this repository public to enable this feature.
/// ```
///
/// Treating that as a lookup failure fails the whole guard closed, which on
/// such a repo blocks EVERY merge forever with no flag that helps — the state
/// #8844 reports. But the guard's question has a definite answer there: a
/// source the plan gates out cannot hold a `required_status_checks` rule, so
/// it configures **no required contexts**, exactly like the ordinary
/// "succeeded, returned nothing" case this fetch already treats as empty.
///
/// The predicate is deliberately narrow, and matches on the message GitHub
/// sends rather than the status code: 403 alone is ambiguous (a token missing
/// a scope, SSO enforcement, a rate-limit refusal and a plan gate all share
/// it), while "upgrade … / make this repository public" is emitted for exactly
/// one reason. Both fragments must be present. Anything else — network,
/// auth scope, rate limit, 404, a malformed response — still fails closed.
///
/// Matching a text signature is the whole reason it stays narrow: if GitHub
/// reworded it, this returns false and the guard fails closed again, which is
/// the safe direction to be wrong in.
#[must_use]
pub fn is_plan_gated(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("upgrade to github") && lower.contains("make this repository public")
}

/// The operator-facing note for a plan-gated source, naming the source, the
/// branch, and what the guard concluded from it.
fn plan_gated_notice(source: &str, base_ref: &str, err: &str) -> String {
    format!(
        "required-check freshness guard (#8248): the {source} lookup for '{base_ref}' is \
gated by this repository's GitHub plan ({err}). Rulesets and branch protection are \
unavailable on a private repository on that plan, so this source cannot make any check \
REQUIRED and is read as configuring none (#8844). Every other lookup failure still \
refuses the merge."
    )
}

/// Whether a failed ruleset read is the transport kind a bounded retry can
/// clear (#13975): no HTTP answer at all (a timeout, a `gh` that could not
/// run), or an HTTP answer that is neither a terminal status nor a refusal.
/// A plan-gated refusal ([`is_plan_gated`]) and a permission/credential
/// refusal (the 401/403 shapes `forge_wait_checks`' `permission_refused`
/// reads later) never clear by retrying; neither does a gone/unprocessable
/// 404/410/422, nor a 429, which [`budget`] already holds and spaces rather
/// than retrying into (#11418). Exhausted, the read returns today's error
/// text unchanged, so every downstream gate stays byte-for-byte fail-closed.
fn ruleset_read_retryable(err: &str) -> bool {
    if is_plan_gated(err) {
        return false;
    }
    // The `ReadError::reason` shapes that reach here: `HTTP <status> for
    // <url>…` (a definite HTTP answer, refused or not) and anything else
    // (no HTTP answer at all). Split on the separators the shapes use.
    if let Some(rest) = err.strip_prefix("HTTP ") {
        return match rest
            .split([' ', ':'])
            .next()
            .and_then(|c| c.parse::<u16>().ok())
        {
            Some(status) => !matches!(status, 401 | 403 | 404 | 410 | 422 | 429),
            None => false,
        };
    }
    true
}

fn parse_iso(label: &str, raw: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| format!("{label} is not a parseable timestamp ({raw:?}): {e}"))
}

/// Split `owner/repo`, rejecting anything malformed — the nwo comes from the
/// caller's already-validated `$REPO_NWO`, so a malformed value is a caller
/// bug, not a forge condition.
fn split_nwo(nwo: &str) -> Result<(&str, &str), String> {
    let (owner, repo) = nwo
        .split_once('/')
        .ok_or_else(|| format!("repository must be owner/repo, got {nwo:?}"))?;
    if owner.is_empty() || repo.is_empty() {
        return Err(format!("repository must be owner/repo, got {nwo:?}"));
    }
    Ok((owner, repo))
}

/// [`fetch_required`] for a caller that needs the base branch's
/// required-context set — #9091's zero-row settle discriminator, `required-checks`
/// and `forge wait-checks`.
///
/// Shared rather than reimplemented so the callers can never disagree about
/// what a given base branch requires: `Ok(vec![])` means "provably requires
/// nothing" (including the plan-gated case, per [`is_plan_gated`]) and `Err`
/// means "could not find out", a distinction both callers fail closed on in
/// their own way.
pub fn required_contexts(nwo: &str, base_ref: &str) -> Result<(Vec<String>, Vec<String>), String> {
    fetch_required(&gh_bin(), nwo, base_ref, default_store().as_deref())
}

/// [`required_contexts`], parameterized on the `gh` binary (see [`gh_api`]).
pub fn required_contexts_with(
    gh: &str,
    nwo: &str,
    base_ref: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    fetch_required(gh, nwo, base_ref, default_store().as_deref())
}

/// [`required_contexts_with`], keeping the rulesets entry in `store` (the
/// caller's ETag store; `None` = unconditional).
pub fn required_contexts_in(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    store: Option<&Path>,
) -> Result<(Vec<String>, Vec<String>), String> {
    fetch_required(gh, nwo, base_ref, store)
}

/// [`ruleset_contexts`] over every page of the branch's effective rules: a
/// requirement past the first page still binds the branch (#18107). Each page
/// gets the same bounded retry; any unread page fails the whole read.
fn all_ruleset_contexts(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    store: Option<&Path>,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<Vec<String>, String> {
    let mut contexts = Vec::new();
    for page in 1.. {
        // The first URL is the shared conditional entry; pages hold 30.
        let next = if page == 1 {
            String::new()
        } else {
            format!("?page={page}")
        };
        let url = format!("repos/{nwo}/rules/branches/{base_ref}{next}");
        let mut read = || conditional(gh, nwo, store, |r| r.read(&url, RULES_OP));
        let body =
            crate::forge_retry::bounded(&mut read, |e| ruleset_read_retryable(e), &mut sleep)?;
        contexts.extend(ruleset_contexts(&body)?);
        let rules: Vec<Value> = serde_json::from_str(body.trim())
            .map_err(|e| format!("rulesets response was not JSON: {e}"))?;
        if rules.len() < 30 {
            break;
        }
    }
    Ok(contexts)
}

/// The contexts a `rules/branches/{ref}` answer requires, in rule order.
pub(crate) fn ruleset_contexts(body: &str) -> Result<Vec<String>, String> {
    let v: serde_json::Value = serde_json::from_str(body.trim())
        .map_err(|e| format!("rulesets response was not JSON: {e}"))?;
    let rules = v.as_array().ok_or("rulesets response was not an array")?;
    Ok(rules
        .iter()
        .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("required_status_checks"))
        .filter_map(|r| r.pointer("/parameters/required_status_checks"))
        .filter_map(|c| c.as_array())
        .flatten()
        .filter_map(|c| c.get("context").and_then(|s| s.as_str()))
        .map(String::from)
        .collect())
}

/// The classic-protection read REST serves to any reader (#11855).
const BRANCH_OP: ForgeOp =
    ForgeOp::uninventoried("branch protection summary read by the freshness guard");

/// Classic branch protection's REST branch summary
/// (`GET /repos/{nwo}/branches/{branch}`, #11855), the fallback for a refused
/// GraphQL `branchProtectionRule` read. Conditional like the rulesets read.
fn classic_from_branch(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    store: Option<&Path>,
) -> Result<String, String> {
    let url = format!("repos/{nwo}/branches/{base_ref}");
    conditional(gh, nwo, store, |r| r.read(&url, BRANCH_OP))
}

/// An unprotected branch requires none. A protected branch whose answer carries no `protection`
/// object, or a `protection` with no `required_status_checks` object (GitHub
/// always sends one, `enforcement_level: "off"` when unused), is an `Err`:
/// the summary was withheld, not empty, and the caller fails closed on it.
fn branch_protection_checks(body: &str) -> Result<Option<Value>, String> {
    let mut v: Value = serde_json::from_str(body.trim())
        .map_err(|e| format!("branch response was not JSON: {e}"))?;
    let protected = v
        .get("protected")
        .and_then(serde_json::Value::as_bool)
        .ok_or("branch response has no `protected` flag")?;
    let Some(protection) = v.get_mut("protection").filter(|p| p.is_object()) else {
        return if protected {
            Err("branch is protected but its `protection` summary was withheld".into())
        } else {
            Ok(None)
        };
    };
    protection
        .get_mut("required_status_checks")
        .filter(|c| c.is_object())
        .map(|c| Some(c.take()))
        .ok_or_else(|| "branch protection summary has no `required_status_checks`".into())
}

/// The union of `contexts` and `checks[].context`, de-duplicated.
pub(crate) fn branch_protection_contexts(body: &str) -> Result<Vec<String>, String> {
    let Some(checks) = branch_protection_checks(body)? else {
        return Ok(Vec::new());
    };
    let named = checks
        .get("contexts")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str);
    let by_app = checks
        .get("checks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("context").and_then(serde_json::Value::as_str));
    let mut out: Vec<String> = Vec::new();
    for ctx in named.chain(by_app) {
        if !ctx.trim().is_empty() && !out.iter().any(|s| s == ctx) {
            out.push(ctx.to_string());
        }
    }
    Ok(out)
}

fn classic_source(id: Option<&Value>) -> Result<Source, String> {
    match id {
        Some(Value::Null) => Ok(Source::Any),
        _ => id
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .map(Source::App)
            .ok_or_else(|| "a classic required check has an unreadable App binding".into()),
    }
}

/// The legacy contexts list alone cannot prove a publisher. Require a
/// matching checks entry for each name, including explicit null for any App.
fn branch_protection_sources(body: &str) -> Result<Vec<(String, Source)>, String> {
    let Some(summary) = branch_protection_checks(body)? else {
        return Ok(Vec::new());
    };
    let checks = summary["checks"]
        .as_array()
        .ok_or("classic required checks were withheld")?;
    let mut sources = Vec::new();
    for entry in checks {
        let name = entry["context"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("a classic required check has no context")?;
        sources.push((name.to_owned(), classic_source(entry.get("app_id"))?));
    }
    let contexts = summary["contexts"]
        .as_array()
        .ok_or("classic required contexts were withheld")?;
    for name in contexts {
        if !sources
            .iter()
            .any(|(ctx, _)| Some(ctx.as_str()) == name.as_str())
        {
            return Err("a classic required context has no readable publisher binding".into());
        }
    }
    Ok(sources)
}

/// Required status check contexts, unioned across rulesets and classic branch
/// protection (#8103), plus any [`plan_gated_notice`] the lookup had to
/// record.
///
/// The rulesets read is retried in-process for transport/timeout failures
/// ([`ruleset_read_retryable`]; at most
/// [`crate::forge_retry::MAX_ATTEMPTS`] attempts, ≤[`crate::forge_retry::MAX_ADDED_WAIT`]
/// of added wait) so one transient failure no longer fails the whole lookup
/// (#13975); refusals are not retried, and an exhausted retry fails closed
/// on exactly today's error.
///
/// The plan gate is evaluated PER SOURCE rather than "only when both are
/// gated": a gated source provably holds no rules of its own, and a source
/// that answered normally is still authoritative for what it does hold.
///
/// The rulesets read is conditional (#11418); the classic read is GraphQL,
/// which has no ETag, so it is sent every time.
fn fetch_required(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    store: Option<&Path>,
) -> Result<(Vec<String>, Vec<String>), String> {
    fetch_required_with(gh, nwo, base_ref, store, crate::forge_retry::thread_sleep)
}

/// [`fetch_required`] with the retry sleeper injected (tests zero the
/// backoff); production goes through [`fetch_required`].
fn fetch_required_with(
    gh: &str,
    nwo: &str,
    base_ref: &str,
    store: Option<&Path>,
    sleep: impl FnMut(std::time::Duration),
) -> Result<(Vec<String>, Vec<String>), String> {
    let (owner, repo) = split_nwo(nwo)?;
    let mut notices: Vec<String> = Vec::new();

    let ruleset = match all_ruleset_contexts(gh, nwo, base_ref, store, sleep) {
        Ok(contexts) => contexts.join("\n"),
        Err(e) if is_plan_gated(&e) => {
            notices.push(plan_gated_notice("ruleset", base_ref, &e));
            String::new()
        }
        Err(e) => return Err(format!("ruleset lookup failed: {e}")),
    };

    let query = "query($owner: String!, $name: String!, $ref: String!) { repository(owner: $owner, name: $name) { ref(qualifiedName: $ref) { branchProtectionRule { requiredStatusCheckContexts } } } }";
    let classic = match gh_api(
        gh,
        nwo,
        &[
            "graphql",
            &format!("-fquery={query}"),
            &format!("-Fowner={owner}"),
            &format!("-Fname={repo}"),
            &format!("-Fref=refs/heads/{base_ref}"),
            "--jq",
            ".data.repository.ref.branchProtectionRule.requiredStatusCheckContexts // [] | .[]",
        ],
    ) {
        Ok(out) => out,
        // The same plan gate, reachable from the legacy source too: whichever
        // API GitHub declines on plan grounds, it is declining to serve a
        // feature the repository does not have.
        Err(e) if is_plan_gated(&e) => {
            notices.push(plan_gated_notice("classic branch-protection", base_ref, &e));
            String::new()
        }
        // #11855: the GraphQL field needs `Administration: read`, which a
        // read-only App token lacks ("Resource not accessible by
        // integration"). The REST branch summary answers the same question
        // with read access alone, so a refused GraphQL read is retried there
        // before the lookup fails closed.
        Err(e) => match classic_from_branch(gh, nwo, base_ref, store)
            .and_then(|body| branch_protection_contexts(&body))
        {
            Ok(contexts) => {
                log::debug!("required contexts for {nwo}@{base_ref}: GraphQL failed ({e}); read the REST branch summary instead (#11855)");
                contexts.join("\n")
            }
            Err(rest) => {
                return Err(format!(
                    "classic branch-protection lookup failed: {e}; REST branch fallback: {rest}"
                ))
            }
        },
    };

    // Union, order-preserving, de-duplicated: a context can legitimately be
    // required by BOTH a ruleset and a classic rule.
    let mut seen: Vec<String> = Vec::new();
    for line in ruleset.lines().chain(classic.lines()) {
        let ctx = line.trim();
        if ctx.is_empty() {
            continue;
        }
        if !seen.iter().any(|s| s == ctx) {
            seen.push(ctx.to_string());
        }
    }
    Ok((seen, notices))
}

/// Classic protection's publisher bindings for an attended queue release.
pub(crate) fn classic_required_sources(
    gh: &str,
    nwo: &str,
    base_ref: &str,
) -> Result<Vec<(String, Source)>, String> {
    let (owner, repo) = split_nwo(nwo)?;
    let query = "query($owner: String!, $name: String!, $ref: String!) { repository(owner: $owner, name: $name) { ref(qualifiedName: $ref) { branchProtectionRule { requiredStatusChecks { context app { databaseId } } } } } }";
    let raw = match gh_api(
        gh,
        nwo,
        &[
            "graphql",
            &format!("-fquery={query}"),
            &format!("-Fowner={owner}"),
            &format!("-Fname={repo}"),
            &format!("-Fref=refs/heads/{base_ref}"),
        ],
    ) {
        Ok(raw) => raw,
        Err(e) => {
            return classic_from_branch(gh, nwo, base_ref, default_store().as_deref())
                .and_then(|body| branch_protection_sources(&body))
                .map_err(|rest| format!("classic branch-protection lookup failed: {e}; REST branch fallback: {rest}"));
        }
    };
    let response: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let rule = response
        .pointer("/data/repository/ref/branchProtectionRule")
        .ok_or("classic branch protection was unreadable")?;
    if rule.is_null() {
        return Ok(Vec::new());
    }
    rule.get("requiredStatusChecks")
        .and_then(Value::as_array)
        .ok_or("classic required checks were unreadable")?
        .iter()
        .map(|entry| {
            let name = entry
                .get("context")
                .and_then(Value::as_str)
                .ok_or("a classic required check has no context")?;
            let id = match entry.get("app") {
                Some(Value::Null) => Some(&Value::Null),
                app => app.and_then(|a| a.get("databaseId")),
            };
            Ok((name.to_string(), classic_source(id)?))
        })
        .collect()
}

/// The check-runs rollup for the PR head, projected to the guard's fields —
/// fully paginated, and failing closed on a short read (#8987).
///
/// Read through [`GhReads::check_runs`] (#11418), the same conditional read
/// and the same ETag entry `forge wait-checks` uses for this SHA, so a guard
/// run after a wait is a free `304`. That read folds every page and returns
/// [`ReadError::Fatal`] when it holds fewer rows than the forge's own
/// `total_count`: a subset is never evaluated as if complete.
pub(crate) fn fetch_check_runs(
    gh: &str,
    nwo: &str,
    head_sha: &str,
) -> Result<Vec<CheckRun>, String> {
    let store = default_store();
    let rollup = conditional(gh, nwo, store.as_deref(), |r| r.check_runs(head_sha))
        .map_err(|e| format!("check-runs read for {head_sha} failed: {e}"))?;
    project_check_runs(&rollup, head_sha)
}

/// The guard's [`CheckRun`]s from a `{total_count, check_runs}` rollup.
fn project_check_runs(rollup: &serde_json::Value, head_sha: &str) -> Result<Vec<CheckRun>, String> {
    let rows = rollup
        .get("check_runs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("check-runs read for {head_sha} had no check_runs array"))?;
    let total = rollup
        .get("total_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if (rows.len() as u64) < total {
        return Err(format!(
            "check-runs read for {head_sha} was SHORT: got {} of {total} check-runs; \
failing closed rather than evaluating the freshness guard on a subset (#8987)",
            rows.len()
        ));
    }
    rows.iter()
        .map(|v| {
            let str_of = |k: &str| v.get(k).and_then(|s| s.as_str());
            let started_at = match str_of("started_at") {
                Some(s) if !s.is_empty() => Some(parse_iso("check run started_at", s)?),
                _ => None,
            };
            let completed_at = match str_of("completed_at") {
                Some(s) if !s.is_empty() => Some(parse_iso("check run completed_at", s)?),
                _ => None,
            };
            Ok(CheckRun {
                app_id: v.pointer("/app/id").and_then(serde_json::Value::as_u64),
                name: str_of("name").unwrap_or_default().to_string(),
                status: str_of("status").unwrap_or_default().to_string(),
                settled: crate::merge_pr::check_runs_rollup::is_settled(v),
                conclusion: str_of("conclusion").map(String::from),
                started_at,
                completed_at,
            })
        })
        .collect()
}

#[cfg(test)]
mod conditional_tests;
