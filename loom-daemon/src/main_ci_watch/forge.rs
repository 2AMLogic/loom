//! The live forge behind the watch: GitHub reads through the ETag'd reader
//! every other CI decision uses, writes through the `gh` facade, git through
//! the workspace checkout, and the merge through the same helper
//! `merge-pr.sh` calls — so the repository's branch protection, Loom's
//! write-scope vet and the permission ladder all still stand between the
//! watch and a landing.
//!
//! CI evidence is scoped to each required publisher and, for the original
//! landing, the destination branch push (see `super::evidence`).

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
use crate::forge_wait_checks::reads::GhReads;
use crate::forge_wait_checks::requirements::{self, RequiredCheck};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_pr::merge_exec;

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
        let nwo = crate::release_resolve::host::repo_slug(root)?;
        Some(Self {
            gh_bin,
            root,
            nwo,
            reads: None,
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
                let repo = &self.nwo;
                let store = crate::forge_etag_store::daemon_store_dir();
                GhReads::new(
                    gh_bin.to_path_buf(),
                    Some(root.to_path_buf()),
                    store.clone().unwrap_or_default(),
                    Some(repo),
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
        self.reads()?.default_branch().ok()
    }

    fn queue_mode(&self) -> Result<bool, String> {
        resolve_merge_mode(self.root)
            .map(|m| m.mode == MergeMode::Queue)
            .map_err(|err| err.to_string())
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

    fn required(&mut self, base: &str) -> Result<Vec<RequiredCheck>, String> {
        let reads = self.reads().ok_or("no forge reader for this workspace")?;
        requirements::read(reads, &crate::forge_cmd::url_encode(base))
            .map(|checks| checks.into_iter().collect())
            .map_err(|e| e.to_string())
    }

    fn ci(
        &mut self,
        sha: &str,
        required: &[RequiredCheck],
        landing: Option<&super::record::Landed>,
    ) -> Option<super::verdict::CiVerdict> {
        if crate::rate_limit_breaker::global_skip_pass("claim_reconciliation") {
            return None;
        }
        super::evidence::read(self.reads()?, sha, required, landing)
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
                "--repo",
                &self.nwo,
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
            &[
                "pr",
                "edit",
                &pr.to_string(),
                "--repo",
                &self.nwo,
                "--add-label",
                REVIEW_LABEL,
            ],
        ));
        matches!(out, Ok(o) if o.status.success())
    }

    fn grant_widening(&mut self, pr: u64, head: &str) -> Result<Vec<String>, String> {
        use crate::forge_grant_widening::{verdict_for, Verdict};
        let pr = u32::try_from(pr).map_err(|_| format!("PR #{pr} is out of range"))?;
        match verdict_for(self.gh_bin, &self.nwo, pr, head) {
            Verdict::NoWidening => Ok(Vec::new()),
            Verdict::Widening(reasons) if reasons.is_empty() => {
                Ok(vec!["a widening with no stated reason".to_string()])
            }
            Verdict::Widening(reasons) => Ok(reasons),
            Verdict::Unreadable(why) => Err(why),
        }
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
        crate::comment_trust::TrustPolicy::for_root(self.root).trusted_bodies(&raw)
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
                "--repo",
                &self.nwo,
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
        // #17578: a deferred write merged nothing and waits for the captain's
        // permit, so it is a hold for a later tick, never a failed attempt.
        merge_exec::Outcome::HeldRequiredCheck { warning }
        | merge_exec::Outcome::StrictBaseUpdated { warning }
        | merge_exec::Outcome::ComparisonChanged { warning }
        | merge_exec::Outcome::WriteDeferred { warning } => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn notice_readback_uses_only_trusted_authors_and_requires_a_complete_listing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let listing = dir.path().join("comments");
        let gh = dir.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\ncat comments\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = crate::write_scope_test_support::WritableRoot::register(dir.path());
        let mut forge = GhForge::resolve(&gh, dir.path()).unwrap();
        assert_eq!(forge.nwo(), root.repo);
        let rows = json!([
            {"user":{"login":"visitor"},"author_association":"NONE","body":"visitor notice"},
            {"user":{"login":"maintainer"},"author_association":"MEMBER","body":"confirmed notice"}
        ]);
        std::fs::write(&listing, rows.to_string()).unwrap();
        assert_eq!(forge.pr_comments(7).unwrap(), ["confirmed notice"]);
        std::fs::write(&listing, format!("{rows} [")).unwrap();
        assert!(forge.pr_comments(7).is_none());
    }

    #[test]
    fn a_deferred_write_holds_the_revert_for_a_later_tick() {
        let deferred = merge_exec::Outcome::WriteDeferred {
            warning: b"Merge held: no permit\n".to_vec(),
        };
        assert!(
            matches!(merge_outcome(deferred), MergeOutcome::Held(why) if why == "Merge held: no permit")
        );
    }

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
}
