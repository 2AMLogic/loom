//! `loom-daemon branch-update` CLI surface (#10771, #15913). The policy itself
//! lives in [`crate::branch_update`]; this file is only the clap shape.

use std::path::PathBuf;

use anyhow::Result;

/// `loom-daemon branch-update` — how PR branches are brought up to date, and
/// the one verb that does it.
#[derive(clap::Subcommand)]
pub(crate) enum BranchUpdateCommand {
    /// Print `merge` or `rebase`: may this repository's PR branches be
    /// rebased? `merge` = `git merge` the default branch in and push without
    /// force; `rebase` = rebase and push with a pinned lease (#9487).
    /// Precedence: `LOOM_BRANCH_UPDATE_STRATEGY` > `.loom/config.json`
    /// `branchUpdateStrategy` > `auto` (rebase only when the forge reports
    /// `allow_rebase_merge=true`). Anything unknown is `merge`. Always exits 0.
    Strategy(StrategyArgs),

    /// Bring the current branch onto the fetched tip of the PR's base, with
    /// the base check inside the verb (#15913): fetch `refs/heads/<BASE>` from
    /// `origin`, require `--base-sha` (the PR's recorded `baseRefOid`) to be
    /// an ancestor of the fetched tip, and only then merge or rebase onto that
    /// tip. Prints the tip on stdout. Exit 0 applied (or already up to date);
    /// 1 a conflict, the tree left mid-merge / mid-rebase for you to resolve;
    /// 3 the recorded base is not an ancestor of the fetched tip — nothing was
    /// touched; 4 anything else (bad `--base` / `--base-sha`, failed fetch).
    Apply(ApplyArgs),
}

impl BranchUpdateCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            BranchUpdateCommand::Strategy(args) => {
                crate::branch_update::handle_strategy(
                    args.repo_dir.as_deref(),
                    args.repo.as_deref(),
                    !args.no_cache,
                    args.quiet,
                );
                Ok(())
            }
            BranchUpdateCommand::Apply(args) => {
                let mode = match args.mode {
                    ApplyMode::Merge => crate::branch_update::Strategy::Merge,
                    ApplyMode::Rebase => crate::branch_update::Strategy::Rebase,
                };
                let code = crate::branch_update::handle_apply(
                    args.repo_dir.as_deref(),
                    &args.base,
                    &args.base_sha,
                    mode,
                    args.message.as_deref(),
                );
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
        }
    }
}

/// `loom-daemon branch-update strategy [--repo-dir DIR] [--repo OWNER/NAME]
/// [--no-cache] [--quiet]`.
#[derive(clap::Args)]
pub(crate) struct StrategyArgs {
    /// Checkout to answer for (default: the current directory).
    #[arg(long, value_name = "DIR")]
    repo_dir: Option<PathBuf>,

    /// `owner/name` to probe (default: parsed from `origin`'s URL).
    #[arg(long, value_name = "OWNER/NAME")]
    repo: Option<String>,

    /// Re-read the forge even when a recent answer is cached.
    #[arg(long)]
    no_cache: bool,

    /// Do not print the reason on stderr.
    #[arg(long)]
    quiet: bool,
}

/// `loom-daemon branch-update apply --base <BRANCH> --base-sha <SHA> --mode
/// <merge|rebase> [--message <MSG>] [--repo-dir <DIR>]`.
#[derive(clap::Args)]
pub(crate) struct ApplyArgs {
    /// Checkout to update (default: the current directory).
    #[arg(long, value_name = "DIR")]
    repo_dir: Option<PathBuf>,

    /// The PR's base branch, fetched as `refs/heads/<BRANCH>` from `origin`.
    #[arg(long, value_name = "BRANCH")]
    base: String,

    /// The PR's recorded base (`baseRefOid`), a full object id. The fetched
    /// tip must descend from it or nothing is touched (#15878, #15885).
    #[arg(long, value_name = "SHA")]
    base_sha: String,

    /// `merge`: a `--no-ff` merge commit (push plainly afterwards). `rebase`:
    /// replay the branch onto the tip (push a pinned lease afterwards).
    #[arg(long, value_enum, value_name = "MODE")]
    mode: ApplyMode,

    /// The merge commit's message (merge mode only; git's default when
    /// absent).
    #[arg(long, value_name = "MSG")]
    message: Option<String>,
}

/// The `--mode` words; converted to the policy's `Strategy`, which stays free
/// of clap.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ApplyMode {
    Merge,
    Rebase,
}
