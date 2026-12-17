//! `loom-daemon guards status` (Issue #10434): effective guard configuration
//! with its source, hook wiring, decision-log summary, and misconfiguration
//! warnings. Argument parsing and rendering only; the logic is
//! [`crate::guards_status`]. Always exits 0 (it is a diagnostic).
//!
//! `guards verdict` (epic #17177) journals one `guard.verdict` span for the
//! generic guard's ask/deny; the logic is [`crate::guard_verdict`].

use std::{io, path::PathBuf};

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
    /// Read a complete Cargo TOML document on stdin. Print its
    /// build.target-dir value when set. Used by the vendored guard.
    CargoTargetDir,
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
            GuardsCommand::CargoTargetDir => {
                if let Some(target) = cargo_target_dir(&io::read_to_string(io::stdin().lock())?)? {
                    println!("{target}");
                }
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

fn cargo_target_dir(config: &str) -> Result<Option<String>> {
    let config: toml::Table = config
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid Cargo TOML"))?;
    let Some(target) = config
        .get("build")
        .and_then(|build| build.get("target-dir"))
    else {
        return Ok(None);
    };
    let target = target
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Cargo build.target-dir must be a string"))?;
    anyhow::ensure!(
        !target.contains(['\0', '\n', '\r', '\x1f']),
        "Cargo build.target-dir cannot be passed to the guard's path scan"
    );
    Ok(Some(if target.is_empty() { "." } else { target }.to_owned()))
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

#[cfg(test)]
mod tests {
    use super::cargo_target_dir;

    #[test]
    fn cargo_target_dir_reads_toml_keys_and_values() {
        for config in [
            "[build]\ntarget-dir = 'some path'",
            "[\"build\"]\n\"target-dir\" = 'some path'",
            "'build'.\"target-dir\" = 'some path'",
            r#"build = { "target\u002ddir" = "some\u0020path" }"#,
        ] {
            assert_eq!(cargo_target_dir(config).unwrap().as_deref(), Some("some path"));
        }
        assert_eq!(cargo_target_dir("[alias]\ntarget-dir = 'elsewhere'").unwrap(), None);
        assert_eq!(
            cargo_target_dir("build.target-dir = ''")
                .unwrap()
                .as_deref(),
            Some(".")
        );
        assert!(cargo_target_dir("build.target-dir = 10").is_err());
        assert!(cargo_target_dir("build.target-dir = '").is_err());
    }
}
