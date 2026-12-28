//! `merge-pr tree-preflight` reads the already-fetched PR on stdin. A
//! single JSON document keeps untrusted check output and PR text separate
//! from the verdict and preserves multi-line logging calls.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::forge_cmd::{detect_forge, ForgeType};
use crate::merge_pr::tree_preflight::{self, Inputs};

#[derive(clap::Args)]
pub(crate) struct TreePreflightArgs {
    #[arg(long)]
    repo: String,
    #[arg(long)]
    pr: String,
    #[arg(long)]
    head_sha: String,
    #[arg(long)]
    repo_root: PathBuf,
    #[arg(long, default_value = "main")]
    default_branch: String,
    #[arg(long)]
    forge_type: Option<String>,
    /// The Gitea base URL the caller fetched the PR from. A tree-check
    /// comment is posted only while the resolved connection still matches.
    #[arg(long, default_value = "")]
    gitea_url: String,
    #[arg(long, default_value = "gh")]
    gh_cmd: PathBuf,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    allow_red_tree: bool,
}

// Keep the numbers in decimal text throughout, including across jq.
fn numbers(ids: &[u64]) -> String {
    ids.iter().map(u64::to_string).collect::<Vec<_>>().join(" ")
}

impl TreePreflightArgs {
    pub(crate) fn run(self) -> Result<()> {
        let pr: Value = serde_json::from_reader(std::io::stdin().lock())?;
        let inputs = Inputs {
            root: &self.repo_root,
            repo: &self.repo,
            pr: &self.pr,
            head_sha: &self.head_sha,
            base_ref: pr
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.default_branch),
            body: pr.get("body").and_then(Value::as_str).unwrap_or_default(),
            forge: match self.forge_type.as_deref() {
                Some(name) => ForgeType::parse(name)
                    .ok_or_else(|| anyhow::anyhow!("unsupported forge: {name}"))?,
                None => detect_forge(Some(&self.repo_root)),
            },
            gitea_url: &self.gitea_url,
            gh_cmd: &self.gh_cmd,
            dry_run: self.dry_run,
            allow_red_tree: self.allow_red_tree,
        };
        match tree_preflight::run(&inputs) {
            Ok(evidence) => println!(
                "{}",
                json!({
                    "status":"LOOM-TREE-PREFLIGHT DONE",
                    "open":numbers(&evidence.open),
                    "conflicts":numbers(&evidence.conflicts),
                    "warnings":evidence.warnings,
                })
            ),
            Err(reason) => {
                println!("{}", json!({"status":"LOOM-TREE-PREFLIGHT BLOCK","reason":reason}));
                std::process::exit(1);
            }
        }
        Ok(())
    }
}
