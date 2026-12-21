//! Complete attended or daemon-mediated curation using one native producer.
//!
//! This is also the points gate (#11663, `docs/design/issue-sizing.md` §5d):
//! it resolves the story points from the issue body and its trusted comments,
//! refuses with no label when they are missing or invalid, and otherwise
//! projects `points:N` (removing any other `points:*` label) and applies
//! `loom:curated`. It writes no telemetry: the daemon emits `issue.estimate`
//! from the curated issue it observes (#12118).
use crate::comment_trust::TrustPolicy;
use crate::forge_call_stats::ops::{self, ForgeOp};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::points_marker::resolve_points;
use crate::story_points::POINTS_LABEL_PREFIX;
use crate::telemetry::trace::journal::forge_output::record_labels;
use crate::tools_mode::{curation_broker, workflow_gate, Entry};
use anyhow::{Context, Result};
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct CurationCompleteArgs {
    /// owner/repo whose CURRENT issue body is fetched.
    #[arg(long)]
    repo: String,
    #[arg(long)]
    issue: u32,
    /// Accepted for compatibility; ignored since the daemon emits the fact (#12118).
    #[arg(long)]
    #[allow(dead_code)]
    model: String,
    /// Accepted for compatibility; ignored since the daemon emits the fact (#12118).
    #[arg(long)]
    #[allow(dead_code)]
    runtime: String,
    /// Accepted for compatibility; echoed in the output, otherwise ignored.
    #[arg(long)]
    completion_id: String,
    /// Main workspace monitored by the daemon, not an issue worktree.
    #[arg(long)]
    pub workspace_root: PathBuf,
}

impl CurationCompleteArgs {
    pub fn run(self) -> Result<()> {
        crate::forge_cmd::decline_gitea(Some(&self.workspace_root));
        let policy = TrustPolicy::for_root(&self.workspace_root);
        // The label writes go to the explicit --repo; vet it first (#9548).
        let (root, repo) = (self.workspace_root.clone(), self.repo.clone());
        let may_write = move || match crate::write_scope::may_write_from(&root, Some(&repo)) {
            crate::write_scope::Verdict::Allow(_) => Ok(()),
            crate::write_scope::Verdict::Deny(why) => Err(why),
        };
        self.run_with(std::ffi::OsStr::new("gh"), &policy, Some(&may_write), &|issue, points| {
            self.project_labels(std::ffi::OsStr::new("gh"), issue, points)
        })
    }

    /// Run on the route `mode` selects for `entry` (#14465, #15254): the
    /// fleet route carries the label projection to the scoped broker
    /// ([`Self::run_fleet`]); every other route is [`Self::run`]. The broker
    /// resolves once the gate chose that route, and before the first forge
    /// read, so a missing caller key is the actionable error.
    pub fn run_gated(self, entry: Entry) -> Result<()> {
        if workflow_gate(&self.workspace_root, true, entry)? {
            self.run_fleet(&curation_broker()?)
        } else {
            self.run()
        }
    }

    /// The fleet route (#14465): the reads (issue body, trusted comments)
    /// still run through the fleet reader the mode gate configured, and the
    /// label projection goes to the broker's scoped `complete_curation`
    /// operation instead of a local `gh` write. There is no write-scope
    /// probe here: it would consult the reader for a credential that never
    /// carries the write; the broker verifies the caller, repository and
    /// target server-side before its first mutation. A broker failure fails
    /// the command — nothing falls back to a local writer.
    pub fn run_fleet<T: crate::fleet_curation_broker::Transport>(
        &self,
        broker: &crate::fleet_curation_broker::Broker<T>,
    ) -> Result<()> {
        self.run_fleet_with(std::ffi::OsStr::new("gh"), broker)
    }

    fn run_fleet_with<T: crate::fleet_curation_broker::Transport>(
        &self,
        gh: &std::ffi::OsStr,
        broker: &crate::fleet_curation_broker::Broker<T>,
    ) -> Result<()> {
        crate::forge_cmd::decline_gitea(Some(&self.workspace_root));
        let policy = TrustPolicy::for_root(&self.workspace_root);
        self.run_with(gh, &policy, None, &|issue, points| {
            let result = broker
                .complete_curation(&self.repo, self.issue, points)
                .map_err(|e| anyhow::anyhow!("fleet curation write failed: {e}"))?;
            if result.changed && !result.replayed {
                let mut added = Vec::new();
                let wanted = format!("{POINTS_LABEL_PREFIX}{points}");
                if !result.previous_points.contains(&wanted) {
                    added.push(wanted.clone());
                }
                if result.curated
                    && issue["labels"].as_array().is_some_and(|labels| {
                        labels.iter().all(|label| label["name"] != "loom:curated")
                    })
                {
                    added.push("loom:curated".to_string());
                }
                let removed = result
                    .previous_points
                    .into_iter()
                    .filter(|label| label != &wanted)
                    .collect();
                record_labels(self.issue.into(), added, removed);
            }
            Ok(())
        })
    }

    fn gh(
        &self,
        gh: &std::ffi::OsStr,
        op: &'static str,
        forge_op: ForgeOp,
        intent: AccessIntent,
        args: &[&str],
    ) -> Result<std::process::Output> {
        let outcome = GhInvocation::new(
            Operation::new(op),
            intent,
            GhTarget::repo(&self.repo).map_err(anyhow::Error::msg)?,
            std::time::Duration::from_secs(30),
        )
        .number(self.issue)
        .forge_op(forge_op)
        .program(gh)
        .current_dir(&self.workspace_root)
        .args(args)
        .run();
        match outcome.into_result() {
            Ok(o) if o.status.success() => Ok(o),
            Ok(o) => anyhow::bail!("{op}: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => anyhow::bail!("{op}: {e}"),
        }
    }

    fn issue_json(&self, gh: &std::ffi::OsStr) -> Result<serde_json::Value> {
        let path = format!("repos/{}/issues/{}", self.repo, self.issue);
        let output = self
            .gh(
                gh,
                "curation_complete.issue_body",
                ops::ISSUE_VIEW_STATE,
                AccessIntent::Read,
                &["api", &path],
            )
            .context("cannot fetch current curated issue")?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    /// Add `points:N` and `loom:curated`, then remove every other `points:*`
    /// label the issue carries. Every write is idempotent.
    fn project_labels(
        &self,
        gh: &std::ffi::OsStr,
        issue: &serde_json::Value,
        points: u32,
    ) -> Result<()> {
        let wanted = format!("{POINTS_LABEL_PREFIX}{points}");
        let path = format!("repos/{}/issues/{}/labels", self.repo, self.issue);
        let add = [
            format!("labels[]={wanted}"),
            "labels[]=loom:curated".to_string(),
        ];
        let args = [
            "api", "-X", "POST", &path, "-f", &add[0], "-f", &add[1], "--silent",
        ];
        self.gh(
            gh,
            "curation_complete.add_labels",
            ops::ISSUE_EDIT_LABELS,
            AccessIntent::Write,
            &args,
        )?;
        let previous = issue
            .get("labels")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|l| l.get("name").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>();
        if issue["labels"].is_array() {
            let added = [wanted.as_str(), "loom:curated"]
                .into_iter()
                .filter(|label| !previous.contains(label))
                .map(str::to_owned)
                .collect();
            record_labels(self.issue.into(), added, vec![]);
        }
        for name in previous
            .into_iter()
            .filter(|name| name.starts_with(POINTS_LABEL_PREFIX) && *name != wanted)
        {
            let path = format!("{path}/{}", super::labels_migrate::enc(name));
            let args = ["api", "-X", "DELETE", &path, "--silent"];
            if let Err(e) = self.gh(
                gh,
                "curation_complete.remove_label",
                ops::ISSUE_EDIT_LABELS,
                AccessIntent::Write,
                &args,
            ) {
                // Already absent is the desired end state.
                if !format!("{e:#}").contains("404") {
                    return Err(e);
                }
            } else {
                record_labels(self.issue.into(), vec![], vec![name.to_owned()]);
            }
        }
        Ok(())
    }

    fn run_with(
        &self,
        gh: &std::ffi::OsStr,
        policy: &TrustPolicy,
        may_write: Option<&dyn Fn() -> std::result::Result<(), String>>,
        project: &dyn Fn(&serde_json::Value, u32) -> Result<()>,
    ) -> Result<()> {
        // Refuse before anything is labeled.
        if let Some(gate) = may_write {
            gate().map_err(|why| anyhow::anyhow!("refusing to label {}: {why}", self.repo))?;
        }
        let issue = self.issue_json(gh)?;
        let path = format!("repos/{}/issues/{}/comments", self.repo, self.issue);
        let listing = self
            .gh(
                gh,
                "curation_complete.issue_comments",
                ops::COMMENT_LIST,
                AccessIntent::Read,
                &["api", &path, "--paginate"],
            )
            .context("cannot fetch the issue's comments")?;
        let comments = policy
            .trusted_bodies(&listing.stdout)
            .context("cannot read the issue's comment listing")?;
        let body = issue.get("body").and_then(|v| v.as_str()).unwrap_or("");
        let points = resolve_points(body, policy.trusts_json(&issue), &comments)
            .map_err(|e| anyhow::anyhow!("issue {}#{}: {e}", self.repo, self.issue))?;
        project(&issue, points)?;
        println!(
            "{}",
            serde_json::json!({"recorded":true,"points":points,"completion_id":self.completion_id})
        );
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[path = "curation_complete_tests.rs"]
mod tests;
