//! Native runtime dispatch behind the existing spawn-worker.sh invocation contract.
//! Unix exec keeps PID, signal semantics and streaming intact; the daemon remains
//! responsible for deadlines/process-group teardown. Models are profiles, not adapters.
pub mod cargo_debuginfo;
// #16272: the per-launch `systemd-run --user --scope` wrap a native harness
// (OpenCode, Pi, Kimi) runs in — the Rust counterpart of
// `defaults/scripts/lib/agent-scope.sh`.
mod agent_scope;
mod claim_owned;
pub(crate) mod claude_ephemeral;
pub mod containment;
// `pub(crate)` rather than private since #8436: `runtime_preference::
// availability` mirrors `credential::resolve`'s ladder to decide whether a
// native tap's API-key pool is the wall, and must read the profile the launch
// would actually use rather than re-deriving one.
pub(crate) mod credential;
pub mod egress_proxy;
mod harness;
pub mod launch_outcome;
// #9473: route opted-in API-key profiles through the host's LLM gateway;
// `pub(crate)` so the daemon's dispatch surfaces can call `guard_dispatch`.
pub(crate) mod llm_gateway;
// #14370: route a launch that names a registered OpenCode seat into that
// seat's persistent container through the session-exec transport.
pub(crate) mod opencode_seat;
// `pub(crate)` since #14370: the OpenCode seat's image check
// (`tokens_pool::opencode_seat::verify_image_cli`) admits an image's CLI
// through the same parser the launch-time probe uses, never a second one.
pub(crate) mod opencode_version;
mod phase_run;
mod profile_check;
pub(crate) mod profiles;
pub(crate) mod prompt;
pub(crate) mod rejection;
pub(crate) mod replay;
pub mod sccache_server;

pub use profile_check::{cli as profile_cli, WorkerArgs as WorkerCommand};
// #11360: the mixed-sweep accounting fixture builds its escalated-Doctor log
// from the exact report `worker run --escalate-claude` prints.
#[cfg(test)]
pub(crate) use phase_run::escalation_report;

use crate::runtime_admission::RuntimeSource;
use harness::Harness;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(clap::Args)]
pub struct WorkerArgs {
    /// Adapter directory supplied by the compatibility stub.
    #[arg(long)]
    pub scripts_dir: Option<PathBuf>,
    /// Worker options, forwarded unchanged to legacy adapters. Use -- before them.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<std::ffi::OsString>,
}

#[derive(Default, Debug)]
pub struct Options {
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub effort: Option<String>,
    pub log: Option<PathBuf>,
    pub skip_permissions: bool,
    /// Internal (#15527): the host proxy's container-reachable base URL, set
    /// only by the host launcher on a contained OpenCode re-exec. Validated
    /// by [`egress_proxy::ContainedRedirect::resolve`]; an older worker
    /// rejects it as an unsupported option, which is the compatibility check.
    pub egress_proxy_base_url: Option<String>,
}
impl Options {
    fn parse(args: &[std::ffi::OsString]) -> Result<Self, LaunchError> {
        let mut out = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let arg = arg
                .to_str()
                .ok_or_else(|| LaunchError::config("native worker options must be UTF-8"))?;
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(a, b)| (a, Some(b)));
            if inline.is_none() && flag == "--use-wrapper" {
                continue;
            }
            if inline.is_none() && flag == "--dangerously-skip-permissions" {
                out.skip_permissions = true;
                continue;
            }
            if ![
                "-p",
                "--prompt",
                "--model",
                "--profile",
                "--effort",
                "--log",
                egress_proxy::BASE_URL_ARG,
            ]
            .contains(&flag)
            {
                // Never echo unknown argument values: an accidental --api-key must not leak.
                return Err(LaunchError::config("unsupported worker option; expected --prompt, --model, --profile, --effort, --log, --use-wrapper or --dangerously-skip-permissions"));
            }
            let value = inline
                .or_else(|| args.next().and_then(|s| s.to_str()))
                .ok_or_else(|| LaunchError::config(format!("{flag} requires a value")))?;
            if value.is_empty() {
                return Err(LaunchError::config(format!("{flag} requires a nonempty value")));
            }
            match flag {
                "-p" | "--prompt" => out.prompt = Some(value.into()),
                "--model" => out.model = Some(value.into()),
                "--profile" => out.profile = Some(value.into()),
                "--effort" => out.effort = Some(value.into()),
                "--log" => out.log = Some(value.into()),
                egress_proxy::BASE_URL_ARG => {
                    if out.egress_proxy_base_url.replace(value.into()).is_some() {
                        return Err(LaunchError::config(format!("{flag} may be given only once")));
                    }
                }
                _ => unreachable!(),
            }
        }
        if out.prompt.is_none() {
            return Err(LaunchError::config("native worker adapters require --prompt; use the harness CLI directly for interactive sessions"));
        }
        if out.model.is_none() {
            out.model = nonempty_env("LOOM_MODEL");
        }
        if out.profile.is_none() {
            out.profile = nonempty_env("LOOM_MODEL_PROFILE");
        }
        Ok(out)
    }
}

#[derive(Debug)]
pub struct LaunchError {
    pub code: i32,
    pub message: String,
    /// The typed preflight boundary that produced this error (#14634): a
    /// closed, non-sensitive vocabulary naming which launch prerequisite
    /// failed. `None` for the post-`exec` mechanics errors (126/127), which
    /// are not preflight outcomes.
    pub stage: Option<LaunchStage>,
}
impl LaunchError {
    fn config(message: impl Into<String>) -> Self {
        Self {
            code: 78,
            message: message.into(),
            stage: None,
        }
    }
    /// A pre-exec failure discovered one step before `exec` would have hit
    /// the same wall itself — the oversized-prompt check in `prompt.rs`
    /// (issue #8506) is the first caller. Carries exit code `126`, matching
    /// `exec`'s own "cannot execute" code (below), rather than the `78`
    /// (`EX_CONFIG`) an ordinary startup-config error gets: this failure
    /// class is "the launch could never have succeeded", identical in kind
    /// to a genuine OS `exec` failure, just caught earlier with a much
    /// clearer message. `role_runner` and any backoff must be able to treat
    /// the two identically.
    fn launch_failure(message: impl Into<String>) -> Self {
        Self {
            code: 126,
            message: message.into(),
            stage: None,
        }
    }
    /// Name the preflight boundary that produced this error (#14634). The
    /// stage rides the rejection's span attribute and the step-log rejection
    /// marker, never the free-form message.
    #[must_use]
    fn with_stage(mut self, stage: LaunchStage) -> Self {
        self.stage = Some(stage);
        self
    }
    /// [`Self::with_stage`] for an error an inner boundary may already have
    /// typed: the innermost typed boundary wins.
    #[must_use]
    fn or_stage(self, stage: LaunchStage) -> Self {
        match self.stage {
            Some(_) => self,
            None => self.with_stage(stage),
        }
    }
}

/// The closed vocabulary of launcher preflight boundaries (#14634). One
/// variant per launch prerequisite that can reject a worker before the
/// harness ever starts; `as_str` is the stable, non-sensitive token that
/// reaches span attributes, the step log's rejection marker, and — prefixed
/// with `preflight_` — the step ledger's outcome reason. Never carries
/// free-form diagnostic text: the message stays on local stderr only.
/// A detail of a boundary keeps the boundary's token as its prefix
/// (`profile_selection_effort`), so a search for the boundary still finds
/// every detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStage {
    /// The runtime name could not be resolved or validated (workspace
    /// lookup, the role/env/config tiers, or a name that failed the charset
    /// check).
    RuntimeResolution,
    /// The launch argv failed the worker options parser.
    WorkerOptions,
    /// Role admission refused this runtime/profile/role pairing.
    RoleAdmission,
    /// Model-profile selection failed for this launch: everything that is
    /// wrong with the profile itself or with the request's shape (an unknown
    /// or malformed profile, no provider binding for this harness, an invalid
    /// credential mapping). The two launch-argument conflicts have their own
    /// variants below.
    ProfileSelection,
    /// Model-profile selection failed because the launch's reasoning effort
    /// is outside the selected profile's `allowedEfforts`.
    ProfileSelectionEffort,
    /// Model-profile selection failed because the launch's bare model differs
    /// from the selected profile's own model.
    ProfileSelectionModel,
    /// The selected model profile excludes this role (`excludedRoles`).
    ProfileRoleExcluded,
    /// The LLM gateway refused, or could not plan, this launch.
    GatewayPlan,
    /// Contained-launch preparation failed (or a gateway pairing it does not
    /// support was requested).
    Containment,
    /// Credential egress proxy preparation failed.
    EgressProxy,
    /// The profile's credential could not be resolved.
    Credential,
    /// Prompt expansion failed.
    PromptExpansion,
    /// No `spawn-<runtime>.sh` runner exists for a legacy adapter runtime.
    RunnerMissing,
    /// Token-pool private-workspace admission failed.
    WorkspaceAdmission,
    /// The worker log (or a launch-record line in it) could not be written.
    LogWrite,
    /// The harness command could not be assembled from the resolved
    /// selection.
    LaunchPrep,
    /// The harness CLI's own version is not qualified for this launch shape
    /// (the OpenCode major guard, #8438/#11283): the probe answered with an
    /// unsupported or canary-unverified version.
    CliQualification,
    /// The caller's `LOOM_PROMPT_MODIFIER` cannot be applied to this launch:
    /// malformed, not registered, no entry for the runtime, or no prompt
    /// argument to modify (#15017). The run never proceeds plain under the
    /// modifier's name.
    PromptModifier,
}

impl LaunchStage {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeResolution => "runtime_resolution",
            Self::WorkerOptions => "worker_options",
            Self::RoleAdmission => "role_admission",
            Self::ProfileSelection => "profile_selection",
            Self::ProfileSelectionEffort => "profile_selection_effort",
            Self::ProfileSelectionModel => "profile_selection_model",
            Self::ProfileRoleExcluded => "profile_role_excluded",
            Self::GatewayPlan => "gateway_plan",
            Self::Containment => "containment",
            Self::EgressProxy => "egress_proxy",
            Self::Credential => "credential",
            Self::PromptExpansion => "prompt_expansion",
            Self::RunnerMissing => "runner_missing",
            Self::WorkspaceAdmission => "workspace_admission",
            Self::LogWrite => "log_write",
            Self::LaunchPrep => "launch_prep",
            Self::CliQualification => "cli_qualification",
            Self::PromptModifier => "prompt_modifier",
        }
    }

    /// The one variant whose marker token is `token`, or `None` for anything
    /// else — an unknown token is never carried through: the reader degrades
    /// to the coarse rejection reason instead of passing foreign text on.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "runtime_resolution" => Self::RuntimeResolution,
            "worker_options" => Self::WorkerOptions,
            "role_admission" => Self::RoleAdmission,
            "profile_selection" => Self::ProfileSelection,
            "profile_selection_effort" => Self::ProfileSelectionEffort,
            "profile_selection_model" => Self::ProfileSelectionModel,
            "profile_role_excluded" => Self::ProfileRoleExcluded,
            "gateway_plan" => Self::GatewayPlan,
            "containment" => Self::Containment,
            "egress_proxy" => Self::EgressProxy,
            "credential" => Self::Credential,
            "prompt_expansion" => Self::PromptExpansion,
            "runner_missing" => Self::RunnerMissing,
            "workspace_admission" => Self::WorkspaceAdmission,
            "log_write" => Self::LogWrite,
            "launch_prep" => Self::LaunchPrep,
            "cli_qualification" => Self::CliQualification,
            "prompt_modifier" => Self::PromptModifier,
            _ => return None,
        })
    }
}

/// The launcher's own typed rejection marker (#14634), written to the launch
/// log the moment a preflight rejection reaches the launcher's exit. This
/// is for operators; step classification uses the separate per-spawn socket.
/// Fields are `code=` (the
/// numeric exit, always `78` here) and, when the failing boundary is typed,
/// `stage=` (a [`LaunchStage`] token). Never the error message: raw
/// diagnostics stay on local stderr and out of receipts and telemetry.
pub const LAUNCH_REJECTED_MARKER: &str = "# LOOM_LAUNCH_REJECTED ";

/// Private worker-to-adapter handoff naming the `loom-daemon` executable that
/// selected this launch (#15532). `spawn-worker.sh` sets it for any worker
/// build that predates the `current_exe()` handoff (every release cut before
/// it shipped, from the `0.20.41` pool floor on); direct `loom-daemon
/// spawn-worker` sets its own `current_exe()` for `agy` and scrubs the
/// variable from every other runtime.
const AGY_WORKER_DAEMON_BIN_ENV: &str = "LOOM_SPAWN_WORKER_DAEMON_BIN";

/// The ledger outcome reason for a rejected preflight whose boundary is
/// proven (the marker exists) but untyped (no stage, or a stage this build
/// does not know).
pub const PREFLIGHT_REJECTED: &str = "preflight_rejected";

/// The ledger outcome reason for a marker naming a typed [`LaunchStage`]:
/// `preflight_<stage>`.
fn stage_reason(stage: LaunchStage) -> &'static str {
    // `_` is not a valid stage token character, so the prefix cannot collide
    // with a stage's own token.
    match stage {
        LaunchStage::RuntimeResolution => "preflight_runtime_resolution",
        LaunchStage::WorkerOptions => "preflight_worker_options",
        LaunchStage::RoleAdmission => "preflight_role_admission",
        LaunchStage::ProfileSelection => "preflight_profile_selection",
        LaunchStage::ProfileSelectionEffort => "preflight_profile_selection_effort",
        LaunchStage::ProfileSelectionModel => "preflight_profile_selection_model",
        LaunchStage::ProfileRoleExcluded => "preflight_profile_role_excluded",
        LaunchStage::GatewayPlan => "preflight_gateway_plan",
        LaunchStage::Containment => "preflight_containment",
        LaunchStage::EgressProxy => "preflight_egress_proxy",
        LaunchStage::Credential => "preflight_credential",
        LaunchStage::PromptExpansion => "preflight_prompt_expansion",
        LaunchStage::RunnerMissing => "preflight_runner_missing",
        LaunchStage::WorkspaceAdmission => "preflight_workspace_admission",
        LaunchStage::LogWrite => "preflight_log_write",
        LaunchStage::LaunchPrep => "preflight_launch_prep",
        LaunchStage::CliQualification => "preflight_cli_qualification",
        LaunchStage::PromptModifier => "preflight_prompt_modifier",
    }
}

fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Account selection needs only these two facts from the Codex adapter argv.
/// Values that look like flags are data, and `--` ends the adapter flags.
fn codex_adapter_args(args: &[std::ffi::OsString]) -> (Option<&str>, bool) {
    let mut model = None;
    let mut headless = nonempty_env("LOOM_RESUME_SESSION_ID").is_some();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        match arg {
            "--" => break,
            "--help" | "-h" => return (model, false),
            "-m" | "--model" => model = args.next().and_then(|s| s.to_str()),
            "-p" | "--prompt" => headless = args.next().is_some(),
            "--effort" | "-s" | "--sandbox" | "-c" | "--config" => {
                args.next();
            }
            _ if arg.starts_with("--prompt=") || arg.starts_with("-p=") => headless = true,
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--model=")
                    .or_else(|| arg.strip_prefix("-m="))
                {
                    model = Some(value);
                }
            }
        }
    }
    (model, headless)
}

/// Identify a binding the caller already pinned. An inherited name by itself
/// cannot identify a seat: a nested launch may still select a different one.
fn inherited_codex_account(root: &Path) -> Option<String> {
    use crate::tokens_pool::{account_inventory_quiet, AccountProvider};
    if std::env::var_os("LOOM_SPAWN_NO_EXPORT").is_some_and(|v| !v.is_empty())
        || std::env::var_os("LOOM_ACCOUNT_PROVIDER").is_some_and(|p| !p.is_empty() && p != "codex")
    {
        return None;
    }
    let home = ["LOOM_CODEX_HOME", "CODEX_HOME"]
        .into_iter()
        .find_map(|key| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
    // An account's credential directory can have a different registry name.
    // An arbitrary home outside the inventory supplies no public identity.
    let registered = |home: PathBuf| {
        let path = home.canonicalize().ok()?;
        account_inventory_quiet(root, AccountProvider::Codex)
            .ok()?
            .into_iter()
            .find(|account| account.credential_reference == path)
            .map(|account| account.id.name)
    };
    if let Some(home) = home {
        if nonempty_env("LOOM_PRIVATE_LEASE_FD").is_some() {
            // A prepared private dispatch supplied the name, home and lease together.
            return nonempty_env("LOOM_ACCOUNT_NAME");
        }
        return registered(home);
    }
    let profile = nonempty_env("LOOM_CODEX_PROFILE")?;
    crate::tokens_pool::paths::codex_profile_root()
        .and_then(|dir| registered(dir.join(&profile)))
        .or(Some(profile))
}

/// The value of `key` as the child `command` will see it: set on the child
/// explicitly, explicitly removed from it, or — otherwise — inherited from
/// this process unchanged by `exec`.
fn child_env(command: &Command, key: &str) -> Option<std::ffi::OsString> {
    match command.get_envs().find(|(name, _)| *name == key) {
        Some((_, value)) => value.map(std::ffi::OsStr::to_os_string),
        None => std::env::var_os(key),
    }
}

/// Record the store while the adapter's actual home override is available.
fn codex_launch_store(command: &Command) -> Option<String> {
    let env = |key| child_env(command, key).filter(|value| !value.is_empty());
    let root = env("LOOM_CODEX_PROFILE_ROOT")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|dir| dir.join(".loom/codex-profiles")));
    let home = if env("LOOM_SPAWN_NO_EXPORT").is_some() {
        match env("CODEX_HOME") {
            Some(home) => PathBuf::from(home),
            None => return Some("codex-sessions".into()),
        }
    } else if let Some(home) = env("LOOM_CODEX_HOME").or_else(|| env("CODEX_HOME")) {
        PathBuf::from(home)
    } else {
        // The adapter appends this profile argument to its root. A nested
        // or absolute spelling cannot identify an archive's direct child.
        let profile = env("LOOM_CODEX_PROFILE")?;
        let Some(name) = profile
            .to_str()
            .filter(|name| egress_proxy::rotation::is_account_name(name))
        else {
            return Some("unmapped".into());
        };
        root.as_ref()?.join(name)
    };
    Some(
        crate::observability::lifecycle::role_session::classify_codex_store(
            None,
            Some(&home),
            root.as_deref(),
        )
        .unwrap_or_else(|| "unmapped".into()),
    )
}

/// The two names under which `spawn-claude.sh` takes its "explicit credential"
/// skip and draws no seat of its own (`LOOM_SPAWN_NO_EXPORT`, or a
/// `CLAUDE_CODE_OAUTH_TOKEN`): whether the child's effective environment
/// carries a non-empty one. An empty value is no bypass, exactly as the
/// adapter's `-z` test reads it.
fn claude_seat_pinned_by_caller(command: &Command) -> bool {
    ["LOOM_SPAWN_NO_EXPORT", "CLAUDE_CODE_OAUTH_TOKEN"]
        .into_iter()
        .any(|key| child_env(command, key).is_some_and(|value| !value.is_empty()))
}

/// The Claude account a launch is already pinned to, read off the environment
/// the child will see. `spawn-claude.sh` draws a seat of its own unless the
/// caller handed over an explicit credential (`LOOM_SPAWN_NO_EXPORT`, or a
/// `CLAUDE_CODE_OAUTH_TOKEN`) — the same two names its own gate checks — so
/// only then does a `LOOM_TOKEN_NAME` describe the seat the child runs on. A
/// name this process merely inherited may be one the pool is about to refuse
/// (#15418): it identifies nothing until the draw is known to be skipped.
/// Since #15975 the launcher's own draw pins the seat the same way, so a
/// launch that drew here reads its seat through this too.
fn pinned_claude_account(command: &Command) -> Option<String> {
    claude_seat_pinned_by_caller(command)
        .then(|| child_env(command, "LOOM_TOKEN_NAME"))
        .flatten()
        .and_then(|value| value.into_string().ok())
}

/// Resolve the account whose home the command check needs, using the
/// launcher's draw. Only its name crosses the admission boundary.
pub(crate) fn step_claude_account(
    root: &Path,
    admitted: &crate::runtime_admission::ResolvedRuntime,
    model: Option<&str>,
) -> Result<Option<String>, LaunchError> {
    let mut command = Command::new(&admitted.adapter);
    command.env_remove(crate::roll_pause::resume::RESUME_ACCOUNT_ENV);
    let args = model.map_or_else(Vec::new, |m| vec!["--model".into(), m.into()]);
    draw_claude_seat(root, &mut command, &args, &mut std::io::sink())?;
    let account = pinned_claude_account(&command);
    if let Some(name) = &account {
        crate::tokens_pool::account_registry::validate_name(name)
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::Credential))?;
    }
    Ok(account)
}

/// The ambient Anthropic credential names `spawn-claude.sh` scrubs before it
/// draws a seat (#10413): Claude Code reads an API-key variable ahead of the
/// OAuth token the pool supplies, so one inherited from the spawning shell
/// would silently shadow the chosen account.
const ANTHROPIC_CREDENTIAL_ENV: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

/// #15975: draw an unpinned Claude launch's seat HERE, in the launcher, and
/// pin it on the child — the Codex launcher draw's counterpart (#15334).
///
/// Until now `spawn-claude.sh` drew the token itself, after this process had
/// accepted the preflight and exec'd, so the closed `loom.runtime.preflight`
/// span could never name the seat. The launcher now makes that draw with the
/// inputs the adapter would have passed to `tokens select`, through the very
/// function that command runs ([`crate::tokens_pool::select::select_launch_seat`]),
/// and hands the result over as an explicit credential, so the adapter takes
/// its existing skip and cannot draw a second seat.
///
/// Every gate of the adapter's own selection block is reproduced, none
/// dropped:
///
/// 1. **`accountProvider`** — the adapter selects from the runtime manifest's
///    provider; only the `claude` pool is launcher-drawn, any other value
///    leaves the adapter exactly as it was.
/// 2. **An explicit credential** (`LOOM_SPAWN_NO_EXPORT`, `CLAUDE_CODE_OAUTH_TOKEN`)
///    skips the adapter's block, so it skips this draw: a caller that pinned
///    is byte-identical to before.
/// 3. **A contained copy, a seat or a private clone** owns its own draw (the
///    adapter inside the boundary): the launcher stands down, as
///    `opencode_seat::route` does on the same three names.
/// 4. **The `ANTHROPIC_*` scrub** (#10413) lives inside the adapter's block,
///    which a pinned token now skips — so it is done here, loudly and by name.
/// 5. **`--auto-unpin`**, the **`--model`** class (an explicit flag over
///    `LOOM_MODEL`, exactly the adapter's precedence) and **`--pin-account`**
///    from `LOOM_RESUME_ACCOUNT` (fail-closed, never another account) all
///    reach the pool through `select_launch_seat`, the one implementation
///    `tokens select` runs.
///
/// A draw that cannot be honoured refuses the launch **closed**, at
/// [`LaunchStage::Credential`], before the preflight is accepted: an empty
/// pool, an account-wide exhaustion, or a resume pin on an unusable account
/// each end here with exit `78` (`EX_CONFIG`, the code the adapter exits
/// with) rather than falling through to a second draw.
///
/// The seat is also written to `log` under the `# LOOM_ACCOUNT name=` marker
/// the adapter prints on its own draw: the daemon reads that line back off
/// the launch log to attribute the run (#3802), to clear the empty-pool
/// brake (#6614) and to mark an exhausted account bad (#4122), so a
/// launcher-drawn seat must surface identically. The marker carries the
/// account name only — never the token.
fn draw_claude_seat(
    root: &Path,
    command: &mut Command,
    args: &[std::ffi::OsString],
    log: &mut dyn Write,
) -> Result<(), LaunchError> {
    // Everything below is read the way the adapter reads it: off the
    // environment the child will run in, not this process's own.
    let env = |key: &str| {
        child_env(command, key)
            .and_then(|value| value.into_string().ok())
            .filter(|value| !value.is_empty())
    };
    let contained = [
        "LOOM_SPAWN_CONTAINERIZED",
        crate::tokens_pool::claude_seat::ACTIVE_ENV,
        "LOOM_PRIVATE_LEASE_FD",
    ]
    .iter()
    .any(|key| env(key).is_some());
    if crate::role_runner::runtime_preflight::adapter_account_provider(
        root,
        "claude",
        Path::new(command.get_program()),
    ) != "claude"
        || claude_seat_pinned_by_caller(command)
        || contained
    {
        return Ok(());
    }
    let ambient: Vec<&str> = ANTHROPIC_CREDENTIAL_ENV
        .into_iter()
        .filter(|key| env(key).is_some())
        .collect();
    let pin_account = env("LOOM_RESUME_ACCOUNT");
    for key in ANTHROPIC_CREDENTIAL_ENV {
        command.env_remove(key);
    }
    if !ambient.is_empty() {
        writeln!(
            log,
            "spawn-worker: unsetting ambient {} — they would shadow the pool token drawn for \
             spawn-claude.sh (Claude Code precedence: API-key env > OAuth-token env > keychain; \
             #10413)",
            ambient.join(" ")
        )
        .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    }
    // The same precedence the adapter resolves its `--model` by, read off the
    // argv this process hands over: an explicit flag wins, then `LOOM_MODEL`.
    let (model, _) = adapter_launch_facts("claude", args);
    let refused = |detail: String| {
        LaunchError::config(format!(
            "Claude account selection failed (drawn by the launcher for spawn-claude.sh, EX_CONFIG \
             78): {detail}"
        ))
        .with_stage(LaunchStage::Credential)
    };
    let workspace = crate::cli::tokens::resolve_tokens_workspace(&root.display().to_string())
        .map_err(|error| refused(error.to_string()))?;
    let selected = crate::tokens_pool::select::select_launch_seat(
        &workspace,
        crate::tokens_pool::select::LaunchSeatRequest {
            model: model.as_deref(),
            pin_account: pin_account.as_deref(),
            rotate_from: crate::tokens_pool::select::RotateFrom::Launch,
            auto_unpin: true,
        },
    )
    .map_err(|error| refused(error.0))?;
    if selected.key.is_empty() {
        return Err(refused(format!(
            "token selection returned an empty key for account '{}'",
            selected.name
        )));
    }
    // What `eval "$(tokens select --export)"` leaves in the adapter's own
    // environment: the credential, the seat's name, and its upstream identity
    // when the pool's manifest carries one.
    command
        .env("CLAUDE_CODE_OAUTH_TOKEN", &selected.key)
        .env("LOOM_TOKEN_NAME", &selected.name);
    if let Some(upstream_id) = selected.upstream_id {
        command.env("LOOM_ACCOUNT_UPSTREAM_ID", upstream_id);
    }
    writeln!(
        log,
        "spawn-worker: claude account={} (mode={}; drawn by the launcher for spawn-claude.sh, #15975)\n\
         {}{}",
        selected.name,
        selected.mode,
        crate::sweep_registry::crash_signals::ACCOUNT_LOG_MARKER,
        selected.name
    )
    .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    Ok(())
}

/// The `--model`/`--effort` a legacy adapter launch resolves, read off the
/// child's own argv and the adapters' documented env tier (#14167): an
/// explicit flag wins, then `LOOM_MODEL` / `LOOM_EFFORT` (plus
/// `LOOM_CODEX_MODEL` for codex, its static per-seat default), then nothing.
/// Beyond that tier the adapter picks its own, so an absent value stays
/// absent rather than being filled with a configured guess. `--` ends
/// adapter flags, and a prompt or config value that looks like a flag is
/// data, mirroring `codex_adapter_args`' scan. For codex an explicit
/// `-c model_reasoning_effort=` is the highest-precedence effort (#14414).
fn adapter_launch_facts(
    runtime: &str,
    args: &[std::ffi::OsString],
) -> (Option<String>, Option<String>) {
    let (model, effort) = adapter_flag_facts(args);
    let env_effort = nonempty_env("LOOM_EFFORT");
    if runtime == "codex" {
        let config = adapter_effort_config(args);
        if model.is_none() {
            // #14302: spawn-codex.sh splits the env-tier model on its first `@`
            // (`model@effort`, #8387) when no `-m` is present; record the base
            // and the suffix it actually launches with, not the raw string.
            let sources = [nonempty_env("LOOM_MODEL"), nonempty_env("LOOM_CODEX_MODEL")];
            let (model, suffix) = codex_env_model_split(sources.each_ref().map(Option::as_deref));
            return (model, codex_effort(config, effort, env_effort, suffix));
        }
        return (model, codex_effort(config, effort, env_effort, None));
    }
    let model = model.or_else(|| nonempty_env("LOOM_MODEL"));
    (model, effort.or(env_effort))
}

/// spawn-codex.sh's effort precedence, highest first: explicit
/// `-c model_reasoning_effort=`, `--effort`, `LOOM_EFFORT`, then the
/// `model@effort` suffix. An explicit config key is what codex launches with
/// even when its value is blank, so a blank one reports absent rather than
/// falling through to a lower tier the adapter would not have used.
fn codex_effort(
    config: CodexEffortConfig<'_>,
    flag: Option<String>,
    env: Option<String>,
    suffix: Option<String>,
) -> Option<String> {
    match config {
        CodexEffortConfig::Explicit(value) if !value.trim().is_empty() => Some(value.to_owned()),
        CodexEffortConfig::Explicit(_) | CodexEffortConfig::Suppressed => None,
        CodexEffortConfig::Unset => flag.or(env).or(suffix),
    }
}

/// spawn-codex.sh's `model@effort` split over the env tier (`LOOM_MODEL`,
/// then `LOOM_CODEX_MODEL`), used only when argv has no `-m`. Each source is
/// split on its first `@`; an empty base falls through to the next source
/// (its suffix is discarded), an empty suffix means no effort. Deliberately
/// not `model_tiers::base_of`, which lower-cases and would change the
/// recorded model. Private workspace admission takes the raw configured model.
fn codex_env_model_split(sources: [Option<&str>; 2]) -> (Option<String>, Option<String>) {
    for value in sources.into_iter().flatten() {
        let (base, suffix) = value.split_once('@').unwrap_or((value, ""));
        if !base.trim().is_empty() {
            return (Some(base.to_owned()), (!suffix.trim().is_empty()).then(|| suffix.to_owned()));
        }
    }
    (None, None)
}

enum CodexEffortConfig<'a> {
    Unset,
    Suppressed,
    Explicit(&'a str),
}

/// Read the last genuine config assignment. The launcher also suppresses its
/// fallback for any inline config containing this text, even inside another
/// key's value. In that case alone there is no effort assignment to report.
fn adapter_effort_config(args: &[std::ffi::OsString]) -> CodexEffortConfig<'_> {
    const KEY: &[u8] = b"model_reasoning_effort=";
    let mut explicit = None;
    let mut suppress_fallback = false;
    let mut args = args.iter().map(|arg| arg.as_encoded_bytes());
    while let Some(arg) = args.next() {
        let config = match arg {
            b"--" => break,
            b"-c" | b"--config" => args.next(),
            b"-p" | b"--prompt" | b"-m" | b"--model" | b"--effort" | b"-s" | b"--sandbox"
            | b"--log" | b"--profile" => {
                args.next();
                continue;
            }
            _ => {
                let inline = arg
                    .strip_prefix(b"-c=")
                    .or_else(|| arg.strip_prefix(b"--config="));
                suppress_fallback |=
                    inline.is_some_and(|kv| kv.windows(KEY.len()).any(|w| w == KEY));
                inline
            }
        };
        if let Some(value) = config.and_then(|kv| kv.strip_prefix(KEY)) {
            explicit = Some(value);
        }
    }
    match explicit {
        Some(value) => std::str::from_utf8(value).map_or(CodexEffortConfig::Suppressed, |value| {
            CodexEffortConfig::Explicit(value.trim_matches(['"', '\'']))
        }),
        None if suppress_fallback => CodexEffortConfig::Suppressed,
        None => CodexEffortConfig::Unset,
    }
}

/// The argv-only half of [`adapter_launch_facts`]: the explicit
/// `--model`/`--effort` flags, env-free so it is unit-testable without
/// racing the process environment.
fn adapter_flag_facts(args: &[std::ffi::OsString]) -> (Option<String>, Option<String>) {
    let mut model = None;
    let mut effort = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        match arg {
            "--" => break,
            "-m" | "--model" => model = args.next().and_then(|s| s.to_str()).map(str::to_owned),
            "--effort" => effort = args.next().and_then(|s| s.to_str()).map(str::to_owned),
            "-p" | "--prompt" | "-s" | "--sandbox" | "-c" | "--config" | "--log" | "--profile" => {
                args.next();
            }
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--model=")
                    .or_else(|| arg.strip_prefix("-m="))
                {
                    model = Some(value.to_owned());
                } else if let Some(value) = arg.strip_prefix("--effort=") {
                    effort = Some(value.to_owned());
                }
            }
        }
    }
    // An empty value is absent, not empty: the dispatch treats `--model ""`
    // as unset, and a blank never names a model.
    (
        model.filter(|value| !value.trim().is_empty()),
        effort.filter(|value| !value.trim().is_empty()),
    )
}

/// Native sweep workers authenticate through their harness, not Claude's pool.
pub fn uses_native_sweep(root: &Path) -> bool {
    uses_native_role(root, "sweep-lifecycle")
}

/// [`uses_native_sweep`] for an arbitrary role: does this root's binding for
/// `role` resolve to a native harness runtime? The work finder's pool
/// pre-flight asks this for `builder` — the role of the step whose dispatch
/// it gates since #11909 — not for the sweep (#13983).
pub fn uses_native_role(root: &Path, role: &str) -> bool {
    crate::runtime_admission::resolve_binding(root, role, None)
        .is_ok_and(|(runtime, _)| is_native(&runtime))
}

pub fn is_native(runtime: &str) -> bool {
    Harness::parse(runtime).is_some()
}

/// Where a native harness or a host shell adapter runs when launched from `root`
/// (#17963). Only a native harness enters native containment.
#[must_use]
pub(crate) fn adapter_environment(
    runtime: &str,
    adapter: &Path,
    root: &Path,
) -> crate::capability::LaunchEnvironment {
    use crate::capability::LaunchEnvironment;
    let native = is_native(runtime);
    if !native
        && !matches!(
            adapter.file_name().and_then(|f| f.to_str()),
            Some("spawn-agy.sh" | "spawn-aider.sh" | "spawn-gemini.sh" | "spawn-generic.sh")
        )
    {
        return LaunchEnvironment::Unresolved;
    }
    if nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some() {
        return LaunchEnvironment::Seat;
    }
    // Only the Harness::parse arm of spawn-worker selects native containment.
    if !native {
        return LaunchEnvironment::Host;
    }
    let seated = runtime == crate::tokens_pool::opencode_seat::RUNTIME
        && nonempty_env("LOOM_ACCOUNT_PROVIDER").is_some_and(|p| p.eq_ignore_ascii_case(runtime));
    let config = crate::config_resolver::resolve_effective_config(root);
    if seated || containment::enabled(&config) {
        LaunchEnvironment::Seat
    } else {
        LaunchEnvironment::Host
    }
}

fn workspace(scripts: Option<&Path>) -> Result<PathBuf, LaunchError> {
    if let Some(root) = std::env::var_os("LOOM_WORKSPACE").filter(|v| !v.is_empty()) {
        return Ok(root.into());
    }
    if let Some(parent) =
        crate::git_utils::git_common_dir_bounded(Path::new("."), std::time::Duration::from_secs(5))
            .and_then(|common| common.parent().map(Path::to_path_buf))
    {
        return Ok(parent);
    }
    scripts
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| LaunchError::config("cannot locate workspace"))
}

/// Point `command`'s stdout/stderr at the `--log` file (creating its directory
/// if needed) and hand back a writer onto the SAME destination, so the
/// dispatcher's own marker lines interleave with the worker's output instead
/// of splitting across two sinks. With no `--log`, both stay on stderr.
fn attach_log(command: &mut Command, path: Option<&Path>) -> Result<Box<dyn Write>, LaunchError> {
    let Some(path) = path else {
        return Ok(Box::new(std::io::stderr()));
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| LaunchError::config(format!("cannot create log directory: {e}")))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| LaunchError::config(format!("cannot open worker log: {e}")))?;
    command.stdout(
        file.try_clone()
            .map_err(|e| LaunchError::config(e.to_string()))?,
    );
    command.stderr(
        file.try_clone()
            .map_err(|e| LaunchError::config(e.to_string()))?,
    );
    Ok(Box::new(file))
}

fn scripts_dir(root: &Path) -> PathBuf {
    let installed = root.join(".loom/scripts");
    if installed.is_dir() {
        installed
    } else {
        root.join("defaults/scripts")
    }
}

pub fn run(args: WorkerArgs) -> Result<(), LaunchError> {
    use crate::{
        observability::lifecycle,
        telemetry::trace::{SpanName, SpanStatus},
    };
    // Inspect explicitly opted-in replay jobs before workspace config, runtime
    // fallback, or account selection. Qualification always stops before exec;
    // `admit-v1` returns a bound ReplayProof that stays attached through exec.
    let replay_proof = match std::env::var_os("LOOM_2AM_REPLAY") {
        Some(mode) => Some(replay::enter(&mode, &args)?),
        None => None,
    };
    let root = match &replay_proof {
        Some(proof) => proof.workspace().to_path_buf(),
        None => workspace(args.scripts_dir.as_deref())?,
    };
    let role = nonempty_env("LOOM_ROLE").or_else(|| {
        Options::parse(&args.args).ok().and_then(|o| {
            o.prompt
                .and_then(|p| prompt::role_invocation(&p).map(|(r, _)| r.to_owned()))
        })
    });
    let attempt = role
        .as_deref()
        .and_then(|r| lifecycle::worker_attempt(&root, r));
    let preflight = attempt
        .as_ref()
        .and_then(|a| a.child(SpanName::RuntimePreflight, Default::default()))
        .or_else(|| lifecycle::inherited(&root, SpanName::RuntimePreflight, Default::default()));
    let mut resolved_runtime = None;
    let result = prepare_worker(
        args,
        &root,
        role.as_deref(),
        preflight.as_ref(),
        attempt.as_ref(),
        &mut resolved_runtime,
        replay_proof.as_ref(),
    )
    .and_then(PreparedWorker::launch);
    if let Some(span) = preflight {
        // A rejected preflight is one of the two shapes an operator reports
        // ("the attempt failed in 300 ms with no runtime span"): record the
        // host memory state at the rejection and the fixed reason. No
        // LaunchError text goes into span attributes — the 256-byte,
        // allowlist-bounded surface never carries free-form error messages.
        // #14634: the typed boundary (`loom.admission.stage`) and the
        // runtime the launcher resolved before rejecting
        // (`loom.launch.runtime` / `loom.launch.source`) ride along as the
        // bounded facts the launcher could prove at this boundary.
        let stage = result.as_ref().err().and_then(|error| error.stage);
        let mut attributes = rejection_attributes(stage, resolved_runtime.as_ref());
        attributes.extend(lifecycle::host_attributes());
        span.finish_attributes(SpanStatus::Error, attributes);
    }
    if let Some(span) = attempt {
        let outcome = if result
            .as_ref()
            .err()
            .is_some_and(|error| matches!(error.code, 126 | 127))
        {
            "spawn_failed"
        } else {
            "rejected"
        };
        // #9420: the runtime was never reached, so this attempt's interval
        // measures admission overhead, not the stage's work.
        span.finish_attempt(outcome, SpanStatus::Error, Some(false));
    }
    result
}

fn rejection_attributes(
    stage: Option<LaunchStage>,
    resolution: Option<&LaunchRuntime>,
) -> crate::telemetry::trace::TraceAttributes {
    let mut attributes = crate::observability::lifecycle::attributes(&[
        ("loom.result", "rejected"),
        ("loom.admission.reason", "preflight-rejected"),
    ]);
    if let Some(stage) = stage {
        attributes.insert("loom.admission.stage".into(), stage.as_str().into());
    }
    if let Some(resolution) = resolution {
        let runtime = match resolution.runtime.as_str() {
            "aider" => "aider",
            "agy" => "agy",
            "claude" => "claude",
            "codex" => "codex",
            "gemini" => "gemini",
            name => Harness::parse(name).map_or("other", Harness::name),
        };
        attributes.insert("loom.launch.runtime".into(), runtime.into());
        attributes.insert("loom.launch.source".into(), resolution.source.as_str().into());
    }
    attributes
}

/// The billing class of a native-harness launch (#10749). The profile is
/// re-looked-up for its declared `billing` and whether it names a credential.
fn native_llm_billing(
    selection: &profiles::Selection,
    config: &serde_json::Value,
    credential_source: &str,
) -> crate::observability::llm_billing::LlmBilling {
    let profile = selection
        .profile
        .as_deref()
        .and_then(|name| profiles::lookup(Some(name), config).ok())
        .map(|(_, profile)| profile);
    crate::observability::llm_billing::LlmBilling::native(
        selection.profile.as_deref(),
        profile.as_ref().and_then(|p| p.billing.as_deref()),
        profile.as_ref().map_or_else(
            || !selection.credential_sources.is_empty(),
            |p| p.credential_env.is_some(),
        ),
        credential_source,
    )
}

/// The runtime this launch runs on, and where that choice came from: the
/// role binding (`LOOM_ROLE` → `runtime_admission::resolve_binding`), then
/// `LOOM_RUNTIME`, then `runtimes.default`, then the built-in `claude`. The
/// single source of truth for the launch's runtime — downstream attribution
/// (e.g. the egress proxy's observe tags, #11300) takes this value rather than
/// rereading the environment.
pub(crate) struct LaunchRuntime {
    pub(crate) runtime: String,
    source: RuntimeSource,
    source_label: &'static str,
}

pub(crate) fn resolve_launch_runtime(
    root: &Path,
    config: &serde_json::Value,
) -> Result<LaunchRuntime, LaunchError> {
    let (runtime, source, source_label) = if let Some(role) = nonempty_env("LOOM_ROLE") {
        let (runtime, source) = crate::runtime_admission::resolve_binding(root, &role, None)
            .map_err(|e| LaunchError::config(e.diagnostic()))?;
        let source_label = source.as_str();
        (runtime, source, source_label)
    } else if let Some(runtime) = nonempty_env("LOOM_RUNTIME") {
        (runtime, RuntimeSource::GlobalEnvironment, "env (LOOM_RUNTIME)")
    } else if let Some(runtime) = config
        .pointer("/runtimes/default")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        (runtime.into(), RuntimeSource::DefaultConfig, "config (runtimes.default)")
    } else {
        ("claude".into(), RuntimeSource::BuiltIn, "default")
    };
    Ok(LaunchRuntime {
        runtime,
        source,
        source_label,
    })
}

/// Open the launch's own log sink: the `--log` file the launch declares
/// (created, appended), else the process stderr every dispatch surface
/// captures as the dispatch log.
fn open_launch_log(path: Option<&Path>) -> Result<Box<dyn Write>, LaunchError> {
    match path {
        None => Ok(Box::new(std::io::stderr())),
        Some(path) => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(|e| {
                    LaunchError::config(format!("cannot create log directory: {e}"))
                })?;
            }
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| LaunchError::config(format!("cannot open worker log: {e}")))?;
            Ok(Box::new(file))
        }
    }
}

/// The launcher's resolved-runtime record (#14634): which runtime the
/// launcher resolved and from which tier, written before any admission,
/// profile, credential or containment check can reject the launch — so a
/// rejected preflight's log proves the selection instead of leaving it
/// unknown.
fn record_resolved_runtime(
    log: &mut dyn Write,
    runtime: &str,
    source: &str,
) -> Result<(), LaunchError> {
    writeln!(log, "spawn-worker: runtime={runtime} (from {source})\n# LOOM_RUNTIME_RESOLVED runtime={runtime}")
        .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))
}

/// The prompt the adapter receives: `prompt` with the registered prompt
/// modifier applied, exactly as the launch rewrites its `-p` value. Admission
/// sizes this, not the bare role prompt. An unresolvable modifier leaves the
/// prompt as is; the launch itself refuses that case.
pub(crate) fn modified_adapter_prompt(root: &Path, runtime: &str, prompt: &str) -> String {
    let config = crate::config_resolver::resolve_effective_config(root);
    match resolve_prompt_modifier(&config, runtime) {
        Ok(Some(transform)) => transform.apply(prompt),
        _ => prompt.to_owned(),
    }
}

/// The single-step caller's prompt modifier as a transform for `runtime`
/// (#15017), `None` when the caller named none.
///
/// A name the launch cannot honor is a `prompt_modifier` preflight rejection:
/// the run must never proceed plain under the modifier's name.
fn resolve_prompt_modifier(
    config: &serde_json::Value,
    runtime: &str,
) -> Result<Option<crate::prompt_modifier::Transform>, LaunchError> {
    let Some(name) = crate::prompt_modifier::current() else {
        return Ok(None);
    };
    crate::prompt_modifier::resolve(config, runtime, name)
        .map(Some)
        .map_err(|rejection| {
            LaunchError::config(rejection.describe(name, runtime))
                .with_stage(LaunchStage::PromptModifier)
        })
}

/// Everything that must stay live until the worker is handed off, including
/// the private seat's lease or the replay proof that must be checked at exec.
struct PreparedWorker<'a> {
    command: Command,
    log: Box<dyn Write>,
    proxy: Option<egress_proxy::Prepared>,
    runtime_span: Option<crate::observability::lifecycle::Span>,
    _private_selection: Option<crate::tokens_pool::private_workspace::dispatch::Selection>,
    replay: Option<&'a replay::ReplayProof>,
}

impl PreparedWorker<'_> {
    /// Native container and seat transports complete their own preflight.
    fn transport(
        command: Command,
        log: Box<dyn Write>,
        proxy: Option<egress_proxy::Prepared>,
    ) -> Self {
        Self {
            command,
            log,
            proxy,
            runtime_span: None,
            _private_selection: None,
            replay: None,
        }
    }

    fn launch(mut self) -> Result<(), LaunchError> {
        if let Some(proof) = self.replay {
            proof.hold(&mut self.command)?;
        }
        let result = if let Some(prepared) = self.proxy {
            // The launcher serves the credential proxy for the lifetime of the child.
            egress_proxy::run_with_proxy(prepared, self.command, &mut self.log)
        } else {
            exec(self.command)
        };
        if let Some(span) = self.runtime_span {
            let mut attrs =
                crate::observability::lifecycle::attributes(&[("loom.result", "spawn_failed")]);
            attrs.insert(
                crate::observability::lifecycle::FAILURE_CLASS.into(),
                "launch-failed".into(),
            );
            attrs.insert(
                crate::telemetry::trace::STATUS_MESSAGE.into(),
                "runtime run ended with spawn_failed (launch-failed)".into(),
            );
            span.finish_attributes(crate::telemetry::trace::SpanStatus::Error, attrs);
        }
        result
    }
}

fn prepare_worker<'a>(
    args: WorkerArgs,
    root: &Path,
    invocation_role: Option<&str>,
    preflight: Option<&crate::observability::lifecycle::Span>,
    attempt: Option<&crate::observability::lifecycle::Span>,
    resolved_runtime: &mut Option<LaunchRuntime>,
    replay_proof: Option<&'a replay::ReplayProof>,
) -> Result<PreparedWorker<'a>, LaunchError> {
    let mut trace_identity = crate::telemetry::trace::TraceAttributes::new();
    // #17560: whether the burst overlay was in force is a fact of this
    // launch's configuration, read with the configuration itself; the span
    // below reports it even if the overlay changes before the span is written.
    let (config, burst) = crate::config_resolver::resolve_launch_config(root);
    let resolution = resolve_launch_runtime(root, &config)
        .map_err(|e| e.or_stage(LaunchStage::RuntimeResolution))?;
    let runtime = resolution.runtime.clone();
    let source = resolution.source_label;
    if runtime.is_empty()
        || !runtime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(
            LaunchError::config("invalid runtime name").with_stage(LaunchStage::RuntimeResolution)
        );
    }
    // #14634: record the launcher's resolved runtime BEFORE any admission,
    // profile, credential or containment check can reject the launch. A
    // rejected preflight's log then proves which runtime the launcher
    // resolved ("all three went to OpenCode") instead of leaving it unknown.
    // The write itself sits in each launch arm below (a native launch's
    // record goes to its declared `--log` file, a legacy adapter's to the
    // captured stderr), preserving the exact sink contract the old
    // post-check write had; only the position moved ahead of the checks, and
    // every consumer anchors on the line's content, not the launch's
    // success.
    *resolved_runtime = Some(resolution);
    let mut log: Box<dyn Write> = Box::new(std::io::stderr());
    // #14167: identity facts ride every runtime span, for every runtime —
    // the repo/item scope the inherited execution root carries, plus the
    // sweep id and role the dispatcher pinned into this process's
    // environment. Stamped before the runtime-specific branches so a legacy
    // adapter's span carries them too; the native branch below refines model
    // and effort from the profile it selected, and the legacy branch reads
    // its launch facts off the handed-over argv.
    trace_identity.extend(crate::observability::lifecycle::inherited_scope(root));
    if let Some(sweep) = nonempty_env("LOOM_SWEEP_ID") {
        trace_identity.insert("loom.sweep_id".into(), sweep);
    }
    if let Some(role) = invocation_role {
        trace_identity.insert("loom.role".into(), role.to_owned());
    }
    // #17560: an uncovered workspace on an active crew host reads `false`.
    trace_identity.insert(
        crate::fleet_burst::overlay::ACTIVE_ATTRIBUTE.into(),
        if burst { "true" } else { "false" }.into(),
    );
    let scripts = args.scripts_dir.unwrap_or_else(|| scripts_dir(root));
    // #11300 slice 3, item 5: an uncontained native launch whose profile
    // declares `credentialProxy` arms a loopback-only proxy inside the native
    // arm below and is served here, in place of the `exec`. Declared out here
    // because the arm's `selection` (and everything it resolved) dies with it.
    let mut native_prepared: Option<egress_proxy::Prepared> = None;
    // #15418: the API-key pool account a native harness's (or a pooled
    // tier-3 adapter's) credential ladder resolved for the child — the seat
    // the launch's spans name. Hoisted for the same reason: it is resolved
    // inside the arm below and would die with it.
    let mut pool_account: Option<String> = None;
    let mut codex_account = None;
    let mut command = if let Some(proof) = replay_proof {
        // The supervisor already bound the adapter, arguments and reserved seat.
        // Do not apply checkout prompt modifiers or draw tier-3 credentials.
        record_resolved_runtime(log.as_mut(), &runtime, source)?;
        let role = nonempty_env("LOOM_ROLE").ok_or_else(|| {
            LaunchError::config("replay admission: missing LOOM_ROLE")
                .with_stage(LaunchStage::RoleAdmission)
        })?;
        if !proof.satisfies(&runtime, &role) {
            return Err(LaunchError::config("replay admission: runtime or role changed")
                .with_stage(LaunchStage::RoleAdmission));
        }
        let admitted = crate::runtime_admission::resolve_and_admit_in(
            root,
            &role,
            Some(&runtime),
            crate::runtime_admission::AdmissionContext::Replay(proof),
        )
        .map_err(|e| LaunchError::config(e.diagnostic()).with_stage(LaunchStage::RoleAdmission))?;
        if let Some(execution) = &admitted.execution {
            writeln!(
                log,
                "{}{}",
                crate::runtime_admission::CONTAINMENT_LOG_MARKER,
                execution.summary()
            )
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
        }
        codex_account = Some(proof.account().to_owned());
        let mut command = Command::new(scripts.join("spawn-codex.sh"));
        command.args(&args.args);
        command
    } else if let Some(harness) = Harness::parse(&runtime) {
        let options =
            Options::parse(&args.args).map_err(|e| e.or_stage(LaunchStage::WorkerOptions))?;
        record_resolved_runtime(
            open_launch_log(options.log.as_deref())
                .map_err(|e| e.or_stage(LaunchStage::LogWrite))?
                .as_mut(),
            &runtime,
            source,
        )?;
        // #15017: checked here, on the host, before admission, containment and
        // credentials — a contained launch's re-exec'd copy re-resolves it.
        let prompt_modifier = resolve_prompt_modifier(&config, &runtime)?;
        // A role-tagged invocation must meet the same capabilities as daemon dispatch.
        // Free-form prompts remain available for controlled, isolated experiments.
        let role = nonempty_env("LOOM_ROLE");
        let prompt_role = options
            .prompt
            .as_deref()
            .and_then(prompt::role_invocation)
            .map(|(r, _)| r);
        // #11400: judge exclusion against the profile this launch will select —
        // an explicit `--profile` — not the env/default profile it overrides.
        let launch_profile = options
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        for role in role.as_deref().into_iter().chain(prompt_role) {
            crate::runtime_admission::resolve_and_admit_profiled(
                root,
                role,
                Some(&runtime),
                launch_profile,
                crate::runtime_admission::AdmissionContext::Host,
            )
            .map_err(|e| {
                LaunchError::config(e.diagnostic()).with_stage(LaunchStage::RoleAdmission)
            })?;
        }
        let mut selection = profiles::select(&runtime, &options, &config)
            .map_err(|e| e.or_stage(LaunchStage::ProfileSelection))?;
        // #15527: the proxy handoff is the host launcher's own argument to the
        // contained re-exec. Anything else supplying it (a hand-built argv, a
        // stale wrapper) is refused before any listener, container or harness.
        if options.egress_proxy_base_url.is_some()
            && nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_none()
        {
            return Err(LaunchError::config(format!(
                "{} is an internal argument of the contained re-exec and is not accepted on the \
                 host",
                egress_proxy::BASE_URL_ARG
            ))
            .with_stage(LaunchStage::WorkerOptions));
        }
        // #11400: the profile actually selected (an explicit `--profile` may
        // differ from the one admission judged) must not exclude this role.
        if let Some(name) = selection.profile.as_deref() {
            for role in role.as_deref().into_iter().chain(prompt_role) {
                let Some(canonical) = crate::runtime_admission::canonical_role(role) else {
                    continue;
                };
                // A native sweep runs every phase in this one session.
                let phases: &[&str] = if canonical == "sweep-lifecycle" {
                    &["builder", "curator", "judge", "doctor"]
                } else {
                    &[canonical]
                };
                for &checked in phases {
                    if profiles::excluded_role(&runtime, Some(name), checked, &config).is_some() {
                        return Err(LaunchError::config(format!(
                            "model profile {name:?} excludes role {checked:?} (excludedRoles, #11400)"
                        ))
                        .with_stage(LaunchStage::ProfileRoleExcluded));
                    }
                }
            }
        }
        trace_identity.insert("loom.provider".into(), selection.provider.clone());
        trace_identity.insert("loom.model".into(), selection.model.clone());
        if let Some(effort) = &selection.effort {
            trace_identity.insert("loom.effort".into(), effort.clone());
        }
        if let Some(model) = &options.model {
            trace_identity.insert("loom.configured_model".into(), model.clone());
        }

        // #9473: decided after profile selection and before both containment
        // and the credential ladder — a routed launch reads no provider key.
        // Reads no secret yet; an opted-in profile it cannot route refuses.
        let gateway = llm_gateway::plan(&runtime, &selection, &config)
            .map_err(|e| e.or_stage(LaunchStage::GatewayPlan))?;

        // #14370: a launch that names a registered OpenCode seat (the identity
        // pair `LOOM_ACCOUNT_PROVIDER=opencode` + `LOOM_ACCOUNT_NAME`) runs in
        // that seat's persistent container instead. Decided here — after
        // admission and profile selection, before the ephemeral containment
        // and prompt expansion below, both of which must happen inside the
        // seat, against its own directories — and handed to the seat transport
        // (`session-exec opencode-seat`), which re-runs this dispatcher inside
        // the container exactly as the ephemeral shape re-runs it.
        if let opencode_seat::Route::Seat(name) = opencode_seat::route(&runtime)? {
            if gateway.is_some() {
                return Err(LaunchError::config(
                    "this launch names an OpenCode seat but its model profile is routed through \
                     the LLM gateway, which a seat does not support yet; unset LOOM_ACCOUNT_PROVIDER \
                     to launch on the host, or drop the profile from LOOM_LLM_GATEWAY_PROFILES \
                     (#9473)",
                )
                .with_stage(LaunchStage::Containment));
            }
            // The credential must travel in the exec's process environment: a
            // host-side substitution proxy would never be reached from the seat.
            // Armed exactly when the uncontained path would arm one
            // (`egress_proxy::prepare_scoped`): the toggle on, and a profile
            // that declares a proxy. A declaration under a flag-off toggle is
            // not an armed proxy and must not refuse the seat.
            if egress_proxy::enabled(&config) && selection.credential_proxy.is_some() {
                return Err(LaunchError::config(
                    "this launch names an OpenCode seat but its model profile turns on credential \
                     substitution (credentialProxy), which a seat does not support: the credential \
                     must travel in the exec's process environment. Unset LOOM_ACCOUNT_PROVIDER to \
                     launch on the host",
                )
                .with_stage(LaunchStage::Containment));
            }
            // The seat holds its own login in its data directory; a host
            // snapshot would be copied over it by the in-container provisioning.
            if std::env::var_os("LOOM_NATIVE_AUTH_FILE").is_some_and(|value| !value.is_empty()) {
                return Err(LaunchError::config(format!(
                    "this launch names OpenCode seat {name:?} but LOOM_NATIVE_AUTH_FILE is set: \
                     the seat holds its own login and an external snapshot would overwrite it. \
                     Unset it, or launch on the host"
                ))
                .with_stage(LaunchStage::Containment));
            }
            let daemon =
                crate::daemon_bin_resolve::resolve_daemon_bin().map_err(LaunchError::config)?;
            let mut command =
                opencode_seat::exec_command(&daemon, root, &selection, &args.args, &|name| {
                    nonempty_env(name).is_some()
                });
            // The item scope of the host's `accounts.session.seatEnv`, which
            // the seat's exec forwards by name. No host secret path: the
            // session runs in the seat container.
            crate::seat_env::apply_to_launch(&mut command, root, &runtime, &args.args, false)
                .map_err(|error| {
                    LaunchError::config(format!("seat environment refused: {error:#}"))
                })?;
            let mut log = attach_log(&mut command, options.log.as_deref())
                .map_err(|e| e.or_stage(LaunchStage::LogWrite))?;
            opencode_seat::write_launch_log(&mut log, &name, attempt.map(|span| span.context()))
                .map_err(|e| {
                    LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
                })?;
            log.flush().map_err(|e| {
                LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
            })?;
            return Ok(PreparedWorker::transport(command, log, None));
        }

        // Per-sweep ephemeral containment (issue #8403). Decided here, after
        // admission and profile selection (so a misconfigured launch still
        // fails fast on the host) but BEFORE prompt expansion and binding
        // provisioning — both of those must happen inside the container,
        // against its own isolated directories, not against the shared
        // workspace the host would use.
        if let Some(profile) = containment::resolve(&config) {
            if gateway.is_some() {
                return Err(LaunchError::config(
                    "this model profile is routed through the LLM gateway, which contained \
                     launches do not support yet; turn off runtimes.containment.native or \
                     drop the profile from LOOM_LLM_GATEWAY_PROFILES (#9473)",
                )
                .with_stage(LaunchStage::Containment));
            }
            // Forward the profile's credential variables by NAME: every
            // declared source (profile resolution re-runs inside the container
            // and fails closed on an unset required source), plus each mapped
            // child variable, which covers an operator who exported the target
            // name directly instead of the source.
            let credentials: Vec<&str> = selection
                .credential_sources
                .iter()
                .map(String::as_str)
                .chain(
                    selection
                        .credentials
                        .iter()
                        .flat_map(|(source, target)| [source.as_str(), target.as_str()]),
                )
                .collect();
            // #8674: with credential substitution on, the real credential is
            // resolved HERE, on the host, and the container is given a
            // per-launch placeholder plus a base URL pointing at a host-side
            // proxy. `prepare` fails closed — it never silently reverts to
            // forwarding the real value — and returns `None` only when the
            // feature is off or the profile opts out.
            let prepared = egress_proxy::prepare(root, &selection, &config, &runtime)
                .map_err(|e| e.or_stage(LaunchStage::EgressProxy))?;
            // #15527: a config-side redirect (`baseUrlConfig`) is applied by the
            // in-container copy, which provisions the OpenCode config; it gets
            // the proxy URL as a REQUIRED argument (see
            // `Prepared::contained_worker_args`).
            let worker_args = match &prepared {
                Some(prepared) => prepared.contained_worker_args(&selection, &runtime, &args.args),
                None => args.args.clone(),
            };
            let mut command = containment::docker_command(
                &profile,
                root,
                &std::env::current_dir().map_err(|e| LaunchError::config(e.to_string()))?,
                options.log.as_deref(),
                &worker_args,
                &credentials,
                prepared.as_ref().map(|p| &p.injection),
            )
            .map_err(|e| e.or_stage(LaunchStage::Containment))?;
            llm_gateway::scrub(&mut command);
            command.env_remove(AGY_WORKER_DAEMON_BIN_ENV);
            let mut log = attach_log(&mut command, options.log.as_deref())
                .map_err(|e| e.or_stage(LaunchStage::LogWrite))?;
            writeln!(log, "{}", profile.dispatch_marker())
                .map_err(|e| LaunchError::config(e.to_string()))?;
            if let Some(prepared) = prepared {
                writeln!(log, "{}", prepared.dispatch_marker())
                    .and_then(|()| log.flush())
                    .map_err(|e| LaunchError::config(e.to_string()))?;
                return Ok(PreparedWorker::transport(command, log, Some(prepared)));
            }
            log.flush()
                .map_err(|e| LaunchError::config(e.to_string()))?;
            return Ok(PreparedWorker::transport(command, log, None));
        }
        // Inside the container, the re-exec'd copy falls through to here (the
        // sentinel made `resolve` return `None`). Materialize the per-launch
        // directories the outer half only NAMED — a no-op on the host (#8565).
        containment::materialize_launch_dirs();
        // Fails closed (78) only when this host has a pool for the profile's
        // credential provider and none of its accounts is usable (#8401).
        let gateway = gateway
            .map(llm_gateway::Plan::open)
            .transpose()
            .map_err(|e| e.or_stage(LaunchStage::GatewayPlan))?;
        // #11300 slice 3, item 5: substitute the credential for an
        // UNCONTAINED native launch through a loopback-only proxy. Host side
        // only — the in-container copy must never arm a second proxy (its
        // credential is the placeholder already, and the real one is not
        // present there).
        // A gateway-routed profile never reaches here with an armed proxy:
        // `llm_gateway::plan` refuses that pairing (gated on the same switch).
        let prepared = if gateway.is_none() && nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_none() {
            egress_proxy::prepare_native(root, &selection, &config, &runtime)
                .map_err(|e| e.or_stage(LaunchStage::EgressProxy))?
        } else {
            None
        };
        let credential = match (&gateway, &prepared) {
            (Some(route), _) => {
                route.adapt(&runtime, &mut selection);
                route.credential()
            }
            (None, Some((_, resolved))) => resolved.clone(),
            (None, None) => credential::resolve(root, &selection)
                .map_err(|e| e.or_stage(LaunchStage::Credential))?,
        };
        // An account name only when the pool decided (`Source::Pool`); a
        // credential from the environment, the gateway or nothing names none.
        pool_account = credential.account.clone();
        // #15527: the contained OpenCode proxy handoff, validated before the
        // prompt is expanded or the harness provisioned. Any invalid or
        // conflicting handoff stops the launch here.
        let contained_redirect = options
            .egress_proxy_base_url
            .as_deref()
            .map(|raw| {
                egress_proxy::ContainedRedirect::resolve(
                    raw,
                    &selection,
                    &runtime,
                    nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some(),
                    gateway.is_some(),
                    &credential,
                )
            })
            .transpose()
            .map_err(|e| e.or_stage(LaunchStage::EgressProxy))?;
        // #10749: how this launch is billed, from the profile's declared class
        // and the credential source actually resolved. Enumerated vocabulary
        // plus the profile name only; never a key, account or path.
        let llm_billing = native_llm_billing(&selection, &config, credential.source.as_str());
        llm_billing.stamp(&mut trace_identity);
        let effective_prompt_profile = prompt::resolve_prompt_profile(
            &config,
            role.as_deref().or(prompt_role),
            nonempty_env("LOOM_PROMPT_PROFILE").as_deref(),
        );
        let expanded = options
            .prompt
            .as_deref()
            .map(|p| prompt::expand_with_profile(root, p, Some(&effective_prompt_profile)))
            .transpose()
            .map_err(|e| e.or_stage(LaunchStage::PromptExpansion))?
            // #15017: the one application site for a native harness — after
            // role expansion, so the text follows the whole role prompt.
            .map(|text| match &prompt_modifier {
                Some(transform) => transform.apply(&text),
                None => text,
            });
        // A resolved modifier with no prompt to modify must not launch plain
        // under the modifier's name (provenance and the digest would record a
        // modified run). Same refusal as the legacy arm (#15017).
        if prompt_modifier.is_some() && expanded.is_none() {
            return Err(LaunchError::config(format!(
                "prompt modifier {:?} needs a prompt to modify; refusing to run without it \
                 (#15017)",
                crate::prompt_modifier::current().unwrap_or_default()
            ))
            .with_stage(LaunchStage::PromptModifier));
        }
        let (mut command, agent_scope) = harness
            .command(
                &options,
                &selection,
                &credential,
                expanded.as_deref(),
                root,
                role.is_some() || prompt_role.is_some(),
            )
            .map_err(|e| e.or_stage(LaunchStage::LaunchPrep))?;
        if let Some(route) = &gateway {
            route
                .finish(&runtime, &selection.provider, &mut command)
                .map_err(|e| e.or_stage(LaunchStage::GatewayPlan))?;
        }
        // The substitution overrides the real credential `credential.apply`
        // wrote above, whatever order the two ran in — later wins per name.
        if let Some((prepared, _)) = &prepared {
            let config_option = selection
                .credential_proxy
                .as_ref()
                .and_then(|proxy| proxy.base_url_config.as_deref());
            prepared
                .apply_native_env(&mut command, &selection.provider, config_option)
                .map_err(|e| e.or_stage(LaunchStage::EgressProxy))?;
        }
        // After provisioning, so the patch lands on the config the harness
        // will read — guarded role or free-form, with or without a provider
        // block in the profile.
        if let Some(redirect) = &contained_redirect {
            redirect
                .apply(&mut command, &selection.provider)
                .map_err(|e| e.or_stage(LaunchStage::EgressProxy))?;
        }
        log = attach_log(&mut command, options.log.as_deref())
            .map_err(|e| e.or_stage(LaunchStage::LogWrite))?;
        // Named before the launch record, so the log says up front whether
        // the run that follows is contained.
        if let Some(decision) = agent_scope.decision() {
            writeln!(log, "{decision}").map_err(|e| {
                LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
            })?;
        }
        // `credentialAccount` is an account NAME, never key material (#8401).
        // `promptBytes` (#8506) is the expanded prompt's size, so an E2BIG-class
        // failure or a slow launch is diagnosable from the log alone.
        // `tap` (#8556) is the ordered-preference resolver's own identity for
        // this launch — `<runtime>[:<profile>]`, rendered through
        // `runtime_preference::Tap` so one grep finds the same string in the
        // `# LOOM_RUNTIME_PREFERENCE` marker, this record, and the tap-attributed
        // usage accounting read back off it (`crate::tap_usage`). Derivable from
        // `runtime` + `profile`, and emitted anyway so the accounting key is
        // stated rather than reconstructed by every reader; the profile is what
        // binds *which* provider and credential source, which is why a bare
        // runtime id cannot distinguish a flat-rate coding plan from a metered
        // endpoint reached through the same harness.
        let tap = match selection.profile.as_deref() {
            Some(profile) => crate::runtime_preference::Tap::with_profile(&runtime, profile),
            None => crate::runtime_preference::Tap::runtime(&runtime),
        };
        let launch = serde_json::json!({"schema":1,"runtime":runtime,"tap":tap.to_string(),"provider":selection.provider,"model":selection.model,"profile":selection.profile,"effort":selection.effort,"credentialSource":credential.source.as_str(),"credentialProvider":credential.provider,"credentialAccount":credential.account,"credentialPool":credential.site().map(|site| site.origin()),"usage":"native-json-events","billing":"not-measured","llmBilling":llm_billing.billing,"llmCredentialKind":llm_billing.credential_kind,"prompt_bytes":expanded.as_deref().map(str::len)}).to_string();
        writeln!(log, "# LOOM_LAUNCH {launch}")
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
        if let Some((prepared, _)) = &prepared {
            writeln!(log, "{}", prepared.dispatch_marker())
                .and_then(|()| log.flush())
                .map_err(|e| {
                    LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
                })?;
        }
        if let Some(route) = &gateway {
            writeln!(log, "{}", route.marker(&runtime)).map_err(|e| {
                LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
            })?;
        }
        native_prepared = prepared.map(|(prepared, _)| prepared);
        command
    } else {
        record_resolved_runtime(log.as_mut(), &runtime, source)?;
        // #15017: the one application site for a legacy adapter — its `-p` /
        // `--prompt` value, so `spawn-<runtime>.sh` and the CLI behind it see
        // the modified prompt and nothing else about the argv changes.
        let mut adapter_args = args.args.clone();
        if let Some(transform) = resolve_prompt_modifier(&config, &runtime)? {
            if !crate::prompt_modifier::apply_to_args(&mut adapter_args, &transform) {
                return Err(LaunchError::config(format!(
                    "prompt modifier {:?} needs a -p/--prompt argument to modify; refusing to run \
                     without it (#15017)",
                    crate::prompt_modifier::current().unwrap_or_default()
                ))
                .with_stage(LaunchStage::PromptModifier));
            }
        }
        let runner = scripts.join(format!("spawn-{runtime}.sh"));
        if !runner.is_file() {
            let available = fs::read_dir(&scripts)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter_map(|e| {
                    e.file_name()
                        .to_str()
                        .and_then(|s| s.strip_prefix("spawn-")?.strip_suffix(".sh"))
                        .map(str::to_string)
                })
                .filter(|s| s != "worker")
                .collect::<Vec<_>>();
            return Err(LaunchError::config(format!("Unknown runtime '{runtime}' (resolved from {source}): no runner found at {}. Available runtimes on disk: {}; native: pi opencode kimi", runner.display(), available.join(" ")))
                .with_stage(LaunchStage::RunnerMissing));
        }
        let mut command = Command::new(runner);
        command.args(&adapter_args);
        if nonempty_env("LOOM_PROMPT_PROFILE").is_none() {
            let env_role = nonempty_env("LOOM_ROLE");
            let arg_role = adapter_args.iter().enumerate().find_map(|(idx, arg)| {
                let s = arg.to_str()?;
                if matches!(s, "-p" | "--prompt" | "--print") {
                    adapter_args
                        .get(idx + 1)
                        .and_then(|v| v.to_str())
                        .and_then(prompt::role_invocation)
                        .map(|(r, _)| r)
                } else if let Some(val) = s
                    .strip_prefix("-p=")
                    .or_else(|| s.strip_prefix("--prompt="))
                    .or_else(|| s.strip_prefix("--print="))
                {
                    prompt::role_invocation(val).map(|(r, _)| r)
                } else {
                    prompt::role_invocation(s).map(|(r, _)| r)
                }
            });
            // Forward what the host configured, never the built-in default
            // (#17713): the adapter applies the default to the launch it holds.
            if let Some(configured) =
                prompt::forwarded_prompt_profile(&config, env_role.as_deref().or(arg_role))
            {
                command.env("LOOM_PROMPT_PROFILE", configured);
            }
        }
        if runtime == "agy" {
            let worker_exe = std::env::current_exe().map_err(|e| {
                LaunchError::config(format!(
                    "cannot resolve running loom-daemon executable for agy floor check: {e}"
                ))
                .with_stage(LaunchStage::LaunchPrep)
            })?;
            command.env(AGY_WORKER_DAEMON_BIN_ENV, worker_exe);
        }
        // #14945: a tier-3 runtime whose manifest declares `credentialPool`
        // (the Antigravity `agy` pilot) draws its key from the API-key pool
        // HERE, in the worker process that exec's the runner — the process
        // the in-flight lease names, so the account's shared concurrency cap
        // frees exactly when the CLI run ends. A short-lived helper would
        // count the lease against the wrong PID. See
        // `credential::resolve_tier3` for why the pool is mandatory (no
        // ambient-key escape) and what refuses.
        match crate::runtime_launch::pooled_tier3(root, &runtime) {
            Err(detail) => {
                return Err(LaunchError::config(format!(
                    "runtime {runtime} has a malformed credential-pool declaration: {detail}"
                ))
                .with_stage(LaunchStage::Credential));
            }
            Ok(None) => {}
            Ok(Some(declaration)) => {
                // env > manifest, the tier-3 precedence: an operator's
                // LOOM_MODEL wins and is forwarded once (spawn-generic.sh's
                // modelFlag); the manifest default is set only when the
                // environment did not supply one, so the CLI sees exactly
                // one --model.
                let env_model = nonempty_env("LOOM_MODEL");
                let model = env_model.clone().or_else(|| declaration.model.clone());
                let selected =
                    credential::resolve_tier3(root, &runtime, &declaration, model.as_deref())
                        .map_err(|e| e.or_stage(LaunchStage::Credential))?;
                // The pool's selection is the ONLY value that reaches the
                // child: `Command::env` overrides the inherited one, so an
                // ambient GEMINI_API_KEY neither wins nor rides along. The
                // value never touches argv, and the record below names the
                // account, never the key.
                command.env(&declaration.env_var, &selected.credential.value);
                pool_account = Some(selected.name.clone());
                if env_model.is_none() {
                    if let Some(model) = &model {
                        command.env("LOOM_MODEL", model);
                    }
                }
                if let Some(model) = &model {
                    trace_identity.insert("loom.model".into(), model.clone());
                }
                if let (_, Some(effort)) = adapter_launch_facts(&runtime, &args.args) {
                    trace_identity.insert("loom.effort".into(), effort);
                }
                let launch = credential::tier3_launch_record(&runtime, model.as_deref(), &selected);
                writeln!(log, "# LOOM_LAUNCH {launch}").map_err(|e| {
                    LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite)
                })?;
            }
        }
        command
    };
    // #14167: a legacy adapter's launch facts are the `--model`/`--effort`
    // its documented precedence resolves — exactly what the dispatch step
    // handed this child over and what `loom.step.model_launched` records
    // daemon-side. Only the adapters whose precedence Loom documents
    // (claude, codex) are read; anything else an adapter script picks for
    // itself stays off the span.
    if matches!(runtime.as_str(), "claude" | "codex") {
        let (model, effort) = adapter_launch_facts(runtime.as_str(), &args.args);
        if let Some(model) = model {
            trace_identity.insert("loom.model".into(), model);
        }
        if let Some(effort) = effort {
            trace_identity.insert("loom.effort".into(), effort);
        }
    }
    // #9473 red line: the gateway contract never crosses into the exec'd
    // process — not `spawn-claude.sh` / `spawn-codex.sh` (subscription seats),
    // and not a native harness either, which holds a routed key only under
    // its own provider-key variable (`llm_gateway::Route::credential`).
    llm_gateway::scrub(&mut command);
    if runtime != "agy" {
        command.env_remove(AGY_WORKER_DAEMON_BIN_ENV);
    }
    let private_selection = if replay_proof.is_none()
        && runtime == "codex"
        && std::env::var_os("LOOM_PRIVATE_LEASE_FD").is_none_or(|fd| fd.is_empty())
        && nonempty_env("LOOM_CODEX_NO_EXEC").is_none()
    {
        // Legacy adapters own their argv contract, including interactive and
        // Codex-specific options. Read selection metadata without imposing the
        // native harness parser's mandatory prompt or restricted flag list.
        let (explicit_model, headless) = codex_adapter_args(&args.args);
        let env_models = [nonempty_env("LOOM_MODEL"), nonempty_env("LOOM_CODEX_MODEL")];
        let model = explicit_model.or_else(|| env_models.iter().find_map(Option::as_deref));
        let owner = format!("worker-{}", uuid::Uuid::new_v4());
        let admission = nonempty_env("LOOM_ROLE")
            .map(|role| crate::runtime_admission::resolve_and_admit(root, &role, Some("codex")));
        let prepared = match admission {
            // #8787: a role refused ONLY for native repository isolation may
            // run on verified private-clone containment, through the one
            // selection that proved it. Every other rejection still fails
            // closed with its own diagnostic.
            Some(Err(rejection)) if rejection.containment_eligible() => {
                let role = rejection.role.clone();
                let (_, selection, _) =
                    crate::tokens_pool::private_workspace::containment::admit_new(
                        root,
                        &role,
                        Some("codex"),
                        rejection,
                        model,
                        crate::tokens_pool::private_workspace::JobKind::Role,
                        None,
                        &owner,
                    )
                    .map_err(|e| {
                        LaunchError::config(e.diagnostic())
                            .with_stage(LaunchStage::WorkspaceAdmission)
                    })?;
                Some(selection)
            }
            Some(Err(rejection)) => {
                return Err(LaunchError::config(rejection.diagnostic())
                    .with_stage(LaunchStage::RoleAdmission))
            }
            _ => crate::tokens_pool::private_workspace::dispatch::Selection::prepare_as(
                root,
                &runtime,
                model,
                crate::tokens_pool::private_workspace::JobKind::Role,
                None,
                &owner,
                crate::tokens_pool::private_workspace::dispatch::ForgeNeed::of_role(
                    &nonempty_env("LOOM_ROLE").unwrap_or_default(),
                ),
            )
            .map_err(|e| {
                LaunchError::config(e.to_string()).with_stage(LaunchStage::WorkspaceAdmission)
            })?,
        };
        if prepared.is_none()
            && headless
            && crate::role_runner::runtime_preflight::adapter_uses_codex_pool(
                root,
                &runtime,
                Path::new(command.get_program()),
            )
            && crate::fs_util::find_executable_on_path("jq").is_some()
        {
            // The same guarded, model-aware draw as `tokens select`. Pin its
            // binding on the child so spawn-codex.sh cannot draw a second seat
            // after the accepted preflight and run have been recorded.
            let (env_model, _) = codex_env_model_split(env_models.each_ref().map(Option::as_deref));
            let selected = crate::runtime_preference::codex_guard::select_shared(
                root,
                explicit_model.or(env_model.as_deref()),
                nonempty_env("LOOM_ROLE").as_deref(),
            )
            .map_err(|error| {
                LaunchError::config(format!("Codex account selection failed: {error}"))
                    .with_stage(LaunchStage::Credential)
            })?;
            let crate::tokens_pool::AccountBinding::CodexHome { directory } = &selected.binding;
            // Match tokens select --export. A normal pool draw sets CODEX_HOME
            // without introducing the higher-priority LOOM_CODEX_HOME pin.
            command
                .env("CODEX_HOME", directory)
                .envs(selected.identity_env());
            codex_account = Some(selected.id.name);
        }
        prepared
    } else {
        None
    };
    if let Some(selection) = &private_selection {
        selection.apply(&mut command);
        codex_account = Some(selection.name.clone());
    } else if runtime == "codex" && codex_account.is_none() {
        codex_account = inherited_codex_account(root)
            .filter(|name| egress_proxy::rotation::is_account_name(name));
        if let Some(name) = &codex_account {
            command
                .env("LOOM_ACCOUNT_NAME", name)
                .env("LOOM_ACCOUNT_PROVIDER", "codex");
        }
    }
    // #15975: an unpinned Claude launch's seat is drawn here, before the
    // preflight is accepted, and pinned on the child as its explicit
    // credential so `spawn-claude.sh` cannot draw a second one — the mirror
    // of the Codex draw above. A launch that cannot draw refuses here.
    if runtime == "claude" {
        draw_claude_seat(root, &mut command, &args.args, log.as_mut())?;
    }
    // #15291/#15418: the pool seat this launch resolved for the child, as
    // `llm.account` (and, on Codex, `loom.codex.account` beside it). Each
    // runtime names the one site that actually resolved it — never a name
    // this process merely inherited, which may be a seat the pool refuses.
    // #16598: the API-key pool label alone — a native harness's pool draw or
    // a pooled tier-3 adapter's — on its own key, before `llm.account` below
    // combines it with a Claude or Codex subscription seat. A credential from
    // the environment, the gateway or a subscription names none.
    crate::observability::llm_account::stamp_pool_key(&mut trace_identity, pool_account.as_deref());
    let launch_account = match runtime.as_str() {
        // The launcher's own Codex draw or the binding the caller pinned.
        "codex" => codex_account,
        // The launcher's own Claude draw (#15975), which pinned the seat on
        // the child as an explicit credential, or a seat the caller pinned.
        // A launch the launcher did not draw for — a contained copy, a
        // non-`claude` account provider — still draws inside
        // `spawn-claude.sh`, after this process has exec'd; that draw is
        // carried back to the open run span by the `tokens select` that made
        // it (`llm_account::record_drawn_seat`).
        "claude" => pinned_claude_account(&command),
        // A native harness's API-key pool draw, or a pooled tier-3 adapter's.
        _ => pool_account,
    };
    crate::observability::llm_account::stamp(
        &mut trace_identity,
        &runtime,
        launch_account.as_deref(),
    );
    command.env("LOOM_RUNTIME", &runtime);
    // The host's `accounts.session.seatEnv`: the item this launch works
    // (`LOOM_REPO` / `LOOM_ISSUE`) and, for a session that runs on the host
    // itself, its seat class's own secret file path. A copy re-executed in a
    // container keeps what its seat was created with: a host path means
    // nothing there. Nothing is set without the block.
    // Replay keeps the repository its proof bound.
    if replay_proof.is_none() {
        // Selection::apply sets the descriptor only for a private clone.
        // Read the child's environment so a caller's existing lease counts
        // too, while a shared Codex profile still gets host validation.
        let private_codex = runtime == "codex"
            && child_env(&command, "LOOM_PRIVATE_LEASE_FD").is_some_and(|fd| !fd.is_empty());
        let host_native = !private_codex && nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_none();
        crate::seat_env::apply_to_launch(&mut command, root, &runtime, &args.args, host_native)
            .map_err(|error| LaunchError::config(format!("seat environment refused: {error:#}")))?;
    }
    // #10607: the same sink variables every tmux session gets (W5,
    // `agent_session::isolation`), so the worker's `gh` front books into this
    // host's sink whatever TMPDIR its runtime pins. An absent directory is
    // created owner-only first, so a container's mount of it finds it
    // private; an existing one is only inspected, never changed.
    let _ = crate::forge_call_stats::agent::worker_sink_dir();
    command.envs(crate::agent_session::isolation::ledger_vars());
    // #10331: plain `gh` in the worker reaches the agent `gh` front first, so
    // its `issue|pr view|list --json` reads are ETag-revalidated (never stale)
    // and everything else execs the next `gh` untouched. `LOOM_GH_SHIM=0`
    // opts out; see defaults/docs/gh-cached.md. The order is
    // `agent_gh::session_path`, shared with interactive sessions (#10516).
    // Replay inherits the supervisor's protected PATH. The worker-owned
    // shim directory cannot be part of that search path.
    if replay_proof.is_none() {
        let current = std::env::var_os("PATH");
        if let Some(path) = crate::agent_gh::session_path(current.as_deref()) {
            command.env("PATH", path);
        }
    }
    // 2am#4367 P4: no gh update check, and the gateway profiles the front's
    // classified reads use — exported only while the daemon has them live.
    // 2am#4501: and the hooks of this release, which the wired user-scope
    // hook command prefers over the machine checkout.
    for (key, value) in crate::forge_gateway::agent_env()
        .into_iter()
        .chain(crate::hooks_home::agent_env())
    {
        match value {
            Some(v) => command.env(key, v),
            None => command.env_remove(key),
        };
    }
    // CARGO_INCREMENTAL=0 for every Loom-spawned worker (#8456, parent #8453
    // item 1). Cargo keys a crate's incremental session state by the crate's
    // ABSOLUTE source path, and every Loom worktree is a new path — so state
    // written under a discarded worktree is never reused and never cleaned
    // (213 GB across 6,402 orphaned session dirs on one shared-target-dir
    // fleet host) — while sccache cannot cache an incrementally-compiled
    // crate at all, so the same host pays the disk AND loses the cache hit.
    // Unconditional by design (not `${VAR:-default}` semantics): this is the
    // spawn-time default Loom owns, never the operator's interactive shell.
    // A worker wanting incremental for one command can still prefix it —
    // `CARGO_INCREMENTAL=1 cargo …` outranks the ambient value per-invocation.
    // Every dispatch surface (sweep registry, role runner, manual
    // spawn-worker.sh) converges on this seam for native harnesses and legacy
    // adapters alike, and a containment container's re-exec'd spawn-worker.sh
    // re-enters it inside the container, so one site covers all of them.
    // Docker boundaries that bypass it (spawn-claude.sh's containment,
    // spawn-codex.sh's session-exec) export it explicitly on their own.
    command.env("CARGO_INCREMENTAL", "0");
    // #11190: cap dev/test debuginfo (default `line-tables-only`) beside it,
    // without overriding an ambient CARGO_PROFILE_*_DEBUG, the repo's own
    // `[profile.*] debug`, or a `cargo.debuginfo: "full"` opt-out. Native
    // containment forwards both names so the in-container seam sees a host
    // value as ambient; spawn-claude.sh's containment forwards the values
    // chosen here, since its re-exec never re-enters this seam.
    let debuginfo = cargo_debuginfo::decide(&cargo_debuginfo::inputs_for(root));
    // A variable set but EMPTY is unset rather than inherited: cargo fails
    // the build on an empty value instead of reading it as unset.
    cargo_debuginfo::apply(&mut command, &debuginfo, |k| std::env::var_os(k));
    let _ = writeln!(log, "{}", debuginfo.marker);
    // #15139: a shared `sccache` server started lazily by this worker's own
    // `cargo` would inherit the per-run TMPDIR the reaper later removes, then
    // fail every compile on the host. Start (or probe) it now under a stable
    // root instead, and point the worker's `RUSTC_WRAPPER` at a shim that
    // keeps every later start on that root too (#17211: the server exits on
    // its idle timeout, long before most workers' first `cargo`). A failure
    // is one log line, never a failed launch.
    let _ = sccache_server::ensure(&mut command, &mut log);
    // The other half of #8453, on the same seam and for the same reason
    // (#8458): when the repo opts in (`cargo.perWorktreeTargetDir`), a spawn
    // that OWNS a sweep's claim runs under that issue worktree's own
    // CARGO_TARGET_DIR, so the `cargo test` the agent runs itself cannot execute
    // a sibling worktree's uplifted binary. Off by default, `None` for a
    // role-runner tick or an interactive spawn (no single worktree to attribute
    // a target dir to), and a no-op on a host whose cargo output is not
    // redirected outside the worktree in the first place.
    let per_worktree = crate::worktree_ops::cargo_target::provision::spawn_target_dir(
        root,
        nonempty_env("LOOM_SWEEP_CLAIM_OWNED").as_deref(),
        nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some(),
    );
    if let Some(dir) = &per_worktree {
        command.env("CARGO_TARGET_DIR", dir);
        let _ = writeln!(log, "# LOOM_CARGO_TARGET_DIR {} (#8458)", dir.display());
    }
    // #8370: every other run gets a Loom-owned dir under `.loom/targets/`, so
    // the agent never improvises one nothing reclaims. `exec()` below keeps
    // this pid, so the owner file names the harness for the whole run.
    let run_id = format!("{}-{}", std::process::id(), chrono::Utc::now().timestamp());
    let (ambient, planned, role) = (
        nonempty_env("CARGO_TARGET_DIR"),
        nonempty_env(crate::run_target_dir::RUN_TARGET_DIR_ENV),
        nonempty_env("LOOM_ROLE"),
    );
    let run_inputs = crate::run_target_dir::SpawnInputs {
        per_worktree: per_worktree.as_deref(),
        ambient: ambient.as_deref(),
        containerized: nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some(),
        planned: planned.as_deref(),
        role: role.as_deref(),
        run_id: &run_id,
    };
    if let Some(dir) = crate::run_target_dir::decide(root, &run_inputs)
        .and_then(|dir| crate::run_target_dir::provision(&dir, std::process::id()))
    {
        command.env("CARGO_TARGET_DIR", &dir);
        let _ = writeln!(log, "# LOOM_CARGO_TARGET_DIR {} (#8370)", dir.display());
    }
    // Preserve #8077 isolation defaults without repointing live IPC/token paths.
    if nonempty_env("LOOM_DAEMON_LOG").is_none() {
        // The host's base, never a step's scratch (#18035).
        command.env(
            "LOOM_DAEMON_LOG",
            crate::forge_etag_store::host_tmp_base()
                .join(format!("loom-worker-isolation-{}/daemon.log", std::process::id())),
        );
    }
    // #18035: a host-native run's own TMPDIR, removed when the run ends. A
    // contained re-exec keeps the container's, and replay its sealed one.
    if replay_proof.is_none() && nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_none() {
        crate::step_scratch::apply(&mut command, root, log.as_mut());
    }
    if nonempty_env("LOOM_TEST_ALLOW_SYSTEMD").is_none() {
        command.env("LOOM_TEST_ALLOW_SYSTEMD", "0");
    }
    // The resolved-runtime record itself moved above the admission/profile
    // checks (#14634) so a rejected preflight's log proves what the launcher
    // resolved; only the preference marker and CLI_START stay here, beside
    // the launch they annotate.
    // #8599: the ordered-preference walk's own marker, verbatim as the daemon
    // rendered and logged it (never extra fields on the resolved-runtime line
    // — `crash_signals::resolved_runtime_after` reads the whole rest of that
    // line as the runtime name). Present only when a `runtimes.preference` /
    // `rolePreference.<role>` list decided this launch, so a host without one
    // writes a byte-identical log. This is the whole point of the variable:
    // the tier is decided in the daemon's process, and the per-launch record
    // is written here.
    if let Some(marker) = nonempty_env(crate::launch_env::PREFERENCE_MARKER_ENV) {
        writeln!(log, "{marker}")
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    }
    trace_identity.insert("loom.runtime".into(), runtime.clone());
    // #10749: Claude/Codex (legacy adapters) are classified by runtime; a
    // native harness already stamped its own billing above.
    if !trace_identity.contains_key(crate::observability::llm_billing::BILLING_KEY) {
        let metered_backstop = nonempty_env(crate::launch_env::PREFERENCE_MARKER_ENV)
            .is_some_and(|marker| marker.contains(" backstop="));
        crate::observability::llm_billing::LlmBilling::for_runtime(
            &runtime,
            nonempty_env("LOOM_MODEL_PROFILE").as_deref(),
            metered_backstop,
        )
        .stamp(&mut trace_identity);
    }
    // Host memory state at the runtime's launch (this span's begin boundary;
    // the daemon stamps the end boundary when the child exits or is observed
    // gone). Clones of this identity carry the snapshot onto the RuntimeRun
    // start and the preflight's accepted finish.
    trace_identity.extend(crate::observability::lifecycle::host_attributes());
    let mut runtime_span = None;
    if let Some(preflight) = preflight {
        let mut accepted = trace_identity.clone();
        accepted.insert("loom.result".into(), "accepted".into());
        preflight.finish_attributes(crate::telemetry::trace::SpanStatus::Ok, accepted);
        if let Some(run) = attempt
            .and_then(|a| {
                a.child(crate::telemetry::trace::SpanName::RuntimeRun, trace_identity.clone())
            })
            .or_else(|| {
                crate::observability::lifecycle::inherited(
                    root,
                    crate::telemetry::trace::SpanName::RuntimeRun,
                    trace_identity.clone(),
                )
            })
        {
            if runtime == "opencode" {
                crate::observability::lifecycle::opencode::bind(&mut command, run.context());
            }
            run.command(&mut command);
            runtime_span = Some(run);
        }
    }
    if let Some(span) = runtime_span.as_ref().or(attempt) {
        use crate::observability::lifecycle::role_session::{write_binding, StoreHint};
        let hint = match runtime.as_str() {
            "codex" => codex_launch_store(&command).map(StoreHint::CodexStore),
            // A childless attempt has no run span carrying the launcher's draw.
            "claude" if runtime_span.is_none() => trace_identity
                .get(crate::observability::llm_account::KEY)
                .cloned()
                .map(StoreHint::ClaudeAccount),
            _ => None,
        };
        write_binding(&mut log, span.context(), hint)
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    }
    if is_native(&runtime) {
        writeln!(log, "# LOOM_CLI_START runtime={runtime}")
            .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    }
    log.flush()
        .map_err(|e| LaunchError::config(e.to_string()).with_stage(LaunchStage::LogWrite))?;
    rejection::Reporter::scrub(&mut command);
    Ok(PreparedWorker {
        command,
        log,
        proxy: native_prepared,
        runtime_span,
        _private_selection: private_selection,
        replay: replay_proof,
    })
}

#[cfg(unix)]
fn exec(mut command: Command) -> Result<(), LaunchError> {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    // #8506: E2BIG (`os error 7`, "Argument list too long") is a distinct
    // launch-class failure — the argv itself was too big for the kernel to
    // accept, never a runtime/config fault — so `role_runner` and any
    // backoff from #8505 can key off the message instead of lumping it in
    // with an arbitrary "cannot execute" failure. The exit code stays `126`
    // either way (unchanged classification for every existing caller); only
    // the message gains a named class prefix.
    let message = if error.raw_os_error() == Some(libc::E2BIG) {
        format!("cannot execute worker harness: argument list too long ({error}); an argv element exceeded the kernel's MAX_ARG_STRLEN")
    } else {
        format!("cannot execute worker harness: {error}")
    };
    Err(LaunchError {
        code: if error.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        },
        message,
        stage: None,
    })
}
#[cfg(not(unix))]
fn exec(mut command: Command) -> Result<(), LaunchError> {
    match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => Err(LaunchError {
            code: 127,
            message: error.to_string(),
            stage: None,
        }),
    }
}

pub fn cli(args: WorkerArgs) -> anyhow::Result<()> {
    let reporter = rejection::Reporter::from_environment();
    if let Err(error) = run(args) {
        eprintln!("{}", error.message);
        // #14634: report before writing the diagnostic log marker. The
        // ledger consumes only the launcher's per-spawn socket. Preflight-class
        // rejections (78) only: post-exec mechanics failures (126/127) are
        // not preflight outcomes and must never read as one. The marker
        // carries the exit code and, when the failing boundary is typed, its
        // stage token — never the free-form message above.
        if error.code == 78 {
            if let Some(reporter) = reporter {
                reporter.report(error.stage);
            }
            match error.stage {
                Some(stage) => {
                    eprintln!(
                        "{}code={} stage={}",
                        LAUNCH_REJECTED_MARKER,
                        error.code,
                        stage.as_str()
                    );
                }
                None => eprintln!("{}code={}", LAUNCH_REJECTED_MARKER, error.code),
            }
        }
        std::process::exit(error.code);
    }
    Ok(())
}

#[cfg(test)]
mod launch_rejection_tests {
    use super::{stage_reason, LaunchStage};

    #[test]
    fn the_stage_vocabulary_is_closed_and_round_trips() {
        let all = [
            LaunchStage::RuntimeResolution,
            LaunchStage::WorkerOptions,
            LaunchStage::RoleAdmission,
            LaunchStage::ProfileSelection,
            LaunchStage::ProfileSelectionEffort,
            LaunchStage::ProfileSelectionModel,
            LaunchStage::ProfileRoleExcluded,
            LaunchStage::GatewayPlan,
            LaunchStage::Containment,
            LaunchStage::EgressProxy,
            LaunchStage::Credential,
            LaunchStage::PromptExpansion,
            LaunchStage::RunnerMissing,
            LaunchStage::WorkspaceAdmission,
            LaunchStage::LogWrite,
            LaunchStage::LaunchPrep,
            LaunchStage::CliQualification,
            LaunchStage::PromptModifier,
        ];
        for stage in all {
            assert_eq!(LaunchStage::parse(stage.as_str()), Some(stage));
            assert!(!stage.as_str().is_empty());
            // Ledger-reason shape: the marker token prefixed, never the raw
            // token alone (a stage name must never collide with an existing
            // outcome reason).
            let reason = stage_reason(stage);
            assert!(reason.starts_with("preflight_"));
            assert_eq!(reason.strip_prefix("preflight_"), Some(stage.as_str()));
            // One token reaches the ledger whole through the per-spawn report
            // socket: a longer name would be truncated on the datagram and
            // read back as no typed reason.
            assert!(
                stage.as_str().len() <= super::rejection::REPORT_BYTES,
                "{} is too long for the report socket",
                stage.as_str()
            );
        }
        assert_eq!(LaunchStage::parse("credential "), None, "exact tokens only");
        assert_eq!(LaunchStage::parse("Credential"), None);
        assert_eq!(LaunchStage::parse(""), None);
    }
}

#[cfg(test)]
mod codex_adapter_tests {
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(loom_config_env)]
    fn private_codex_workers_use_the_seats_bind_for_new_and_inherited_leases() {
        use crate::env_test_support::EnvGuard;
        use crate::seat_env::{DIR_ENV, ISSUE_ENV, REPO_ENV};
        use crate::tokens_pool::private_workspace::with_mixed_codex_profiles;

        const LEASE: &str = "LOOM_PRIVATE_LEASE_FD";
        const KEY: &str = "EXAMPLE_SERVICE_KEY_FILE";
        let _env = EnvGuard::clear(&[
            "LOOM_ROLE",
            "LOOM_SPAWN_CONTAINERIZED",
            "RUSTC_WRAPPER",
            LEASE,
            KEY,
        ])
        .and_set("LOOM_RUNTIME", Some("codex".as_ref()))
        .and_set(REPO_ENV, Some("parent/repo".as_ref()));
        with_mixed_codex_profiles(|root| {
            // A missing host source exposes any accidental host validation,
            // even on runners whose uid matches the seat's uid.
            let dir = tempfile::tempdir().unwrap();
            let defaults = dir.path().join("defaults.json");
            let tier = serde_json::json!({"accounts":{"session":{"seatEnv":{"secretFile":{
                "variable": KEY, "classes":{"codex": dir.path().join("missing.key")}
            }}}}});
            std::fs::write(&defaults, tier.to_string()).unwrap();
            let _config = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", defaults)
                .and_set(DIR_ENV, Some(dir.path().as_os_str()));
            std::fs::write(root.join("spawn-codex.sh"), "").unwrap();
            let prepare = |profile: &str| {
                let _profile = EnvGuard::set("LOOM_CODEX_PROFILE", profile);
                let args = super::WorkerArgs {
                    scripts_dir: Some(root.to_owned()),
                    args: vec!["-p".into(), "/loom:judge 42".into()],
                };
                super::prepare_worker(args, root, None, None, None, &mut None, None)
            };
            let error = prepare("host").err().expect("host must validate its file");
            assert!(error.message.contains("missing.key"), "{error:?}");

            let fresh = prepare("alice").unwrap();
            assert!(fresh._private_selection.is_some());
            let fd = super::child_env(&fresh.command, LEASE).expect("new private lease");
            let _lease = EnvGuard::set(LEASE, fd);
            let inherited = prepare("alice").unwrap();
            assert!(inherited._private_selection.is_none());
            for worker in [&fresh, &inherited] {
                let value = |key| super::child_env(&worker.command, key);
                assert!(value(KEY).is_none());
                assert_eq!(value(REPO_ENV).unwrap(), "a/b");
                assert_eq!(value(ISSUE_ENV).unwrap(), "42");
            }
        });
    }

    #[test]
    fn codex_launch_store_records_only_the_archive_location_the_adapter_will_use() {
        let mut cmd = std::process::Command::new("codex");
        cmd.env("LOOM_CODEX_PROFILE_ROOT", "/fixture/profiles")
            .env("CODEX_HOME", "/fixture/profiles/alpha")
            .env("LOOM_CODEX_HOME", "/fixture/external/alpha")
            .env_remove("LOOM_SPAWN_NO_EXPORT");
        assert_eq!(super::codex_launch_store(&cmd).as_deref(), Some("unmapped"));
        cmd.env("LOOM_SPAWN_NO_EXPORT", "1");
        assert_eq!(super::codex_launch_store(&cmd).as_deref(), Some("codex-profile:alpha"));
        cmd.env_remove("LOOM_SPAWN_NO_EXPORT")
            .env_remove("CODEX_HOME")
            .env_remove("LOOM_CODEX_HOME")
            .env("LOOM_CODEX_PROFILE", "alpha/alternate");
        assert_eq!(super::codex_launch_store(&cmd).as_deref(), Some("unmapped"));
    }

    #[test]
    fn selection_reads_model_without_rejecting_legacy_arguments() {
        for args in [
            vec!["-m", "gpt-5", "--json"],
            vec!["--model=gpt-5", "--unknown=literal"],
            vec![
                "--model", "old", "-m=gpt-5", "--prompt", "--model", "ignored",
            ],
            vec!["--model=gpt-5", "--config", "--model", "ignored"],
            vec!["--model=gpt-5", "--", "--model=ignored"],
        ] {
            let args = args
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            assert_eq!(super::codex_adapter_args(&args).0, Some("gpt-5"));
        }
    }
}

#[cfg(test)]
mod adapter_launch_facts_tests {
    use super::CodexEffortConfig::{Explicit, Suppressed, Unset};

    fn facts(args: &[&str]) -> (Option<String>, Option<String>) {
        let args = args
            .iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>();
        super::adapter_flag_facts(&args)
    }

    #[test]
    fn explicit_flags_win_and_inline_forms_are_read() {
        assert_eq!(
            facts(&["--model", "sonnet", "--effort", "high"])
                .0
                .as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            facts(&["--model", "sonnet", "--effort", "high"])
                .1
                .as_deref(),
            Some("high")
        );
        assert_eq!(facts(&["--model=opus"]).0.as_deref(), Some("opus"));
        assert_eq!(facts(&["--effort=max"]).1.as_deref(), Some("max"));
        assert_eq!(facts(&["-m", "gpt-5"]).0.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn a_prompt_or_config_value_that_looks_like_a_flag_is_data() {
        let (model, effort) = facts(&["-p", "--model not-a-flag", "--model", "sonnet"]);
        assert_eq!(model.as_deref(), Some("sonnet"));
        assert_eq!(effort, None);
        let (model, _) = facts(&["-c", "model=\"--model=x\"", "--model", "sonnet"]);
        assert_eq!(model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn a_double_dash_ends_adapter_flags() {
        let (model, effort) = facts(&["--", "--model", "ignored", "--effort", "ignored"]);
        assert_eq!(model, None);
        assert_eq!(effort, None);
    }

    #[test]
    fn a_trailing_flag_without_a_value_leaves_the_fact_absent() {
        assert_eq!(facts(&["-p", "prompt", "--model"]).0, None);
        assert_eq!(facts(&["-p", "prompt", "--effort"]).1, None);
    }

    #[test]
    fn an_empty_value_is_absent_not_empty() {
        assert_eq!(facts(&["--model=", "--effort="]).0, None);
        assert_eq!(facts(&["--model=", "--effort="]).1, None);
    }

    fn split(a: Option<&str>, b: Option<&str>) -> (Option<String>, Option<String>) {
        super::codex_env_model_split([a, b])
    }

    #[test]
    fn env_model_splits_on_first_at_without_changing_case() {
        assert_eq!(
            split(Some("GPT-5-Codex@high"), None),
            (Some("GPT-5-Codex".into()), Some("high".into()))
        );
        assert_eq!(split(Some("a@b@c"), None), (Some("a".into()), Some("b@c".into())));
        assert_eq!(split(Some("gpt-5"), None), (Some("gpt-5".into()), None));
    }

    #[test]
    fn env_model_empty_base_falls_through_and_empty_suffix_is_no_effort() {
        assert_eq!(
            split(Some("@high"), Some("seat@low")),
            (Some("seat".into()), Some("low".into()))
        );
        assert_eq!(split(Some("@high"), None), (None, None));
        assert_eq!(split(Some("gpt-5-codex@"), None), (Some("gpt-5-codex".into()), None));
        assert_eq!(split(Some("a@x"), Some("b@y")), (Some("a".into()), Some("x".into())));
    }

    #[test]
    fn a_config_effort_override_is_read_only_outside_data() {
        let get = |args: &[&str]| {
            let args = args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            match super::adapter_effort_config(&args) {
                Explicit(value) => Some(value.to_owned()),
                Suppressed | Unset => None,
            }
        };
        assert_eq!(get(&["-c", "model_reasoning_effort=low"]).as_deref(), Some("low"));
        assert_eq!(get(&["--config", "model_reasoning_effort=\"low\""]).as_deref(), Some("low"));
        assert_eq!(get(&["--config=model_reasoning_effort=low"]).as_deref(), Some("low"));
        assert_eq!(get(&["-c=model_reasoning_effort=high"]).as_deref(), Some("high"));
        assert_eq!(get(&["-c", "model_reasoning_effort="]).as_deref(), Some(""));
        assert_eq!(
            get(&[
                "-c",
                "model_reasoning_effort=low",
                "-c",
                "model_reasoning_effort=high"
            ])
            .as_deref(),
            Some("high")
        );
        assert_eq!(get(&["-p", "-c model_reasoning_effort=low"]), None);
        assert_eq!(get(&["--", "-c", "model_reasoning_effort=low"]), None);
        assert_eq!(get(&["-c", "foo=bar"]), None);
        assert_eq!(get(&["--effort", "-c", "model_reasoning_effort=low"]), None);
    }

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    #[test]
    fn codex_effort_precedence_is_config_then_flag_then_env_then_suffix() {
        // The three rows of #14414 (explicit config beside --effort / env / suffix).
        assert_eq!(super::codex_effort(Explicit("low"), some("high"), None, None), some("low"));
        assert_eq!(super::codex_effort(Explicit("low"), None, some("high"), None), some("low"));
        assert_eq!(super::codex_effort(Explicit("low"), None, None, some("high")), some("low"));
        // Without an explicit config the pre-existing order is unchanged.
        assert_eq!(super::codex_effort(Unset, some("a"), some("b"), some("c")), some("a"));
        assert_eq!(super::codex_effort(Unset, None, some("b"), some("c")), some("b"));
        assert_eq!(super::codex_effort(Unset, None, None, some("c")), some("c"));
        assert_eq!(super::codex_effort(Unset, None, None, None), None);
        // A blank explicit value is what codex launches with: absent, not a fallthrough.
        assert_eq!(super::codex_effort(Explicit(""), some("high"), None, some("c")), None);
        assert_eq!(super::codex_effort(Suppressed, some("a"), some("b"), some("c")), None);
    }

    #[test]
    fn unrelated_config_data_never_supplies_a_codex_effort() {
        let effort = |tail: &[&str]| {
            let args: Vec<_> = ["--effort", "high"]
                .into_iter()
                .chain(tail.iter().copied())
                .map(std::ffi::OsString::from)
                .collect();
            super::adapter_launch_facts("codex", &args).1
        };
        let unrelated = r#"developer_instructions="model_reasoning_effort=low""#;
        let real = "model_reasoning_effort=medium";
        for flag in ["-c=", "--config="] {
            let inline = format!("{flag}{unrelated}");
            assert_eq!(effort(&[&inline]), None);
            assert_eq!(effort(&["-c", real, &inline]), some("medium"));
            assert_eq!(effort(&[&inline, "--config", real]), some("medium"));
            assert_eq!(effort(&["--prompt", &inline]), some("high"));
            assert_eq!(effort(&["--", &inline]), some("high"));
        }
        assert_eq!(effort(&["--config", unrelated]), some("high"));
    }

    #[test]
    fn a_config_effort_wins_for_codex_with_or_without_a_model_flag() {
        let args = |a: &[&str]| a.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let with_model = args(&[
            "-m",
            "gpt-5",
            "--effort",
            "high",
            "-c",
            "model_reasoning_effort=low",
        ]);
        assert_eq!(super::adapter_launch_facts("codex", &with_model).1, some("low"));
        let no_model = args(&["--effort", "high", "-c", "model_reasoning_effort=low"]);
        assert_eq!(super::adapter_launch_facts("codex", &no_model).1, some("low"));
        // Non-codex runtimes are unchanged: the config key is not read.
        assert_eq!(super::adapter_launch_facts("claude", &no_model).1, some("high"));
    }
}

#[cfg(test)]
mod launch_seat_tests {
    use super::pinned_claude_account;
    use crate::env_test_support::EnvGuard;
    use std::process::Command;

    const KEYS: [&str; 3] = [
        "LOOM_SPAWN_NO_EXPORT",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "LOOM_TOKEN_NAME",
    ];

    /// The environment a launch inherits, as a daemon started from inside an
    /// agent session leaves it: carrying that session's own seat name.
    fn inherited(stale_seat: Option<&str>) -> EnvGuard {
        EnvGuard::clear(&KEYS).and_set("LOOM_TOKEN_NAME", stale_seat.map(std::ffi::OsStr::new))
    }

    /// #15418: the launcher's `agent-9` against the pool's `agent-2`. A name
    /// the launcher merely inherited identifies nothing while the adapter is
    /// still going to draw a seat of its own.
    #[test]
    #[serial_test::serial]
    fn an_unpinned_launch_trusts_no_inherited_seat_name() {
        let _env = inherited(Some("agent-9"));
        assert_eq!(pinned_claude_account(&Command::new("spawn-claude.sh")), None);
        // An empty bypass is no bypass, exactly as the adapter's `-z` reads it.
        let mut command = Command::new("spawn-claude.sh");
        command.env("LOOM_SPAWN_NO_EXPORT", "");
        assert_eq!(pinned_claude_account(&command), None);
    }

    #[test]
    #[serial_test::serial]
    fn a_launch_the_caller_pinned_names_the_seat_the_child_runs_on() {
        for bypass in ["LOOM_SPAWN_NO_EXPORT", "CLAUDE_CODE_OAUTH_TOKEN"] {
            let _env = inherited(Some("agent-9"));
            let mut command = Command::new("spawn-claude.sh");
            command.env(bypass, "1").env("LOOM_TOKEN_NAME", "agent-2");
            assert_eq!(pinned_claude_account(&command).as_deref(), Some("agent-2"), "{bypass}");
        }
        // Pinned through the inherited environment alone.
        let _env = inherited(Some("agent-2"))
            .and_set("LOOM_SPAWN_NO_EXPORT", Some(std::ffi::OsStr::new("1")));
        assert_eq!(
            pinned_claude_account(&Command::new("spawn-claude.sh")).as_deref(),
            Some("agent-2")
        );
    }

    #[test]
    #[serial_test::serial]
    fn the_child_commands_view_of_the_environment_wins() {
        // The launcher inherited a bypass, but the launch removes it: the
        // adapter draws, so the inherited name names nothing.
        let _env = inherited(Some("agent-9"))
            .and_set("LOOM_SPAWN_NO_EXPORT", Some(std::ffi::OsStr::new("1")));
        let mut command = Command::new("spawn-claude.sh");
        command.env_remove("LOOM_SPAWN_NO_EXPORT");
        assert_eq!(pinned_claude_account(&command), None);
        // Pinned, with no seat name to show for it.
        let mut command = Command::new("spawn-claude.sh");
        command
            .env("CLAUDE_CODE_OAUTH_TOKEN", "opaque")
            .env_remove("LOOM_TOKEN_NAME");
        assert_eq!(pinned_claude_account(&command), None);
    }
}

#[cfg(test)]
mod claude_draw_tests {
    use super::{child_env, draw_claude_seat, pinned_claude_account, LaunchStage};
    use crate::env_test_support::EnvGuard;
    use crate::tokens_pool::{allowlist, bad_tokens, failure_counts};
    use std::process::Command;

    /// Every variable the draw reads, cleared for each case so a fleet host's
    /// exported overrides (this suite may itself run inside an agent session)
    /// and a sibling case's setting cannot decide it.
    const KEYS: [&str; 12] = [
        "LOOM_SPAWN_NO_EXPORT",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "LOOM_TOKEN_NAME",
        "LOOM_ACCOUNT_UPSTREAM_ID",
        "LOOM_SHARED_TOKENS_DIR",
        "LOOM_RESUME_ACCOUNT",
        "LOOM_MODEL",
        "LOOM_SPAWN_CONTAINERIZED",
        "LOOM_CLAUDE_SEAT_ACTIVE",
        "LOOM_PRIVATE_LEASE_FD",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
    ];

    fn env() -> EnvGuard {
        EnvGuard::clear(&KEYS)
    }

    /// A workspace whose `.loom/tokens` holds one `.token` per name, and the
    /// environment a daemon started from inside an agent session leaves: the
    /// launcher's own stale seat name, and an ambient Anthropic key.
    fn workspace(seats: &[&str], stale_seat: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".loom").join("tokens");
        std::fs::create_dir_all(&dir).unwrap();
        for seat in seats {
            std::fs::write(dir.join(format!("{seat}.token")), format!("key-{seat}")).unwrap();
        }
        std::env::set_var("LOOM_TOKEN_NAME", stale_seat);
        std::env::set_var("ANTHROPIC_API_KEY", "ambient-console-key");
        tmp
    }

    fn args(flags: &[&str]) -> Vec<std::ffi::OsString> {
        std::iter::once("-p")
            .chain(flags.iter().copied())
            .map(std::ffi::OsString::from)
            .collect()
    }

    fn draw(
        root: &Path,
        command: &mut Command,
        args: &[std::ffi::OsString],
        log: &mut Vec<u8>,
    ) -> Result<(), super::LaunchError> {
        draw_claude_seat(root, command, args, log)
    }

    fn value(command: &Command, key: &str) -> Option<String> {
        child_env(command, key).and_then(|value| value.into_string().ok())
    }

    fn pinned(command: &Command) -> Option<String> {
        value(command, "LOOM_TOKEN_NAME")
            .filter(|_| value(command, "CLAUDE_CODE_OAUTH_TOKEN").is_some())
    }

    fn refused(result: Result<(), super::LaunchError>) -> super::LaunchError {
        let error = result.expect_err("the launch must refuse");
        assert_eq!(error.code, 78, "EX_CONFIG, the code the adapter exits with");
        assert_eq!(error.stage, Some(LaunchStage::Credential));
        error
    }

    /// #15975 AC 1: the pool's seat, not the launcher's inherited one, pinned
    /// on the child as the credential the adapter will honor — and nothing of
    /// the key or the stale name on the launch log.
    #[test]
    #[serial_test::serial]
    fn an_unpinned_launch_draws_the_pool_seat_and_pins_it_on_the_child() {
        let _env = env();
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        bad_tokens::mark_bad(root.path(), "agent-9", "exhausted").unwrap();
        let mut command = Command::new("spawn-claude.sh");
        command
            .env("ANTHROPIC_AUTH_TOKEN", "ambient-bearer")
            .env_remove("LOOM_TOKEN_NAME");
        let mut log = Vec::new();
        draw(root.path(), &mut command, &args(&["hello"]), &mut log).unwrap();
        assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN").as_deref(), Some("key-agent-2"));
        assert_eq!(pinned(&command).as_deref(), Some("agent-2"));
        assert_eq!(
            pinned_claude_account(&command).as_deref(),
            Some("agent-2"),
            "the launch's seat is read back the way a caller-pinned one is"
        );
        assert_eq!(
            value(&command, "LOOM_ACCOUNT_UPSTREAM_ID"),
            None,
            "no manifest row, none fabricated"
        );
        // Gate 5: the adapter skips its own scrub once pinned, so the launcher
        // scrubs, and says so by name — never by value.
        assert_eq!(value(&command, "ANTHROPIC_API_KEY"), None);
        assert_eq!(value(&command, "ANTHROPIC_AUTH_TOKEN"), None);
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN"), "{log}");
        assert!(log.contains("#10413"), "{log}");
        // The marker the daemon attributes the run by (#3802, #6614, #4122).
        assert!(
            log.contains(&format!(
                "{}agent-2",
                crate::sweep_registry::crash_signals::ACCOUNT_LOG_MARKER
            )),
            "{log}"
        );
        assert!(!log.contains("key-agent-2"), "credential material on the launch log: {log}");
        assert!(!log.contains("ambient-console-key") && !log.contains("ambient-bearer"), "{log}");
        assert!(!log.contains("agent-9"), "the inherited seat name on the launch log: {log}");
    }

    /// AC 6: a caller that already pinned is byte-identical — no draw, no
    /// scrub, no log line, and an empty pool is no refusal.
    #[test]
    #[serial_test::serial]
    fn a_launch_the_caller_pinned_is_left_untouched() {
        let _env = env();
        for bypass in ["LOOM_SPAWN_NO_EXPORT", "CLAUDE_CODE_OAUTH_TOKEN"] {
            let root = workspace(&[], "agent-9");
            let mut command = Command::new("spawn-claude.sh");
            command.env(
                bypass,
                if bypass == "LOOM_SPAWN_NO_EXPORT" {
                    "1"
                } else {
                    "opaque"
                },
            );
            let mut log = Vec::new();
            draw(root.path(), &mut command, &args(&["hello"]), &mut log).unwrap();
            assert!(log.is_empty(), "{bypass}: {log:?}");
            assert_eq!(value(&command, "LOOM_TOKEN_NAME").as_deref(), Some("agent-9"), "{bypass}");
            if bypass == "LOOM_SPAWN_NO_EXPORT" {
                assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN"), None, "{bypass}");
            } else {
                assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN").as_deref(), Some("opaque"));
            }
            // The adapter's skipped branch keeps its environment byte-identical.
            assert_eq!(
                value(&command, "ANTHROPIC_API_KEY").as_deref(),
                Some("ambient-console-key")
            );
        }
    }

    /// Gate 4: only the `claude` pool is launcher-drawn. Any other
    /// `accountProvider` leaves the adapter's own selection exactly as it was.
    #[test]
    #[serial_test::serial]
    fn a_non_claude_account_provider_is_left_to_the_adapter() {
        let _env = env();
        let root = workspace(&["agent-2"], "agent-9");
        let runtimes = root.path().join(".loom").join("runtimes");
        std::fs::create_dir_all(&runtimes).unwrap();
        for manifest in [
            r#"{"accountProvider":"codex"}"#,
            r#"{"accountProvider":"zai"}"#,
        ] {
            std::fs::write(runtimes.join("claude.json"), manifest).unwrap();
            let mut command = Command::new("spawn-claude.sh");
            let mut log = Vec::new();
            draw(root.path(), &mut command, &args(&["hello"]), &mut log).unwrap();
            assert!(log.is_empty(), "{manifest}: {log:?}");
            assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN"), None, "{manifest}");
            assert_eq!(
                value(&command, "ANTHROPIC_API_KEY").as_deref(),
                Some("ambient-console-key")
            );
        }
        std::fs::write(runtimes.join("claude.json"), r#"{"accountProvider":"claude"}"#).unwrap();
        let mut command = Command::new("spawn-claude.sh");
        draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()).unwrap();
        assert_eq!(pinned(&command).as_deref(), Some("agent-2"));
    }

    /// A contained copy, a seat's in-container adapter or a private clone owns
    /// its own draw — the same three names `opencode_seat::route` reads.
    #[test]
    #[serial_test::serial]
    fn a_contained_copy_or_seat_draws_nothing_here() {
        let _env = env();
        for sentinel in [
            "LOOM_SPAWN_CONTAINERIZED",
            "LOOM_CLAUDE_SEAT_ACTIVE",
            "LOOM_PRIVATE_LEASE_FD",
        ] {
            let root = workspace(&[], "agent-9");
            std::env::set_var(sentinel, "1");
            let mut command = Command::new("spawn-claude.sh");
            let mut log = Vec::new();
            draw(root.path(), &mut command, &args(&["hello"]), &mut log).unwrap();
            std::env::remove_var(sentinel);
            assert!(log.is_empty(), "{sentinel}: {log:?}");
            assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN"), None, "{sentinel}");
            assert_eq!(
                value(&command, "ANTHROPIC_API_KEY").as_deref(),
                Some("ambient-console-key")
            );
        }
    }

    /// AC 5: a draw that cannot be honoured refuses the launch closed at the
    /// credential boundary, before anything is pinned — never a fallthrough to
    /// the adapter's own draw.
    #[test]
    #[serial_test::serial]
    fn an_empty_pool_refuses_the_launch_at_the_credential_stage() {
        let _env = env();
        for shared in [None, Some("")] {
            if let Some(shared) = shared {
                std::env::set_var("LOOM_SHARED_TOKENS_DIR", shared);
            }
            let root = tempfile::tempdir().unwrap();
            let mut command = Command::new("spawn-claude.sh");
            let mut log = Vec::new();
            let error = refused(draw(root.path(), &mut command, &args(&["hello"]), &mut log));
            assert!(
                error.message.starts_with("Claude account selection failed"),
                "{}",
                error.message
            );
            assert!(error.message.contains("EX_CONFIG 78"), "{}", error.message);
            assert!(error.message.contains("loom-daemon tokens bootstrap"), "{}", error.message);
            assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN"), None, "nothing was pinned");
            assert!(log.is_empty(), "no seat, so no account marker: {log:?}");
            if shared.is_some() {
                std::env::remove_var("LOOM_SHARED_TOKENS_DIR");
            }
        }
        // Every account bad is the same refusal, and names the pool.
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        for seat in ["agent-2", "agent-9"] {
            bad_tokens::mark_bad(root.path(), seat, "exhausted").unwrap();
        }
        let mut command = Command::new("spawn-claude.sh");
        let error = refused(draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()));
        assert!(error.message.contains("All 2 tokens"), "{}", error.message);
    }

    /// Gate 3: `LOOM_RESUME_ACCOUNT` reaches the pool as a pin — honoured
    /// when usable, refused closed when not, never another account.
    #[test]
    #[serial_test::serial]
    fn a_resume_pin_is_honoured_or_refuses_never_falls_back() {
        let _env = env();
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        bad_tokens::mark_bad(root.path(), "agent-9", "exhausted").unwrap();
        std::env::set_var("LOOM_RESUME_ACCOUNT", "agent-2");
        let mut command = Command::new("spawn-claude.sh");
        draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()).unwrap();
        assert_eq!(pinned(&command).as_deref(), Some("agent-2"));

        // The pinned account is the bad one: refused — and agent-2, the only
        // other seat, which a draw would have handed out, stays unpinned.
        for pin in ["agent-9", "gone"] {
            std::env::set_var("LOOM_RESUME_ACCOUNT", pin);
            let mut command = Command::new("spawn-claude.sh");
            let error =
                refused(draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()));
            assert!(
                error
                    .message
                    .contains(&format!("Pinned account '{pin}' cannot be used")),
                "{}",
                error.message
            );
            assert_eq!(value(&command, "CLAUDE_CODE_OAUTH_TOKEN"), None, "no fallback to agent-2");
        }
    }

    /// Gate 2: the `.bad_tokens` skip narrows to the class of the model the
    /// adapter will run — an explicit `--model` over `LOOM_MODEL`, exactly the
    /// adapter's own precedence.
    #[test]
    #[serial_test::serial]
    fn the_model_class_narrows_the_skip_as_the_adapter_resolves_its_model() {
        let _env = env();
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        // `agent-2` is bad for `sonnet` only; the allowlist makes it the one
        // drawn account whenever it is eligible, so the seat names the rule.
        bad_tokens::mark_bad_for_model(root.path(), "agent-2", "exhausted", Some("sonnet"))
            .unwrap();
        allowlist::write_allowlist(root.path(), &["agent-2".to_string()]).unwrap();
        let seat = |flags: &[&str], env_model: Option<&str>| {
            if let Some(model) = env_model {
                std::env::set_var("LOOM_MODEL", model);
            } else {
                std::env::remove_var("LOOM_MODEL");
            }
            let mut command = Command::new("spawn-claude.sh");
            draw(root.path(), &mut command, &args(flags), &mut Vec::new()).unwrap();
            pinned(&command)
        };
        assert_eq!(
            seat(&["hello", "--model", "opus"], None).as_deref(),
            Some("agent-2"),
            "bad only for sonnet"
        );
        assert_eq!(
            seat(&["hello", "--model=sonnet"], None).as_deref(),
            Some("agent-9"),
            "bad for sonnet"
        );
        assert_eq!(seat(&["hello"], None).as_deref(), Some("agent-9"), "no model: account-wide");
        assert_eq!(seat(&["hello"], Some("opus")).as_deref(), Some("agent-2"), "the env tier");
        assert_eq!(
            seat(&["hello", "--model", "sonnet"], Some("opus")).as_deref(),
            Some("agent-9"),
            "the flag wins over the env tier"
        );
        // A prompt that looks like the flag is data, not the flag: the
        // launcher reads `--model` where the adapter's own scan does.
        assert_eq!(
            seat(&["--model", "opus"], Some("sonnet")).as_deref(),
            Some("agent-9"),
            "`-p --model opus` is a prompt, so the env tier decides"
        );
    }

    /// Gate 1: `--auto-unpin` runs before the draw, as the adapter's does.
    #[test]
    #[serial_test::serial]
    fn the_draw_runs_the_auto_unpin_first() {
        let _env = env();
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        allowlist::write_allowlist(root.path(), &["agent-9".to_string()]).unwrap();
        for _ in 0..failure_counts::DEFAULT_THRESHOLD {
            failure_counts::record_failure(
                root.path(),
                "agent-9",
                failure_counts::DEFAULT_THRESHOLD,
            )
            .unwrap();
        }
        bad_tokens::mark_bad(root.path(), "agent-9", "exhausted").unwrap();
        let mut command = Command::new("spawn-claude.sh");
        draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()).unwrap();
        assert!(
            allowlist::read_allowlist(root.path()).is_empty(),
            "the exhausted pin was cleared"
        );
        assert_eq!(failure_counts::get_count(root.path(), "agent-9"), 0);
        assert_eq!(pinned(&command).as_deref(), Some("agent-2"));
    }

    /// The pool manifest's upstream identity rides along, as the adapter's
    /// `eval` of `tokens select --export` carries it.
    #[test]
    #[serial_test::serial]
    fn the_upstream_identity_rides_along_when_the_manifest_has_one() {
        let _env = env();
        let root = workspace(&["agent-2", "agent-9"], "agent-9");
        bad_tokens::mark_bad(root.path(), "agent-9", "exhausted").unwrap();
        std::fs::write(
            root.path().join(".loom").join("tokens").join("index.json"),
            r#"{"version":3,"accounts":[
                {"name":"agent-2","provider":"claude","upstream_id":"monitor:1","email":"a@x.com","file":"agent-2.token","source":"monitor-db","materialized":true}
            ]}"#,
        )
        .unwrap();
        let mut command = Command::new("spawn-claude.sh");
        draw(root.path(), &mut command, &args(&["hello"]), &mut Vec::new()).unwrap();
        assert_eq!(value(&command, "LOOM_ACCOUNT_UPSTREAM_ID").as_deref(), Some("monitor:1"));
    }

    use std::path::Path;
}
