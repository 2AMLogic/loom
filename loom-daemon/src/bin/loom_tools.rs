//! `loom-tools`: the tools-only entry point (#12938, epic #12708; design
//! `docs/design/loom-tools-cli-boundary.md` §6.2 step 4, §7.3, §10).
//!
//! The tools-only installer (`scripts/install/provision-tools.sh`) can run
//! the commands advertised by `capabilities` without a daemon. Both binaries
//! use the library's handlers, including the worktree operations in #14474.
//!
//! `forge <verb>` (#14395 reads, #14519 the shared non-queue writes) is the
//! `forge` family: the same `ForgeAction` tree and handler `loom-daemon forge`
//! runs, including the merge-queue verbs (#14520). Shared forge writes also
//! record `loom.output.*` attributes onto the active `loom.role_attempt` span
//! in the ambient trace journal (#16653, design §18). A forge verb that can
//! reach the forge, `checkpoint read` (§10.3), or a role-keyed PR lease
//! resolves `mode` ([`tools_mode`]) before forge read routing is enabled.
//! Routing is enabled only in fleet mode. `strip-ansi`, the other checkpoint
//! actions, `config get`, `verdict-lock` and `journal-ci-refusal` run
//! without the mode gate.
//!
//! The top-level reads and config-inspection commands (#14429, §13.7) are
//! the same story one level up: the same Args trees and handlers
//! `loom-daemon` runs, registered in `install_compat::TOOLS_COMMANDS`, with
//! the forge-reaching ones (`pr-queue` without `--input`, `premise-check
//! --issue`, `forge-probe`, `check-stale-blocked`, `labels undeclared` /
//! `migrate`) behind the same gate and the write forms (`labels generate
//! --write`, `labels undeclared --prune`, `labels migrate --apply`,
//! `forge-probe --live-write`, `forge-inventory gate --update`) refused with
//! exit 64 before any handler runs.
//!
//! `champion-hold`, `curation-complete` and `notify-cleared-blockers` (#14465, §13.9)
//! apply the same mode gate. On the local route the workflow writes run on the
//! caller's scoped `gh` credential; on the fleet route they go to the scoped
//! curation-write broker (`complete_curation`, `notify_cleared_blocker`),
//! never an ambient credential, with no local fallback on broker failure.
//!
//! `gateway refresh|status|clean` (#14884) is the session-mode gateway
//! publisher: a daemon-free pass of the same profile publisher the daemon's
//! loop runs, into a session-owned destination. `refresh` resolves `mode`
//! and requires `session`; `status` and `clean` run ungated (a leftover
//! publication is reported and removed whatever the mode). No forge call.
//!
//! Worktree commands (#14474, §13.10) resolve mode at a nested forge read.
//! Local worktree operations remain available offline. The installed
//! `worktree.sh` wrapper reaches them with no daemon through a daemon-first
//! backstop (#14476, §13.11); a mode refusal for `check-claim`, `check-open-pr`
//! or `check-branch` is their `EX_PROBE_FAILED`, never the `1` that means a
//! verified clear.

use std::io::Write;

use anyhow::Result;
use clap::{Parser, Subcommand};
use loom_daemon::cli::{
    config_get_dispatch, handle_checkpoint_command, handle_forge_inventory_read_command,
    handle_forge_probe_read_command, handle_forge_read_command, handle_labels_read_command,
    handle_lease_command, handle_operator_decision_command, handle_park_record_command,
    handle_resolve_model_command, handle_resolve_role_model_command, handle_strip_ansi_command,
    AffectedFilesCommand, ChampionHoldCommand, CheckPointsMarkerArgs, CheckpointAction, ConfigArgs,
    CurationCompleteArgs, DuplicateScanArgs, ForgeInventoryCommand, ForgeProbeArgs, ForgeReadCli,
    GuardsCommand, HooksHomeArgs, InstallBinaryCommand, InstallCompatCommand, LabelDuplicatesArgs,
    LabelsArgs, LeaseCli, NotifyClearedBlockersArgs, OperatorDecisionCli, ParkRecordCli,
    PrQueueArgs, PremiseCheckArgs, ReleaseFetchArgs, ResolveModelArgs, ResolveRoleModelArgs,
    ResyncPayloadArgs, RolesCommand, SkipLabelsArgs, StaleBlockedArgs, WorktreeCommands,
};
use loom_daemon::install_compat;
use loom_daemon::script_helpers;
use loom_daemon::tools_mode::{self, Entry};

#[derive(Parser)]
#[command(
    name = "loom-tools",
    about = "Loom command-line tools for agent sessions"
)]
#[command(version = loom_daemon::self_update::BUILD_IDENTITY)]
struct ToolsCli {
    #[command(subcommand)]
    command: ToolsCommands,
}

#[derive(Subcommand)]
enum ToolsCommands {
    /// Strip ANSI noise from stdin, or deep-clean a captured log with `--file`.
    StripAnsi {
        /// Post-process a captured log file instead of filtering stdin.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
    },
    /// Manage builder checkpoints for progress tracking.
    Checkpoint {
        #[command(subcommand)]
        action: CheckpointAction,
    },
    /// Read the resolved effective config (`config get mode`).
    Config(ConfigArgs),
    /// Download, verify and print a release binary (`--bin loom-tools` for
    /// this one): the same checksum/signature/glibc verification as
    /// `loom-daemon release-fetch`.
    ReleaseFetch(ReleaseFetchArgs),
    /// Stage a binary beside its destination and publish it over it, keeping
    /// the previous one as `<dest>.previous` (same as `loom-daemon install-binary`).
    #[command(subcommand)]
    InstallBinary(InstallBinaryCommand),
    /// Resync a workspace's installed Loom from the payload embedded in this
    /// binary (same as `loom-daemon resync-payload`).
    ResyncPayload(ResyncPayloadArgs),
    /// Resolve a logical model tier/alias to the concrete model ID — the
    /// same arguments, stdout and exit codes as `loom-daemon resolve-model`
    /// (#13878), so `resolve-model.sh` works with no daemon binary installed.
    ResolveModel(ResolveModelArgs),
    /// Resolve a role's model for an attended (Task-tool) subagent spawn —
    /// the same arguments, stdout and exit codes as `loom-daemon
    /// resolve-role-model` (issue #13956), so `resolve-role-model.sh` works
    /// with no daemon binary installed.
    ResolveRoleModel(ResolveRoleModelArgs),
    /// The `forge` verbs (`check-claim`, `wait-checks`, `comment`,
    /// `create-issue`, `verdict-lock`, ...): the same arguments, stdout, stdin
    /// and exit codes as `loom-daemon forge` (#14395 reads; #14519 the shared
    /// non-queue writes; #14520 the merge-queue verbs). A verb that can
    /// reach the forge resolves `mode` first. Local verbs, including
    /// `verdict-lock` and `journal-ci-refusal`, run offline.
    Forge(ForgeReadCli),
    /// Read Champion hold evidence for a pull request.
    #[command(subcommand)]
    ChampionHold(ChampionHoldCommand),
    /// Project the trusted points estimate and curation labels.
    CurationComplete(CurationCompleteArgs),
    /// Notify dependents whose cited blockers have closed.
    NotifyClearedBlockers(NotifyClearedBlockersArgs),

    /// Render, read, apply and retract the `loom:blocked` park record: the
    /// same arguments, stdin, stdout and exit codes as `loom-daemon
    /// park-record` (#14464). `render`, `parse`, `retract --file`, `released`
    /// and `decision` run offline; `apply` and a forge `retract` edit the body
    /// (and `apply` the labels) on the person's own credential, or in fleet
    /// mode through the scoped write broker.
    ParkRecord(ParkRecordCli),
    /// Validate, apply and resolve an operator decision: the same arguments,
    /// stdin, stdout and exit codes as `loom-daemon operator-decision`
    /// (#14464). `resolve` records only from an attended terminal.
    OperatorDecision(OperatorDecisionCli),
    /// Publish and renew issue leases, or claim, check, fence and release
    /// role-keyed pull-request leases.
    Lease(LeaseCli),
    /// Query the label registry (#10013): the same subcommands, stdout and
    /// exit codes as `loom-daemon labels` (#14429). `undeclared` and
    /// `migrate`'s dry runs read the forge through the mode gate; the write
    /// forms (`generate --write`, `undeclared --prune`, `migrate --apply`)
    /// are refused with exit 64 (#14396).
    Labels(LabelsArgs),
    /// Ordered PR work for Judge, Doctor and Champion (#10518): the same
    /// JSON queue and exit codes as `loom-daemon pr-queue` (#14429).
    /// `--input` runs offline; without it the queue is fetched with the
    /// person's own `gh`, through the mode gate.
    PrQueue(PrQueueArgs),
    /// The premise gate (#8396): the same KEY=VALUE report and exit codes as
    /// `loom-daemon premise-check` (#14429). `--issue` reads the forge
    /// through the mode gate; `--body-file` is hermetic and never gated.
    PremiseCheck(PremiseCheckArgs),
    /// The similarity scan behind `check-duplicate.sh` (#8360): the same
    /// verdict lines, near-match file and exit codes as `loom-daemon
    /// duplicate-scan` (#14429). Stdin in, no forge call.
    DuplicateScan(DuplicateScanArgs),
    /// Validate the Curator's points marker in one stdin body (#9056): the
    /// same line and exit codes as `loom-daemon check-points-marker`
    /// (#14429). Stdin in, no forge call.
    CheckPointsMarker(CheckPointsMarkerArgs),
    /// `labels.yml` duplicate-declared-name scan (#8875): the same count and
    /// report as `loom-daemon label-duplicates` (#14429). One file in, no
    /// forge call.
    LabelDuplicates(LabelDuplicatesArgs),
    /// The hosted-qualification probe runner (#9789): the same sanitized
    /// receipt and exit codes as `loom-daemon forge-probe` (#14429), on the
    /// credentials its runbook exports. Its whole purpose is forge calls, so
    /// the mode gate always runs; `--live-write` (the write cases) is
    /// refused with exit 64 before the gate (#14396).
    ForgeProbe(ForgeProbeArgs),
    /// The forge operation inventory (#9777): the same verbs, views and
    /// exit codes as `loom-daemon forge-inventory` (#14429). No forge call,
    /// so no gate; `gate --update` (a baseline rewrite) is refused with
    /// exit 64 (#14396).
    #[command(subcommand)]
    ForgeInventory(ForgeInventoryCommand),
    /// Curator's affected-files preflight (#9400): the same classification
    /// lines and exit codes as `loom-daemon affected-files check` (#14429).
    /// Local git objects and one body file in, no forge call.
    #[command(subcommand)]
    AffectedFiles(AffectedFilesCommand),
    /// The per-repository `loom:blocked` re-check (#8927): strictly
    /// read-only, always exit 0, the same report as `loom-daemon
    /// check-stale-blocked` (#14429). It always reads the forge, so the
    /// mode gate always runs.
    CheckStaleBlocked(StaleBlockedArgs),
    /// The combined skip-label list for fallback queries (#8255): the same
    /// four renderings and exit codes as `loom-daemon skip-labels` (#14429).
    /// Offline.
    SkipLabels(SkipLabelsArgs),
    /// The per-stage runtime draw tables (#11726): the same text/JSON views
    /// as `loom-daemon roles draw` (#14429). Reads config and admission
    /// state; launches nothing.
    #[command(subcommand)]
    Roles(RolesCommand),
    /// Guard configuration diagnostics (#10434, #11568): `guards status` and
    /// the `remote-exec` classifier, the same output and exit codes as
    /// `loom-daemon guards` (#14429). Offline.
    #[command(subcommand)]
    Guards(GuardsCommand),
    /// The installed-Loom compatibility contract (#10716): `show` and
    /// `check`, the same output and exit codes as `loom-daemon
    /// install-compat` (#14429).
    #[command(subcommand)]
    InstallCompat(InstallCompatCommand),
    /// Print the directory this release's sessions run their wired
    /// user-scope hooks from (2am#4501): the same line and exit codes as
    /// `loom-daemon hooks-home` (#14429).
    HooksHome(HooksHomeArgs),
    /// Atomic file-based issue claiming in this checkout (`claim`, `extend`,
    /// `release`, `check`, `list`, `cleanup`): the same arguments, stdout and
    /// exit codes as `loom-daemon claim` (#14487), so an attended builder can
    /// claim with no daemon binary installed. Filesystem only: no forge call
    /// and no mode gate.
    ///
    /// Exit codes: `0` success, `1` already claimed / general error, `2`
    /// invalid arguments, `3` claim not found, `4` agent-ID mismatch.
    Claim {
        /// One of: `claim`, `extend`, `release`, `check`, `list`, `cleanup`.
        #[arg(value_name = "COMMAND")]
        command: Option<String>,

        /// Positional command arguments (issue number, agent id, ttl).
        #[arg(value_name = "ARGS", trailing_var_arg = true)]
        args: Vec<String>,
    },
    #[command(flatten)]
    Worktree(WorktreeCommands),
    /// Print this binary's side of the install-compat contract as JSON: the
    /// same object `loom-daemon install-compat show --json` prints, so the
    /// shell wrappers carry no capability rules of their own.
    Capabilities {
        /// Accepted for symmetry with `install-compat show --json`; the
        /// output is always JSON.
        #[arg(long)]
        json: bool,
        /// A repo clone whose default-branch `.loom/install-metadata.json` to
        /// classify against this binary.
        #[arg(long, value_name = "PATH")]
        repo: Option<std::path::PathBuf>,
    },
    /// The session-mode gateway read profiles (#14884): `refresh` publishes,
    /// `status` inspects and `clean` withdraws the profiles a session-only
    /// host publishes for itself — no daemon loop runs there, so its fleet
    /// reads would otherwise fall back to a direct App token and its smaller
    /// quota. Daemon-free, no forge call, and no credential in argv or
    /// output; the profiles are the same read-only ones the daemon
    /// publishes, at `<session root>/.loom/gh-config-gateway` (default root
    /// `~/.local/share/loom/session`).
    Gateway {
        #[command(subcommand)]
        action: GatewayAction,
    },
}

/// The `gateway` verbs (#14884).
#[derive(Subcommand)]
enum GatewayAction {
    /// Publish the gateway read profile of every owner configured in the
    /// host defaults tier (`~/.local/share/loom/config/defaults.json`; a
    /// repository setting cannot redirect it). Run at session start and
    /// after a key rotation: a second invocation picks up a rotated key,
    /// drops removed owners and withdraws a profile whose key no longer
    /// resolves. Requires `mode` = session.
    Refresh,
    /// Report the publication — per owner current, due for refresh, stray or
    /// missing, plus the `gh-ok` marker readers validate. Read-only; prints
    /// no credentials. Freshness is the age of each owner's `hosts.yml`
    /// against the 5-minute republish cadence the daemon's loop uses.
    Status,
    /// Remove the session publication (leaving session mode). That directory
    /// only: a daemon host's workspace publication is never touched.
    /// Idempotent.
    Clean,
}

/// `capabilities`: one JSON object on stdout. Read-only, no forge call.
fn capabilities(repo: Option<&std::path::Path>) -> Result<()> {
    let daemon = install_compat::DaemonCompat::this_binary(None).ok_or_else(|| {
        anyhow::anyhow!("this binary's version or SUPPORTS_INSTALLED is not MAJOR.MINOR.PATCH")
    })?;
    let installed = match repo {
        Some(repo) => install_compat::read_default_branch(repo)?,
        None => None,
    };
    let mut obj = install_compat::capabilities_json(&daemon, installed.as_ref());
    obj["binary"] = "loom-tools".into();
    println!("{obj}");
    Ok(())
}

/// `gateway refresh|status|clean` (#14884): the session-mode publication, a
/// daemon-free pass of the same publisher the daemon's loop runs. `refresh`
/// resolves `mode` first and requires `session` (it applies the session
/// route like every gated command, discarding inherited fleet routing);
/// `status` and `clean` run without the gate — a leftover publication is
/// reported and removed whatever the mode. `status` prints nothing when
/// there is no publication and the host is not in session mode, so a fleet
/// host's `loom status` stays quiet.
fn gateway(action: GatewayAction) -> Result<()> {
    use loom_daemon::forge_gateway::{session, PassOutcome};

    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    match action {
        GatewayAction::Refresh => {
            let mode = tools_mode::configure_forge_read_route(&cwd).map_err(anyhow::Error::msg)?;
            if mode != "session" {
                anyhow::bail!(
                    "`gateway refresh` publishes the session profiles, but mode is {mode:?}; a \
                     daemon or fleet host gets its profiles from its own route. Set mode to \
                     \"session\" (env `LOOM_MODE` or the `mode` key in .loom-local/local.json) \
                     to publish them here"
                );
            }
            let base = session::checked_base().map_err(anyhow::Error::msg)?;
            let host = session::host_tier_config();
            let (outcome, warnings) = session::refresh_real(&base, &host);
            for w in &warnings {
                eprintln!("loom-tools gateway: {w}");
            }
            match outcome {
                PassOutcome::Published { ref owners, .. } if !owners.is_empty() => {
                    println!(
                        "gateway read profiles published for [{}] into {}",
                        owners.join(", "),
                        base.display()
                    );
                    Ok(())
                }
                PassOutcome::Published { failed, .. } => anyhow::bail!(
                    "no gateway profile could be published ({}); fix the key sources named \
                     above and run 'loom-tools gateway refresh' again",
                    failed.join(", ")
                ),
                PassOutcome::Off => anyhow::bail!(
                    "forge.gateway is not set in the host defaults tier ({}); nothing \
                     published. Configure it there — a repository tier cannot redirect a host \
                     key",
                    crate_defaults_path()
                ),
                PassOutcome::GhTooOld(seen) => anyhow::bail!(
                    "gh {} is below the minimum {}; nothing published (an older gh ignores \
                     api_host and would send the key to GitHub)",
                    seen.map_or_else(|| "missing".to_string(), |v| v.to_string()),
                    loom_daemon::forge_gateway::MIN_GH_VERSION
                ),
                PassOutcome::Unchanged => Ok(()),
            }
        }
        GatewayAction::Status => {
            let base = session::session_root()
                .map(|root| session::session_base_at(&root))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no session root resolves: {} is explicitly empty or no home directory \
                         is set",
                        session::SESSION_ROOT_ENV
                    )
                })?;
            let st =
                session::status(&base, &session::host_tier_config(), std::time::SystemTime::now());
            let on_session_host = tools_mode::quiet_mode(&cwd).as_deref() == Some("session");
            if st.exists || on_session_host {
                for line in session::render_status(&st) {
                    println!("{line}");
                }
            }
            Ok(())
        }
        GatewayAction::Clean => {
            let base = session::checked_base().map_err(anyhow::Error::msg)?;
            if session::clean(&base) {
                println!("removed the session gateway profiles at {}", base.display());
            } else {
                println!("no session gateway profiles at {}", base.display());
            }
            Ok(())
        }
    }
}

/// Where `gateway refresh` expected `forge.gateway`: the private defaults
/// path, for its refusal text.
fn crate_defaults_path() -> String {
    loom_daemon::config_resolver::private_defaults_path()
        .map_or_else(|| "(no host defaults file resolves)".to_string(), |p| p.display().to_string())
}

/// Resolve `mode`, then (fleet route only) adopt the exported read routing.
fn mode_gate() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    tools_mode::configure_forge_reads(&cwd).map_err(anyhow::Error::msg)
}

/// `apply --new` files through `create-issue.sh`, which calls `$LOOM_DAEMON_BIN
/// forge create-issue` (default `loom-daemon`). A tools-only host has no daemon
/// binary, so unless the caller named one, the nested call resolves to this
/// binary: the filing stays on the route the mode gate just chose.
fn use_this_binary_for_nested_filing() {
    if std::env::var_os("LOOM_DAEMON_BIN").is_some_and(|v| !v.is_empty()) {
        return;
    }
    if let Ok(me) = std::env::current_exe() {
        std::env::set_var("LOOM_DAEMON_BIN", me);
    }
}

fn run() -> Result<()> {
    match ToolsCli::parse().command {
        ToolsCommands::StripAnsi { file } => handle_strip_ansi_command(file.as_deref()),
        ToolsCommands::Checkpoint { action } => {
            if matches!(action, CheckpointAction::Read { .. }) {
                mode_gate()?;
            }
            handle_checkpoint_command(action)
        }
        ToolsCommands::Config(args) => config_get_dispatch(args),
        ToolsCommands::ReleaseFetch(args) => args.run(),
        ToolsCommands::InstallBinary(cmd) => cmd.run(),
        ToolsCommands::ResyncPayload(args) => args.run(),
        // No forge call, so no mode gate (§10.3 gates `checkpoint read` only).
        ToolsCommands::ResolveModel(args) => handle_resolve_model_command(&args),
        ToolsCommands::ResolveRoleModel(args) => handle_resolve_role_model_command(&args),
        ToolsCommands::Forge(cli) => {
            // Refuse an unserved verb before the gate can enable any routing
            // for it; the local verbs (verdict-lock, journal-ci-refusal) are
            // served but never gated.
            if cli.is_served() && cli.reaches_forge() {
                if let Err(err) = mode_gate() {
                    // `check-claim`, `check-open-pr` and `check-branch` exit 1
                    // to mean VERIFIED clear. A mode the gate cannot resolve
                    // is no verdict, so for them the refusal takes the verb's
                    // own `EX_PROBE_FAILED` instead of the generic error exit
                    // (#14476): `worktree.sh` reads 1 as "clear to claim".
                    if let Some(code) = cli.no_verdict_exit() {
                        exit_with(err, code);
                    }
                    return Err(err);
                }
            }
            handle_forge_read_command(cli)
        }
        ToolsCommands::ChampionHold(cmd) => cmd.run_with_gate(|root| {
            tools_mode::check_workflow_route(root, false, Entry::Tools).map(|_| ())
        }),
        // The workflow gate is the handlers' own (#15254): `loom-daemon` runs
        // the same one for these two writes.
        ToolsCommands::CurationComplete(args) => args.run_gated(Entry::Tools),
        ToolsCommands::NotifyClearedBlockers(args) => args.run_gated(Entry::Tools),
        ToolsCommands::ParkRecord(cli) => handle_park_record_command(cli),
        ToolsCommands::OperatorDecision(cli) => {
            if cli.files_new_issue() {
                use_this_binary_for_nested_filing();
            }
            handle_operator_decision_command(cli)
        }
        ToolsCommands::Lease(cli) => {
            // Classified by effect, from the parsed invocation: the renewer
            // actions, and an `ensure` the environment settles by itself, never
            // resolve `mode`. PR leases resolve it for their own workspace.
            if cli.needs_issue_mode_gate() {
                if let Err(error) = mode_gate() {
                    return cli.handle_issue_mode_error(error);
                }
            }
            handle_lease_command(cli)
        }
        // #14429, design §13.7: the same classified-by-effect gate the forge
        // and park-record families use, and the same exit-64 refusals for
        // the write forms (#14396).
        ToolsCommands::Labels(args) => {
            if args.is_read() && args.reaches_forge() {
                mode_gate()?;
            }
            handle_labels_read_command(args)
        }
        ToolsCommands::PrQueue(args) => {
            if args.reaches_forge() {
                mode_gate()?;
            }
            args.run()
        }
        ToolsCommands::PremiseCheck(args) => {
            if args.reaches_forge() {
                mode_gate()?;
            }
            args.run()
        }
        ToolsCommands::DuplicateScan(args) => args.run(),
        ToolsCommands::CheckPointsMarker(args) => args.run(),
        ToolsCommands::LabelDuplicates(args) => args.run(),
        ToolsCommands::ForgeProbe(args) => {
            // Refuse a write form before the gate can enable any routing
            // for it, exactly as a `forge` write verb is.
            if args.is_read() && args.reaches_forge() {
                mode_gate()?;
            }
            handle_forge_probe_read_command(args)
        }
        ToolsCommands::ForgeInventory(cmd) => handle_forge_inventory_read_command(cmd),
        ToolsCommands::AffectedFiles(cmd) => cmd.run(),
        ToolsCommands::CheckStaleBlocked(args) => {
            mode_gate()?;
            args.run()
        }
        ToolsCommands::SkipLabels(args) => args.run(),
        ToolsCommands::Roles(cmd) => cmd.run(),
        ToolsCommands::Guards(cmd) => cmd.run(),
        ToolsCommands::InstallCompat(cmd) => cmd.run(),
        ToolsCommands::HooksHome(args) => args.run(),
        // Filesystem only (`.loom/claims/`), so no mode gate: it works with
        // `mode` unset, offline. Same handler `Commands::Claim` calls.
        ToolsCommands::Claim { command, args } => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
            std::process::exit(script_helpers::claim::run(&cwd, command.as_deref(), &args));
        }
        ToolsCommands::Worktree(commands) => commands.run_tools(),
        ToolsCommands::Capabilities { json: _, repo } => capabilities(repo.as_deref()),
        ToolsCommands::Gateway { action } => gateway(action),
    }
}

fn main() {
    if let Err(err) = run() {
        exit_with(err, 1);
    }
}

/// Report a command error exactly as `main` does and exit with `code`. The
/// one caller that passes another code does so for a verb whose exit status
/// is data, so its text must not change with it.
fn exit_with(err: anyhow::Error, code: i32) -> ! {
    eprintln!("Error: {err:?}");
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{ToolsCli, ToolsCommands};

    /// Run `f` on an 8 MiB thread, like the binary's main thread: the clap
    /// tree now carries `ForgeAction`, whose debug-build parse frames do not
    /// fit libtest's 2 MiB worker (#10616).
    fn on_main_sized_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    /// Every top-level command is represented. Families listed by verb also
    /// have their verbs checked, with `forge` covered by `forge_read` tests.
    #[test]
    fn capability_list_matches_the_clap_tree() {
        use loom_daemon::install_compat::TOOLS_COMMANDS;
        on_main_sized_stack(|| {
            let mut cmd = ToolsCli::command();
            cmd.build();

            for listed in TOOLS_COMMANDS
                .iter()
                .filter(|path| !path.starts_with("forge "))
            {
                let found = listed.split(' ').try_fold(&cmd, |parent, segment| {
                    parent
                        .find_subcommand(segment)
                        .filter(|child| child.get_name() != "help")
                });
                assert!(found.is_some(), "`{listed}` names no loom-tools command");
            }

            for family in cmd
                .get_subcommands()
                .filter(|child| child.get_name() != "help")
            {
                let name = family.get_name();
                let lists_verbs = TOOLS_COMMANDS.iter().any(|path| {
                    path.strip_prefix(name)
                        .is_some_and(|tail| tail.starts_with(' '))
                });
                assert!(
                    lists_verbs || TOOLS_COMMANDS.contains(&name),
                    "`{name}` is served but missing from TOOLS_COMMANDS"
                );
                if name == "forge" || !lists_verbs {
                    continue;
                }
                for verb in family
                    .get_subcommands()
                    .filter(|child| child.get_name() != "help")
                {
                    let path = format!("{name} {}", verb.get_name());
                    assert!(
                        TOOLS_COMMANDS.contains(&path.as_str())
                            || TOOLS_COMMANDS
                                .iter()
                                .any(|listed| listed.starts_with(&format!("{path} "))),
                        "`{path}` is served but missing from TOOLS_COMMANDS"
                    );
                }
            }
        });
    }

    /// #14395: `loom-tools forge <verb>` accepts the daemon's argv, including
    /// the exit-code-as-data verbs.
    #[test]
    fn forge_reads_keep_the_daemon_argv_surface() {
        on_main_sized_stack(|| {
            for argv in [
                vec!["loom-tools", "forge", "check-claim", "42"],
                vec!["loom-tools", "forge", "check-open-pr", "42"],
                vec!["loom-tools", "forge", "wait-checks", "7"],
                vec![
                    "loom-tools",
                    "forge",
                    "issue",
                    "view",
                    "42",
                    "--json",
                    "labels",
                ],
                vec![
                    "loom-tools",
                    "forge",
                    "parent",
                    "split-state",
                    "--parent",
                    "9",
                ],
            ] {
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                assert!(matches!(cli.command, ToolsCommands::Forge(_)), "{argv:?}");
            }
        });
    }

    /// #14464: both families keep the daemon's argv, and both gates are
    /// chosen from the parsed invocation's effects: only a form that can reach
    /// the forge reports `reaches_forge`, and only a form that edits an
    /// existing issue or PR's marker record reports `edits_marker` — a
    /// preview reads, a filing files, a resolution comments.
    #[test]
    fn park_record_and_operator_decision_classify_by_effect() {
        on_main_sized_stack(|| {
            // (argv tail, reaches the forge?, edits a marker record?)
            let park: [(&[&str], bool, bool); 9] = [
                (&["render", "--blocked-by", "5"], false, false),
                (&["parse", "--json"], false, false),
                (&["released", "--pr", "7"], false, false),
                (&["decision", "--pr", "7", "--outcome", "hold"], false, false),
                (&["guide-conflict-route", "--base-ref", "main"], false, false),
                (&["apply", "--issue", "7", "--blocked-by", "5", "--dry-run"], true, false),
                (&["apply", "--issue", "7", "--blocked-by", "5"], true, true),
                (&["apply", "--pr", "7", "--reason", "waiting"], true, true),
                (
                    &[
                        "retract",
                        "--issue",
                        "7",
                        "--blocked-by",
                        "5",
                        "--reason",
                        "r",
                    ],
                    true,
                    true,
                ),
            ];
            for (tail, want, edits) in park {
                let mut argv = vec!["loom-tools", "park-record"];
                argv.extend(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::ParkRecord(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert_eq!(c.reaches_forge(), want, "{argv:?}");
                assert_eq!(c.edits_marker(), edits, "{argv:?}");
            }
            for (tail, reaches, edits) in [
                (
                    &[
                        "retract",
                        "--file",
                        "-",
                        "--blocked-by",
                        "5",
                        "--reason",
                        "r",
                    ][..],
                    false,
                    false,
                ),
                (
                    &[
                        "retract",
                        "--issue",
                        "7",
                        "--blocked-by",
                        "5",
                        "--reason",
                        "r",
                        "--dry-run",
                    ][..],
                    true,
                    false,
                ),
            ] {
                let mut argv = vec!["loom-tools", "park-record"];
                argv.extend(tail);
                let cli = ToolsCli::try_parse_from(&argv).unwrap();
                let ToolsCommands::ParkRecord(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert_eq!(c.reaches_forge(), reaches, "{argv:?}");
                assert_eq!(c.edits_marker(), edits, "{argv:?}");
            }

            let od: [(&[&str], bool, bool, bool); 6] = [
                (&["validate", "--input", "-"], false, false, false),
                (
                    &[
                        "apply",
                        "--new",
                        "--title",
                        "T",
                        "--input",
                        "-",
                        "--dry-run",
                    ],
                    false,
                    false,
                    false,
                ),
                (&["apply", "--new", "--title", "T", "--input", "-"], true, true, false),
                (&["apply", "7", "--input", "-"], true, false, true),
                (&["apply", "7", "--input", "-", "--dry-run"], true, false, false),
                (&["resolve", "7", "--option", "a", "--dry-run"], true, false, false),
            ];
            for (tail, reaches, files, edits) in od {
                let mut argv = vec!["loom-tools", "operator-decision"];
                argv.extend(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::OperatorDecision(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert_eq!(c.reaches_forge(), reaches, "{argv:?}");
                assert_eq!(c.files_new_issue(), files, "{argv:?}");
                assert_eq!(c.edits_marker(), edits, "{argv:?}");
            }
            // An unknown effect refuses before any forge call.
            let bad = ToolsCli::try_parse_from([
                "loom-tools",
                "operator-decision",
                "resolve",
                "7",
                "--option",
                "a",
                "--effect",
                "bogus",
                "--dry-run",
            ])
            .unwrap();
            let ToolsCommands::OperatorDecision(c) = bad.command else {
                panic!()
            };
            assert!(!c.reaches_forge());
        });
    }

    /// #14488: `loom-tools lease` keeps the daemon's argv, and the mode gate is
    /// chosen from the parsed invocation's effects.
    #[test]
    fn lease_keeps_the_daemon_argv_and_classifies_by_effect() {
        on_main_sized_stack(|| {
            // (argv tail, uses the issue-mode gate)
            let table: [(&[&str], bool); 21] = [
                (&["ensure", "7", "--watch-pid", "1", "--force"], true),
                (&["publish", "7"], true),
                (&["publish", "7", "--host", "h", "--require-ownership"], true),
                // A usage error reaches no forge: it keeps the script's exit 1
                // whatever the mode resolves to.
                (&["publish"], false),
                (&["publish", "bogus"], false),
                (&["fence", "7"], true),
                (&["fence", "7", "--host", "h", "--sweep-id", "s"], true),
                (&["fence"], false),
                (&["fence", "bogus"], false),
                (&["fence", "7", "--ttl-minutes", "abc"], false),
                (&["co-occupancy", "7"], true),
                (&["release", "7"], true),
                (&["renewer", "stop", "--issue", "7"], false),
                (&["renewer", "sanitize-exec", "--check"], false),
                (&["pr", "check", "7", "--role", "judge"], false),
                // #17629: the renewal verbs gate by effect, like `publish`.
                (&["renewer", "start", "7", "--watch-pid", "1"], true),
                (&["renewer", "start", "bogus"], false),
                (&["renewer", "renew-once", "7"], true),
                (&["renewer", "renew-once"], false),
                (&["renewer", "claim", "7", "--pid", "1", "--token", "t"], false),
                (&["renewer", "check", "7", "--token", "t"], false),
            ];
            for (tail, issue_gate) in table {
                let mut argv = vec!["loom-tools", "lease"];
                argv.extend(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::Lease(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert_eq!(c.needs_issue_mode_gate(), issue_gate, "{argv:?}");
            }
        });
    }

    /// #17628: `lease publish` takes the script's argv verbatim, flags after
    /// the issue number included, so its own parser can keep the script's
    /// exit 1 for a usage error where clap would exit 2.
    #[test]
    fn lease_publish_takes_the_script_argv_verbatim() {
        on_main_sized_stack(|| {
            for (tail, expected) in [
                (
                    vec!["publish", "7", "--host", "h", "--sweep-id", "s"],
                    vec!["7", "--host", "h", "--sweep-id", "s"],
                ),
                (vec!["publish", "7", "--require-ownership"], vec!["7", "--require-ownership"]),
                (
                    vec!["publish", "7", "--ttl-minutes", "0.5", "--bogus"],
                    vec!["7", "--ttl-minutes", "0.5", "--bogus"],
                ),
                (vec!["publish", "--host", "h", "7"], vec!["--host", "h", "7"]),
                (vec!["publish", "bogus"], vec!["bogus"]),
                (vec!["publish"], vec![]),
            ] {
                let mut argv = vec!["loom-tools", "lease"];
                argv.extend(&tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::Lease(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert_eq!(
                    c.publish_args().map(<[String]>::to_vec),
                    Some(expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                    "{argv:?}"
                );
            }
        });
    }

    /// #14476: a mode refusal takes the verb's own no-verdict code for the
    /// three `0`/`1`/`5` forge verbs and stays a plain command error for the
    /// rest. Exit `1` is those verbs' VERIFIED-clear answer, which
    /// `worktree.sh`'s fresh-branch probe acts on.
    #[test]
    fn forge_data_verbs_refuse_a_mode_error_with_their_no_verdict_code() {
        on_main_sized_stack(|| {
            for tail in [
                vec!["check-claim", "42"],
                vec!["check-claim", "42", "--force-claim"],
                vec!["check-open-pr", "42"],
                vec!["check-branch", "42"],
                vec![
                    "check-branch",
                    "42",
                    "--branch",
                    "feature/issue-42",
                    "--closed-pr-head",
                ],
            ] {
                let mut argv = vec!["loom-tools", "forge"];
                argv.extend(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::Forge(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert!(c.is_served() && c.reaches_forge(), "{argv:?}");
                assert_eq!(c.no_verdict_exit(), Some(5), "{argv:?}");
            }
            for tail in [
                vec!["issue", "view", "42"],
                vec!["pr", "list"],
                vec!["wait-checks", "7"],
            ] {
                let mut argv = vec!["loom-tools", "forge"];
                argv.extend(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let ToolsCommands::Forge(c) = cli.command else {
                    panic!("{argv:?}")
                };
                assert!(c.reaches_forge(), "{argv:?}");
                assert_eq!(c.no_verdict_exit(), None, "{argv:?}");
            }
        });
    }

    /// #14429: the top-level reads and config-inspection commands keep the
    /// daemon's argv, and the gate / refusal classification is by parsed
    /// effect: only a forge-reaching form reports `reaches_forge`, and only
    /// a write form is `!is_read` (refused with exit 64, #14396).
    #[test]
    fn top_level_reads_classify_by_effect() {
        use loom_daemon::cli::{
            AffectedFilesCommand, GuardsCommand, InstallCompatCommand, RolesCommand,
        };
        on_main_sized_stack(|| {
            // (argv tail after the subcommand name, reaches forge?, is read?)
            let cases: [(&[&str], bool, bool); 12] = [
                (&["labels", "list"], false, true),
                (&["labels", "get", "loom:issue"], false, true),
                (&["labels", "check"], false, true),
                (&["labels", "generate"], false, true),
                (&["labels", "generate", "--write"], false, false),
                (
                    &[
                        "labels",
                        "undeclared",
                        "--repo",
                        "a/b",
                        "--labels-file",
                        "f",
                    ],
                    true,
                    true,
                ),
                (
                    &[
                        "labels",
                        "undeclared",
                        "--repo",
                        "a/b",
                        "--labels-file",
                        "f",
                        "--prune",
                    ],
                    true,
                    false,
                ),
                (&["labels", "migrate", "--repo", "a/b"], true, true),
                (&["labels", "migrate", "--apply"], true, false),
                (&["pr-queue", "--role", "judge"], true, true),
                (&["pr-queue", "--role", "judge", "--input", "f"], false, true),
                (&["premise-check", "--body-file", "b", "--title", "T"], false, true),
            ];
            for (tail, reaches, read) in cases {
                let mut argv = vec!["loom-tools"];
                argv.extend_from_slice(tail);
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                let (got_reaches, got_read) = match &cli.command {
                    ToolsCommands::Labels(a) => (a.reaches_forge(), a.is_read()),
                    ToolsCommands::PrQueue(a) => (a.reaches_forge(), true),
                    ToolsCommands::PremiseCheck(a) => (a.reaches_forge(), true),
                    _ => panic!("{argv:?}: not a classifier command"),
                };
                assert_eq!(got_reaches, reaches, "{argv:?}: reaches_forge");
                assert_eq!(got_read, read, "{argv:?}: is_read");
            }
            // `premise-check --issue` is forge mode and gated.
            let cli =
                ToolsCli::try_parse_from(["loom-tools", "premise-check", "--issue", "7"]).unwrap();
            let ToolsCommands::PremiseCheck(a) = cli.command else {
                panic!()
            };
            assert!(a.reaches_forge());
            // Whole-tree families: everything parses, nothing reaches the
            // forge except `forge-probe`, and the write forms are not reads.
            for argv in [
                vec!["loom-tools", "check-points-marker", "--issue", "7"],
                vec!["loom-tools", "label-duplicates", "labels.yml"],
                vec!["loom-tools", "check-stale-blocked", "--json"],
                vec!["loom-tools", "skip-labels", "--jq-not"],
                vec!["loom-tools", "hooks-home"],
                vec![
                    "loom-tools",
                    "duplicate-scan",
                    "--pool",
                    "open-issues",
                    "--title",
                    "t",
                ],
                vec!["loom-tools", "affected-files", "check", "--body-file", "b"],
                vec!["loom-tools", "guards", "status", "--json"],
                vec!["loom-tools", "roles", "draw", "--json"],
                vec!["loom-tools", "install-compat", "show", "--json"],
            ] {
                let cli =
                    ToolsCli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                assert!(
                    matches!(
                        cli.command,
                        ToolsCommands::CheckPointsMarker(_)
                            | ToolsCommands::LabelDuplicates(_)
                            | ToolsCommands::CheckStaleBlocked(_)
                            | ToolsCommands::SkipLabels(_)
                            | ToolsCommands::HooksHome(_)
                            | ToolsCommands::DuplicateScan(_)
                            | ToolsCommands::AffectedFiles(AffectedFilesCommand::Check(_))
                            | ToolsCommands::Guards(GuardsCommand::Status(_))
                            | ToolsCommands::Roles(RolesCommand::Draw(_))
                            | ToolsCommands::InstallCompat(InstallCompatCommand::Show(_))
                    ),
                    "{argv:?}"
                );
            }
            let probe_read = ToolsCli::try_parse_from([
                "loom-tools",
                "forge-probe",
                "--origin",
                "https://x.example.com",
            ])
            .unwrap();
            let ToolsCommands::ForgeProbe(a) = probe_read.command else {
                panic!()
            };
            assert!(a.is_read() && a.reaches_forge());
            let probe_write =
                ToolsCli::try_parse_from(["loom-tools", "forge-probe", "--live-write"]).unwrap();
            let ToolsCommands::ForgeProbe(a) = probe_write.command else {
                panic!()
            };
            assert!(!a.is_read());
            let inv_read =
                ToolsCli::try_parse_from(["loom-tools", "forge-inventory", "report"]).unwrap();
            let ToolsCommands::ForgeInventory(c) = inv_read.command else {
                panic!()
            };
            assert!(c.is_read());
            let inv_write =
                ToolsCli::try_parse_from(["loom-tools", "forge-inventory", "gate", "--update"])
                    .unwrap();
            let ToolsCommands::ForgeInventory(c) = inv_write.command else {
                panic!()
            };
            assert!(!c.is_read());
        });
    }

    /// #13878: `loom-tools resolve-model` accepts the same argv as
    /// `loom-daemon resolve-model`. The daemon-side mirror of this table is
    /// `resolve_model_keeps_its_alias_surface` in `legacy_script_cmds.rs`;
    /// both roots wrap the one `ResolveModelArgs` struct, so the surfaces
    /// cannot drift.
    #[test]
    fn resolve_model_keeps_the_daemon_argv_surface() {
        for argv in [
            vec!["loom-tools", "resolve-model", "opus"],
            vec![
                "loom-tools",
                "resolve-model",
                "claude-opus-5",
                "--task-alias",
            ],
            vec!["loom-tools", "resolve-model", "opus", "--downgrade"],
            vec![
                "loom-tools",
                "resolve-model",
                "opus",
                "--generation",
                "--config",
                "x.json",
            ],
        ] {
            let argv2 = argv.clone();
            let ok = on_main_sized_stack(move || {
                ToolsCli::try_parse_from(&argv2)
                    .map(|cli| matches!(cli.command, ToolsCommands::ResolveModel(_)))
                    .map_err(|e| e.to_string())
            });
            assert_eq!(ok, Ok(true), "{argv:?}");
        }
    }

    /// The rejections mirror the daemon root's
    /// `tier_routing_and_jev_tier_entry_points_are_rejected`: removed tier-2.5
    /// routing, an unknown runtime flag, and a missing MODEL are clap errors,
    /// not silent aliases.
    #[test]
    fn resolve_model_rejects_the_daemon_rejections() {
        for argv in [
            vec!["loom-tools", "resolve-model", "--tier", "routine"],
            vec!["loom-tools", "resolve-model", "opus", "--runtime", "claude"],
            vec!["loom-tools", "resolve-model"],
        ] {
            let argv2 = argv.clone();
            let err = on_main_sized_stack(move || ToolsCli::try_parse_from(&argv2).is_err());
            assert!(err, "{argv:?} must be rejected");
        }
    }
}
