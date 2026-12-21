//! Read-only `gh` state probes shared by over-threshold modules (#9985).
//!
//! Each helper runs one `gh ... view` through the [`GhInvocation`] facade and
//! returns the raw [`Output`] only when the process actually ran; a spawn
//! failure, collect failure, or timeout is `None`. Callers keep their own
//! exit-status and stdout interpretation. These live here (rather than inline
//! in `stash_retirement` / `sweep_outcome_summary`) so those files do not grow.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use crate::cmd_out::CmdOutcome;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

/// Deadline for a single probe (previously unbounded at both call sites).
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

fn ran(outcome: CmdOutcome) -> Option<Output> {
    match outcome {
        CmdOutcome::Ran(output) => Some(output),
        _ => None,
    }
}

/// `gh issue view <issue> --json state -q .state`, run from `repo_root`.
pub(crate) fn issue_state_output(repo_root: &Path, issue: u64) -> Option<Output> {
    let issue = issue.to_string();
    ran(GhInvocation::new(
        Operation::new("issue.view"),
        AccessIntent::Read,
        GhTarget::None,
        PROBE_TIMEOUT,
    )
    .args(["issue", "view", &issue, "--json", "state", "-q", ".state"])
    .current_dir(repo_root)
    .run())
}

/// [`issue_state_output`] with an explicit `owner/repo` target, so the facade
/// selects the per-owner credential registered in the calling (daemon)
/// process (#8876). A malformed slug yields `None`, never an untargeted read.
pub(crate) fn issue_state_output_for_repo(
    repo_root: &Path,
    slug: &str,
    issue: u64,
) -> Option<Output> {
    let target = GhTarget::repo(slug).ok()?;
    let issue = issue.to_string();
    ran(
        GhInvocation::new(Operation::new("issue.view"), AccessIntent::Read, target, PROBE_TIMEOUT)
            .args(["issue", "view", &issue, "--json", "state", "-q", ".state"])
            .current_dir(repo_root)
            .run(),
    )
}

/// `gh pr view <pr> --repo <repo> --json mergedAt`.
pub(crate) fn pr_merged_at_output(repo: &str, pr: u32) -> Option<Output> {
    let pr = pr.to_string();
    ran(GhInvocation::new(
        Operation::new("pr.view"),
        AccessIntent::Read,
        GhTarget::repo(repo).unwrap_or(GhTarget::None),
        PROBE_TIMEOUT,
    )
    .forge_op(crate::forge_call_stats::ops::PR_VIEW_STATE)
    .args(["pr", "view", &pr, "--repo", repo, "--json", "mergedAt"])
    .run())
}

/// Resolve the `owner/repo` slug for a reader-only `gh` subcommand (such as
/// `gh run list`) whose argv `cwd_route` does not derive: honours `LOOM_REPO`
/// (or `GH_REPO` when `LOOM_REPO` is unset), else agrees with
/// [`crate::gh_invocation::cwd_route::checkout_answer`], else falls back to the
/// checkout's `origin` remote when repo facts are unpopulated. Never returns a
/// slug when local checkout sources disagree.
pub(crate) fn reader_repo_for_root(repo_root: &Path) -> Option<String> {
    reader_repo_for_root_with_env(
        repo_root,
        std::env::var_os("LOOM_REPO").as_deref(),
        std::env::var_os("GH_REPO").as_deref(),
    )
}

fn reader_repo_for_root_with_env(
    repo_root: &Path,
    loom_repo: Option<&std::ffi::OsStr>,
    gh_repo: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let env_val = loom_repo.or(gh_repo);
    if let Some(val) = env_val {
        let trimmed = val.to_string_lossy();
        let trimmed = trimmed.trim();
        if !trimmed.is_empty() {
            return GhTarget::repo(trimmed).ok().and_then(|t| t.slug());
        }
    }
    match crate::gh_invocation::cwd_route::checkout_answer(
        repo_root,
        crate::forge_repo_facts::GhRepoEnv::Honour,
    ) {
        crate::gh_invocation::cwd_route::CwdAnswer::Sole(slug) => Some(slug),
        crate::gh_invocation::cwd_route::CwdAnswer::Disagree => None,
        crate::gh_invocation::cwd_route::CwdAnswer::Unresolved => {
            crate::credential_preflight::nwo_from_git_remote(repo_root)
                .and_then(|s| GhTarget::repo(&s).ok())
                .and_then(|t| t.slug())
        }
    }
}

/// `gh run list ...` run from `repo_root` through the facade (#10282), so the
/// main-health-gate CI probe emits an `invoke github` span. `Ok(stdout)` only
/// on a zero exit; anything else is `Err(reason)` (the caller maps it to
/// "unknown", never to a verdict).
pub(crate) fn run_list_stdout(
    repo_root: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let mut inv =
        GhInvocation::new(Operation::new("run.list"), AccessIntent::Read, GhTarget::None, timeout)
            .args(
                std::iter::once("run")
                    .chain(std::iter::once("list"))
                    .chain(args.iter().copied()),
            )
            .current_dir(repo_root);
    if let Some(slug) = reader_repo_for_root(repo_root) {
        inv = inv.reader_repo(&slug);
    }
    let outcome = inv.run();
    match ran(outcome) {
        Some(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Some(out) => Err(format!("`gh run list` exited {:?}", out.status.code())),
        None => Err("`gh run list` did not run (spawn failure or timeout)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::process::Command;

    #[test]
    fn reader_repo_for_root_resolves_git_origin_and_env_overrides() {
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(reader_repo_for_root_with_env(bare.path(), None, None), None);

        let repo = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/2AMLogic/loom.git"
            ])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success());

        assert_eq!(
            reader_repo_for_root_with_env(repo.path(), None, None).as_deref(),
            Some("2AMLogic/loom")
        );
        assert_eq!(
            reader_repo_for_root_with_env(repo.path(), Some(OsStr::new("acme/override")), None)
                .as_deref(),
            Some("acme/override")
        );
        // Empty LOOM_REPO overrides GH_REPO and falls back to the checkout.
        assert_eq!(
            reader_repo_for_root_with_env(
                repo.path(),
                Some(OsStr::new("")),
                Some(OsStr::new("acme/ignored"))
            )
            .as_deref(),
            Some("2AMLogic/loom")
        );
        // Non-GitHub / malformed host values do not produce a reader route.
        assert_eq!(
            reader_repo_for_root_with_env(
                repo.path(),
                Some(OsStr::new("ghe.example.com/acme/widget")),
                None
            ),
            None
        );
    }
}
