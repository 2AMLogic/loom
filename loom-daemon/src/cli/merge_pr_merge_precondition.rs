//! `loom-daemon merge-pr merge-precondition` (#8191 slice): the
//! merge-precondition gate — the fresh head read, the `--expected-head` pin,
//! the required-context conclusion gate, the deferred `--release-hold` write
//! and the parent re-pin — as one callable sequence.
//!
//! # Protocol
//!
//! Runs the five steps in `merge-pr.sh`'s order, deciding in-process
//! (`merge_pr::merge_precondition`; the gate's reads and verdict are the
//! `required-checks` verb's own functions). A pending hold release's audit
//! body arrives on stdin, and only under `--release-hold-pending`: otherwise
//! the verb never reads stdin, which is the caller's. Writes records
//! followed by one terminator: `LOOM-MERGE-PRECONDITION DONE` (exit 0),
//! `... DRY-RUN` (exit 0), `... BLOCK` and the refusal (exit 1), `... HOLD`
//! (exit 5) or `... HEAD-MISMATCH` (exit 8). The shell checks `merge-pr
//! --help` for this verb before choosing it, and falls back to the retained
//! shell steps on a result that carries no terminator — unless a record
//! claimed a forge write, in which case it stops without a second write.
//!
//! The host binds the reads and writes the steps already shared with their
//! own verbs: the uncached PR read through `forge_get_pr_nocache` (the
//! merge-exec bridge, so the `gh` / `gh-cached --no-cache` split and Gitea
//! stay in one place), the required-context lookup behind
//! `merge-pr required-checks`, its audit comment behind
//! `forge_comment::post_comment`, and the hold release's two writes through
//! `forge_gh_comment_rl_safe` / `forge_gh_remove_label_rl_safe` in
//! `lib/forge-helpers.sh` (the slice 2-7 bridge, so the #9548 write-scope
//! vet and the permission ladder stay in one place).

use crate::merge_pr::queue_release::QueueChecks;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::forge_merge_queue::mode::{resolve_merge_mode_from, MergeMode, MERGE_MODE_ENV};
use crate::forge_merge_queue::preflight::github_preflight;
use crate::merge_pr::checks_failure::required::{self, Inputs as GateInputs};
use crate::merge_pr::merge_exec::{Host as MergeExecHost, SystemHost as MergeExecHostImpl};
use crate::merge_pr::merge_precondition::{self, Host, Inputs, Record};

/// The live forge, the caller's working directory and the shell helper library.
pub(crate) struct SystemHost {
    exec: MergeExecHostImpl,
    forge_type: String,
    forge_helpers: PathBuf,
    /// The `gh` the required-context lookup reads through.
    gh: String,
    repo_root: PathBuf,
}

impl SystemHost {
    pub(crate) fn new(
        forge_helpers: PathBuf,
        forge_type: String,
        gh_cmd: String,
        repo_root: String,
    ) -> Self {
        Self {
            exec: MergeExecHostImpl::new(
                &forge_helpers,
                forge_type.clone(),
                gh_cmd,
                repo_root.clone(),
            ),
            forge_type,
            forge_helpers,
            gh: crate::gh_invocation::gh_bin(),
            repo_root: PathBuf::from(repo_root),
        }
    }

    fn helper_cmd(&self, script: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(script)
            .arg("_")
            .arg(&self.forge_helpers)
            .args(args)
            .env("LOOM_FORGE_TYPE", &self.forge_type)
            .stdin(Stdio::null());
        cmd
    }

    /// Run one forge-helpers write. Its stdout is dropped: the protocol owns
    /// this process's stdout. Its stderr is the caller's, as it was when the
    /// shell called the helper directly.
    fn helper_status(&self, script: &str, args: &[&str]) -> bool {
        self.helper_cmd(script, args)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

impl Host for SystemHost {
    fn get_pr_nocache(&self, repo: &str, pr: &str) -> String {
        self.exec.get_pr_nocache(repo, pr)
    }

    fn required_checks(
        &self,
        repo: &str,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<GateInputs, String> {
        required::live_inputs_with(&self.gh, repo, base_ref, head_sha)
    }

    fn note(&self, text: &str) {
        let _ = writeln!(std::io::stderr(), "{text}");
    }

    fn post_bypass_comment(&self, repo: &str, pr: &str, body: &str) -> Result<(), String> {
        crate::forge_comment::post_comment("gh", None, repo, pr, true, body).map(|_| ())
    }

    fn post_hold_release_comment(&self, repo: &str, pr: &str, body: &str) -> bool {
        // Four arguments, as `_apply_champion_hold_release` passed them: the
        // trailing `1` makes the dashboard footer's link a `/pull/N` one.
        let script = r#"unset FORGE_TYPE; source "$1" || exit 127; forge_detect || exit 127; shift; forge_gh_comment_rl_safe "$@""#;
        self.helper_status(script, &[repo, pr, body, "1"])
    }

    fn remove_label(&self, repo: &str, pr: &str, label: &str) -> bool {
        let script = r#"unset FORGE_TYPE; source "$1" || exit 127; forge_detect || exit 127; shift; forge_gh_remove_label_rl_safe "$@""#;
        self.helper_status(script, &[repo, pr, label])
    }

    fn merge_mode(&self) -> Result<MergeMode, String> {
        // A malformed tier must not silently select the direct merge path.
        let mode = std::env::var(MERGE_MODE_ENV).ok();
        let config = crate::config_resolver::resolve_effective_config_checked(&self.repo_root)
            .map_err(|e| format!("could not read merge mode configuration: {e}"))?;
        resolve_merge_mode_from(mode.as_deref(), &config)
            .map(|resolved| resolved.mode)
            .map_err(|e| e.to_string())
    }

    fn queue_required_checks(&self, repo: &str, base_ref: &str) -> Result<QueueChecks, String> {
        let capability =
            github_preflight(&self.gh, repo, Some(base_ref)).map_err(|e| e.to_string())?;
        let classic = crate::merge_pr::stale_checks::fetch::classic_required_sources(
            &self.gh, repo, base_ref,
        )?;
        Ok(QueueChecks {
            rules: capability.required_sources,
            classic,
        })
    }

    fn blocked_release_at(
        &self,
        repo: &str,
        number: u64,
        comment_count: usize,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        let trusted = crate::cli::forge_verdict_cmd::read_trusted_comments(
            repo,
            number,
            &self.repo_root,
            Some(comment_count),
            || None,
        )?;
        crate::champion_hold::blocked_release_at(&trusted)
    }

    fn blocker_open(&self, repo: &str, blocker: &crate::park_record::BlockerRef) -> bool {
        crate::merge_pr::kept_set::forge::blocker_open(&self.repo_root, repo, blocker)
    }

    fn repin(&self, ref_name: &str, sha: &str) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["update-ref", ref_name, sha])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn local_branch_exists(&self, branch: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[derive(clap::Args)]
pub(crate) struct MergePreconditionArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,

    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// The PR's head SHA as the script first read it (`$PR_HEAD_SHA`).
    #[arg(long, value_name = "SHA", default_value = "")]
    head_sha: String,

    /// The caller's `--expected-head` pin; empty when unpinned.
    #[arg(long, value_name = "SHA", default_value = "")]
    expected_head_sha: String,

    /// The branch the merge lands on (`$PR_JSON`'s `.base.ref`, or the default).
    #[arg(long, value_name = "REF", default_value = "main")]
    base_ref: String,

    /// The base commit the script read before deciding a queue release.
    #[arg(long, value_name = "SHA", default_value = "")]
    base_sha: String,

    /// Detected forge type (`github` or `gitea`); the gate is GitHub-only.
    #[arg(long, value_name = "TYPE", default_value = "github")]
    forge_type: String,

    /// Path to `lib/forge-helpers.sh`, for the head read and the hold release.
    #[arg(long, value_name = "PATH")]
    forge_helpers: PathBuf,

    /// `gh` command path (`gh` or `gh-cached`) passed to `forge_get_pr_nocache`.
    #[arg(long, value_name = "CMD", default_value = "gh")]
    gh_cmd: String,

    /// Repository root directory (cwd for `forge_detect`, and for the re-pin's `git -C`).
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo_root: String,

    /// The PR's head branch (`$PR_BRANCH`).
    #[arg(long, value_name = "REF", default_value = "")]
    branch: String,

    /// Repository merge method, for the `--dry-run` summary.
    #[arg(long, value_name = "METHOD", default_value = "squash")]
    merge_method: String,

    /// Report would-be outcomes and write nothing.
    #[arg(long)]
    dry_run: bool,

    /// Override a red conclusion of this required context (repeatable).
    #[arg(long, value_name = "CONTEXT")]
    allow_red_required: Vec<String>,

    /// Override a missing or pending state of this required context (repeatable).
    #[arg(long, value_name = "CONTEXT")]
    allow_missing_required: Vec<String>,

    /// The caller passed `--release-hold` (names the hold in the exit-5 note).
    #[arg(long)]
    release_hold: bool,

    /// Write the hold release the review-signal guards decided (#14101); its
    /// audit body is read from stdin.
    #[arg(long)]
    release_hold_pending: bool,

    /// The operator the hold release names.
    #[arg(long, value_name = "LOGIN", default_value = "")]
    release_operator: String,

    /// The merge-ordering guard pinned `refs/loom/parent/<branch>`.
    #[arg(long)]
    pin_written: bool,

    /// `--no-cleanup-worktree`: the `--dry-run` summary says the worktree stays.
    #[arg(long)]
    no_cleanup_worktree: bool,
}

impl MergePreconditionArgs {
    pub(crate) fn run(self) -> Result<()> {
        let hold_release = self.release_hold_pending.then(|| {
            let mut body = String::new();
            if std::io::stdin().read_to_string(&mut body).is_err() {
                // An unreadable body is not an empty one: refuse to guess it.
                eprintln!(
                    "merge-pr merge-precondition: could not read the hold-release body from stdin"
                );
                std::process::exit(2);
            }
            (self.release_operator.clone(), body)
        });
        let inputs = Inputs {
            repo: self.repo,
            pr: self.pr,
            head_sha: self.head_sha,
            expected_head_sha: self.expected_head_sha,
            base_ref: self.base_ref,
            base_sha: self.base_sha,
            forge_type: self.forge_type.clone(),
            dry_run: self.dry_run,
            allow_red_required: self.allow_red_required,
            allow_missing_required: self.allow_missing_required,
            release_hold: self.release_hold,
            hold_release,
            branch: self.branch,
            pin_written: self.pin_written,
            merge_method: self.merge_method,
            cleanup_worktree: !self.no_cleanup_worktree,
        };
        let host =
            SystemHost::new(self.forge_helpers, self.forge_type, self.gh_cmd, self.repo_root);
        let mut out = std::io::stdout().lock();
        let outcome = merge_precondition::run(&inputs, &host, |record: Record| {
            record.write_wire(&mut out)?;
            out.flush()
        })?;
        outcome.write_wire(&mut out)?;
        out.flush()?;
        let exit_code = outcome.exit_code();
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_the_wrapper_flags_value_form_included() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: MergePreconditionArgs,
        }

        let parsed = Wrapper::try_parse_from([
            "merge-precondition",
            "--repo=owner/repo",
            "--pr=42",
            "--head-sha=aaaa1111bbbb2222cccc3333dddd4444eeee5555",
            "--expected-head-sha=bbbb2222cccc3333dddd4444eeee5555ffff6666",
            "--forge-helpers=/x/forge-helpers.sh",
            "--gh-cmd=gh-cached",
            "--repo-root=/x",
            "--branch=feature/x",
            "--allow-red-required=Lint",
            "--allow-missing-required=CI Result",
            "--release-hold",
            "--release-hold-pending",
            "--release-operator=alice",
            "--pin-written",
            "--no-cleanup-worktree",
            "--dry-run",
        ])
        .expect("clap must accept every flag the wrapper passes");

        assert_eq!(parsed.args.expected_head_sha, "bbbb2222cccc3333dddd4444eeee5555ffff6666");
        assert_eq!(parsed.args.allow_red_required, vec!["Lint"]);
        assert_eq!(parsed.args.allow_missing_required, vec!["CI Result"]);
        assert!(parsed.args.release_hold && parsed.args.release_hold_pending);
        assert!(parsed.args.pin_written && parsed.args.no_cleanup_worktree && parsed.args.dry_run);
    }
}
