//! `loom-daemon command-analysis` — the shell guards' door onto the shared
//! command lexer (#12236, slice 1 of #11113).
//!
//! The guard hooks used to re-derive "what will this command execute" with
//! hand-written shell masking, so literal text (a heredoc body, a quoted
//! argument) was scanned as a live command. This verb answers from
//! [`crate::role_tool_policy::command_match`], which lexes the command
//! line, recurses into `$( )`, backticks, `bash -c`/`eval` payloads and
//! wrappers, and treats a heredoc body as data unless a shell reads it or it is
//! written to a file. A line ASSEMBLED and handed to an interpreter (`echo "gh pr
//! merge 1" | bash`, `eval "$(…)"`, `$X`) counts as executing it too (#15525): exit
//! 1 is a verdict the hook trusts, so the lexer must not miss a spelling the
//! hook's shell fallback catches. The full-suite CI run pins this binary to prove it.
//!
//! ```text
//! loom-daemon command-analysis gh-pr-merge --command "$COMMAND"
//! ```
//!
//! Exit 0 = the command would execute `gh pr merge`; exit 1 = it would not.
//! Stdout is empty, except that exit 0 carries `analysis-budget-exhausted`
//! (#15570) when the generated-text scan ran out of budget before it could
//! rule out a merge: still fail closed, but for a command too large or too
//! deeply nested to analyze, not for a merge. Any other exit (no binary, a
//! daemon predating the verb) is "unanswered" and the caller must fail closed.

use anyhow::Result;

use crate::role_tool_policy::command_match::{
    check_gh_pr_merge, GhPrMergeCheck, ANALYSIS_BUDGET_EXHAUSTED,
};

/// Exit code for "this command does not execute the queried program".
pub(crate) const EX_NO: i32 = 1;

#[derive(clap::Subcommand)]
pub(crate) enum CommandAnalysisCommand {
    /// Exit 0 when the command line would execute `gh pr merge` (or when its
    /// analysis ran out of budget, which then prints
    /// `analysis-budget-exhausted`), 1 when not.
    GhPrMerge(GhPrMergeArgs),
}

#[derive(clap::Args)]
pub(crate) struct GhPrMergeArgs {
    /// The Bash command line to analyze.
    #[arg(long, value_name = "CMD")]
    pub command: String,
}

impl CommandAnalysisCommand {
    pub(crate) fn run(self) -> Result<()> {
        let code = match self {
            Self::GhPrMerge(args) => match check_gh_pr_merge(&args.command) {
                GhPrMergeCheck::Clean => EX_NO,
                GhPrMergeCheck::MergeDetected => 0,
                GhPrMergeCheck::BudgetExhausted => {
                    println!("{ANALYSIS_BUDGET_EXHAUSTED}");
                    0
                }
            },
        };
        std::process::exit(code);
    }
}
