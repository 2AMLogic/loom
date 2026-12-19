//! `loom-daemon pi-usage` (Issue #8594, the Pi half) — per-model token usage
//! read back out of the Pi `--mode json` event stream a launch's own log
//! captured.
//!
//! # Why this exists
//!
//! The Pi sibling of `opencode-usage` / `codex-usage`, with the same two jobs:
//!
//! 1. **Backfill.** A Pi sweep or role tick that ran before this reader landed
//!    published labels but no `tokens_by_model`. Its log still holds the
//!    stream, so this gets the numbers out — a table, or `--json`.
//! 2. **Verification.** It calls the same [`crate::pi_usage`] functions
//!    the sweep and role-tick journals do, against the same log, so running it
//!    after a Pi sweep shows exactly what that sweep's `tokens_by_model`
//!    carries — how #8594's "matches the numbers in Pi's own stream for that
//!    launch" criterion is checked by hand.
//!
//! Read-only: the reader opens nothing but a `.loom/logs/sweep-issue-<N>.log`,
//! `role-<role>.log` or `step-<role>-<item>.log` (its single open is gated on
//! [`crate::pi_usage::is_launch_log_path`]), so Pi's agent directory and
//! its auth store are unreachable from here. This command adds no read of its
//! own.
//!
//! # Which log
//!
//! `--issue <N>` reads `sweep-issue-<N>.log` and `--role <ROLE>` alone reads
//! the role-tick `role-<ROLE>.log`. `--role <ROLE> --step <ITEM>` reads
//! `step-<ROLE>-<ITEM>.log` ([`crate::launch_record::step_log_path`]) — the log
//! every daemon-dispatched role session writes (#11898), so the gate's newest
//! accepted shape has a hand-verification path too (#16265). A step log is
//! named by a [`crate::step_role::StepRole`], so with `--step` the `--role`
//! value is parsed as one (`curator`, `champion_promote`, `builder`, `judge`,
//! `doctor`, `champion_merge`); alone it stays any role name.
//!
//! `--messages` lists each contributing assistant message with the **exact**
//! Pi session id it belonged to (the stream's `session` header) — the precise
//! attribution #8507's design note deferred.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::pi_usage::{self, PiMessageUsage};

/// `loom-daemon pi-usage` arguments.
#[derive(clap::Args)]
pub(crate) struct PiUsageArgs {
    /// Workspace root whose `.loom/logs/` holds the launch log. Defaults to
    /// the current directory.
    #[arg(long, value_name = "PATH")]
    pub directory: Option<PathBuf>,

    /// Read this issue's sweep log (`sweep-issue-<N>.log`) — the log a sweep's
    /// own `tokens_by_model` is read from.
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "role",
        required_unless_present_any = ["role", "step"]
    )]
    pub issue: Option<u32>,

    /// Read this role's tick log (`role-<ROLE>.log`) instead; with `--step`,
    /// the step role the step log is named by.
    #[arg(long, value_name = "ROLE")]
    pub role: Option<String>,

    /// Read a step's log (`step-<ROLE>-<ITEM>.log`, the log every
    /// daemon-dispatched role session writes, #11898). `--role` then names the
    /// step role: `curator`, `champion_promote`, `builder`, `judge`, `doctor`
    /// or `champion_merge`.
    #[arg(long, value_name = "ITEM", requires = "role", conflicts_with = "issue")]
    pub step: Option<u32>,

    /// Only include messages since this point: `7d`, `36h`, `90m`, `2w`, or an
    /// absolute `YYYY-MM-DD` (00:00 UTC).
    #[arg(long, value_name = "SPEC", default_value = "30d")]
    pub since: String,

    /// Only include messages before this RFC3339 instant (default: now).
    #[arg(long, value_name = "RFC3339")]
    pub until: Option<String>,

    /// Ignore the window entirely and report every message in the log.
    #[arg(long, conflicts_with_all = ["since", "until"])]
    pub all_time: bool,

    /// List each contributing assistant message, not just per-model totals.
    #[arg(long)]
    pub messages: bool,

    /// Emit machine-readable JSON instead of the human-readable table.
    #[arg(long)]
    pub json: bool,
}

impl PiUsageArgs {
    /// # Errors
    /// Propagates an invalid `--since`/`--until`, or a current-directory
    /// lookup failure when `--directory` was not given.
    pub(crate) fn run(self) -> Result<()> {
        let window =
            super::usage_window::resolve(&self.since, self.until.as_deref(), self.all_time)?;
        let log = self.log_path()?;
        let messages = pi_usage::messages_in_log(&log, window);
        let readable = messages.is_some();
        let messages = messages.unwrap_or_default();
        let totals = pi_usage::fold_messages(messages.clone()).unwrap_or_default();

        if self.json {
            println!(
                "{}",
                serde_json::json!({
                    "log": log,
                    "log_readable": readable,
                    "window": window.map(|(s, e)| serde_json::json!({
                        "since": s.to_rfc3339(),
                        "until": e.to_rfc3339(),
                    })),
                    "tokens_by_model": totals,
                    "messages": messages.iter().map(message_json).collect::<Vec<_>>(),
                })
            );
            return Ok(());
        }

        println!("Launch log: {}", log.display());
        if !readable {
            println!("\nLog not found or not readable.");
            return Ok(());
        }
        match window {
            Some((since, until)) => println!("Window: {since} .. {until}"),
            None => println!("Window: all time"),
        }
        if totals.is_empty() {
            println!("\nNo attributable Pi usage found.");
            return Ok(());
        }
        println!(
            "\n{:<34} {:>12} {:>12} {:>12} {:>12}",
            "MODEL", "INPUT", "OUTPUT", "CACHE READ", "CACHE WRITE"
        );
        for row in &totals {
            println!(
                "{:<34} {:>12} {:>12} {:>12} {:>12}",
                row.model,
                row.input,
                row.output,
                row.cache_read,
                row.cache_write_5m + row.cache_write_1h
            );
        }
        if self.messages {
            println!(
                "\n{:<30} {:<24} {:<38} {:>10} {:>10}",
                "AT", "MODEL", "SESSION", "INPUT", "OUTPUT"
            );
            for m in &messages {
                println!(
                    "{:<30} {:<24} {:<38} {:>10} {:>10}",
                    m.at.to_rfc3339(),
                    m.model,
                    m.session_id.as_deref().unwrap_or("-"),
                    m.input,
                    m.output
                );
            }
        }
        Ok(())
    }

    fn log_path(&self) -> Result<PathBuf> {
        let root = match &self.directory {
            Some(dir) => dir.clone(),
            None => std::env::current_dir().context("resolving the current directory")?,
        };
        Ok(match (&self.role, self.step) {
            (Some(role), Some(item)) => {
                crate::launch_record::step_log_path(&root, item, step_role(role)?)
            }
            (Some(role), None) => {
                crate::role_runner::role_log_path(&root.join(".loom").join("logs"), role)
            }
            (None, _) => match self.issue {
                Some(issue) => crate::launch_record::sweep_log_path(&root, issue),
                None => {
                    anyhow::bail!("pass --issue <N>, --role <ROLE>, or --role <ROLE> --step <ITEM>")
                }
            },
        })
    }
}

/// `--role` as the [`StepRole`] a step log is named by. Alone, `--role` is any
/// role name (the role-tick log); with `--step` it must be one a step runs as,
/// and the error names them all — a Champion step is `champion_promote` or
/// `champion_merge`, never `champion`.
fn step_role(role: &str) -> Result<crate::step_role::StepRole> {
    use crate::step_role::StepRole;

    let valid = StepRole::ALL.map(StepRole::as_str).join(", ");
    role.parse()
        .map_err(|e| anyhow::anyhow!("{e}: with --step, --role must be one of: {valid}"))
}

/// One message row's JSON form. Spelled out rather than derived so the wire
/// shape is reviewable here and cannot silently grow a field.
fn message_json(m: &PiMessageUsage) -> serde_json::Value {
    serde_json::json!({
        "at": m.at.to_rfc3339(),
        "session_id": m.session_id,
        "cwd": m.cwd,
        "model": m.model,
        "provider": m.provider,
        "input": m.input,
        "output": m.output,
        "reasoning": m.reasoning,
        "cache_read": m.cache_read,
        "cache_write": m.cache_write,
        "cache_write_1h": m.cache_write_1h,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::cli::whole_cli_parse::try_parse_cli;
    use crate::pi_usage::{self, is_launch_log_path};
    use crate::step_role::StepRole;
    use crate::{launch_record, role_runner};

    /// `loom-daemon pi-usage <args..>` through the whole `Cli`, as the binary
    /// parses it, down to the [`PiUsageArgs`].
    fn parse(args: &[&str]) -> Result<PiUsageArgs, clap::Error> {
        Ok(match try_parse_cli(args)?.command {
            Some(crate::cli::Commands::Telemetry(
                super::super::telemetry::TelemetryCommand::PiUsage(a),
            )) => a,
            _ => panic!("pi-usage did not dispatch through the flattened Telemetry variant"),
        })
    }

    fn parse_err(args: &[&str]) -> clap::Error {
        match parse(args) {
            Ok(_) => panic!("{args:?} should not parse"),
            Err(err) => err,
        }
    }

    /// One assistant `message_end` with usage — the only event counted.
    const MESSAGE_END: &str = r#"{"type":"message_end","message":{"role":"assistant","model":"m","usage":{"input":1,"output":1},"timestamp":1}}"#;

    #[test]
    fn issue_form_still_reads_the_sweep_log() {
        let root = tempfile::tempdir().unwrap();
        let mut a = parse(&["loom-daemon", "pi-usage", "--issue", "42"]).unwrap();
        assert_eq!(a.issue, Some(42));
        assert!(a.role.is_none() && a.step.is_none());
        a.directory = Some(root.path().to_path_buf());
        assert_eq!(a.log_path().unwrap(), launch_record::sweep_log_path(root.path(), 42));
    }

    #[test]
    fn role_alone_still_reads_the_role_tick_log() {
        let root = tempfile::tempdir().unwrap();
        // Any role name: the role-tick log is not named by a `StepRole`.
        let mut a = parse(&["loom-daemon", "pi-usage", "--role", "champion"]).unwrap();
        assert!(a.step.is_none() && a.issue.is_none());
        a.directory = Some(root.path().to_path_buf());
        assert_eq!(
            a.log_path().unwrap(),
            role_runner::role_log_path(&root.path().join(".loom").join("logs"), "champion")
        );
    }

    #[test]
    fn role_with_step_reads_the_step_log() {
        let root = tempfile::tempdir().unwrap();
        let mut a = parse(&[
            "loom-daemon",
            "pi-usage",
            "--role",
            "builder",
            "--step",
            "16164",
        ])
        .unwrap();
        assert_eq!(a.step, Some(16164));
        assert_eq!(a.role.as_deref(), Some("builder"));
        assert!(a.issue.is_none());
        a.directory = Some(root.path().to_path_buf());
        let log = a.log_path().unwrap();
        assert_eq!(log, launch_record::step_log_path(root.path(), 16164, StepRole::Builder));
        assert_eq!(log.file_name().and_then(|n| n.to_str()), Some("step-builder-16164.log"));
        // The gate admits exactly what the CLI produces (#16265: it accepted
        // this shape, but the CLI could not produce it).
        assert!(is_launch_log_path(&log));
        // Missing: "not readable", never a table. Present: the real reader
        // reads it through the same gate.
        assert_eq!(pi_usage::messages_in_log(&log, None), None);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, MESSAGE_END).unwrap();
        let messages = pi_usage::messages_in_log(&log, None).expect("readable");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model, "m");
    }

    #[test]
    fn champion_step_roles_name_their_own_logs() {
        let root = tempfile::tempdir().unwrap();
        for (role, step_role) in [
            ("champion_promote", StepRole::ChampionPromote),
            ("champion_merge", StepRole::ChampionMerge),
        ] {
            let mut a = parse(&["loom-daemon", "pi-usage", "--role", role, "--step", "7"]).unwrap();
            a.directory = Some(root.path().to_path_buf());
            assert_eq!(
                a.log_path().unwrap(),
                launch_record::step_log_path(root.path(), 7, step_role)
            );
        }
    }

    #[test]
    fn step_requires_role() {
        let err = parse_err(&["loom-daemon", "pi-usage", "--step", "7"]);
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        let rendered = err.to_string();
        assert!(rendered.contains("--role <ROLE>"), "{rendered}");
        assert!(!rendered.contains("--issue"), "{rendered}");
    }

    #[test]
    fn step_conflicts_with_issue() {
        for argv in [
            vec!["loom-daemon", "pi-usage", "--issue", "5", "--step", "7"],
            vec![
                "loom-daemon",
                "pi-usage",
                "--issue",
                "5",
                "--role",
                "builder",
                "--step",
                "7",
            ],
        ] {
            let err = parse_err(&argv);
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{argv:?}");
        }
    }

    #[test]
    fn some_log_form_is_still_required() {
        assert_eq!(
            parse_err(&["loom-daemon", "pi-usage"]).kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn invalid_step_role_names_every_valid_role() {
        let root = tempfile::tempdir().unwrap();
        // `--role` stays a free string at parse time; the step-form check is
        // at `log_path()`, and its error lists every role a step runs as.
        let mut a = parse(&[
            "loom-daemon",
            "pi-usage",
            "--role",
            "champion",
            "--step",
            "7",
        ])
        .unwrap();
        a.directory = Some(root.path().to_path_buf());
        let err = a
            .log_path()
            .expect_err("`champion` is not a step role")
            .to_string();
        assert!(err.contains("unknown step role `champion`"), "{err}");
        for role in StepRole::ALL {
            assert!(err.contains(role.as_str()), "{role} missing from: {err}");
        }
    }
}
