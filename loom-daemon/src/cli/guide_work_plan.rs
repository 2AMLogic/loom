//! Rollout-safe no-op CLI compatibility stubs for `loom-daemon guide` (#18124).
//!
//! `WORK_LOG.md` and `WORK_PLAN.md` living-document maintenance is retired,
//! but `loom-daemon` auto-updates across fleet hosts before every consumer
//! repository merges a Loom resync PR. Keeping the `guide` subcommands and
//! flags as zero-side-effect no-ops prevents un-resynced repositories whose
//! installed Guide prompt still invokes `loom-daemon guide ...` from failing
//! with clap exit code 2 (`unrecognized subcommand`).

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::Result;

/// Concise retirement notice printed by every retired living-docs subcommand.
pub(crate) const RETIRED_NOTICE: &str =
    "guide: WORK_LOG.md and WORK_PLAN.md maintenance is retired; skipping (no-op)";

#[derive(Debug, clap::Subcommand)]
pub(crate) enum GuideCommand {
    /// Retired no-op compatibility stub for `guide work-plan-receipt`.
    #[command(subcommand)]
    WorkPlanReceipt(WorkPlanReceiptCommand),
    /// Retired no-op compatibility stub for `guide work-plan-region`.
    WorkPlanRegion(DocsWorktreeArgs),
    /// Retired no-op compatibility stub for `guide work-plan-splice`.
    WorkPlanSplice(WorkPlanSpliceArgs),
    /// Retired no-op compatibility stub for `guide create-docs-pr`.
    CreateDocsPr(DocsWorktreeArgs),
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum WorkPlanReceiptCommand {
    /// Retired no-op compatibility stub for `guide work-plan-receipt record`.
    Record(RecordArgs),
    /// Retired no-op compatibility stub for `guide work-plan-receipt reset`.
    Reset(DocsWorktreeArgs),
    /// Retired no-op compatibility stub for `guide work-plan-receipt read`.
    Read(ReadArgs),
}

#[derive(Debug, clap::Args)]
pub(crate) struct DocsWorktreeArgs {
    /// Legacy docs worktree path (accepted and ignored).
    #[arg(long, value_name = "DIR")]
    pub(crate) docs_worktree: PathBuf,
}

#[derive(Debug, clap::Args)]
pub(crate) struct RecordArgs {
    #[command(flatten)]
    pub(crate) wt: DocsWorktreeArgs,

    /// Legacy outcome classification (accepted and ignored).
    #[arg(long, value_name = "TEXT")]
    pub(crate) outcome: String,

    /// Legacy render hash (accepted and ignored).
    #[arg(long, value_name = "HEX", default_value_t)]
    pub(crate) render_hash: String,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ReadArgs {
    #[command(flatten)]
    pub(crate) wt: DocsWorktreeArgs,

    /// Legacy receipt field name (accepted and ignored).
    #[arg(long, value_name = "NAME")]
    pub(crate) field: String,
}

#[derive(Debug, clap::Args)]
pub(crate) struct WorkPlanSpliceArgs {
    #[command(flatten)]
    pub(crate) wt: DocsWorktreeArgs,

    /// Return `current` so older prompts skip writing the plan.
    #[arg(long)]
    pub(crate) if_changed: bool,

    /// Legacy preview flag (accepted and ignored).
    #[arg(long)]
    pub(crate) check: bool,
}

impl GuideCommand {
    pub(crate) fn run(self) -> Result<()> {
        writeln!(io::stderr().lock(), "{RETIRED_NOTICE}")?;
        if let Self::WorkPlanSplice(args) = self {
            // Older prompts pipe the whole plan under Bash pipefail. Closing
            // early can give the producer SIGPIPE even though we exit zero.
            let stdin = io::stdin();
            if !stdin.is_terminal() {
                io::copy(&mut stdin.lock(), &mut io::sink())?;
            }
            // Both preview and apply treat anything else as a change.
            if args.if_changed {
                writeln!(io::stdout().lock(), "current")?;
            }
        }
        Ok(())
    }
}
