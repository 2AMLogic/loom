//! Bind mounts for the ephemeral Claude adapter. The launcher renders these
//! as Docker argv and step admission resolves files through the same binds.

use crate::forge_call_stats::agent;
use crate::step_role::StepRole;
use crate::worktree_ops::cargo_target::{
    cargo_metadata_target_directory, provision::planned_spawn_target_dir, resolve_target_dir_with,
};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(crate) struct Bind {
    pub source: PathBuf,
    pub destination: PathBuf,
    read_only: bool,
}

impl Bind {
    fn parity(path: PathBuf, read_only: bool) -> Self {
        Self {
            destination: path.clone(),
            source: path,
            read_only,
        }
    }

    fn volume_arg(&self) -> OsString {
        let mut arg = self.source.as_os_str().to_owned();
        arg.push(":");
        arg.push(&self.destination);
        if self.read_only {
            arg.push(":ro");
        }
        arg
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn config_home(workspace: &Path) -> PathBuf {
    env_path("CLAUDE_CONFIG_DIR").map_or_else(
        || {
            env_path("HOME")
                .unwrap_or_else(|| PathBuf::from("/home/loom"))
                .join(".claude")
        },
        |home| workspace.join(home),
    )
}

pub(crate) fn credential_proxy_enabled(workspace: &Path) -> bool {
    let enabled = |value: &str| matches!(value, "1" | "true" | "yes");
    if let Ok(value) = std::env::var("LOOM_SWEEP_CREDENTIAL_PROXY") {
        if !value.is_empty() {
            return enabled(&value);
        }
    }
    let config = crate::config_resolver::resolve_effective_config(workspace);
    match crate::config_resolver::get_path(&config, "runtimes.containment.claudeCredentialProxy") {
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::String(value)) => enabled(value),
        _ => false,
    }
}

pub(crate) struct Mounts {
    pub binds: Vec<Bind>,
    cargo_target: Option<PathBuf>,
}

impl Mounts {
    fn resolve(
        workspace: &Path,
        credential_proxy: bool,
        cargo_target: Option<PathBuf>,
        sink_mount: fn(&Path) -> Option<(PathBuf, PathBuf)>,
    ) -> Self {
        let mut binds = vec![Bind::parity(workspace.to_path_buf(), false)];
        let home = env_path("HOME");
        let tokens = env_path("LOOM_SHARED_TOKENS_DIR").unwrap_or_else(|| {
            home.as_deref()
                .unwrap_or(Path::new("/"))
                .join(".loom/tokens")
        });
        if !credential_proxy && tokens.is_dir() && !under(&tokens, workspace) {
            binds.push(Bind::parity(tokens, true));
        }
        if let Some(gh) = home.as_ref().map(|home| home.join(".config/gh")) {
            let token_set = |key| std::env::var_os(key).is_some_and(|value| !value.is_empty());
            if !token_set("GH_TOKEN") && !token_set("GITHUB_TOKEN") && gh.is_dir() {
                binds.push(Bind::parity(gh, true));
            }
        }
        if let Some(gateway) = env_path(crate::forge_gateway::DIR_ENV) {
            if gateway.ends_with(".loom/gh-config-gateway")
                && gateway.is_dir()
                && !gateway.is_symlink()
            {
                binds.push(Bind::parity(gateway, true));
            }
        }
        if let Some(sink) =
            env_path(agent::SINK_DIR_ENV).filter(|dir| agent::is_mountable_sink(dir))
        {
            if let Some((source, destination)) = sink_mount(&sink) {
                binds.push(Bind {
                    source,
                    destination,
                    read_only: false,
                });
            }
        }
        if let Some(git) = home
            .map(|home| home.join(".gitconfig"))
            .filter(|git| git.is_file())
        {
            binds.push(Bind::parity(git, true));
        }
        if let Some(target) = cargo_target.as_ref().filter(|path| !under(path, workspace)) {
            binds.push(Bind::parity(target.clone(), false));
        }
        Self {
            binds,
            cargo_target,
        }
    }

    pub(crate) fn for_step(
        workspace: &Path,
        worker_step: Option<(u32, StepRole)>,
        credential_proxy: bool,
    ) -> Self {
        let ambient = env_path("CARGO_TARGET_DIR");
        let target = worker_step
            .and_then(|(item, role)| worker_cargo_target(workspace, item, role, ambient.as_deref()))
            .or_else(|| cargo_target(workspace, ambient.as_deref()));
        Self::resolve(workspace, credential_proxy, target, agent::planned_container_mount)
    }
}

fn worker_cargo_target(
    workspace: &Path,
    item: u32,
    role: StepRole,
    ambient: Option<&Path>,
) -> Option<PathBuf> {
    let claim = (role == StepRole::Builder).then(|| item.to_string());
    if let Some(target) = planned_spawn_target_dir(workspace, claim.as_deref()) {
        return Some(target);
    }
    let planned = std::env::var(crate::run_target_dir::RUN_TARGET_DIR_ENV).ok();
    // An unplanned run gets a directory inside the workspace bind,
    // regardless of the run ID the worker ends up assigning.
    crate::run_target_dir::decide(
        workspace,
        &crate::run_target_dir::SpawnInputs {
            ambient: ambient.and_then(Path::to_str),
            planned: planned.as_deref(),
            role: Some(role.role_name()),
            run_id: "admission",
            ..Default::default()
        },
    )
}

// A bind of the workspace itself differs from a target under that workspace.
fn under(path: &Path, workspace: &Path) -> bool {
    path != workspace && path.starts_with(workspace)
}

fn cargo_target(workspace: &Path, ambient: Option<&Path>) -> Option<PathBuf> {
    workspace.join("Cargo.toml").is_file().then(|| {
        ambient.map_or_else(
            || resolve_target_dir_with(workspace, None, &cargo_metadata_target_directory),
            |path| workspace.join(path),
        )
    })
}

#[derive(clap::Args)]
pub(super) struct MountArgs {
    #[arg(long)]
    workspace: PathBuf,
    #[arg(long)]
    credential_proxy: bool,
}

pub(super) fn print_mount_args(args: MountArgs) -> anyhow::Result<()> {
    let target = cargo_target(&args.workspace, env_path("CARGO_TARGET_DIR").as_deref());
    let mounts =
        Mounts::resolve(&args.workspace, args.credential_proxy, target, agent::container_mount);
    let mut stdout = io::stdout().lock();
    let mut arg = |value: &OsStr| -> io::Result<()> {
        stdout.write_all(value.as_bytes())?;
        stdout.write_all(b"\0")
    };
    for bind in mounts.binds {
        arg(OsStr::new("-v"))?;
        arg(&bind.volume_arg())?;
    }
    if let Some(target) = mounts.cargo_target {
        if !under(&target, &args.workspace) {
            let _ = std::fs::create_dir_all(&target);
        }
        let mut assignment = OsString::from("CARGO_TARGET_DIR=");
        assignment.push(target);
        arg(OsStr::new("-e"))?;
        arg(&assignment)?;
    }
    // The adapter uses the frame only after receiving its terminating field.
    arg(OsStr::new(""))?;
    Ok(())
}
