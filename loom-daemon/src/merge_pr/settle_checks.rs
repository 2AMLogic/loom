//! Reconcile `gh pr checks --json bucket,name` with one head's raw checks (#18135).
//!
//! GitHub can leave a finished check `in_progress` with both a conclusion and
//! a completion time. `gh` reports it as pending. Only reinterpret that bucket
//! if the complete REST snapshot reproduces **all** of the original buckets.
//! Otherwise even an unrelated rerun or changed legacy status could disappear
//! behind a settled success. Ordering differs across APIs, so compare multisets.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::PathBuf;

use serde_json::Value;

use super::check_runs_rollup::{gh_bucket, is_settled};
use super::checks_failure::required::GREEN_CONCLUSIONS;
use super::sequence::is_full_sha;
use super::stale_checks::parse_timestamp;
use crate::forge_wait_checks::reads::GhReads;

#[derive(clap::Args, Debug)]
pub(crate) struct Args {
    /// Pull request number.
    #[arg(value_name = "PR")]
    pr: u32,

    /// Full head SHA being evaluated, captured before reading the input rows.
    #[arg(long, value_name = "SHA")]
    expected_head_sha: String,

    /// `owner/repo` (default: `LOOM_REPO`, else the `origin` remote).
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing or invalid `{key}`"))
}

fn validate_timestamp(row: &Value, key: &str) -> Result<(), String> {
    if !row[key].is_null() {
        parse_timestamp(text(row, key)?).map_err(|e| format!("invalid `{key}`: {e}"))?;
    }
    Ok(())
}

/// `gh` uppercases conclusions for display. A green bucket also needs the
/// exact REST spelling accepted by the required-check gate.
fn conclusion_bucket(run: &Value) -> Result<&'static str, String> {
    let conclusion = text(run, "conclusion")?;
    let bucket = gh_bucket(&conclusion.to_ascii_uppercase());
    if matches!(bucket, "pass" | "skipping") && !GREEN_CONCLUSIONS.contains(&conclusion) {
        return Err("unrecognized green check-run conclusion".into());
    }
    Ok(bucket)
}

/// A missing array or count is never evidence of zero checks.
fn counted<'a>(doc: &'a Value, key: &str) -> Result<&'a [Value], String> {
    let rows = doc
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing or invalid `{key}` array"))?;
    if doc.get("total_count").and_then(Value::as_u64) != Some(rows.len() as u64) {
        return Err(format!("missing or inconsistent `total_count` for `{key}`"));
    }
    Ok(rows)
}

/// Pending rows of one name are indistinguishable. One unfinished run
/// keeps them all pending. Otherwise apply the worst terminal bucket.
fn rank(bucket: &str) -> u8 {
    match bucket {
        "pending" => 4,
        "fail" => 3,
        "cancel" => 2,
        "skipping" => 1,
        _ => 0,
    }
}

fn settle(rows: &Value, check_runs: &Value, status: &Value, head: &str) -> Result<Value, String> {
    let rows = rows.as_array().ok_or("stdin is not a JSON array")?;
    let mut input = Vec::new();
    for row in rows {
        input.push((text(row, "name")?, text(row, "bucket")?));
    }

    let mut reported = Vec::new();
    let mut updates = BTreeMap::new();
    // Overlapping pages can reproduce the right names and buckets while
    // counting one finished run twice in place of an unfinished namesake.
    let mut run_ids = HashSet::new();
    for run in counted(check_runs, "check_runs")? {
        let id = run["id"]
            .as_u64()
            .ok_or("missing or invalid check-run id")?;
        if !run_ids.insert(id) {
            return Err(format!("duplicate check-run id {id}"));
        }
        if text(run, "head_sha")? != head {
            return Err("check run belongs to a different head".into());
        }
        validate_timestamp(run, "started_at")?;
        validate_timestamp(run, "completed_at")?;
        let name = text(run, "name")?;
        let original = match text(run, "status")? {
            "completed" => conclusion_bucket(run)?,
            "queued" | "requested" | "waiting" | "pending" | "in_progress" => "pending",
            _ => return Err("unknown check-run status".into()),
        };
        reported.push((name, original));
        if original == "pending" {
            let next = if run["status"] == "in_progress" && is_settled(run) {
                conclusion_bucket(run)?
            } else {
                "pending"
            };
            let worst = updates.entry(name).or_insert(next);
            if rank(next) > rank(worst) {
                *worst = next;
            }
        }
    }

    let statuses = counted(status, "statuses")?;
    if text(status, "sha")? != head {
        return Err("combined status belongs to a different head".into());
    }
    let mut combined = if statuses.is_empty() {
        "pending"
    } else {
        "success"
    };
    for s in statuses {
        validate_timestamp(s, "created_at")?;
        let name = text(s, "context")?;
        let state = text(s, "state")?;
        match state {
            "success" => {}
            "failure" | "error" => combined = "failure",
            "pending" => {
                // A pending legacy status cannot be settled by a namesake run.
                updates.remove(name);
                if combined == "success" {
                    combined = "pending";
                }
            }
            _ => return Err("unknown commit status state".into()),
        }
        reported.push((name, gh_bucket(&state.to_ascii_uppercase())));
    }
    if text(status, "state")? != combined {
        return Err("combined status disagrees with its contexts".into());
    }

    input.sort_unstable();
    reported.sort_unstable();
    if input != reported {
        return Err("check names or buckets changed between reads".into());
    }
    let mut out = rows.clone();
    for row in &mut out {
        if row["bucket"] == "pending" {
            if let Some(&bucket) = updates.get(text(row, "name")?) {
                row["bucket"] = Value::from(bucket);
            }
        }
    }
    Ok(Value::Array(out))
}

pub(crate) fn cli_entrypoint(args: &Args) -> ! {
    match run(args) {
        Ok(rows) => {
            println!("{rows}");
            std::process::exit(0)
        }
        Err(why) => {
            eprintln!("forge settle-checks: {why}");
            std::process::exit(1)
        }
    }
}

fn run(args: &Args) -> Result<Value, String> {
    let head = &args.expected_head_sha;
    if !is_full_sha(head) {
        return Err("expected a full head SHA".into());
    }
    if crate::forge_cmd::detect_forge(None) == crate::forge_cmd::ForgeType::Gitea {
        return Err("gitea-unsupported".into());
    }
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| format!("cannot read stdin: {e}"))?;
    let rows = serde_json::from_str(&raw).map_err(|e| format!("stdin is not JSON: {e}"))?;
    let env_repo = std::env::var("LOOM_REPO")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut reads = GhReads::new(
        PathBuf::from(crate::gh_invocation::gh_bin()),
        std::env::current_dir().ok(),
        crate::forge_etag_store::disk_cache_dir(),
        args.repo.as_deref().or(env_repo.as_deref()),
    )?
    .with_caller("forge_settle_checks");
    let verify_head = |reads: &mut GhReads| {
        let current = reads.pull(args.pr).map_err(|e| e.reason().to_string())?;
        if current.sha != *head {
            return Err("PR head changed".to_string());
        }
        Ok(())
    };
    verify_head(&mut reads)?;
    let runs = reads.check_runs(head).map_err(|e| e.reason().to_string())?;
    let status = reads.statuses(head).map_err(|e| e.reason().to_string())?;
    let result = settle(&rows, &runs, &status, head)?;
    verify_head(&mut reads)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
