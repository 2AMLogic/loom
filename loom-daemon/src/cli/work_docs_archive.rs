//! Rollout-safe no-op CLI compatibility stubs for `loom-daemon work-docs` (#18124).
//!
//! `WORK_LOG.md` and `WORK_PLAN.md` rotation and verification are retired with
//! Guide's living-document maintenance. Keeping `work-docs archive|check` and
//! their legacy flags as zero-side-effect no-ops preserves rollout
//! compatibility while un-resynced repositories still carry older prompts.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;

use super::guide_work_plan::RETIRED_NOTICE;

#[derive(Debug, clap::Subcommand)]
pub(crate) enum WorkDocsCommand {
    /// Retired no-op compatibility stub for `work-docs archive`.
    Archive(ArchiveArgs),
    /// Retired no-op compatibility stub for `work-docs check`.
    Check(CheckArgs),
}

#[derive(Debug, clap::Args)]
pub(crate) struct RootArgs {
    /// Legacy directory argument (accepted and ignored).
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub(crate) root: PathBuf,
}

#[derive(Debug, clap::Args)]
pub(crate) struct CheckArgs {
    #[command(flatten)]
    pub(crate) root: RootArgs,

    /// Legacy WORK_PLAN mode flag (accepted and ignored).
    #[arg(long)]
    pub(crate) plan: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ArchiveArgs {
    #[command(flatten)]
    pub(crate) root: RootArgs,

    /// Legacy age cutoff in days (accepted and ignored).
    #[arg(
        long,
        value_name = "N",
        default_value_t = 60,
        allow_hyphen_values = true
    )]
    pub(crate) older_than_days: i64,

    /// Legacy dry-run flag (accepted and ignored).
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Legacy WORK_PLAN mode flag (accepted and ignored).
    #[arg(long)]
    pub(crate) plan: bool,
}

impl WorkDocsCommand {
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
        cmd: WorkDocsCommand,
    }

    #[test]
    fn all_retired_work_docs_subcommands_parse_and_exit_as_zero_side_effect_no_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap();

        let invocations: &[&[&str]] = &[
            &["work-docs", "archive"],
            &[
                "work-docs",
                "archive",
                "--root",
                root,
                "--older-than-days",
                "60",
                "--dry-run",
            ],
            &[
                "work-docs",
                "archive",
                "--root",
                root,
                "--plan",
                "--dry-run",
            ],
            &["work-docs", "check"],
            &["work-docs", "check", "--root", root],
            &["work-docs", "check", "--root", root, "--plan"],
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
