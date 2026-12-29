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
//! loom-daemon command-analysis gh-pr-merge-target --command "$COMMAND" --cwd "$CWD"
//! loom-daemon command-analysis disk-wide-find --command "$COMMAND"
//! ```
//!
//! For `gh-pr-merge`, exit 0 = the command would execute it; exit 1 = not.
//! Stdout is empty, except that exit 0 carries `analysis-budget-exhausted`
//! (#15570) when the generated-text scan ran out of budget before it could
//! rule out a merge: still fail closed, but for a command too large or too
//! deeply nested to analyze, not for a merge. Any other exit (no binary, a
//! daemon predating the verb) is "unanswered" and the caller must fail closed.
//!
//! `gh-pr-merge-target` (#17950) is asked once a merge was found: exit 0,
//! printing the deny reason, when every merge is aimed at a repository this
//! installation does not manage; exit 1 when one is aimed at a managed
//! repository, or when any aim could not be worked out, so the hook keeps
//! its usual redirect. The merge is denied either way; this only chooses the
//! message, and an unanswered call is the usual redirect too.
//!
//! `disk-wide-find` (#17847) fails the other way round: it guards against a
//! slow command, not a dangerous one, so the hook denies only on exit 0 with
//! the printed reason and allows on every other answer.

use std::path::PathBuf;

use anyhow::Result;

use crate::role_tool_policy::command_match::{
    check_gh_pr_merge, disk_wide_find, GhPrMergeCheck, ANALYSIS_BUDGET_EXHAUSTED, MAX_BOUNDED_DEPTH,
};
use crate::write_scope::MergeTarget;

/// Exit code for "this command does not execute the queried program".
pub(crate) const EX_NO: i32 = 1;

#[derive(clap::Subcommand)]
pub(crate) enum CommandAnalysisCommand {
    /// Exit 0 when the command line would execute `gh pr merge` (or when its
    /// analysis ran out of budget, which then prints
    /// `analysis-budget-exhausted`), 1 when not.
    GhPrMerge(CommandArgs),
    /// Exit 0, printing the deny reason, when every `gh pr merge` the command
    /// line would execute is aimed at a repository this installation does not
    /// manage; 1 otherwise (no merge, a managed target, or an aim that could
    /// not be worked out).
    GhPrMergeTarget(MergeTargetArgs),
    /// Exit 0, printing the deny reason, when the command line would run an
    /// unbounded `find` from `/` or the home directory; 1 when not.
    DiskWideFind(CommandArgs),
}

#[derive(clap::Args)]
pub(crate) struct CommandArgs {
    /// The Bash command line to analyze.
    #[arg(long, value_name = "CMD")]
    pub command: String,
}

#[derive(clap::Args)]
pub(crate) struct MergeTargetArgs {
    /// The Bash command line to analyze.
    #[arg(long, value_name = "CMD")]
    pub command: String,
    /// The directory the command starts in (default: this process's).
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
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
            Self::GhPrMergeTarget(args) => {
                let cwd = args
                    .cwd
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let targets = crate::write_scope::merge_targets(&args.command, &cwd);
                match unmanaged_reason(&targets) {
                    Some(reason) => {
                        println!("{reason}");
                        0
                    }
                    None => EX_NO,
                }
            }
            Self::DiskWideFind(args) => {
                let home = std::env::var("HOME").ok();
                match disk_wide_find(&args.command, home.as_deref()) {
                    Some(start) => {
                        println!("{}", deny_reason(&start));
                        0
                    }
                    None => EX_NO,
                }
            }
        };
        std::process::exit(code);
    }
}

/// The `loom:gh-pr-merge-unmanaged` deny message (#17950): `Some` only when
/// `targets` has at least one merge and every one of them is aimed at a
/// repository this installation does not manage.
fn unmanaged_reason(targets: &[MergeTarget]) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let mut named: Vec<String> = Vec::with_capacity(targets.len());
    for target in targets {
        let MergeTarget::Unmanaged { nwo, via } = target else {
            return None;
        };
        // One merge seen twice by the lexer names its target once.
        let name = format!("{nwo} ({via})");
        if !named.contains(&name) {
            named.push(name);
        }
    }
    let (list, is) = if let [one] = named.as_slice() {
        (one.clone(), "which is not a repository")
    } else {
        (named.join(", "), "none of them a repository")
    };
    Some(format!(
        "BLOCKED [gh-pr-merge-unmanaged]: this pull-request merge is aimed at {list}, {is} this \
         installation manages (not the origin of a registered workspace or of this Loom \
         checkout). Loom's merge script is no route to it either: it merges only the \
         repository of the checkout it runs in, and only one this installation manages. To \
         merge there, ask the operator, or use a session started in that repository."
    ))
}

/// The `loom:disk-wide-find` deny message.
fn deny_reason(start: &str) -> String {
    format!(
        "BLOCKED [disk-wide-find]: this `find` starts at `{start}` with nothing to bound it, so it \
         walks the whole disk or home directory, competes for disk I/O and often runs into the \
         tool timeout. Search the repository or worktree instead (`find \"$(git rev-parse \
         --show-toplevel)\" -name ...`), or bound the walk with `-maxdepth \
         {MAX_BOUNDED_DEPTH}` or less, or `-prune` the trees you do not need (#17847)."
    )
}
