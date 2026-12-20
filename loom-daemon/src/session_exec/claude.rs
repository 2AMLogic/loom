//! Enter an adopted Claude seat with the credential selected on the host.
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use super::{host, HostArgs};
use crate::tokens_pool::{account_registry, claude_seat as seat, paths, select};

pub(crate) const EXPECTED_CONTAINER_ENV: &str = "LOOM_CLAUDE_EXPECTED_CONTAINER_ID";

/// Verify the same binding the launcher requires before sending anything to the seat.
pub(crate) fn verified_container(name: &str, workspace: &Path) -> Result<String> {
    account_registry::validate_name(name)?;
    let root = seat::seat_root().context("Claude seats disabled")?;
    ensure!(seat::is_seat(&root, name), "Claude seat {name} is not registered");
    let workdir = workspace
        .to_str()
        .context("Claude seat workspace is not UTF-8")?;
    let container = seat::container_name(name);
    let state = host::inspect_ready(&container, workdir)?;
    let home = seat::home_dir(&root, name);
    let binding = ClaudeSeat {
        home: &home,
        workspace,
        expected_container: None,
    };
    Ok(binding.verify(&container, &state)?.id.to_owned())
}

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    workspace: PathBuf,
    /// Container instance verified during fresh-step command admission.
    #[arg(long, hide = true)]
    expected_container_id: Option<String>,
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
    // Admission and the in-seat adapter must agree on whether the configured
    // role body fits on argv. Forward only the inputs to that decision.
    for key in [
        "LOOM_PROMPT_PROFILE",
        "LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES",
        crate::launch_env::STEP_STARTED_UTC_ENV,
        crate::launch_env::STEP_TIMEOUT_SECS_ENV,
        crate::launch_env::STEP_DEADLINE_UTC_ENV,
    ] {
        if std::env::var_os(key).is_some() {
            env.push(key.into());
        }
    }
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
        expected_container: request.expected_container_id.as_deref(),
    };
    let code = host::run_with_seat(
        HostArgs {
            owner_pid: None,
            container: seat::container_name(&name),
            workdir: std::env::current_dir()?.display().to_string(),
            env,
            child_env,
            stderr_file: None,
            codex_stdout_id: None,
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
    expected_container: Option<&'a str>,
}

impl ClaudeSeat<'_> {
    fn verify<'a>(&self, container: &str, state: &'a Value) -> Result<host::VerifiedSeat<'a>> {
        let verified = host::verify_seat(
            container,
            state,
            "Claude",
            seat::RUNTIME,
            seat::CONTAINMENT,
            &[(seat::CONTAINER_CLAUDE_HOME, self.home, "home")],
            |others| seat::check_mount_sources(self.home, self.workspace, others.iter().copied()),
        )?;
        ensure!(
            self.expected_container
                .is_none_or(|expected| verified.id == expected),
            "Claude seat {container} changed after command admission"
        );
        Ok(verified)
    }
}

impl host::Seat for ClaudeSeat<'_> {
    fn runtime(&self) -> &'static str {
        seat::RUNTIME
    }

    fn bind_launch(&self, args: &mut HostArgs, state: &Value) -> Result<()> {
        self.verify(&args.container, state)?.bind(args);
        Ok(())
    }
}
