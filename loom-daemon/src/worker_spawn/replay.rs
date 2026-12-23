//! Explicit, fail-closed replay boundary for 2am restricted stages.
//!
//! `LOOM_2AM_REPLAY=qualify-v1` verifies the signed per-job launch record and
//! always exits 78 before normal selection or adapter execution.
//! `LOOM_2AM_REPLAY=admit-v1` verifies the same record and returns a
//! [`ReplayProof`] that can satisfy `worktreeIsolation` for the bound Codex
//! role, then re-verifies every binding against the `Command` about to be
//! exec'd. See `defaults/docs/guardrail-parity-codex.md`.
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use crate::runtime_admission::ExecutionProvenance;

use super::{LaunchError, LaunchStage, WorkerArgs};

/// Proof that this process is an authenticated, confined 2am replay launch.
/// Deliberately neither `Clone` nor constructible outside this module.
pub struct ReplayProof {
    #[cfg(target_os = "linux")]
    inner: linux::Launch,
    #[cfg(not(target_os = "linux"))]
    _private: (),
}

impl std::fmt::Debug for ReplayProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayProof").finish_non_exhaustive()
    }
}

impl ReplayProof {
    #[cfg(target_os = "linux")]
    pub(crate) fn account(&self) -> &str {
        self.inner.account()
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn account(&self) -> &str {
        unreachable!("ReplayProof cannot be constructed outside Linux")
    }

    #[cfg(target_os = "linux")]
    pub(super) fn workspace(&self) -> &Path {
        self.inner.workspace()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn workspace(&self) -> &Path {
        unreachable!("ReplayProof cannot be constructed outside Linux")
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn satisfies(&self, runtime: &str, role: &str) -> bool {
        self.inner.satisfies(runtime, role)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn satisfies(&self, _runtime: &str, _role: &str) -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn provenance(
        &self,
        satisfied: Vec<String>,
        native: BTreeMap<String, String>,
    ) -> ExecutionProvenance {
        self.inner.provenance(satisfied, native)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn provenance(
        &self,
        _satisfied: Vec<String>,
        _native: BTreeMap<String, String>,
    ) -> ExecutionProvenance {
        unreachable!("ReplayProof cannot be constructed outside Linux")
    }

    /// Re-verify every bound input against the `Command` about to be exec'd.
    #[cfg(target_os = "linux")]
    pub(super) fn hold(&self, command: &mut Command) -> Result<(), LaunchError> {
        self.inner.hold(command).map_err(|reason| {
            LaunchError::config(format!("replay admission: {reason}"))
                .with_stage(LaunchStage::Containment)
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn hold(&self, _command: &mut Command) -> Result<(), LaunchError> {
        Err(LaunchError::config("replay admission: Linux confinement required")
            .with_stage(LaunchStage::Containment))
    }
}

fn valid_stage_args(args: &WorkerArgs) -> bool {
    // stage-entry supplies one literal prompt and optionally the runner's
    // headless permission flag. No profile, config or trailing CLI overrides.
    matches!(args.args.as_slice(), [flag, prompt, rest @ ..]
        if (flag == "-p" || flag == "--prompt") && !prompt.is_empty()
            && (rest.is_empty() || matches!(rest, [last] if last == "--dangerously-skip-permissions")))
}

pub(super) fn enter(mode: &OsStr, args: &WorkerArgs) -> Result<ReplayProof, LaunchError> {
    if mode == "qualify-v1" {
        let reason = if !valid_stage_args(args) {
            "unsupported replay worker arguments"
        } else {
            check(args)
                .err()
                .unwrap_or("launch record verified; replay admission is pending")
        };
        return Err(LaunchError::config(format!("replay qualification: {reason}"))
            .with_stage(LaunchStage::Containment));
    }
    if mode != "admit-v1" {
        return Err(LaunchError::config("replay qualification: unsupported replay mode")
            .with_stage(LaunchStage::Containment));
    }
    if !valid_stage_args(args) {
        return Err(LaunchError::config("replay admission: unsupported replay worker arguments")
            .with_stage(LaunchStage::Containment));
    }
    admit(args).map_err(|reason| {
        LaunchError::config(format!("replay admission: {reason}"))
            .with_stage(LaunchStage::Containment)
    })
}

/// Verify the signed replay launch record and immutable profile controls for
/// `codex-hooks verify --allow-sealed` under `LOOM_2AM_REPLAY=admit-v1`.
#[cfg(target_os = "linux")]
pub(crate) fn verify_for_hooks(
    codex_home: &Path,
    launch_dir: &Path,
) -> Result<String, &'static str> {
    linux::verify_for_hooks(codex_home, launch_dir)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_for_hooks(
    _codex_home: &Path,
    _launch_dir: &Path,
) -> Result<String, &'static str> {
    Err("Linux confinement required")
}

#[cfg(not(target_os = "linux"))]
fn check(_: &WorkerArgs) -> Result<(), &'static str> {
    Err("Linux confinement required")
}

#[cfg(not(target_os = "linux"))]
fn admit(_: &WorkerArgs) -> Result<ReplayProof, &'static str> {
    Err("Linux confinement required")
}

#[cfg(target_os = "linux")]
fn check(args: &WorkerArgs) -> Result<(), &'static str> {
    linux::check(args)
}

#[cfg(target_os = "linux")]
fn admit(args: &WorkerArgs) -> Result<ReplayProof, &'static str> {
    linux::launch(args, true).map(|inner| ReplayProof { inner })
}

#[cfg(target_os = "linux")]
mod linux;
