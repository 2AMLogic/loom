//! A Worker's replay table is private to its caller. GitHub's record of a
//! completed write is visible to a replacement sweep on a different host.

use std::path::Path;

use serde_json::{json, Value};

use crate::cmd_out::CmdOutcome;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

/// Check the target over the Worker's 24-hour replay window before beginning
/// a new command. Use a fresh, complete GitHub listing and match the writer
/// identity, the generated footer and the original payload.
pub(super) fn existing(cwd: &Path, op: &str, request: &Value) -> Result<Option<Value>, String> {
    let repo = request["repo"].as_str().expect("constructed request");
    let key = request["idempotency_key"]
        .as_str()
        .expect("constructed request");
    let (owner, _) = repo.split_once('/').ok_or("invalid repository")?;
    let app = if op == "comment_pr" {
        "2am-pr-write"
    } else {
        "2am-bot-issues"
    };
    let writer = format!("{app}-{}[bot]", owner.to_ascii_lowercase());
    let since = (chrono::Utc::now() - chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let endpoint = if op == "create_issue" {
        format!(
            "repos/{repo}/issues?state=all&creator={app}-{}%5Bbot%5D&per_page=100&since={since}",
            owner.to_ascii_lowercase()
        )
    } else {
        format!("repos/{repo}/issues/{}/comments?per_page=100&since={since}", request["number"])
    };
    // Only the locally constructed hex key enters the jq program. Filter in
    // gh so unrelated bodies never enter the daemon or its logs.
    let filter = format!(
        r#"[.[] | select(.created_at >= "{since}") | select((.body // "") | contains("{key}"))]"#
    );
    let response = GhInvocation::new(
        Operation::new("forge.worker.reconcile"),
        AccessIntent::Read,
        GhTarget::repo(repo)?,
        crate::forge_cmd::FORGE_CMD_TIMEOUT,
    )
    .current_dir(cwd)
    .gateway_exempt()
    .args([
        "api",
        "--hostname",
        "github.com",
        "--paginate",
        "--jq",
        &filter,
        &endpoint,
    ])
    .run();
    let unreadable = || {
        format!("Could not reconcile {op} on {repo} with Worker marker key {key}. Check GitHub before resubmitting.")
    };
    let CmdOutcome::Ran(output) = response else {
        return Err(unreadable());
    };
    if !output.status.success() {
        return Err(unreadable());
    }
    // gh applies --jq to each page separately. Even an empty successful
    // page prints []; a missing or malformed page stream cannot prove absence.
    let pages = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Vec<Value>>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unreadable())?;
    if pages.is_empty() {
        return Err(unreadable());
    }
    for row in pages.into_iter().flatten() {
        if row["user"]["type"] != "Bot"
            || row["user"]["login"] != writer
            || (op == "create_issue" && !row["pull_request"].is_null())
        {
            continue;
        }
        let Some(body) = row["body"].as_str() else {
            continue;
        };
        // Only the Worker's own trailing marker and attribution count. The
        // authenticated fleet caller is part of the footer on GitHub.
        let Some((prefix, attribution)) = body.trim_end().rsplit_once('\n') else {
            continue;
        };
        let Some(caller) = attribution
            .strip_prefix("— filed by ")
            .and_then(|v| v.strip_suffix(" via 2am-bot-issues"))
        else {
            continue;
        };
        let Some((content, marker)) = prefix.rsplit_once("\n\n") else {
            continue;
        };
        if !(caller == "fleet-roles" || caller.starts_with("fleet-roles-"))
            || marker != format!("<!-- 2am-bot-issues {caller} {op} {key} -->")
        {
            continue;
        }
        if Some(content.trim()) != request["body"].as_str().map(str::trim)
            || (op == "create_issue" && row["title"] != request["title"])
        {
            return Err(format!("Worker marker key {key} exists on {repo} with edited content. Reconcile it before resubmitting."));
        }
        let url = row["html_url"]
            .as_str()
            .filter(|u| !u.is_empty())
            .ok_or_else(unreadable)?;
        let number = if op == "create_issue" {
            row["number"].as_u64().ok_or_else(unreadable)?
        } else {
            request["number"]
                .as_u64()
                .expect("constructed comment request")
        };
        return Ok(Some(json!({"url": url, "number": number, "replayed": true})));
    }
    Ok(None)
}
