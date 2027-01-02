//! `loom-daemon fleet-dispatch` (#12449): clap wiring only. The server is the
//! lib crate's `fleet_dispatch` module.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};

use crate::fleet_burst::scheduler::{FleetStoreDefinition, Scheduler};
use crate::fleet_captain::CaptainGate;
use crate::fleet_dispatch::{
    self,
    identity::{TailscaleWhois, DEFAULT_TAILSCALE_SOCKET},
    no_verdict::{self, Ledger},
    roster::{FleetStoreRoster, RosterSource},
    server::{self, Options, Server, SystemClock},
    table::{Policy, DEFAULT_GRACE, DEFAULT_NO_PROGRESS_LADDER},
    write_budget::{self, check_writer},
    write_hold, write_permit,
};
use crate::fleet_store::{self as store};

/// `loom-daemon fleet-dispatch` arguments.
#[derive(Args)]
pub(crate) struct FleetDispatchArgs {
    #[command(subcommand)]
    command: FleetDispatchCommand,
}

#[derive(Subcommand)]
enum FleetDispatchCommand {
    /// Run the captain's claim arbiter: workers in fleet mode ask it before
    /// their forge pre-claim. Binds a tailnet address; callers are identified
    /// by the tailnet daemon's `whois` and the fleet store's dispatcher roster.
    Serve {
        /// Address to bind: the captain's tailnet address (never a wildcard).
        #[arg(long, value_name = "IP")]
        bind: String,
        /// TCP port.
        #[arg(long, default_value_t = server::DEFAULT_PORT)]
        port: u16,
        /// The workspace whose config names the fleet store, the captain and
        /// the telemetry exporters.
        #[arg(long, value_name = "PATH", default_value = ".")]
        workspace: String,
        /// Start-up grace window, seconds: claims are refused with `grace`
        /// until it ends or every fleet-mode host has heartbeated.
        #[arg(long, default_value_t = DEFAULT_GRACE.as_secs())]
        grace_secs: u64,
        /// The no-progress cooldown ladder, seconds, comma-separated (#12541):
        /// the fleet-wide hold on an `(repo, item, step)` after its first,
        /// second, third and later consecutive releases that did not move
        /// the item. Up to four rungs; the last repeats. `0` turns it off.
        #[arg(
            long,
            value_name = "SECS[,SECS...]",
            default_value = "1800,7200,21600,86400"
        )]
        no_progress_cooldown_secs: String,
        /// The fleet-wide hold on content-creating writes, seconds (#17575):
        /// how long every host's claim waits after a host's lease comment is
        /// refused because GitHub blocked content creation and the refusal
        /// named no `Retry-After`. One probe write then ends the hold.
        #[arg(long, value_name = "SECS", default_value_t = write_hold::DEFAULT_HOLD.as_secs())]
        write_hold_secs: u64,
        /// The tailnet daemon's LocalAPI socket.
        #[arg(long, value_name = "PATH", default_value = DEFAULT_TAILSCALE_SOCKET)]
        tailscale_socket: PathBuf,
        /// Serve even when this host is not the declared `fleet.captain`.
        #[arg(long)]
        no_captain_gate: bool,
    },
    /// Take or give back the captain-hosted fleet issue-filing lock (#13918).
    /// The shell filer (`lib/filing-lock.sh`) calls it after taking the
    /// host-local lock. With fleet mode off, an unreachable captain or an
    /// older captain it exits 0 and prints nothing: file under the local lock.
    #[command(subcommand)]
    FilingLock(FilingLockCommand),
    /// Ask the captain for a content-creating write's permit (#17578), or
    /// answer one that was the hold's probe. A writer that stays direct —
    /// a verdict, a merge, a proposal — calls it before its write. With
    /// fleet mode off, an unreachable captain or an older captain it exits 0
    /// and prints nothing: write as before.
    #[command(subcommand)]
    WritePermit(WritePermitCommand),
}

/// Exit code of a filing acquire that gave up waiting: `EX_TEMPFAIL`, the one
/// `create-issue.sh` already returns for a deferred burst. A write-permit
/// acquire that got no permit in its wait exits with it too.
const EXIT_DEFERRED: i32 = 75;

#[derive(Subcommand)]
enum FilingLockCommand {
    /// Ask the captain for the fleet filing slot, waiting up to `--wait-secs`.
    /// Prints the holder id on stdout when it is granted (pass it to
    /// `release`), nothing when the captain is off or unreachable (exit 0, file
    /// under the local lock), and exits 75 when the slot stayed held (do not
    /// file).
    Acquire {
        /// What is being filed, for the captain's log.
        #[arg(long, default_value = "issue-filing")]
        label: String,
        /// Longest wait while another host holds the slot, seconds.
        #[arg(long, default_value_t = crate::filing_lock::DEFAULT_WAIT_SECS)]
        wait_secs: u64,
        /// Re-ask under this holder id: refreshes a grant's TTL.
        #[arg(long)]
        holder: Option<String>,
    },
    /// Give the slot back. Always exits 0: a failed unlock is freed by the
    /// captain's TTL.
    Release {
        /// The holder id `acquire` printed.
        #[arg(long)]
        holder: String,
    },
}

#[derive(Subcommand)]
enum WritePermitCommand {
    /// Wait up to `--wait-secs` for a permit to make a content-creating
    /// write. Prints the permit id on stdout when the captain granted it
    /// (answer it with `done`), nothing when the captain was not asked, and
    /// exits 75 when no permit came: the write must wait.
    Acquire {
        /// What is being written: `verdict` (a claim, a verdict, a merge:
        /// the last to wait) or `proposal` (an Architect, Hermit or Guide
        /// proposal: the first to wait).
        #[arg(long, value_name = "verdict|proposal")]
        class: String,
        /// The identity GitHub counts the write against.
        #[arg(long, value_name = "ID", default_value = write_budget::DEFAULT_WRITER)]
        writer: String,
        /// Longest wait while the identity has no permit free.
        #[arg(long, default_value_t = write_permit::DEFAULT_WAIT.as_secs())]
        wait_secs: u64,
    },
    /// Answer a permit: `--landed` once its write is on the forge, or
    /// `--blocked` when GitHub refused it as content creation.
    Done {
        /// The permit id `acquire` printed.
        #[arg(long)]
        permit: String,
        /// The write landed.
        #[arg(long)]
        landed: bool,
        /// GitHub refused the write; `--retry-after-secs` is its
        /// `Retry-After`, when it named one.
        #[arg(long)]
        blocked: bool,
        #[arg(long)]
        retry_after_secs: Option<u64>,
    },
}

impl FleetDispatchArgs {
    pub(crate) async fn run(self) -> Result<()> {
        match self.command {
            FleetDispatchCommand::Serve {
                bind,
                port,
                workspace,
                grace_secs,
                no_progress_cooldown_secs,
                write_hold_secs,
                tailscale_socket,
                no_captain_gate,
            } => {
                let ladder = parse_ladder(&no_progress_cooldown_secs)?;
                serve(
                    &bind,
                    port,
                    &workspace,
                    grace_secs,
                    ladder,
                    Duration::from_secs(write_hold_secs),
                    tailscale_socket,
                    no_captain_gate,
                )
                .await
            }
            FleetDispatchCommand::FilingLock(cmd) => filing_lock(cmd).await,
            FleetDispatchCommand::WritePermit(cmd) => write_permit_cmd(cmd).await,
        }
    }
}

/// `fleet-dispatch filing-lock …` (module docs of
/// [`crate::fleet_dispatch::filing`]).
async fn filing_lock(cmd: FilingLockCommand) -> Result<()> {
    use crate::fleet_dispatch::filing::{self, Hold, Tier};
    let root = filing::workspace_root();
    // A one-shot process: daemon startup never runs here, so without the
    // setup below every span `filing::acquire`/`release` records and every
    // `log::warn!` it emits is dropped — the fail-open the fleet tier exists
    // to make loud would be silent on the shell path (#14129). Register the
    // standalone ops sink over this process's own queue files (the watchdog's
    // short-lived treatment, #12806) and drain them once at exit; what does
    // not flush stays queued, retried by the next filing's flush.
    init_stderr_logger();
    let config = crate::observability::read_config(&root);
    let export_in_process =
        crate::observability::standalone_ops::register_sink(&config, &root, FILING_QUEUE_TAG);
    let mut deferred: Option<i32> = None;
    match cmd {
        FilingLockCommand::Acquire {
            label,
            wait_secs,
            holder,
        } => {
            let holder = holder.unwrap_or_else(filing::new_holder);
            let root = root.clone();
            let tier = tokio::task::spawn_blocking(move || {
                filing::acquire(&root, &label, &holder, Duration::from_secs(wait_secs))
            })
            .await
            .map_err(|e| anyhow!("filing-lock acquire task failed: {e}"))?;
            match tier {
                Tier::Granted(hold) => println!("{}", hold.holder),
                Tier::Off | Tier::FailOpen { .. } => {}
                Tier::Deferred { reason } => {
                    eprintln!("filing-lock: deferred: {reason}");
                    deferred = Some(EXIT_DEFERRED);
                }
            }
        }
        FilingLockCommand::Release { holder } => {
            if let Some(url) = filing::endpoint(&root) {
                tokio::task::spawn_blocking(move || filing::release(&Hold::new(&url, &holder)))
                    .await
                    .map_err(|e| anyhow!("filing-lock release task failed: {e}"))?;
            }
        }
    }
    if export_in_process {
        // Best-effort: what does not drain stays queued (Queued), retried by
        // the next filing's flush.
        let _ = crate::observability::standalone_ops::flush_pending(
            &config,
            &root,
            FILING_QUEUE_TAG,
            FILING_FLUSH_TIMEOUT,
        );
    }
    if let Some(code) = deferred {
        std::process::exit(code);
    }
    Ok(())
}

/// `fleet-dispatch write-permit …` (module docs of
/// [`crate::fleet_dispatch::write_permit`]). The same one-shot setup as the
/// filing lock: the standalone ops sink, drained once at exit.
#[allow(clippy::too_many_lines)]
async fn write_permit_cmd(cmd: WritePermitCommand) -> Result<()> {
    use crate::fleet_dispatch::filing;
    use crate::fleet_dispatch::write_permit::{self, Answer};
    let root = filing::workspace_root();
    init_stderr_logger();
    let config = crate::observability::read_config(&root);
    let export_in_process =
        crate::observability::standalone_ops::register_sink(&config, &root, WRITE_PERMIT_QUEUE_TAG);
    let mut deferred = false;
    match cmd {
        WritePermitCommand::Acquire {
            class,
            writer,
            wait_secs,
        } => {
            let kind = write_permit::class_of(&class)
                .with_context(|| format!("--class must be verdict or proposal, not {class:?}"))?;
            check_writer(&writer).map_err(|m| anyhow!("--writer: {m}"))?;
            let root = root.clone();
            let answer = tokio::task::spawn_blocking(move || {
                write_permit::acquire(&root, &writer, kind, Duration::from_secs(wait_secs))
            })
            .await
            .map_err(|e| anyhow!("write-permit acquire task failed: {e}"))?;
            match answer {
                Answer::Granted {
                    permit: Some(permit),
                } => println!("{}", permit.id),
                Answer::Granted { permit: None } | Answer::Off | Answer::FailOpen { .. } => {}
                Answer::Wait {
                    reason,
                    retry_after_s,
                } => {
                    eprintln!(
                        "write-permit: deferred: {reason} (retry in {:?}s)",
                        retry_after_s.unwrap_or(1)
                    );
                    deferred = true;
                }
            }
        }
        WritePermitCommand::Done {
            permit,
            landed,
            blocked,
            retry_after_secs,
        } => {
            if landed == blocked {
                bail!("pass exactly one of --landed or --blocked");
            }
            if let Some(url) = filing::endpoint(&root) {
                tokio::task::spawn_blocking(move || {
                    write_permit::done(
                        &write_permit::Permit::new(&url, &permit),
                        landed,
                        retry_after_secs,
                    )
                })
                .await
                .map_err(|e| anyhow!("write-permit done task failed: {e}"))?;
            }
        }
    }
    if export_in_process {
        // Best-effort: what does not drain stays queued (Queued), retried by
        // the next write's flush.
        let _ = crate::observability::standalone_ops::flush_pending(
            &config,
            &root,
            WRITE_PERMIT_QUEUE_TAG,
            FILING_FLUSH_TIMEOUT,
        );
    }
    if deferred {
        std::process::exit(EXIT_DEFERRED);
    }
    Ok(())
}

/// The filing-lock CLI's queue-file tag, distinct from the captain server's
/// and the watchdog's, so a queue left behind by a flush that ran out of time
/// is retried by the next filing's flush, never mixed with theirs.
const FILING_QUEUE_TAG: &str = "filing-lock";

/// The write-permit CLI's queue-file tag, for the same reason.
const WRITE_PERMIT_QUEUE_TAG: &str = "write-permit";

/// Longest the one-shot export may block the shell filer: the watchdog's
/// bound (`watchdog::loom_ui::EXPORT_TIMEOUT`). A slower exporter keeps the
/// spans queued; the next filing flushes them.
const FILING_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// Stderr logger for the one-shot subcommand (the daemon's `setup_logging`
/// targets its own log file and never runs here). Normal grants and releases
/// print nothing; a fail-open or a failed unlock warns. `RUST_LOG` overrides.
/// Shared with `burst` (#17557), another one-shot command.
pub(super) fn init_stderr_logger() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .try_init();
}

/// The captain's burst scheduler (#17559) for the workspace at `root`:
/// `None` unless this host is the fleet captain and configures a fleet
/// store, which names the ledger and holds the definition. Why it is `None`
/// is logged: a captain that silently never ran its calendar would read as a
/// store with no schedule.
fn burst_scheduler(gate: &CaptainGate, root: &Path) -> Option<Scheduler> {
    if !gate.is_armed() {
        return None;
    }
    let effective = crate::config_resolver::resolve_effective_config(root);
    let ledger = store::resolve_location(&effective, &|k| std::env::var(k).ok())
        .and_then(|location| super::burst_cmd::ledger_for(location.as_ref()));
    let ledger = match ledger {
        Ok(Some(ledger)) => ledger,
        Ok(None) => {
            log::info!("fleet-dispatch: no fleet store is configured; bursts are not scheduled");
            return None;
        }
        Err(why) => {
            log::warn!("fleet-dispatch: bursts are not scheduled: {why:#}");
            return None;
        }
    };
    // The gate's evidence: the captain's own pool, the one its heartbeat
    // publishes.
    let tokens_dir = crate::tokens_pool::paths::resolve_tokens_dir(root);
    Some(Scheduler::new(
        gate.clone(),
        ledger,
        Arc::new(FleetStoreDefinition::new(root)),
        Some(tokens_dir),
    ))
}

/// The `--no-progress-cooldown-secs` ladder: one to four whole seconds,
/// the last repeated to fill four rungs.
fn parse_ladder(spec: &str) -> Result<[Duration; 4]> {
    let rungs: Vec<u64> = spec
        .split(',')
        .map(|r| r.trim().parse::<u64>())
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow!("invalid --no-progress-cooldown-secs {spec:?}: {e}"))?;
    if rungs.is_empty() || rungs.len() > DEFAULT_NO_PROGRESS_LADDER.len() {
        bail!("--no-progress-cooldown-secs takes one to four values, got {spec:?}");
    }
    let mut ladder = [Duration::ZERO; 4];
    for (i, slot) in ladder.iter_mut().enumerate() {
        *slot = Duration::from_secs(rungs[i.min(rungs.len() - 1)]);
    }
    Ok(ladder)
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    bind: &str,
    port: u16,
    workspace: &str,
    grace_secs: u64,
    no_progress: [Duration; 4],
    write_hold: Duration,
    tailscale_socket: PathBuf,
    no_captain_gate: bool,
) -> Result<()> {
    let addr: std::net::IpAddr = bind
        .parse()
        .map_err(|e| anyhow!("invalid --bind address {bind:?}: {e}"))?;
    crate::serve::validate_bind(addr, true).map_err(|e| anyhow!(e))?;
    let root = crate::worktree_ops::repo::resolve_repo_root(workspace)
        .with_context(|| format!("resolving workspace {workspace}"))?;

    let gate =
        crate::fleet_captain::resolve_gate_for_root(&root, &crate::sweep_registry::host_identity());
    if !gate.is_armed() {
        let message = gate.message("fleet-dispatch serve");
        if !no_captain_gate {
            bail!("{message} (pass --no-captain-gate to serve anyway)");
        }
        log::warn!("{message} — serving anyway (--no-captain-gate)");
    }

    let source: Arc<dyn RosterSource> = Arc::new(FleetStoreRoster::new(&root));
    let loader = Arc::clone(&source);
    let roster = tokio::task::spawn_blocking(move || loader.load())
        .await
        .map_err(|e| anyhow!("roster load task failed: {e}"))?
        .context("loading the dispatcher roster from the fleet store")?;
    // #17578: the content-creation budget's rate is the fleet store's.
    let write_budget = roster.write_budget();
    if let Some(warning) = roster.write_budget_warning() {
        log::warn!("fleet-dispatch: {warning}");
    }
    let unresolved = roster.unresolved();
    if !unresolved.is_empty() {
        log::warn!(
            "fleet-dispatch: {} of {} dispatchers have no host record with a `host_id` and a \
             `tailnet_node` in fleet.json `hosts[]`, so their calls will be refused 403: {}",
            unresolved.len(),
            roster.host_ids().len(),
            unresolved.join(", ")
        );
    }

    let observability = crate::observability::read_config(&root);
    let _exporters =
        crate::observability::standalone_ops::start(&observability, &root, "fleet-dispatch");

    let policy = Policy::for_lease_ttl_minutes(
        crate::claim_reconciliation::resolve_lease_ttl_minutes(),
        Duration::from_secs(grace_secs),
    )
    .with_no_progress(no_progress);
    let epoch = fleet_dispatch::new_epoch();
    // #13943: `tokens refresh --fleet` asks this captain to run the probe
    // now. The runner is the same `tokens check --ranking` invocation the
    // daemon's own `autonomous.tokenRankingRefresh` loop makes (issue
    // #4080), writing the `.ranking` the heartbeat answer publishes — an
    // on-demand probe and a scheduled one leave the same artifact, from
    // the same pool.
    let probe_runner = std::sync::Mutex::new(
        crate::token_ranking_refresh::ScriptRankingRefreshRunner::new(root.clone()),
    );
    let probe: Arc<dyn Fn() -> crate::token_ranking_refresh::RefreshOutcome + Send + Sync> =
        Arc::new(move || {
            use crate::token_ranking_refresh::RankingRefreshRunner as _;
            probe_runner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .refresh()
        });
    let effective = crate::config_resolver::resolve_effective_config(&root);
    // #17558: every answer says whether a burst is running on this captain,
    // read from the fleet's ledger and the store's cached definition.
    let burst = match burst_publisher(&gate, &effective) {
        Ok(burst) => burst,
        Err(e) => {
            log::warn!("fleet-dispatch: {e:#}; answers carry no burst");
            None
        }
    };
    let captain = Server::new(
        TailscaleWhois::new(tailscale_socket),
        Arc::new(SystemClock::start()),
        roster,
        policy,
        epoch.clone(),
    )
        // #13942: every heartbeat answer publishes the captain's own pool
        // probe, so fleet workers converge on one probe result.
        .with_token_probe(crate::tokens_pool::paths::resolve_tokens_dir(&root))
        // #15091: the captain's own Codex holds ride the same answer, merged
        // with what workers report upward, so a hold learned on any host
        // blocks the account fleet-wide within one heartbeat.
        .with_codex_health(root.clone())
        // #16596: key-mark reports are accepted only for registered pool accounts.
        .with_api_key_pool(root.clone())
        // #17575: the fleet-wide hold on a content-creation block lasts
        // `--write-hold-secs` when the refusal named no `Retry-After`.
        .with_write_hold(write_hold)
        // #13943: and a `tokens refresh --fleet` request makes the captain
        // produce that probe on demand instead of waiting for the next tick.
        .with_token_refresh(probe);
    // #18047: the Judge's no-verdict passes outlive this process. A file that
    // cannot be read is never served as an empty history.
    let no_verdicts = crate::autonomy_marker::resolve_loom_dir()
        .ok_or_else(|| anyhow!("no home directory to keep it in"))
        .and_then(|dir| {
            let path = dir.join(no_verdict::LEDGER_FILE);
            Ledger::open(&path).with_context(|| path.display().to_string())
        });
    let captain = match no_verdicts {
        Ok(ledger) => captain.with_no_verdicts(ledger),
        Err(e) => {
            log::warn!("fleet-dispatch: serving no no-verdict ledger: {e:#}");
            captain
        }
    };
    // #17559: the captain runs the store's burst calendar. Only the captain:
    // a host serving under `--no-captain-gate` never schedules a burst.
    let captain = match burst_scheduler(&gate, &root) {
        Some(scheduler) => {
            // The first read, so the first sweep already knows the calendar.
            let scheduler = tokio::task::spawn_blocking(move || {
                scheduler.reload();
                scheduler
            })
            .await
            .map_err(|e| anyhow!("burst definition load task failed: {e}"))?;
            captain.with_burst_scheduler(scheduler)
        }
        None => captain,
    };
    // #17558: every answer says whether a burst is running on this captain.
    let server = Arc::new(match burst {
        Some(publisher) => {
            captain.with_burst(Arc::new(move || publisher.current(chrono::Utc::now())))
        }
        None => captain,
    });
    let opts = Options::default();
    let listener = tokio::net::TcpListener::bind((addr, port))
        .await
        .map_err(|e| anyhow!("failed to bind {addr}:{port}: {e}"))?;
    println!(
        "loom-daemon fleet-dispatch serve: listening on http://{} (epoch {epoch}, assignment \
         TTL {}s, grace {}s, no-progress cooldown {:?}s, write hold {}s, write budget {})",
        listener.local_addr()?,
        policy.assignment_ttl.as_secs(),
        policy.grace.as_secs(),
        policy.no_progress.map(|d| d.as_secs()),
        write_hold.as_secs(),
        write_budget.describe()
    );
    let _maintenance = server::spawn_maintenance(Arc::clone(&server), source, opts);
    let _queue_feed = server::start_queue_feed(&server, &effective, &root, &|key_ref, aws| {
        key_ref.read(aws, crate::forge_mirror::CONFIG_KEY)
    });
    server::run(listener, server, opts).await
}

/// The captain's burst publisher for the workspace whose effective config is
/// `effective` (#17558): `fleet.repo` names the fleet, whose ledger lives
/// under `<loom dir>/fleet-burst` and whose definition is in the snapshot
/// cache. `Ok(None)` when no fleet store is configured.
///
/// # Errors
/// The configured fleet store is not a plain `OWNER/REPO`, this host has no
/// home directory for the ledger or the cache.
fn burst_publisher(
    gate: &CaptainGate,
    effective: &serde_json::Value,
) -> anyhow::Result<Option<crate::fleet_burst::publish::Publisher>> {
    if !gate.is_armed() {
        return Ok(None);
    }
    let loom_dir = crate::autonomy_marker::resolve_loom_dir()
        .ok_or_else(|| anyhow!("no home directory to keep the burst history in"))?;
    crate::fleet_burst::publish::Publisher::for_workspace(effective, &loom_dir, &|k| {
        std::env::var(k).ok()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_parses_pads_and_rejects() {
        let secs = |s: &str| parse_ladder(s).unwrap().map(|d| d.as_secs());
        assert_eq!(secs("1800,7200,21600,86400"), [1800, 7200, 21600, 86400]);
        assert_eq!(secs("600"), [600; 4]);
        assert_eq!(secs("60, 120"), [60, 120, 120, 120]);
        assert_eq!(secs("0"), [0; 4]);
        assert!(parse_ladder("").is_err());
        assert!(parse_ladder("1,2,3,4,5").is_err());
        assert!(parse_ladder("ten").is_err());
    }
}
