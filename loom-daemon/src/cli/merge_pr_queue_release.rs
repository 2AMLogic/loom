//! `loom-daemon merge-pr queue-release` (#18107): may the `--release-hold`
//! being requested be recorded for the merge queue?
//!
//! The retained shell path of `merge-pr.sh` asks this before its direct gate; the
//! native path asks the same question inside `merge-pr merge-precondition`.
//! Read-only: the caller makes the release writes.
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | record it | `LOOM-QUEUE-RELEASE-RECORD`, then what to tell the operator | 0 |
//! | direct mode | `LOOM-QUEUE-RELEASE-DIRECT` | 1 |
//! | queue repository, do not record | `LOOM-QUEUE-RELEASE-KEEP`, then why | 3 |
//! | unreadable or red required context | `LOOM-QUEUE-RELEASE-BLOCKED`, then why | 4 |
//!
//! `--after-audit` answers `LOOM-QUEUE-RELEASE-UNCHANGED` (exit 0) or `KEEP`.
//!
//! Logic: [`crate::merge_pr::queue_release`].

use std::io::Read;
use std::path::PathBuf;

use anyhow::Result;

use super::merge_pr_merge_precondition::SystemHost;
use crate::merge_pr::queue_release::{self, At, Decision};

/// First stdout line when the release is to be recorded.
const RECORD: &str = "LOOM-QUEUE-RELEASE-RECORD";
/// The `--after-audit` answer that permits the label removal.
const UNCHANGED: &str = "LOOM-QUEUE-RELEASE-UNCHANGED";
/// First stdout line when a queue repository's hold stands.
const KEEP: &str = "LOOM-QUEUE-RELEASE-KEEP";

#[derive(clap::Args)]
pub(crate) struct QueueReleaseArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,
    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,
    /// The head `merge-pr release-hold` accepted.
    #[arg(long, value_name = "SHA")]
    head_sha: String,
    /// The head the required-context gate read.
    #[arg(long, value_name = "SHA", required_unless_present = "after_audit")]
    checked_head_sha: Option<String>,
    /// The branch the merge lands on.
    #[arg(long, value_name = "REF", default_value = "main")]
    base_ref: String,
    /// The base commit from the same PR read as the release head.
    #[arg(long, value_name = "SHA", required_unless_present = "after_audit")]
    base_sha: Option<String>,
    /// Path to `lib/forge-helpers.sh`, for the head re-read.
    #[arg(long, value_name = "PATH")]
    forge_helpers: PathBuf,
    /// `gh` command path passed to `forge_get_pr_nocache`.
    #[arg(long, value_name = "CMD", default_value = "gh")]
    gh_cmd: String,
    /// Repository root: where `champion.mergeMode` is resolved.
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo_root: String,
    /// After the audit POST: may the label still be removed? Reads the PR as
    /// first read from stdin and compares it with a fresh read.
    #[arg(long)]
    after_audit: bool,
    /// The caller's red-context overrides (repeatable).
    #[arg(long, value_name = "CONTEXT")]
    allow_red_required: Vec<String>,
    /// The caller's missing-context overrides (repeatable).
    #[arg(long, value_name = "CONTEXT")]
    allow_missing_required: Vec<String>,
}

impl QueueReleaseArgs {
    pub(crate) fn run(self) -> Result<()> {
        let host =
            SystemHost::new(self.forge_helpers, "github".to_string(), self.gh_cmd, self.repo_root);
        if self.after_audit {
            let mut before = String::new();
            std::io::stdin().read_to_string(&mut before)?;
            let (repo, pr) = (&self.repo, &self.pr);
            let head = self.checked_head_sha.as_deref().unwrap_or(&self.head_sha);
            match queue_release::unchanged_after_audit(&host, repo, pr, head, &before) {
                Ok(()) => println!("{UNCHANGED}"),
                Err(why) => {
                    println!("{KEEP}\n{}", queue_release::audit_only_message(pr, &why));
                    std::process::exit(3)
                }
            }
            return Ok(());
        }
        let (checked_head, base_sha) =
            (self.checked_head_sha.unwrap_or_default(), self.base_sha.unwrap_or_default());
        let at = At {
            repo: &self.repo,
            pr: &self.pr,
            base_ref: &self.base_ref,
            base_sha: &base_sha,
            release_head: &self.head_sha,
            checked_head: &checked_head,
        };
        match queue_release::decide_live(
            &host,
            &at,
            &self.allow_red_required,
            &self.allow_missing_required,
        ) {
            Decision::Record => {
                println!("{RECORD}\n{}", queue_release::recorded_message(&self.pr));
                Ok(())
            }
            Decision::Keep(why) => {
                println!("{KEEP}\n{}", queue_release::kept_message(&self.pr, &why));
                std::process::exit(3)
            }
            Decision::Blocked(why) => {
                println!("LOOM-QUEUE-RELEASE-BLOCKED\n{why}");
                std::process::exit(4)
            }
            Decision::NotApplicable => {
                println!("LOOM-QUEUE-RELEASE-DIRECT");
                std::process::exit(1)
            }
        }
    }
}
