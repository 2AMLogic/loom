//! `loom-daemon merge-pr release-hold` (#13517): the eligibility decision for
//! `merge-pr.sh <N> --release-hold`, with the #16144 stale-check guard.
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | releasable | `LOOM-HOLD-RELEASE-OK`, then the audit-comment body | 0 |
//! | refused | `Merge blocked: --release-hold refused ...` | 1 |
//! | could not read inputs | — | 2 |
//!
//! Fail-closed like its siblings: the caller proceeds only on exit 0 AND the
//! sentinel. Trusted-author comment bodies arrive on stdin; labels as an arg.
//!
//! The stale-check guard needs the head's required-check rows and the base
//! tip. Live, they are read from `--repo` / `--base-ref`; offline (the fixture
//! seam, like `merge-pr required-checks --from-stdin`), `--from-stdin` reads
//! one JSON document carrying the comments and those rows. With neither the
//! verb exits 2: the guard is never skipped by omission. Logic and contract:
//! [`crate::merge_pr::hold_release`].

use anyhow::Result;
use serde_json::Value;
use std::io::Read;

#[derive(clap::Args)]
pub(crate) struct ReleaseHoldArgs {
    /// The PR number.
    #[arg(long, value_name = "N")]
    pr: String,
    /// The current head SHA.
    #[arg(long, value_name = "SHA")]
    head_sha: String,
    /// The authenticated forge login releasing the hold.
    #[arg(long, value_name = "LOGIN")]
    operator: String,
    /// Labels, newline-separated.
    #[arg(long, value_name = "LABELS")]
    labels: String,
    /// The repository as owner/repo, for the stale-check guard's forge reads (#16144).
    #[arg(long, value_name = "OWNER/REPO", default_value = "")]
    repo: String,
    /// The branch the merge lands on, for the stale-check guard.
    #[arg(long, value_name = "REF", default_value = "main")]
    base_ref: String,
    /// Skip the stale-check guard (#16144); the audit comment records it.
    #[arg(long)]
    allow_stale_checks: bool,
    /// Read one JSON document from stdin (trusted comments + the guard's
    /// rows) instead of reading the forge.
    #[arg(long)]
    from_stdin: bool,
}

impl ReleaseHoldArgs {
    pub(crate) fn run(self) -> Result<()> {
        use crate::merge_pr::hold_release::{
            evaluate, parse_freshness_doc, read_freshness, Decision, OK,
        };
        let mut raw = String::new();
        if std::io::stdin().read_to_string(&mut raw).is_err() {
            eprintln!("merge-pr release-hold: could not read stdin");
            std::process::exit(2);
        }
        let (comments, freshness) = if self.from_stdin {
            let doc: Value = match serde_json::from_str(&raw) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("merge-pr release-hold: --from-stdin is not a JSON document: {e}");
                    std::process::exit(2);
                }
            };
            let comments = doc
                .get("comments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            (comments, parse_freshness_doc(&doc))
        } else {
            if self.repo.trim().is_empty() {
                eprintln!(
                    "merge-pr release-hold: --repo OWNER/REPO is required for the stale-check \
                     guard's forge reads (#16144), or pass --from-stdin"
                );
                std::process::exit(2);
            }
            (
                raw,
                read_freshness(
                    &crate::gh_invocation::gh_bin(),
                    &self.repo,
                    &self.base_ref,
                    &self.head_sha,
                ),
            )
        };
        match evaluate(
            &self.pr,
            &self.labels,
            &comments,
            &self.head_sha,
            &self.operator,
            freshness.as_ref().map_err(String::as_str),
            self.allow_stale_checks,
        ) {
            Decision::Release(body) => {
                println!("{OK}\n{body}");
                std::process::exit(0)
            }
            Decision::Refuse(msg) => {
                println!("{msg}");
                std::process::exit(1)
            }
        }
    }
}
