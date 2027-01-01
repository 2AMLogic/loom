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
//! verb exits 2: the guard is never skipped by omission.
//!
//! The head checks need one more input when a marker's head differs from the
//! current one (#16907): whether only the base branch was merged in between.
//! Live, that is read from the clone in the working directory and from
//! `--repo` ([`crate::merge_pr::hold_release::lineage_for`]); offline, the
//! same document's `head_lineage` row states it, and a malformed row exits 2
//! like any other unreadable input. Logic and contract:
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
    /// Read one JSON document from stdin (trusted comments, the guard's rows
    /// and the head checks' `head_lineage` row) instead of reading the forge.
    #[arg(long)]
    from_stdin: bool,
}

/// What [`crate::merge_pr::hold_release::evaluate`] reads beyond its
/// arguments: the trusted comment bodies, the stale-check guard's inputs (or
/// the reason they could not be read), and the head checks' lineage reader
/// (#16907).
struct Inputs {
    comments: String,
    freshness: Result<crate::merge_pr::hold_release::Freshness, String>,
    lineage: Box<dyn Fn(&str) -> crate::merge_pr::hold_release::Lineage>,
}

impl ReleaseHoldArgs {
    pub(crate) fn run(self) -> Result<()> {
        use crate::merge_pr::hold_release::{
            evaluate, lineage_for, parse_freshness_doc, parse_lineage_doc, read_freshness,
            Decision, OK,
        };
        let mut raw = String::new();
        if std::io::stdin().read_to_string(&mut raw).is_err() {
            eprintln!("merge-pr release-hold: could not read stdin");
            std::process::exit(2);
        }
        let gh = crate::gh_invocation::gh_bin();
        let inputs = if self.from_stdin {
            let doc: Value = match serde_json::from_str(&raw) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("merge-pr release-hold: --from-stdin is not a JSON document: {e}");
                    std::process::exit(2);
                }
            };
            let lineage_doc = match parse_lineage_doc(&doc) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("merge-pr release-hold: --from-stdin: {e}");
                    std::process::exit(2);
                }
            };
            let comments = doc
                .get("comments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Inputs {
                comments,
                freshness: parse_freshness_doc(&doc),
                lineage: Box::new(move |recorded| lineage_doc.lineage(recorded)),
            }
        } else {
            if self.repo.trim().is_empty() {
                eprintln!(
                    "merge-pr release-hold: --repo OWNER/REPO is required for the stale-check \
                     guard's forge reads (#16144), or pass --from-stdin"
                );
                std::process::exit(2);
            }
            let freshness = read_freshness(&gh, &self.repo, &self.base_ref, &self.head_sha);
            // Only a recorded head that moved reads anything (#16907), in the
            // clone the caller stands in.
            let dir = std::env::current_dir().map_err(|e| e.to_string());
            let pr = self.pr.parse().ok();
            let repo = self.repo.clone();
            let base_ref = self.base_ref.clone();
            let head_sha = self.head_sha.clone();
            Inputs {
                comments: raw,
                freshness,
                lineage: Box::new(move |recorded| {
                    lineage_for(&gh, &dir, &repo, pr, recorded, &head_sha, &base_ref)
                }),
            }
        };
        let Inputs {
            comments,
            freshness,
            lineage,
        } = inputs;
        match evaluate(
            &self.pr,
            &self.base_ref,
            &self.labels,
            &comments,
            &self.head_sha,
            &self.operator,
            freshness.as_ref().map_err(String::as_str),
            self.allow_stale_checks,
            &lineage,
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
