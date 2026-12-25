//! `loom-daemon merge-pr pre-merge-guards` (#8191 slice): the pre-merge
//! policy guards — merge-ordering pin, version policy, workflow scope — as
//! one callable sequence.
//!
//! # Protocol
//!
//! Runs the three guards in `merge-pr.sh`'s order, deciding in-process
//! (`merge_pr::pre_merge_guards`). Writes `LEVEL\ttext` records followed by
//! one terminator: `LOOM-PRE-MERGE-GUARDS DONE` (exit 0) or
//! `LOOM-PRE-MERGE-GUARDS BLOCK` and the refusal (exit 1). The shell checks
//! `merge-pr --help` for this verb before choosing it, and falls back to the
//! retained per-guard functions on a result that carries no terminator.
//!
//! The host binds the reads and writes the guards already shared with their
//! own verbs: the live child query and the parent-tip pin
//! (`merge_pr::stacked_children`), the on-disk version-bump checker
//! (`merge_pr::version_policy`), and the two workflow-scope reads behind
//! `merge-pr workflow-scope` (`super::merge_pr_workflow_scope::block_message`,
//! where the asker-dependent `gh api -i user` pin stays listed).

use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;

use crate::merge_pr::pre_merge_guards::{self, Host, Inputs};
use crate::merge_pr::stacked_children::{
    discover_open_children, parse_children, try_establish_pin, Child, PinRefusal,
};
use crate::merge_pr::version_policy::{evaluate, Report};

/// The live forge, the caller's checkout and working directory.
pub(crate) struct SystemHost {
    /// The `gh` program the child query runs.
    gh: String,
    /// The caller's working directory, for the workflow-scope reads.
    cwd: PathBuf,
}

impl SystemHost {
    pub(crate) fn new() -> Self {
        Self {
            gh: std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".to_string()),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

impl Host for SystemHost {
    fn open_children(&self, repo: &str, branch: &str) -> Vec<Child> {
        parse_children(&discover_open_children(&self.gh, repo, branch))
    }

    fn pin_parent_tip(
        &self,
        repo_root: &std::path::Path,
        branch: &str,
        head_sha: &str,
    ) -> Result<(), PinRefusal> {
        try_establish_pin(repo_root, branch, head_sha)
    }

    fn version_policy(&self, inputs: &crate::merge_pr::version_policy::Inputs<'_>) -> Report {
        evaluate(inputs)
    }

    fn workflow_scope_block(&self, repo: &str, pr: &str) -> Option<String> {
        super::merge_pr_workflow_scope::block_message(&self.cwd, repo, pr)
    }
}

#[derive(clap::Args)]
pub(crate) struct PreMergeGuardsArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,

    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// The PR's head branch (`$PR_BRANCH`).
    #[arg(long, value_name = "BRANCH", default_value = "")]
    branch: String,

    /// The PR's head SHA (`$PR_HEAD_SHA`).
    #[arg(long, value_name = "SHA", default_value = "")]
    head_sha: String,

    /// The checkout the parent pin and the version-policy diff use (`$REPO_ROOT`).
    #[arg(long, value_name = "PATH")]
    repo_root: PathBuf,

    /// The default branch (`$DEFAULT_BRANCH_NAME`); empty skips the version policy guard.
    #[arg(long, value_name = "BRANCH", default_value = "")]
    default_branch: String,

    /// Detected forge type (`github` or `gitea`).
    #[arg(long, value_name = "TYPE", default_value = "github")]
    forge_type: String,

    /// Report would-be outcomes and write no ref.
    #[arg(long)]
    dry_run: bool,

    /// The operator asserts open stacked children are reconciled.
    #[arg(long)]
    allow_stacked_children: bool,
}

impl PreMergeGuardsArgs {
    pub(crate) fn run(self) -> Result<()> {
        let inputs = Inputs {
            repo: self.repo,
            pr: self.pr,
            branch: self.branch,
            head_sha: self.head_sha,
            repo_root: self.repo_root,
            default_branch: self.default_branch,
            forge_type: self.forge_type,
            dry_run: self.dry_run,
            allow_stacked_children: self.allow_stacked_children,
        };
        let result = pre_merge_guards::run(&inputs, &SystemHost::new());
        let exit_code = result.exit_code();
        {
            let mut out = std::io::stdout().lock();
            out.write_all(&result.render_wire())?;
            out.flush()?;
        }
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
        Ok(())
    }
}
