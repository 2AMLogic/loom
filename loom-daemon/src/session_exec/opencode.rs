//! Enter a registered OpenCode seat with the credential resolved on the host
//! (issue #14370). The host's `spawn-worker` decides a launch goes to a seat
//! and `exec`s this subcommand; it supervises the same `docker exec` transport
//! Codex and Claude use, running `spawn-worker.sh` inside the seat so the
//! native preflight (admission, profile selection, prompt expansion, the
//! guarded binding) re-runs there exactly as the per-sweep ephemeral shape
//! re-runs it.
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use super::{host, HostArgs};
use crate::tokens_pool::opencode_seat as seat;

#[derive(clap::Args)]
pub struct Args {
    /// The workspace the launch was resolved for (the daemon root whose
    /// registered repositories the seat mounts).
    #[arg(long)]
    workspace: PathBuf,
    /// A variable forwarded BY NAME into the exec: the launch's credential
    /// variables, as the host's profile selection named them. Docker copies
    /// the value from this process's environment, so no value ever reaches
    /// argv; a name this process does not carry is not forwarded at all.
    #[arg(long = "env", value_name = "NAME")]
    env: Vec<String>,
    /// Original spawn-worker arguments, unchanged.
    #[arg(last = true)]
    args: Vec<String>,
}

/// The OpenCode seat a launch enters: its registered data and config
/// directories and the workspace the mount checks shield. Implements the
/// shared [`host::Seat`] binding.
pub(super) struct OpenCodeSeat<'a> {
    data: &'a Path,
    config: &'a Path,
    workspace: &'a Path,
}

pub(super) fn run(request: Args) -> Result<i32> {
    ensure!(
        std::env::var_os("LOOM_PRIVATE_LEASE_FD").is_none(),
        "cannot enter an OpenCode seat with a private-clone lease"
    );
    let name = std::env::var("LOOM_ACCOUNT_NAME").context("missing OpenCode seat name")?;
    let name = seat::validate_seat_name(&name)?;
    let root = seat::seat_root().context("OpenCode seats disabled")?;
    ensure!(seat::is_seat(&root, name), "OpenCode seat {name} is not registered");
    // The seat's login lives in its own data directory. An external snapshot
    // would be copied over it by the in-container provisioning, so it is
    // refused here rather than silently dropped or applied.
    ensure!(
        std::env::var_os("LOOM_NATIVE_AUTH_FILE").is_none_or(|value| value.is_empty()),
        "LOOM_NATIVE_AUTH_FILE cannot accompany a launch into OpenCode seat {name}: the seat \
         holds its own login. Unset it, or log in inside the seat"
    );

    let data = seat::data_dir(&root, name);
    let config = seat::config_dir(&root, name);
    let mut env = vec![
        format!("LOOM_WORKSPACE={}", request.workspace.display()),
        format!("{}=1", seat::ACTIVE_ENV),
        "LOOM_SPAWN_CONTAINERIZED=1".into(),
        "CARGO_INCREMENTAL=0".into(),
    ];
    // Credential variables by name only, and only those this process carries:
    // the value must be read by docker from this environment at exec time.
    for name in &request.env {
        ensure!(
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !name.starts_with(|c: char| c.is_ascii_digit()),
            "refusing to forward malformed variable name {name:?} into an OpenCode seat"
        );
        ensure!(
            !seat::is_reserved_env(name),
            "refusing to forward {name} into an OpenCode seat: the seat owns it"
        );
        if std::env::var_os(name).is_some_and(|value| !value.is_empty()) {
            env.push(name.clone());
        }
    }
    env.extend(host::seat_context_env());
    let identity = host::git_identity_env()?;
    env.extend(identity.env);
    let child_env = identity.child_env;

    let mut command = vec![request
        .workspace
        .join(".loom/scripts/spawn-worker.sh")
        .display()
        .to_string()];
    command.extend(request.args);
    let binding = OpenCodeSeat {
        data: &data,
        config: &config,
        workspace: &request.workspace,
    };
    host::run_with_seat(
        HostArgs {
            owner_pid: None,
            container: seat::container_name(name),
            workdir: std::env::current_dir()?.display().to_string(),
            env,
            child_env,
            stderr_file: None,
            codex_stdout_id: None,
            command,
        },
        Some(&binding),
    )
}

impl host::Seat for OpenCodeSeat<'_> {
    fn runtime(&self) -> &'static str {
        seat::RUNTIME
    }

    fn redispatches_worker(&self) -> bool {
        true
    }

    /// Bind both the log record and the exec to the same inspected instance.
    /// A container recreated under the same name cannot receive this launch.
    fn bind_launch(&self, args: &mut HostArgs, state: &Value) -> Result<()> {
        host::verify_seat(
            &args.container,
            state,
            "OpenCode",
            seat::RUNTIME,
            seat::CONTAINMENT,
            &[
                (seat::CONTAINER_DATA_HOME, self.data, "data directory"),
                (seat::CONTAINER_CONFIG_HOME, self.config, "config directory"),
            ],
            |others| {
                seat::check_mount_sources(
                    seat::SeatHomes {
                        data: self.data,
                        config: self.config,
                    },
                    self.workspace,
                    others.iter().copied(),
                )
            },
        )?
        .bind(args);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use host::Seat as _;

    #[test]
    fn a_well_formed_inspect_binds_the_launch_to_the_instance() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("alice/data");
        let config = dir.path().join("alice/config");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let state = serde_json::json!({
            "Id": "abc123", "Image": format!("sha256:{}", "d".repeat(64)),
            "Config": {"Image": "img:1", "Labels": {
                "loom.session-runtime": "opencode", "loom.containment": "opencode-session",
                "loom.session-posture": "container-boundary-v1"}},
            "HostConfig": {"Privileged": false, "CapDrop": ["ALL"],
                           "SecurityOpt": ["no-new-privileges"]},
            "Mounts": [
                {"Type": "bind", "Source": data.canonicalize().unwrap(), "RW": true,
                 "Destination": "/home/loom/.loom-opencode-seat/data"},
                {"Type": "bind", "Source": config.canonicalize().unwrap(), "RW": true,
                 "Destination": "/home/loom/.loom-opencode-seat/config"},
            ],
        });
        let mut args = HostArgs {
            owner_pid: None,
            container: "loom-opencode-session-alice".into(),
            workdir: "/ws".into(),
            env: vec![],
            child_env: vec![],
            stderr_file: None,
            codex_stdout_id: None,
            command: vec![],
        };
        OpenCodeSeat {
            data: &data,
            config: &config,
            workspace: Path::new("/ws"),
        }
        .bind_launch(&mut args, &state)
        .unwrap();
        assert_eq!(args.container, "abc123", "the exec targets the inspected instance");
    }

    #[test]
    fn a_container_of_another_seat_kind_is_refused() {
        let state = serde_json::json!({
            "Id": "abc", "Image": "sha256:dd",
            "Config": {"Image": "img:1", "Labels": {
                "loom.session-runtime": "claude", "loom.containment": "claude-session",
                "loom.session-posture": "container-boundary-v1"}},
            "HostConfig": {"Privileged": false, "CapDrop": ["ALL"],
                           "SecurityOpt": ["no-new-privileges"]},
            "Mounts": [],
        });
        let mut args = HostArgs {
            owner_pid: None,
            container: "loom-opencode-session-alice".into(),
            workdir: "/ws".into(),
            env: vec![],
            child_env: vec![],
            stderr_file: None,
            codex_stdout_id: None,
            command: vec![],
        };
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("alice/data");
        let config = dir.path().join("alice/config");
        let error = OpenCodeSeat {
            data: &data,
            config: &config,
            workspace: Path::new("/ws"),
        }
        .bind_launch(&mut args, &state)
        .unwrap_err();
        assert!(error.to_string().contains("not a managed OpenCode seat"), "{error:#}");
    }

    #[test]
    fn the_seat_state_variables_are_the_ones_a_caller_may_not_forward() {
        for name in [
            "LOOM_OPENCODE_SEAT_ACTIVE",
            "LOOM_SPAWN_CONTAINERIZED",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "LOOM_NATIVE_AUTH_FILE",
            "LOOM_NATIVE_TOOLS_DIR",
            "LOOM_OPENCODE_SEAT_ROOT",
            "HOME",
            "PATH",
            "OPENCODE_DISABLE_AUTOUPDATE",
        ] {
            assert!(seat::is_reserved_env(name), "{name}");
        }
        for name in ["ZAI_API_KEY", "OPENAI_API_KEY", "GH_TOKEN", "LOOM_MODEL"] {
            assert!(!seat::is_reserved_env(name), "{name}");
        }
    }
}
