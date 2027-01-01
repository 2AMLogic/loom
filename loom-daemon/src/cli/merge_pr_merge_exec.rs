//! `loom-daemon merge-pr merge-exec` (#8191 slice): the synchronous merge-retry
//! loop and post-merge verification orchestrator.
//!
//! # Protocol
//!
//! Runs `forge_merge_pr` + `forge_get_pr_nocache` through `--forge-helpers`,
//! classifies failed merge responses in-process (`merge_pr::response`), routes
//! retries in-process (`merge_pr::merge_route`), and verifies the merge via
//! two uncached PR reads. Writes single-line `LEVEL\ttext` records followed by
//! one terminal sentinel (`LOOM-MERGE-EXEC DONE` / `FAIL` / `HEAD-MOVED|…` /
//! `HOLD` / `HELPER-ERROR|<code>`). A helper error carries its diagnostic and
//! exit code, preserving the shell's behavior on malformed PR JSON.
//!
//! The shell checks for this verb in `merge-pr --help` before choosing the executor.
//! After dispatch it stops on an unknown outcome because the forge may have
//! received the merge request.

use std::io::Write;

use anyhow::Result;

use crate::merge_pr::merge_exec::{
    execute, Inputs, Outcome, SystemHost, DEFAULT_INITIAL_DELAY_SECS, DEFAULT_MAX_RETRIES,
    DEFAULT_VERIFY_RETRY_DELAY_SECS,
};
use crate::telemetry::trace::journal::forge_output::{record_ambient, ForgeOutput};

#[derive(clap::Args)]
pub(crate) struct MergeExecArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,

    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// Optimistic-concurrency head SHA precondition (`$MERGE_PRECONDITION_SHA`).
    #[arg(long, value_name = "SHA", default_value = "")]
    precondition_sha: String,

    /// Base ref checked by the protected-file gate.
    #[arg(long, requires = "checked_base_sha")]
    checked_base_ref: Option<String>,

    /// Base commit checked by the protected-file gate.
    #[arg(long, requires = "checked_base_ref")]
    checked_base_sha: Option<String>,

    /// Hold a retry for a fresh pass through the configured merge tree checks.
    #[arg(long)]
    tree_checks_declared: bool,

    /// Repository merge method (`squash`, `merge`, `rebase`).
    #[arg(long, value_name = "METHOD", default_value = "squash")]
    merge_method: String,

    /// Path to `lib/forge-helpers.sh`.
    #[arg(long, value_name = "PATH")]
    forge_helpers: String,

    /// Detected forge type (`github` or `gitea`).
    #[arg(long, value_name = "TYPE", default_value = "github")]
    forge_type: String,

    /// `gh` command path (`gh` or `gh-cached`) passed to `forge_get_pr_nocache`.
    #[arg(long, value_name = "CMD", default_value = "gh")]
    gh_cmd: String,

    /// Repository root directory (cwd for `forge_detect` / `loom_write_repo`).
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo_root: String,

    /// Maximum merge attempts (`MAX_MERGE_RETRIES`).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_RETRIES)]
    max_retries: i64,

    /// Initial stale-base retry delay in seconds (`MERGE_RETRY_DELAY`).
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_INITIAL_DELAY_SECS)]
    delay: i64,

    /// Override HTTP 405 await delay in seconds (defaults to `merge_route::AWAIT_SECS`).
    #[arg(long, value_name = "SECS")]
    await_delay: Option<i64>,

    /// Post-merge verification retry delay in seconds.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_VERIFY_RETRY_DELAY_SECS)]
    verify_delay: i64,
}

impl MergeExecArgs {
    pub(crate) fn run(self) -> Result<()> {
        let inputs = Inputs {
            repo: self.repo,
            pr_number: self.pr,
            precondition_sha: self.precondition_sha,
            checked_base: self.checked_base_ref.zip(self.checked_base_sha),
            tree_checks_declared: self.tree_checks_declared,
            merge_method: self.merge_method,
            max_retries: self.max_retries,
            initial_delay_secs: self.delay,
            await_delay_secs: self.await_delay,
            verify_retry_delay_secs: self.verify_delay,
        };
        let host =
            SystemHost::new(self.forge_helpers, self.forge_type, self.gh_cmd, self.repo_root);
        let result = execute(&inputs, &host);
        if let (Outcome::Merged { .. }, Ok(pr)) = (&result.outcome, inputs.pr_number.parse()) {
            record_ambient(&ForgeOutput::Merged(pr));
        }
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
