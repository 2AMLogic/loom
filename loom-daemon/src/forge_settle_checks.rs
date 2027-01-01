//! `loom-daemon forge settle-checks <pr>` (#18135): re-bucket the `pending`
//! rows of a `gh pr checks --json bucket,name` read whose check run has in
//! fact finished.
//!
//! # The gap
//!
//! GitHub sometimes leaves a finished check run at `status: in_progress` with
//! a string `conclusion` and a `completed_at` (#13758). `gh pr checks` reads
//! the conclusion only of a `completed` run, so it buckets that row `pending`
//! for as long as the head stands, and Champion's `ci-green` criterion and
//! `greenCi` condition, which see the bucket alone, deferred an approved PR
//! with `ci_pending` indefinitely. The merge path's own classifiers already
//! read such a run as finished ([`is_settled`]: the required-check gate,
//! #15371; the merge queue, #13764); this verb gives Champion's reader the
//! same rule.
//!
//! # Contract
//!
//! Stdin is the row array `gh pr checks <pr> --json bucket,name` printed.
//! The verb reads the PR's head, that commit's check runs and its legacy
//! statuses ([`GhReads`]: paginated, a read short of the forge's own count
//! refused), prints the same array with each provably finished `pending` row
//! re-bucketed, and exits 0. Every other outcome exits 1 with the reason on
//! stderr and nothing on stdout, so a caller keeps the rows `gh` reported:
//! evidence that cannot be read never turns a pending check green.
//!
//! # What is re-bucketed
//!
//! Only a `pending` row, and only by name, since a row carries nothing else.
//! The `pending` rows named `N` are re-bucketed when all of these hold:
//!
//! - no legacy status with context `N` is unfinished (that status is itself
//!   one of the `pending` rows, and the rows cannot be told apart);
//! - every check run named `N` that the forge does not list as `completed` is
//!   settled per [`is_settled`] (a string `conclusion` and a non-null
//!   `completed_at`; a half-written row stays pending);
//! - there are at least as many such runs as `pending` rows named `N`, so
//!   every row is accounted for by raw evidence (a run that completed between
//!   the two reads is picked up by the next read instead).
//!
//! They then take the worst bucket among those runs, through `gh`'s own
//! bucket table: a finished failure is named as failing, a cancellation keeps
//! its `cancel` bucket, and a conclusion `gh` has no terminal bucket for
//! stays `pending`. Rows of every other name, and every row that is not
//! `pending`, are printed as read, so a settled success never hides another
//! check that is still running or has failed.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;

use serde_json::Value;

use crate::agent_gh::pr_checks::bucket;
use crate::forge_wait_checks::reads::GhReads;
use crate::merge_pr::check_runs_rollup::is_settled;

/// The `forge_call_stats` caller this verb's reads are recorded under.
pub const CALLER: &str = "forge_settle_checks";

/// `forge settle-checks <pr> [--repo OWNER/REPO]`.
#[derive(Debug, Clone)]
pub struct Args {
    pub pr: u32,
    pub repo: Option<String>,
}

/// A string field of a JSON object, if it has one.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// How bad a bucket is for a merge decision; the worst one among a name's
/// runs decides. `pending` outranks the green buckets so an unrecognised
/// conclusion is never read as a pass.
fn rank(bucket: &str) -> u8 {
    match bucket {
        "fail" => 4,
        "cancel" => 3,
        "pending" => 2,
        "skipping" => 1,
        _ => 0,
    }
}

/// `rows` with each provably finished `pending` row re-bucketed (see the
/// module docs). `check_runs` is the head's complete `{total_count,
/// check_runs}` document and `status` its combined-status payload.
///
/// # Errors
///
/// A one-line reason when any input is outside its contract. The caller
/// prints nothing, so the rows stay as `gh` reported them.
pub fn settle(rows: &Value, check_runs: &Value, status: &Value) -> Result<Value, String> {
    let rows = rows
        .as_array()
        .ok_or("the rows on stdin are not a JSON array")?;
    let mut pending: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        let (Some(name), Some(bucket)) = (text(row, "name"), text(row, "bucket")) else {
            return Err("a row has no string `name` and `bucket`".into());
        };
        if bucket == "pending" {
            *pending.entry(name).or_default() += 1;
        }
    }

    let runs = check_runs
        .get("check_runs")
        .and_then(Value::as_array)
        .ok_or("`check_runs` is missing or not an array")?;
    // A read short of the forge's own count can hide the one run still going.
    match check_runs.get("total_count").and_then(Value::as_u64) {
        Some(total) if total <= runs.len() as u64 => {}
        _ => return Err("check-runs `total_count` is missing or exceeds the rows read".into()),
    }
    if runs.iter().any(|r| text(r, "name").is_none()) {
        return Err("a check run has no string `name`".into());
    }
    let statuses: &[Value] = match status.get("statuses") {
        Some(Value::Array(a)) => a,
        None | Some(Value::Null) => &[],
        Some(_) => return Err("`statuses` is not an array".into()),
    };
    if status
        .get("total_count")
        .and_then(Value::as_u64)
        .is_some_and(|total| total > statuses.len() as u64)
    {
        return Err("commit status `total_count` exceeds the statuses read".into());
    }
    if statuses
        .iter()
        .any(|s| text(s, "context").is_none() || text(s, "state").is_none())
    {
        return Err("a commit status has no string `context` and `state`".into());
    }

    let finished: BTreeMap<&str, &'static str> = pending
        .iter()
        .filter_map(|(name, &count)| Some((*name, finished_bucket(name, count, runs, statuses)?)))
        .collect();
    Ok(Value::Array(
        rows.iter()
            .map(|row| {
                let to = text(row, "name").and_then(|n| finished.get(n));
                let mut row = row.clone();
                if let (Some(to), Some("pending")) = (to, text(&row, "bucket")) {
                    row["bucket"] = Value::from(*to);
                }
                row
            })
            .collect(),
    ))
}

/// The bucket the `count` pending rows named `name` have in fact reached, or
/// `None` while the evidence leaves any of them unfinished.
fn finished_bucket(
    name: &str,
    count: usize,
    runs: &[Value],
    statuses: &[Value],
) -> Option<&'static str> {
    let status_unfinished = statuses.iter().any(|s| {
        text(s, "context") == Some(name)
            && !matches!(text(s, "state"), Some("success" | "failure" | "error"))
    });
    if status_unfinished {
        return None;
    }
    let open: Vec<&Value> = runs
        .iter()
        .filter(|r| text(r, "name") == Some(name) && text(r, "status") != Some("completed"))
        .collect();
    if open.len() < count || !open.iter().all(|r| is_settled(r)) {
        return None;
    }
    let worst = open
        .iter()
        .filter_map(|r| text(r, "conclusion"))
        .map(|c| bucket(&c.to_ascii_uppercase()))
        .max_by_key(|b| rank(b))?;
    (worst != "pending").then_some(worst)
}

/// Run the verb: exit 0 with the re-bucketed rows on stdout, or exit 1 with
/// the reason on stderr and nothing on stdout.
pub fn cli_entrypoint(args: &Args) -> ! {
    match run(args) {
        Ok(rows) => {
            println!("{rows}");
            std::process::exit(0)
        }
        Err(why) => {
            eprintln!("forge settle-checks: {why}; the rows stand as read");
            std::process::exit(1)
        }
    }
}

fn run(args: &Args) -> Result<String, String> {
    if crate::forge_cmd::detect_forge(None) == crate::forge_cmd::ForgeType::Gitea {
        return Err("gitea-unsupported".into());
    }
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| format!("cannot read stdin: {e}"))?;
    let rows: Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("stdin is not JSON: {e}"))?;
    let env_repo = std::env::var("LOOM_REPO")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut reads = GhReads::new(
        PathBuf::from(crate::gh_invocation::gh_bin()),
        std::env::current_dir().ok(),
        crate::forge_etag_store::disk_cache_dir(),
        args.repo.clone().or(env_repo).as_deref(),
    )?
    .with_caller(CALLER);
    let head = reads.pull(args.pr).map_err(|e| e.reason().to_string())?;
    let runs = reads
        .check_runs(&head.sha)
        .map_err(|e| e.reason().to_string())?;
    let status = reads
        .statuses(&head.sha)
        .map_err(|e| e.reason().to_string())?;
    settle(&rows, &runs, &status).map(|rows| rows.to_string())
}

#[cfg(test)]
mod tests;
