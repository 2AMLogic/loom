//! The live forge behind the watch: GitHub reads through the ETag'd reader
//! every other CI decision uses, writes through the `gh` facade, git through
//! the workspace checkout, and the merge through the same helper
//! `merge-pr.sh` calls — so the repository's branch protection, Loom's
//! write-scope vet and the permission ladder all still stand between the
//! watch and a landing.
//!
//! The CI rollup is folded exactly as `forge wait-checks` folds it — the
//! superseded-twin drop (#11097), the stranded-run settle (#14128) and the
//! vanished-workflow fold (#13940), over the same public classifiers — so a
//! watch never reads green where the merge path would have read red. What is
//! deliberately different is the required set: `wait-checks` decides over
//! every observed check when the protection read is refused for want of a
//! permission (#11837), which is right for a wait and wrong for an automatic
//! revert. Here a refused lookup is `Err`, and the watch concludes nothing
//! until it succeeds (the `judge` step of `super::tick`).

use std::path::Path;

use serde_json::{json, Value};

use super::revert;
use super::tick::{Forge, MergeOutcome, PullFacts, REVIEW_LABEL};
use crate::claim_reconciliation::gh_call;
use crate::claim_reconciliation::orphan_stack_git;
use crate::forge_call_stats::ops;
use crate::forge_cmd::{ForgeType, FORGE_CMD_TIMEOUT};
use crate::forge_merge_method::{resolve_merge_method, RepoMergeFlags};
use crate::forge_merge_queue::mode::{resolve_merge_mode, MergeMode};
use crate::forge_wait_checks::reads::{GhReads, ReadError};
use crate::forge_wait_checks::verdict::{self, Rollup};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_pr::{check_runs_rollup, merge_exec, superseded_runs};

/// The `forge_call_stats` caller the CI reads are recorded under.
const CALLER: &str = "main_ci_watch";

/// The workspace's GitHub repository, as the watch reads and writes it.
pub struct GhForge<'a> {
    gh_bin: &'a Path,
    root: &'a Path,
    nwo: String,
    /// `None` until the first read needs it; `Some(None)` when no reader
    /// could be built for this root.
    reads: Option<Option<GhReads>>,
    queue: bool,
    merge_method: Option<String>,
}

impl<'a> GhForge<'a> {
    /// The forge for a registered workspace root: `None` when the root is not
    /// a GitHub checkout or its repository cannot be named, in which case
    /// the watch is idle there.
    #[must_use]
    pub fn resolve(gh_bin: &'a Path, root: &'a Path) -> Option<Self> {
        if crate::forge_cmd::detect_forge(Some(root)) != ForgeType::GitHub {
            log::debug!(
                "main_ci_watch: {} is not a GitHub workspace — the watch is idle there",
                root.display()
            );
            return None;
        }
        let nwo = crate::forge_cmd::repo_nwo_in(&gh_bin.to_string_lossy(), Some(root))
            .filter(|n| !n.is_empty() && n.contains('/'))?;
        let queue = resolve_merge_mode(root).is_ok_and(|m| m.mode == MergeMode::Queue);
        Some(Self {
            gh_bin,
            root,
            nwo,
            reads: None,
            queue,
            merge_method: None,
        })
    }

    /// `owner/repo`.
    #[must_use]
    pub fn nwo(&self) -> &str {
        &self.nwo
    }

    fn reads(&mut self) -> Option<&mut GhReads> {
        let (gh_bin, root) = (self.gh_bin, self.root);
        self.reads
            .get_or_insert_with(|| {
                let repo = std::env::var("LOOM_REPO").ok().filter(|s| !s.is_empty());
                let store = crate::forge_etag_store::daemon_store_dir();
                GhReads::new(
                    gh_bin.to_path_buf(),
                    Some(root.to_path_buf()),
                    store.clone().unwrap_or_default(),
                    repo.as_deref(),
                )
                .map_err(|e| log::debug!("main_ci_watch: no CI reads for {}: {e}", root.display()))
                .ok()
                .map(|r| {
                    let r = r.with_caller(CALLER);
                    if store.is_some() {
                        r
                    } else {
                        r.ephemeral()
                    }
                })
            })
            .as_mut()
    }

    /// A facade invocation in the workspace root, booked under `op`.
    fn gh(&self, op: &'static str, intent: AccessIntent, args: &[&str]) -> GhInvocation {
        gh_call::inv(op, intent, self.gh_bin, self.root).args(args)
    }

    /// The repository's merge method, as `merge-pr.sh` resolves it: the first
    /// of merge, rebase, squash the repository allows.
    fn merge_method(&mut self) -> String {
        if let Some(m) = &self.merge_method {
            return m.clone();
        }
        let nwo = self.nwo.clone();
        // The `allow_*_merge` flags may be hidden from a reader App: the
        // writer that will merge reads them itself, as `forge merge-method`
        // does.
        let inv = GhInvocation::new(
            Operation::new("main_ci_watch.merge_method"),
            AccessIntent::Read,
            GhTarget::None,
            FORGE_CMD_TIMEOUT,
        )
        .forge_op(ops::REPO_VIEW)
        .writer_identity()
        .program(self.gh_bin)
        .current_dir(self.root)
        .args(["api", &format!("repos/{nwo}")]);
        let flags = crate::cmd_out::decode_json::<RepoMergeFlags, _>(inv.run(), |_| false)
            .value()
            .unwrap_or_default();
        let method = resolve_merge_method(None, flags).unwrap_or_else(|_| "merge".to_string());
        self.merge_method = Some(method.clone());
        method
    }

    /// A scratch file under the workspace state dir for a body `gh` reads
    /// with `--body-file`: forge-controlled text belongs on a stream, never
    /// on an argument vector. The file lives as long as the caller holds it.
    fn body_file(&self, body: &str) -> Result<tempfile::NamedTempFile, String> {
        use std::io::Write as _;
        let dir = self.root.join(".loom/state/main-ci-watch/bodies");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut file = tempfile::Builder::new()
            .prefix("body-")
            .suffix(".md")
            .tempfile_in(&dir)
            .map_err(|e| format!("could not stage a body file: {e}"))?;
        file.write_all(body.as_bytes())
            .map_err(|e| format!("could not write a body file: {e}"))?;
        file.flush()
            .map_err(|e| format!("could not write a body file: {e}"))?;
        Ok(file)
    }

    fn trusted(&self, row: &Value) -> bool {
        // A same-repository branch needed write access to push; a fork PR
        // only counts when its author is trusted (the H14 rule
        // `merge_pr::consolidate::find_open_candidate` applies).
        let same_repo = row
            .pointer("/head/repo/full_name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(&self.nwo));
        same_repo
            || crate::comment_trust::TrustPolicy::for_root(self.root).trusts_json(&json!({
                "authorAssociation": row.get("authorAssociation").cloned().unwrap_or(Value::Null),
                "author": row.get("author").cloned().unwrap_or(Value::Null),
            }))
    }
}

impl Forge for GhForge<'_> {
    fn nwo(&self) -> &str {
        &self.nwo
    }

    fn default_branch(&mut self) -> Option<String> {
        crate::worktree_cli::default_branch::resolve(self.root)
    }

    fn queue_mode(&self) -> bool {
        self.queue
    }

    fn pull(&mut self, pr: u64) -> Option<PullFacts> {
        let nwo = self.nwo.clone();
        let body = self
            .reads()?
            .read(&format!("repos/{nwo}/pulls/{pr}"), ops::PR_VIEW_STATE)
            .ok()?;
        let v: Value = serde_json::from_str(&body).ok()?;
        PullFacts::from_json(&v)
    }

    fn required(&mut self, base: &str) -> Result<Vec<String>, String> {
        let reads = self.reads().ok_or("no forge reader for this workspace")?;
        reads.required(base).map(|(contexts, _)| contexts)
    }

    fn ci(&mut self, sha: &str) -> Option<Rollup> {
        if crate::rate_limit_breaker::global_skip_pass("claim_reconciliation") {
            return None;
        }
        let reads = self.reads()?;
        let mut runs = reads.check_runs(sha).ok()?;
        let rows = runs.get("check_runs").and_then(Value::as_array)?.clone();
        if superseded_runs::needs_runs(&rows) {
            if let Ok(superseded) = reads
                .workflow_runs(sha)
                .map_err(|e| e.reason().to_string())
                .and_then(|p| superseded_runs::superseded_suites(&p, sha))
            {
                superseded_runs::drop_superseded(&mut runs, &superseded);
            }
        }
        if rows.iter().any(check_runs_rollup::is_stranded_candidate) {
            if let Ok(payload) = reads.workflow_runs(sha) {
                check_runs_rollup::fail_stranded_rows(&mut runs, &payload, sha);
            }
        }
        let status = match reads.statuses(sha) {
            Ok(s) => s,
            // The legacy-status read needs a permission the fleet Apps do not
            // hold (#10633): the rollup covers check-runs only. A required
            // context only a legacy status reports then stays unseen, which
            // holds the verdict — never a false green.
            Err(ReadError::Denied {
                denial: crate::forge_denial::Denial::Permission,
                ..
            }) => json!({"statuses": [], "total_count": 0}),
            Err(_) => return None,
        };
        let mut rollup = verdict::fold(&runs, &status).ok()?;
        if rollup.blocking_failing().is_empty() && rollup.blocking_pending().is_empty() {
            if let Ok(payload) = reads.workflow_runs(sha) {
                fold_vanished_failed_workflows(&payload, &rows, sha, &mut rollup);
            }
        }
        Some(rollup)
    }

    fn remote_branch(&mut self, branch: &str) -> Result<Option<String>, String> {
        orphan_stack_git::live_tip(self.root, branch)
    }

    fn construct(
        &mut self,
        plan: &revert::Plan<'_>,
        message: &str,
    ) -> Result<String, revert::ConstructError> {
        let scratch = revert::scratch_path(self.root, plan.pr);
        revert::construct("git", self.root, &scratch, plan, message)
    }

    fn push_branch(&mut self, branch: &str, head: &str) -> Result<(), String> {
        orphan_stack_git::push_new_branch(self.root, branch, head)
    }

    fn adopt(&mut self, branch: &str, base: &str, marker: &str) -> Result<Option<u64>, String> {
        let path = format!(
            "repos/{}/pulls?state=open&head={}:{}&per_page=20",
            self.nwo,
            self.nwo.split('/').next().unwrap_or_default(),
            branch
        );
        let out = gh_call::output(self.gh(
            "main_ci_watch.pr_by_branch",
            AccessIntent::Read,
            &["api", &path],
        ))
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(gh_call::stderr(&out));
        }
        let v: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("the PR listing is not JSON: {e}"))?;
        let rows = v
            .as_array()
            .ok_or_else(|| "the PR listing is not an array".to_string())?;
        let mut found: Vec<u64> = rows
            .iter()
            .filter(|r| self.trusted(r))
            .filter(|r| r.pointer("/base/ref").and_then(Value::as_str) == Some(base))
            .filter(|r| {
                r.get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(marker))
            })
            .filter_map(|r| r.get("number").and_then(Value::as_u64))
            .collect();
        found.sort_unstable();
        // The oldest PR on the branch carrying this revert's marker.
        Ok(found.first().copied())
    }

    fn open_pr(
        &mut self,
        branch: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<u64, String> {
        let file = self.body_file(body)?;
        let path = file.path().to_str().unwrap_or_default();
        let out = gh_call::output(self.gh(
            "main_ci_watch.pr_create",
            AccessIntent::Write,
            &[
                "pr",
                "create",
                "--head",
                branch,
                "--base",
                base,
                "--title",
                title,
                "--body-file",
                path,
            ],
        ));
        let out = out.map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(gh_call::stderr(&out));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let url = stdout
            .lines()
            .rev()
            .find(|l| l.starts_with("http"))
            .unwrap_or_default();
        url.rsplit('/')
            .next()
            .unwrap_or_default()
            .parse::<u64>()
            .map_err(|_| format!("could not read the new PR's number from {url:?}"))
    }

    fn request_review(&mut self, pr: u64) -> bool {
        let out = gh_call::output(self.gh(
            "main_ci_watch.review_label",
            AccessIntent::Write,
            &["pr", "edit", &pr.to_string(), "--add-label", REVIEW_LABEL],
        ));
        matches!(out, Ok(o) if o.status.success())
    }

    fn merge_pr(&mut self, pr: u64, head: &str) -> MergeOutcome {
        let method = self.merge_method();
        let host = merge_exec::SystemHost::new(
            self.root.join(".loom/scripts/lib/forge-helpers.sh"),
            "github",
            self.gh_bin.to_string_lossy().into_owned(),
            self.root,
        );
        let inputs =
            merge_exec::Inputs::new(self.nwo.clone(), pr.to_string(), head.to_string(), method);
        merge_outcome(merge_exec::execute(&inputs, &host).outcome)
    }

    fn pr_comments(&mut self, pr: u64) -> Option<Vec<String>> {
        let path = format!("repos/{}/issues/{pr}/comments?per_page=100", self.nwo);
        let raw = gh_call::ok_stdout(
            self.gh("main_ci_watch.pr_comments", AccessIntent::Read, &["api", &path, "--paginate"])
                .forge_op(ops::COMMENT_LIST),
        )?;
        let text = String::from_utf8_lossy(&raw);
        let mut bodies = Vec::new();
        // `--paginate` concatenates one JSON array per page.
        for doc in serde_json::Deserializer::from_str(&text).into_iter::<Value>() {
            let Ok(Value::Array(items)) = doc else { break };
            for c in items {
                if let Some(b) = c.get("body").and_then(Value::as_str) {
                    bodies.push(b.to_string());
                }
            }
        }
        Some(bodies)
    }

    fn comment(&mut self, pr: u64, body: &str) -> bool {
        let Ok(file) = self.body_file(body) else {
            return false;
        };
        let out = gh_call::output(self.gh(
            "main_ci_watch.notice",
            AccessIntent::Write,
            &[
                "pr",
                "comment",
                &pr.to_string(),
                "--body-file",
                file.path().to_str().unwrap_or_default(),
            ],
        ));
        matches!(out, Ok(o) if o.status.success())
    }
}

/// What one `merge_exec` outcome means to the watch.
fn merge_outcome(outcome: merge_exec::Outcome) -> MergeOutcome {
    match outcome {
        merge_exec::Outcome::Merged { merged_at } => MergeOutcome::Merged { merged_at },
        // #17231: a strict base updated the branch instead of merging, as
        // `merge_exec` itself groups it with a required-check hold. The
        // update moves the revert PR off the head this watch built, so the
        // next tick's `land_pr` head-pin check (against `Revert::built`)
        // concludes `revert_head_moved` before any CI read or merge call, and
        // the revert is left for a human.
        merge_exec::Outcome::HeldRequiredCheck { warning }
        | merge_exec::Outcome::StrictBaseUpdated { warning } => {
            MergeOutcome::Held(String::from_utf8_lossy(&warning).trim().to_string())
        }
        merge_exec::Outcome::HeadMoved { current_sha, .. } => MergeOutcome::HeadMoved {
            current: current_sha,
        },
        merge_exec::Outcome::Failed { message }
        | merge_exec::Outcome::HelperError(merge_exec::HelperError { message, .. }) => {
            MergeOutcome::Failed(String::from_utf8_lossy(&message).trim().to_string())
        }
    }
}

/// The terminal-failed workflow runs on `sha` that own no check run (#13940):
/// a startup failure registers zero check runs, so the rollup alone reads the
/// failure as an absence. Mirrors `forge_wait_checks`' own fold over the
/// public classifiers; doubt adds nothing.
fn fold_vanished_failed_workflows(payload: &Value, rows: &[Value], sha: &str, rollup: &mut Rollup) {
    if rows
        .iter()
        .any(|row| check_runs_rollup::check_suite_id(row).is_none())
    {
        return;
    }
    for (suite, run) in check_runs_rollup::failed_runs(payload, sha) {
        if rows
            .iter()
            .any(|row| check_runs_rollup::check_suite_id(row) == Some(suite))
        {
            continue;
        }
        let Some(name) = run.get("name").and_then(Value::as_str) else {
            continue;
        };
        let failed = verdict::Failed {
            name: name.to_string(),
            url: run
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string(),
            run_id: run
                .get("id")
                .and_then(Value::as_u64)
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string()),
        };
        rollup.total += 1;
        rollup.seen.insert(failed.name.clone());
        let at = rollup
            .failing
            .partition_point(|n| n.as_str() < failed.name.as_str());
        if rollup.failing.get(at).map(String::as_str) != Some(failed.name.as_str()) {
            rollup.failing.insert(at, failed.name.clone());
            let at = rollup
                .failed_detail
                .partition_point(|f| f.name < failed.name);
            rollup.failed_detail.insert(at, failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_names_are_valid() {
        for op in [
            "main_ci_watch.merge_method",
            "main_ci_watch.pr_by_branch",
            "main_ci_watch.pr_create",
            "main_ci_watch.review_label",
            "main_ci_watch.pr_comments",
            "main_ci_watch.notice",
        ] {
            assert!(Operation::is_valid(op), "{op}");
        }
        assert_eq!(CALLER, "main_ci_watch");
    }

    #[test]
    fn a_strict_base_update_is_a_hold_never_a_merge_or_a_refusal() {
        // #17231: the forge updated the revert branch instead of merging it.
        // Nothing landed, and it is not a refusal to count: the watch waits,
        // and the moved head stops it on the next tick (`revert_head_moved`).
        assert_eq!(
            merge_outcome(merge_exec::Outcome::StrictBaseUpdated {
                warning: b"  branch was behind main; updated it\n".to_vec(),
            }),
            MergeOutcome::Held("branch was behind main; updated it".to_string())
        );
        assert_eq!(
            merge_outcome(merge_exec::Outcome::HeldRequiredCheck {
                warning: b"required check pending".to_vec(),
            }),
            MergeOutcome::Held("required check pending".to_string())
        );
        assert_eq!(
            merge_outcome(merge_exec::Outcome::HeadMoved {
                stale_sha: "a".repeat(40),
                current_sha: "b".repeat(40),
                message: Vec::new(),
            }),
            MergeOutcome::HeadMoved {
                current: "b".repeat(40)
            }
        );
    }

    #[test]
    fn a_vanished_failed_workflow_is_folded_in_as_its_own_name() {
        let sha = "a".repeat(40);
        let payload = json!({"total_count": 1, "workflow_runs": [{
            "id": 5, "name": "CI", "head_sha": sha, "status": "completed",
            "conclusion": "startup_failure", "check_suite_id": 77,
            "html_url": "https://ci/5", "workflow_id": 3, "event": "push",
            "created_at": "2026-12-04T01:00:00Z"
        }]});
        let rows = vec![
            json!({"name": "lint", "check_suite": {"id": 9}, "status": "completed", "conclusion": "success"}),
        ];
        let mut rollup = Rollup::default();
        fold_vanished_failed_workflows(&payload, &rows, &sha, &mut rollup);
        assert_eq!(rollup.failing, vec!["CI".to_string()]);
        assert_eq!(rollup.total, 1);

        // A run that owns a check run was already reported by it.
        let owned = vec![json!({"name": "CI", "check_suite": {"id": 77}})];
        let mut rollup = Rollup::default();
        fold_vanished_failed_workflows(&payload, &owned, &sha, &mut rollup);
        assert!(rollup.failing.is_empty());

        // A row without a suite id could belong to any run: nothing is added.
        let doubtful = vec![json!({"name": "x"})];
        fold_vanished_failed_workflows(&payload, &doubtful, &sha, &mut rollup);
        assert!(rollup.failing.is_empty());
    }
}
