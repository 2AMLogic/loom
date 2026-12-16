//! Qualification only. Even an authenticated, matching record cannot construct
//! an admission context or reach an adapter. See guardrail-parity-codex.md.
use std::ffi::OsStr;

use super::{LaunchError, LaunchStage, WorkerArgs};

pub(super) fn qualify(mode: &OsStr, args: &WorkerArgs) -> LaunchError {
    // stage-entry supplies one literal prompt and optionally the runner's
    // headless permission flag. No profile, config or trailing CLI overrides.
    let stage_args = matches!(args.args.as_slice(), [flag, prompt, rest @ ..]
        if (flag == "-p" || flag == "--prompt") && !prompt.is_empty()
            && (rest.is_empty() || matches!(rest, [last] if last == "--dangerously-skip-permissions")));
    let reason = if mode != "qualify-v1" {
        "unsupported replay mode"
    } else if !stage_args {
        "unsupported replay worker arguments"
    } else {
        check(args)
            .err()
            .unwrap_or("launch record verified; replay admission is pending")
    };
    LaunchError::config(format!("replay qualification: {reason}"))
        .with_stage(LaunchStage::Containment)
}

#[cfg(not(target_os = "linux"))]
fn check(_: &WorkerArgs) -> Result<(), &'static str> {
    Err("Linux confinement required")
}

#[cfg(target_os = "linux")]
use linux::check;

#[cfg(target_os = "linux")]
mod linux;
