//! Rollout-safe no-op CLI compatibility stubs for `loom-daemon guide` (#18124).
//!
//! `WORK_LOG.md` and `WORK_PLAN.md` living-document maintenance is retired,
//! but `loom-daemon` auto-updates across fleet hosts before every consumer
//! repository merges a Loom resync PR. Keeping the `guide` subcommands and
//! flags as zero-side-effect no-ops prevents un-resynced repositories whose
//! installed Guide prompt still invokes `loom-daemon guide ...` from failing
//! with clap exit code 2 (`unrecognized subcommand`).

use std::io::Write;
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

    /// Legacy conditional-splice flag (accepted and ignored).
    #[arg(long)]
    pub(crate) if_changed: bool,

    /// Legacy preview flag (accepted and ignored).
    #[arg(long)]
    pub(crate) check: bool,
}

impl GuideCommand {
    pub(crate) fn run(self) -> Result<()> {
        self.run_with_writer(&mut std::io::stdout().lock())
    }

    fn run_with_writer(self, out: &mut impl Write) -> Result<()> {
        let _ = self;
        writeln!(out, "{RETIRED_NOTICE}")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        cmd: GuideCommand,
    }

    #[test]
    fn all_retired_guide_subcommands_parse_and_exit_as_zero_side_effect_no_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().to_str().unwrap();

        let invocations: &[&[&str]] = &[
            &["guide", "work-plan-region", "--docs-worktree", wt],
            &[
                "guide",
                "work-plan-receipt",
                "record",
                "--docs-worktree",
                wt,
                "--outcome",
                "current",
                "--render-hash",
                "0123456789ab",
            ],
            &[
                "guide",
                "work-plan-receipt",
                "record",
                "--docs-worktree",
                wt,
                "--outcome",
                "current",
            ],
            &["guide", "work-plan-receipt", "reset", "--docs-worktree", wt],
            &[
                "guide",
                "work-plan-receipt",
                "read",
                "--docs-worktree",
                wt,
                "--field",
                "receipt",
            ],
            &["guide", "work-plan-splice", "--docs-worktree", wt],
            &[
                "guide",
                "work-plan-splice",
                "--docs-worktree",
                wt,
                "--if-changed",
            ],
            &[
                "guide",
                "work-plan-splice",
                "--docs-worktree",
                wt,
                "--if-changed",
                "--check",
            ],
            &["guide", "create-docs-pr", "--docs-worktree", wt],
        ];

        for argv in invocations {
            let parsed = Harness::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            let mut out = Vec::new();
            parsed.cmd.run_with_writer(&mut out).unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("{RETIRED_NOTICE}\n"),
                "unexpected notice for {argv:?}"
            );
            assert_eq!(
                std::fs::read_dir(tmp.path()).unwrap().count(),
                0,
                "retired no-op touched disk for {argv:?}"
            );
        }
    }
}
