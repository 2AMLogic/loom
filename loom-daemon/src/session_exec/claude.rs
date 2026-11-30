//! Enter an adopted Claude seat with the credential selected on the host.
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

use super::{host, posture, HostArgs};
use crate::tokens_pool::{account_registry, claude_seat as seat, paths, select, session_lifecycle};

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    workspace: PathBuf,
    /// Original spawn-claude arguments, including --use-wrapper when requested.
    #[arg(last = true)]
    args: Vec<String>,
}

pub(super) fn run(request: Args) -> Result<i32> {
    ensure!(
        std::env::var_os("LOOM_PRIVATE_LEASE_FD").is_none(),
        "cannot enter a Claude seat with a private-clone lease"
    );
    let name = std::env::var("LOOM_TOKEN_NAME").context("missing Claude account name")?;
    account_registry::validate_name(&name)?;
    let root = seat::seat_root().context("Claude seats disabled")?;
    ensure!(seat::is_seat(&root, &name), "Claude seat {name} is not registered");
    // Explicit-token callers bypass selection. Never pair their bearer with a
    // stale inherited account name or run a seat after its token was revoked.
    let file = paths::resolve_tokens_dir(&request.workspace).join(format!("{name}.token"));
    let selected =
        select::read_token_file(&file).context("cannot verify the selected seat credential")?;
    ensure!(
        !selected.is_empty()
            && std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().as_ref() == Some(&selected),
        "process credential does not match the selected Claude seat"
    );

    let mut env = vec![
        "CLAUDE_CODE_OAUTH_TOKEN".into(),
        "LOOM_TOKEN_NAME".into(),
        format!("LOOM_WORKSPACE={}", request.workspace.display()),
        "LOOM_CLAUDE_SEAT_ACTIVE=1".into(),
        "LOOM_CLAUDE_HOST_SELECTS_ACCOUNT=1".into(),
        "LOOM_SPAWN_CONTAINERIZED=1".into(),
        "CARGO_INCREMENTAL=0".into(),
    ];
    // Only carry launch context. HOME, CLAUDE_CONFIG_DIR, PATH, alternate
    // provider keys and host token-pool paths belong to the container.
    env.extend(host::seat_context_env());
    let identity = host::git_identity_env()?;
    env.extend(identity.env);
    let child_env = identity.child_env;
    let mut command = vec![request
        .workspace
        .join(".loom/scripts/spawn-claude.sh")
        .display()
        .to_string()];
    command.extend(request.args);
    let home = seat::home_dir(&root, &name);
    let binding = ClaudeSeat {
        home: &home,
        workspace: &request.workspace,
    };
    let code = host::run_with_seat(
        HostArgs {
            owner_pid: None,
            container: seat::container_name(&name),
            workdir: std::env::current_dir()?.display().to_string(),
            env,
            child_env,
            stderr_file: None,
            command,
        },
        Some(&binding),
    );
    apply_account_failure(binding.home, &request.workspace, &name);
    code
}

/// The wrapper inside a seat cannot reach the host pool, so it leaves
/// `kind<TAB>phrase` in the seat's mounted home. Apply it as the host would
/// have: a dead or exhausted login is marked bad before the next selection.
fn apply_account_failure(home: &Path, workspace: &Path, name: &str) {
    let record = home.join(".loom-account-failure");
    let Ok(text) = std::fs::read_to_string(&record) else {
        return;
    };
    let _ = std::fs::remove_file(&record);
    let (kind, phrase) = text.trim().split_once('\t').unwrap_or((text.trim(), ""));
    if matches!(kind, "auth-dead" | "exhausted") {
        let reason = format!("{kind}: {}", phrase.chars().take(200).collect::<String>());
        if let Err(error) = crate::tokens_pool::bad_tokens::mark_bad_in_dir(
            &paths::resolve_tokens_dir(workspace),
            name,
            &reason,
        ) {
            eprintln!("session-exec: could not mark Claude account {name} bad: {error}");
        }
    }
}

/// The Claude seat a launch enters: its registered home and the workspace the
/// mount checks shield. Implements the shared [`host::Seat`] binding.
pub(super) struct ClaudeSeat<'a> {
    pub(super) home: &'a Path,
    pub(super) workspace: &'a Path,
}

impl host::Seat for ClaudeSeat<'_> {
    fn runtime(&self) -> &'static str {
        seat::RUNTIME
    }

    /// Bind both the log record and the exec to the same inspected instance.
    /// A container recreated under the same name cannot receive this launch.
    fn bind_launch(&self, args: &mut HostArgs, state: &Value) -> Result<()> {
        let home = self.home;
        let workspace = self.workspace;
        let labels = &state["Config"]["Labels"];
        ensure!(
            labels[seat::RUNTIME_LABEL] == seat::RUNTIME
                && labels[seat::CONTAINMENT_LABEL] == seat::CONTAINMENT
                && labels[session_lifecycle::SESSION_POSTURE_LABEL]
                    == session_lifecycle::SESSION_POSTURE,
            "container {} is not a managed Claude seat",
            args.container
        );
        let violations = posture::container_violations(state);
        ensure!(violations.is_empty(), "Claude seat posture mismatch: {}", violations.join(", "));
        let mounts = state["Mounts"]
            .as_array()
            .context("missing Claude seat mounts")?;
        let registered_home = home.canonicalize()?;
        let is_home = |m: &Value| m["Destination"] == seat::CONTAINER_CLAUDE_HOME;
        ensure!(
            mounts.iter().any(|m| is_home(m)
                && m["Type"] == "bind"
                && m["RW"] == true
                && m["Source"].as_str().map(Path::new) == Some(&registered_home)),
            "Claude seat does not mount its registered home"
        );
        seat::check_mount_sources(
            home,
            workspace,
            mounts
                .iter()
                .filter(|m| !is_home(m))
                .filter_map(|m| m["Source"].as_str().map(Path::new)),
        )?;
        if let Ok(dir) = std::env::var("GH_CONFIG_DIR") {
            if !dir.is_empty() && posture::mounted(state, &dir) {
                args.env.push("GH_CONFIG_DIR".into());
            }
        }
        let (Some(id), Some(digest), Some(image)) =
            (state["Id"].as_str(), state["Image"].as_str(), state["Config"]["Image"].as_str())
        else {
            bail!("Claude seat inspect has no container or image identity");
        };
        ensure!(
            !id.is_empty() && digest.starts_with("sha256:") && !image.is_empty(),
            "incomplete Claude seat launch identity"
        );
        eprintln!("# LOOM_DISPATCH_MODE mode=container image={image} cpus=none memory=none containment={} container_id={id} image_digest={digest}", seat::CONTAINMENT);
        args.container = id.to_owned();
        Ok(())
    }
}
