//! `loom-daemon merge-pr review-signal-guards` (#8191 slice): the
//! review-signal guards — the `loom:pr` review-signal guard with its
//! hold-state warning and override comment, the `--release-hold` decision and
//! the verdict-label contradiction — as one callable sequence.
//!
//! # Protocol
//!
//! Runs the three guards in `merge-pr.sh`'s order, deciding in-process
//! (`merge_pr::review_signal_guards`). Labels arrive on stdin. Writes records
//! followed by one terminator: `LOOM-REVIEW-SIGNAL-GUARDS DONE` (exit 0),
//! `LOOM-REVIEW-SIGNAL-GUARDS BLOCK` and the refusal (exit 1), or
//! `LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD` (exit 7). The shell checks
//! `merge-pr --help` for this verb before choosing it, and falls back to the
//! retained per-guard functions on a result that carries no terminator.
//!
//! The host binds the reads and the one write the guards already shared with
//! their own verbs: the trusted-comment listing and filter behind
//! `forge trusted-comments` and `merge-pr hold-state`, the stale-check and
//! lineage reads behind `merge-pr release-hold`, the sequence-marker read
//! behind `merge-pr verdict-contradiction`'s exit-7 line, and
//! `forge_gh_comment_rl_safe` through `lib/forge-helpers.sh` (the slice 2-5
//! bridge, so the #9548 write-scope vet stays in one place).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::claim_reconciliation::gh_call;
use crate::cmd_out::DEFAULT_TIMEOUT;
use crate::comment_trust::TrustPolicy;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_pr::hold_release::{self, Freshness, Lineage};
use crate::merge_pr::partial_comment::now_timestamp;
use crate::merge_pr::review_signal_guards::{self, Host, Inputs, GITEA};

/// The trusted-comment listing, booked under its own facade op.
const OP_TRUSTED_BODIES: &str = "review_signal_guards.trusted_bodies";

/// The live forge, the caller's working directory and the shell helper library.
pub(crate) struct SystemHost {
    forge_type: String,
    forge_helpers: PathBuf,
    gh: String,
    /// The workspace root the trust policy and the facade read from.
    root: PathBuf,
}

impl SystemHost {
    pub(crate) fn new(forge_type: String, forge_helpers: PathBuf) -> Self {
        Self {
            forge_type,
            forge_helpers,
            gh: crate::gh_invocation::gh_bin(),
            root: super::forge_identity_cmd::workspace(),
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
}

impl Host for SystemHost {
    fn trusted_comments(&self, repo: &str, pr: &str) -> Vec<String> {
        if self.forge_type == GITEA {
            eprintln!(
                "trusted-comments: comment authorship cannot be authenticated on Gitea yet \
(#9548) — comments read as absent"
            );
            return Vec::new();
        }
        // The listing `_trusted_pr_comments` fetched, same argv; the filter
        // `forge trusted-comments` ran, in-process.
        let path = format!("repos/{repo}/issues/{pr}/comments");
        let Some(listing) = gh_call::ok_stdout(
            gh_call::read(OP_TRUSTED_BODIES, Path::new(&self.gh), &self.root).args([
                "api",
                &path,
                "--paginate",
            ]),
        ) else {
            return Vec::new();
        };
        match TrustPolicy::for_root(&self.root).trusted_bodies(&listing) {
            Some(bodies) => bodies,
            None => {
                eprintln!(
                    "trusted-comments: could not authenticate comment authors ('loom-daemon \
forge trusted-comments' failed); comments read as absent (#9548)"
                );
                Vec::new()
            }
        }
    }

    fn operator_login(&self) -> String {
        // The second asker-dependent read of the family (#13744's is the
        // first): `gh api user` answers for the credential that asks, and the
        // audit comment must name the credential that will release the hold
        // and merge — the writer, never a reader App. Pinned through the
        // facade's explicit, audited marker (`GhInvocation::writer_identity`),
        // which `tests/writer_read_guard.rs` lists with this file and reason.
        GhInvocation::new(
            Operation::new("merge_pr.review_signal_operator"),
            AccessIntent::Read,
            GhTarget::None,
            DEFAULT_TIMEOUT,
        )
        .writer_identity()
        .args(["api", "user", "--jq", ".login // empty"])
        .run()
        .ok_stdout_trimmed()
        .unwrap_or_default()
    }

    fn hold_release_freshness(
        &self,
        repo: &str,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<Freshness, String> {
        hold_release::read_freshness(&self.gh, repo, base_ref, head_sha)
    }

    fn hold_release_lineage(
        &self,
        repo: &str,
        pr: &str,
        recorded: &str,
        head_sha: &str,
        base_ref: &str,
    ) -> Lineage {
        // The clone the caller stands in, as `merge-pr release-hold` read it.
        let dir = std::env::current_dir().map_err(|e| e.to_string());
        hold_release::lineage_for(
            &self.gh,
            &dir,
            repo,
            pr.parse().ok(),
            recorded,
            head_sha,
            base_ref,
        )
    }

    fn post_override_comment(&self, repo: &str, pr: &str, body: &str) -> bool {
        // Three arguments, as `_check_loom_pr_label` passed them: no `is_pr`,
        // so the footer link is `/issues/N` exactly as it was (the call that
        // passes `1` is the hold release's, written by the shell for now).
        // Unset FORGE_TYPE before sourcing so forge_detect runs
        // _load_gitea_config when LOOM_FORGE_TYPE=gitea.
        let script = r#"unset FORGE_TYPE; source "$1" || exit 127; forge_detect || exit 127; shift; forge_gh_comment_rl_safe "$@" 2>/dev/null"#;
        self.helper_cmd(script, &[repo, pr, body])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    fn sequenced_after(&self, repo: &str, pr: &str) -> Option<u32> {
        super::merge_pr_labels::sequenced_after(repo, pr)
    }

    fn now_timestamp(&self) -> String {
        now_timestamp()
    }
}

#[derive(clap::Args)]
pub(crate) struct ReviewSignalGuardsArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,

    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// The PR's head SHA (`$PR_HEAD_SHA`).
    #[arg(long, value_name = "SHA", default_value = "")]
    head_sha: String,

    /// The branch the merge lands on (`$PR_JSON`'s `.base.ref`, or the default).
    #[arg(long, value_name = "REF", default_value = "main")]
    base_ref: String,

    /// Detected forge type (`github` or `gitea`).
    #[arg(long, value_name = "TYPE", default_value = "github")]
    forge_type: String,

    /// Path to `lib/forge-helpers.sh`, for the override audit comment.
    #[arg(long, value_name = "PATH")]
    forge_helpers: PathBuf,

    /// Report would-be outcomes and write nothing.
    #[arg(long)]
    dry_run: bool,

    /// The operator asserts responsibility for merging without a `loom:pr`.
    #[arg(long)]
    allow_unapproved: bool,

    /// Run the Champion hold-release decision (`--release-hold`).
    #[arg(long)]
    release_hold: bool,

    /// Skip the release's stale-check guard (`--allow-stale-checks`).
    #[arg(long)]
    allow_stale_checks: bool,

    /// This run already posted its override audit comment.
    #[arg(long)]
    override_commented: bool,
}

impl ReviewSignalGuardsArgs {
    pub(crate) fn run(self) -> Result<()> {
        let mut raw = String::new();
        if std::io::stdin().read_to_string(&mut raw).is_err() {
            // Unreadable stdin means an unknown label set, which is not the
            // same as an empty one.
            eprintln!("merge-pr review-signal-guards: could not read labels from stdin");
            std::process::exit(2);
        }
        // `printf '%s\n' "$PR_LABELS" | …` adds exactly one newline that
        // `$PR_LABELS` never carried; strip it back, so the audit comment
        // renders the label set's own bytes (the verb's own convention).
        let labels = raw.strip_suffix('\n').unwrap_or(&raw).to_string();
        let inputs = Inputs {
            repo: self.repo,
            pr: self.pr,
            head_sha: self.head_sha,
            labels,
            base_ref: self.base_ref,
            forge_type: self.forge_type.clone(),
            dry_run: self.dry_run,
            allow_unapproved: self.allow_unapproved,
            release_hold: self.release_hold,
            allow_stale_checks: self.allow_stale_checks,
            override_commented: self.override_commented,
        };
        let host = SystemHost::new(self.forge_type, self.forge_helpers);
        let mut out = std::io::stdout().lock();
        let outcome = review_signal_guards::run(&inputs, &host, |record| {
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
