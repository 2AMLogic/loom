//! `loom-daemon guards status` (Issue #10434): effective guard configuration
//! with its source, hook wiring, decision-log summary, and misconfiguration
//! warnings. Argument parsing and rendering only; the logic is
//! [`crate::guards_status`]. Always exits 0 (it is a diagnostic).
//!
//! `guards verdict` (epic #17177) journals one `guard.verdict` span for the
//! generic guard's ask/deny; the logic is [`crate::guard_verdict`].

use std::path::PathBuf;

use anyhow::Result;

use crate::guards_status::{self, Inputs, DEFAULT_ASK_THRESHOLD};

#[derive(clap::Subcommand)]
pub enum GuardsCommand {
    /// Show every guard category's effective value and source (env, config or
    /// default), hook wiring in repo and `~/.claude` settings, a per-rule
    /// ask/deny summary of the decision log, and warnings for known
    /// misconfigurations.
    Status(StatusArgs),
    /// The `loom:remote-fleet-exec` hook classifier (#11568): exit 1 and print
    /// `ASK [remote-fleet-exec]: …` when the command runs a destructive (or
    /// unresolvable) remote payload on, or pushes files onto, a fleet host;
    /// exit 0 otherwise, or when `guards.remoteFleetExec=false`.
    RemoteExec(RemoteExecArgs),
    /// Record one ask or deny from the generic destructive-command guard as a
    /// `guard.verdict` span (epic #17177). Reads the command on stdin (hashed,
    /// never stored) and appends the span to the execution's trace journal
    /// (`LOOM_TRACE_CONTEXT_FILE` + `LOOM_TRACEPARENT`). Silent, and always
    /// exits 0: with no traced execution it records nothing.
    Verdict(VerdictArgs),
}

#[derive(clap::Args)]
pub struct VerdictArgs {
    /// The guard's decision.
    #[arg(long, value_enum)]
    verdict: crate::guard_verdict::Verdict,

    /// The guard's rule tag (the second argument of its deny/ask helper).
    #[arg(
        long,
        value_name = "TAG",
        default_value = "",
        allow_hyphen_values = true
    )]
    rule: String,
}

#[derive(clap::Args)]
pub struct RemoteExecArgs {
    /// The Bash command to classify (as the hook masked it).
    #[arg(long, value_name = "COMMAND")]
    for_command: String,

    /// The tool call's working directory: relative script paths resolve
    /// here, and config is read from here. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct StatusArgs {
    /// Repository root. Defaults to the Git root of the current directory,
    /// or the current directory outside a worktree.
    #[arg(long, value_name = "PATH")]
    repo: Option<PathBuf>,

    /// Emit the report as JSON.
    #[arg(long)]
    json: bool,

    /// Asks within 7 days before suggesting the toggle.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_ASK_THRESHOLD)]
    ask_threshold: usize,
}

impl GuardsCommand {
    pub fn run(self) -> Result<()> {
        match self {
            GuardsCommand::Status(args) => args.run(),
            GuardsCommand::Verdict(args) => {
                crate::guard_verdict::record_process(args.verdict, &args.rule);
                Ok(())
            }
            GuardsCommand::RemoteExec(args) => {
                let cwd = args
                    .cwd
                    .filter(|p| p.is_dir())
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                if let Some(reason) =
                    crate::remote_fleet_exec::check_process(&args.for_command, &cwd)
                {
                    println!("{reason}");
                    std::process::exit(1);
                }
                Ok(())
            }
        }
    }
}

impl StatusArgs {
    fn run(self) -> Result<()> {
        let directory = self
            .repo
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let inputs = Inputs {
            git_root: crate::session_scratch::repo_root_for(&directory),
            directory,
            home: std::env::var_os("HOME").map(PathBuf::from),
            now: chrono::Utc::now(),
            ask_threshold: self.ask_threshold,
            log_path: std::env::var_os("LOOM_GUARD_DECISION_LOG_FILE").map(PathBuf::from),
            inherited_scratch_root: std::env::var_os(crate::session_scratch::ROOT_ENV),
            scratch_free_gb: None,
        };
        let report = guards_status::collect(&inputs);
        if self.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", guards_status::render(&report));
        }
        Ok(())
    }
}
