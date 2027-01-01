//! The two guards between review and the fresh merge-time head read (#8191).
//! A red tree may post a comment. Only a completed preflight can hand off
//! the two sets of issue numbers used by post-merge bookkeeping.

use std::path::Path;

use super::partial_conflict::{self, Frame, Step};
use super::post_merge_bookkeeping::commit_messages_from_pages;
use super::refs;
use super::tree_checks::{self, Report};
use crate::claim_reconciliation::gh_call;

pub struct Inputs<'a> {
    pub root: &'a Path,
    pub repo: &'a str,
    pub pr: &'a str,
    pub head_sha: &'a str,
    pub base_ref: &'a str,
    pub body: &'a str,
    pub forge: crate::forge_cmd::ForgeType,
    /// The Gitea instance that supplied the PR; unused on GitHub.
    pub gitea_url: &'a str,
    /// The optional cached reader is used only for closingIssuesReferences.
    pub gh_cmd: &'a Path,
    pub dry_run: bool,
    pub allow_red_tree: bool,
}

#[derive(Default)]
pub struct Evidence {
    pub warnings: Vec<String>,
    pub open: Vec<u64>,
    pub conflicts: Vec<u64>,
}

/// Run the tree gate first. Only an actual check failure is overridable.
/// A dry run reports the refusal and still inspects the PR's references.
pub fn run(input: &Inputs<'_>) -> Result<Evidence, String> {
    let mut evidence = Evidence::default();
    let pr = input.pr;
    let report = check_tree(input).report(pr, input.head_sha, input.allow_red_tree, |body| {
        if !input.dry_run {
            let source = Some(input.gitea_url);
            tree_checks::post_comment(input.root, input.forge, source, input.repo, pr, body);
        }
    });
    let refusal = match report {
        Report::Clean => None,
        Report::Bypassed(message) => {
            evidence.warnings.push(message);
            None
        }
        Report::Refused(message) => Some(message),
        Report::Unavailable(why) => Some(format!(
            "Merge blocked: PR #{pr}'s merge.treeChecks gate (#10026) could not run (exit 2): {why}. A gate that cannot run refuses the merge; fix the cause (build/roll loom-daemon, config, fetch); --allow-red-tree overrides only a failing check, not a gate that cannot run."
        )),
    };
    if let Some(reason) = refusal {
        if !input.dry_run {
            return Err(reason);
        }
        evidence
            .warnings
            .push(format!("[dry-run] Would BLOCK merge of PR #{pr}: {reason}"));
    }
    if input.forge == crate::forge_cmd::ForgeType::GitHub && !input.body.is_empty() {
        inspect_references(input, &mut evidence);
    }
    Ok(evidence)
}

fn check_tree(input: &Inputs<'_>) -> tree_checks::Outcome {
    let path = input.root.join(".loom/config.json");
    let config = match std::fs::read_to_string(&path) {
        Ok(json) => json,
        // Only an absent entry opts out. A link whose target is missing also
        // reads as NotFound, but the checks it declares are unavailable.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return tree_checks::Outcome::Clean
        }
        Err(e) => {
            return tree_checks::Outcome::Unknown(format!("could not read {}: {e}", path.display()))
        }
    };
    // The shell invoked the strict evaluator only when jq reported a
    // nonzero length for (.merge.treeChecks // []). Keep that opt-in
    // boundary here, including false and empty legacy values. Invalid JSON
    // must reach the evaluator so it reports the original parse error.
    // jq accepts a leading UTF-8 BOM. Only the probe gets that concession:
    // declared checks still use the original file, just like tree-checks.
    let probe = config.strip_prefix('\u{feff}').unwrap_or(&config);
    if let Ok(doc) = serde_json::from_str::<serde_json::Value>(probe) {
        use serde_json::Value;
        let empty = match doc.pointer("/merge/treeChecks") {
            None | Some(Value::Null | Value::Bool(false)) => true,
            Some(Value::Array(items)) => items.is_empty(),
            Some(Value::Object(map)) => map.is_empty(),
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Number(n)) => n.as_f64() == Some(0.0),
            Some(Value::Bool(true)) => false,
        };
        if empty {
            return tree_checks::Outcome::Clean;
        }
    }
    tree_checks::evaluate(
        input.root,
        Some(&config),
        "origin",
        input.pr,
        input.base_ref,
        input.head_sha,
    )
}

fn inspect_references(input: &Inputs<'_>, evidence: &mut Evidence) {
    // Match jq -r inside a shell command substitution, then printf '%s\n'.
    let body = input.body.replace('\0', "");
    let body = body.trim_end_matches('\n');
    let text = format!("{body}\n");
    for advisory in [
        refs::backticked_partial_increment_warnings(&text, input.pr, input.dry_run),
        refs::unparseable_loom_issue_trailer_warnings(&text, input.pr, input.dry_run),
    ] {
        if !advisory.is_empty() {
            evidence
                .warnings
                .push(advisory.trim_end_matches('\n').to_owned());
        }
    }
    let declarations = refs::partial_increment_refs(&text);
    if declarations.is_empty() {
        return;
    }
    let frame = read_frame(input, body, declarations);
    for step in partial_conflict::plan(&frame, input.pr, input.dry_run) {
        match step {
            Step::Open(n) => evidence.open.push(n),
            Step::Conflict(n) => evidence.conflicts.push(n),
            Step::Warning(message) => evidence
                .warnings
                .extend(message.split('\n').map(str::to_owned)),
        }
    }
}

/// These reads are best effort. Keep complete pages even when a later
/// request fails, just as the old `gh api --paginate | jq` pipeline did.
fn read_frame(input: &Inputs<'_>, body: &str, declarations: Vec<u64>) -> Frame {
    // The cached reader launches LOOM_GH_BIN itself, after these reads have
    // moved to the repository root. Resolve a relative path before that move;
    // a bare name keeps its PATH lookup.
    let gh_override = std::env::var("LOOM_GH_BIN")
        .ok()
        .filter(|path| path.contains(std::path::MAIN_SEPARATOR))
        .and_then(|path| std::path::absolute(path).ok());
    let read = |op, bin: &Path, args: &[&str]| {
        let mut call = gh_call::read(op, bin, input.root)
            .reader_repo(input.repo)
            .args(args);
        if let Some(path) = &gh_override {
            call = call.child_env("LOOM_GH_BIN", Some(path.into()));
        }
        gh_call::output(call).ok()
    };
    let gh = crate::gh_invocation::gh_bin();
    let gh = Path::new(&gh);
    let commits = format!("repos/{}/pulls/{}/commits", input.repo, input.pr);
    let commit_messages = read("tree_preflight.commits", gh, &["api", &commits, "--paginate"])
        .map(|out| commit_messages_from_pages(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default();
    // reader_repo selects a reader credential. gh needs the repository of the PR itself.
    let graphql_close_refs = read(
        "tree_preflight.close_targets",
        input.gh_cmd,
        &[
            "pr",
            "view",
            input.pr,
            "--json",
            "closingIssuesReferences",
            "--jq",
            ".closingIssuesReferences[].number",
            "--repo",
            input.repo,
        ],
    )
    .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    .unwrap_or_default();
    let issues = declarations
        .into_iter()
        .map(|n| {
            let path = format!("repos/{}/issues/{n}", input.repo);
            let response = read("tree_preflight.issue_read", gh, &["api", &path]);
            (n.to_string(), super::post_merge_bookkeeping::issue_json(response))
        })
        .collect();
    Frame {
        body: body.to_owned(),
        commit_messages: commit_messages
            .replace('\0', "")
            .trim_end_matches('\n')
            .to_owned(),
        graphql_close_refs,
        issues,
    }
}
