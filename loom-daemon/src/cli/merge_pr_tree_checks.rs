//! `loom-daemon merge-pr tree-checks` (#10026): the repo-configured pre-merge
//! merge-tree gate. Logic and contract: [`crate::merge_pr::tree_checks`].
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | no checks declared / all passed | `LOOM-TREE-CHECKS-CLEAN` | 0 |
//! | a check failed, `--allow-red-tree` | `LOOM-TREE-CHECKS-BYPASSED …` (audit comment posted) | 0 |
//! | a check failed | the refusal with the check's real output (comment posted) | 1 |
//! | could not build the tree / run a check | the reason | 2 |
//!
//! `--dry-run` never posts a comment. Exit 2 must refuse the merge: a guard
//! that cannot run is not a pass. Callers only invoke this when the config
//! declares checks, so an older binary never affects repos that do not opt in.

use crate::merge_pr::tree_checks::{self, Report, CLEAN};
use anyhow::Result;

#[derive(clap::Args)]
pub(crate) struct TreeChecksArgs {
    /// The PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// The repository as owner/repo (comment target).
    #[arg(long, value_name = "OWNER/REPO")]
    repo: String,

    /// The PR head SHA being merged.
    #[arg(long, value_name = "SHA")]
    head_sha: String,

    /// The branch the merge lands on.
    #[arg(long, value_name = "REF")]
    base_ref: String,

    /// Git remote to fetch from.
    #[arg(long, value_name = "NAME", default_value = "origin")]
    remote: String,

    /// Config file (default: `<repo root>/.loom/config.json`).
    #[arg(long, value_name = "PATH")]
    config: Option<std::path::PathBuf>,

    /// Warn and record an audit comment instead of refusing a red tree.
    #[arg(long)]
    allow_red_tree: bool,

    /// Report only; post no comments.
    #[arg(long)]
    dry_run: bool,
}

impl TreeChecksArgs {
    pub(crate) fn run(self) -> Result<()> {
        let root = crate::repo_root::find_repo_root_from_cwd()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let cfg_path = self
            .config
            .clone()
            .unwrap_or_else(|| root.join(".loom/config.json"));
        let json = std::fs::read_to_string(&cfg_path).ok();
        let outcome = tree_checks::evaluate(
            &root,
            json.as_deref(),
            &self.remote,
            &self.pr,
            &self.base_ref,
            &self.head_sha,
        );
        let report = outcome.report(&self.pr, &self.head_sha, self.allow_red_tree, |body| {
            if !self.dry_run {
                let forge = crate::forge_cmd::detect_forge(Some(&root));
                tree_checks::post_comment(&root, forge, None, &self.repo, &self.pr, body);
            }
        });
        match report {
            Report::Clean => println!("{CLEAN}"),
            Report::Bypassed(msg) => println!("{msg}"),
            Report::Refused(msg) => {
                println!("{msg}");
                std::process::exit(1);
            }
            Report::Unavailable(msg) => {
                println!("{msg}");
                std::process::exit(2);
            }
        }
        Ok(())
    }
}
