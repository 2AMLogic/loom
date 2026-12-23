//! `loom-daemon burst on | off | status` (#17557): the operator's switch for
//! a captain-managed burst. Clap wiring, the captain gate and the wording;
//! the interval and its history are [`crate::fleet_burst`].
//!
//! Run it on the fleet captain. In order, every verb:
//!
//! 1. resolves the captain gate ([`crate::fleet_captain::resolve_gate_for_root`])
//!    for `--workspace`. Only the host named `fleet.captain` goes further:
//!    another host is refused (exit [`EX_NOT_CAPTAIN`]) and writes nothing,
//!    so it cannot start an interval of its own; with no captain configured
//!    every host is refused (exit [`EX_NO_CAPTAIN`]);
//! 2. needs a fleet store (`fleet.repo`): it names the fleet whose ledger
//!    this is, and holds the burst definition;
//! 3. `on` needs that definition, and is held to its bounds. `off` and
//!    `status` act on an interval that is running whatever the store says
//!    now: ending a burst, and seeing one, never wait on the store. With no
//!    interval running they need the definition too, so a fleet that defines
//!    no burst gets a refusal from all three verbs, not "inactive".
//!
//! Nothing here writes to the store or to a rendered config tier.
//!
//! A burst the store's calendar started (#17559, [`crate::fleet_burst::scheduler`])
//! is an interval like any other: `off` ends it and `on` extends it, and
//! `status` names the occurrence that started it.
//!
//! An attended MCP session runs the same verbs through the daemon
//! ([`serve`], #17560): one [`Host`] resolution and one [`execute`], over the
//! captain's own ledger, with [`BurstReply::code`] the exit code below and the
//! CLI's wording.
//!
//! # Exit codes
//!
//! | Exit | Meaning |
//! |---|---|
//! | `0` | Done: started, extended, stopped, already not active, or the status was printed |
//! | `2` | Error: an unusable flag, or the workspace, the store or the ledger could not be read or written |
//! | [`EX_NOT_CAPTAIN`] (3) | A captain is configured and it is not this host |
//! | [`EX_NO_CAPTAIN`] (4) | No fleet captain is configured |
//! | [`EX_REFUSED`] (5) | Refused by the definition: none in the store, a malformed one, over its maximum, or an `on` that would not move the deadline later |

use std::path::Path;
use std::time::Duration as StdDuration;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use clap::{Args, Subcommand};

use super::fleet_captain_cmd::{EX_NOT_CAPTAIN, EX_NO_CAPTAIN, EX_USAGE};
use crate::fleet_burst::{
    self, defined_in, Decision, Defined, End, EndCause, Interval, Ledger, Outcome, Record, Refusal,
    Request, Status,
};
use crate::fleet_captain::CaptainGate;
use crate::fleet_store::burst::{self as definition, Definition};
use crate::fleet_store::fetch::{self, Policy};
use crate::fleet_store::gh::GhTransport;
use crate::fleet_store::{self as store};
use crate::types::{BurstReply, BurstVerb};

/// Refused by the burst definition or its bounds.
pub(crate) const EX_REFUSED: i32 = 5;

/// `loom-daemon burst` arguments.
#[derive(Args)]
pub(crate) struct BurstArgs {
    /// The daemon workspace: its config names the fleet captain
    /// (`fleet.captain`) and the fleet store (`fleet.repo`) that defines the
    /// burst. Defaults to the current repo.
    #[arg(long, value_name = "PATH", default_value = ".", global = true)]
    workspace: String,

    /// Read the burst definition from the cached store snapshot without
    /// contacting the forge.
    #[arg(long, global = true)]
    offline: bool,

    #[command(subcommand)]
    command: BurstCommand,
}

#[derive(Subcommand)]
pub(crate) enum BurstCommand {
    /// Start a burst, or extend the one that is running. With no burst
    /// running it starts one of `--hours`. Over a running burst it asks for
    /// the burst to end `--hours` from now: accepted only when that is later
    /// than the current deadline, and the whole burst, first start to new
    /// deadline, stays within the store's maximum. A refused request leaves
    /// the deadline where it was.
    On {
        /// How long, in hours (fractions allowed). Defaults to the store's
        /// `burst.default_hours`.
        #[arg(long, value_name = "N", value_parser = parse_hours)]
        hours: Option<Duration>,
        /// Why, recorded in the captain's history.
        #[arg(long)]
        reason: String,
        /// Who is asking (default: this host's identity).
        #[arg(long, value_name = "WHO")]
        by: Option<String>,
    },
    /// End the running burst now. With none running it changes nothing.
    Off {
        /// Why, recorded in the captain's history.
        #[arg(long)]
        reason: String,
        /// Who is asking (default: this host's identity).
        #[arg(long, value_name = "WHO")]
        by: Option<String>,
    },
    /// Print whether a burst is running, since when, its absolute deadline,
    /// who started it and why.
    Status {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
}

fn parse_hours(text: &str) -> Result<Duration, String> {
    text.trim()
        .parse::<f64>()
        .ok()
        .and_then(definition::hours)
        .ok_or_else(|| format!("`{text}` is not a number of hours above zero"))
}

/// What a verb needs from the host: injected, so tests run without a forge,
/// a home directory or the wall clock.
pub(crate) struct Site<'a> {
    pub(crate) gate: CaptainGate,
    /// `--by`'s default: this host's identity.
    pub(crate) host_id: &'a str,
    /// The fleet's ledger; `None` when no fleet store is configured.
    pub(crate) ledger: Option<Ledger>,
    /// Reads the definition from the store. Called at most once, and only
    /// when the verb needs it.
    pub(crate) defined: &'a dyn Fn() -> Defined,
}

/// What a verb came to: the exit code, what to print, and the history
/// records it appended (each becomes a `loom.burst` span).
#[derive(Debug, Default)]
pub(crate) struct Reply {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) recorded: Vec<Record>,
}

impl Reply {
    fn refused(verb: &str, code: i32, why: impl std::fmt::Display) -> Self {
        Self {
            code,
            stderr: format!("burst {verb} refused: {why}"),
            ..Self::default()
        }
    }

    fn failed(verb: &str, why: impl std::fmt::Display) -> Self {
        Self {
            code: EX_USAGE,
            stderr: format!("burst {verb}: error: {why}"),
            ..Self::default()
        }
    }
}

const NO_STORE: &str =
    "no fleet store is configured (`fleet.repo`), so this fleet defines no burst.";

/// Run `command` at `now` on the host `site` describes.
pub(crate) fn execute(command: &BurstCommand, site: &Site<'_>, now: DateTime<Utc>) -> Reply {
    let verb = match command {
        BurstCommand::On { .. } => "on",
        BurstCommand::Off { .. } => "off",
        BurstCommand::Status { .. } => "status",
    };
    match &site.gate {
        CaptainGate::Armed { .. } => {}
        CaptainGate::Refused {
            captain,
            current_host_id,
        } => {
            let mut reply = Reply::refused(
                verb,
                EX_NOT_CAPTAIN,
                format!(
                    "this host ({current_host_id}) is not the fleet captain. The captain, \
                     {captain}, owns the burst: run this there."
                ),
            );
            reply.recorded = gate_refusal(command, site, Refusal::NotCaptain, now);
            return reply;
        }
        CaptainGate::NoCaptainDeclared => {
            let mut reply = Reply::refused(
                verb,
                EX_NO_CAPTAIN,
                "no fleet captain is configured (`fleet.captain`): no host owns a burst, so none \
                 is active.",
            );
            reply.recorded = gate_refusal(command, site, Refusal::NoCaptain, now);
            return reply;
        }
    }
    let Some(ledger) = &site.ledger else {
        return Reply::refused(verb, EX_REFUSED, NO_STORE);
    };
    let done = match command {
        BurstCommand::On { hours, reason, by } => {
            request(site, by.as_deref(), reason).and_then(|r| on(site, ledger, &r, *hours, now))
        }
        BurstCommand::Off { reason, by } => {
            request(site, by.as_deref(), reason).and_then(|r| off(site, ledger, &r, now))
        }
        BurstCommand::Status { json } => status(site, ledger, *json, now),
    };
    done.unwrap_or_else(|why| Reply::failed(verb, why))
}

fn request(site: &Site<'_>, by: Option<&str>, reason: &str) -> Result<Request, String> {
    Request::new(by.unwrap_or(site.host_id), fleet_burst::SOURCE_MANUAL, reason)
        .map_err(|e| format!("--{e}"))
}

/// The span-only record of an `on` or `off` the captain gate turned away.
/// It is never written to a ledger: this host does not own one.
fn gate_refusal(
    command: &BurstCommand,
    site: &Site<'_>,
    refusal: Refusal,
    now: DateTime<Utc>,
) -> Vec<Record> {
    let (by, reason, hours) = match command {
        BurstCommand::On { hours, reason, by } => (by, reason, *hours),
        BurstCommand::Off { reason, by } => (by, reason, None),
        BurstCommand::Status { .. } => return Vec::new(),
    };
    // An unusable `--by` or `--reason` is refused by the gate all the same;
    // there is just nothing well-formed to export about it.
    request(site, by.as_deref(), reason)
        .map(|request| fleet_burst::refused_at_gate(&request, refusal, hours, now))
        .into_iter()
        .collect()
}

fn io(e: std::io::Error) -> String {
    format!("the burst ledger: {e}")
}

fn on(
    site: &Site<'_>,
    ledger: &Ledger,
    request: &Request,
    hours: Option<Duration>,
    now: DateTime<Utc>,
) -> Result<Reply, String> {
    let definition = match (site.defined)().usable()? {
        Ok(definition) => definition,
        Err((refusal, why)) => {
            let decision = ledger.refuse(request, refusal, hours, now).map_err(io)?;
            let mut reply =
                Reply::refused("on", EX_REFUSED, format!("{why}{}", standing(&decision)));
            reply.recorded = decision.recorded;
            return Ok(reply);
        }
    };
    let decision = ledger.on(&definition, request, hours, now).map_err(io)?;
    let asked = hours.unwrap_or(definition.default_length);
    let mut reply = match (decision.outcome, &decision.status.interval) {
        (Outcome::Started, Some(i)) => Reply {
            stdout: format!(
                "burst started: active until {} ({}), by {}: {}",
                stamp(i.until),
                length(i.until - i.started_at),
                i.by,
                i.reason
            ),
            ..Reply::default()
        },
        (Outcome::Extended { previous_until }, Some(i)) => Reply {
            stdout: format!(
                "burst extended: active until {} (was {}), started {}",
                stamp(i.until),
                stamp(previous_until),
                stamp(i.started_at)
            ),
            ..Reply::default()
        },
        (Outcome::Refused(refusal), active) => Reply::refused(
            "on",
            EX_REFUSED,
            format!(
                "{}{}",
                on_refusal(refusal, &definition, asked, active.as_ref(), now),
                standing(&decision)
            ),
        ),
        // `on` returns nothing else, and a start or an extension always
        // leaves an active interval.
        _ => return Err("the ledger reported no interval after `on`".to_string()),
    };
    reply.recorded = decision.recorded;
    Ok(reply)
}

/// Why an `on` of `asked` was refused, in the operator's terms.
fn on_refusal(
    refusal: Refusal,
    definition: &Definition,
    asked: Duration,
    active: Option<&Interval>,
    now: DateTime<Utc>,
) -> String {
    let max = length(definition.max_length);
    match (refusal, active) {
        (Refusal::OverMaximum, Some(i)) => format!(
            "ending {} from now would make this burst {} long, and the store allows {max}. It \
             may run until {} at the latest.",
            length(asked),
            length(now + asked - i.started_at),
            stamp(i.started_at + definition.max_length),
        ),
        (Refusal::OverMaximum, None) => {
            format!("{} is longer than the {max} the store allows.", length(asked))
        }
        (Refusal::NotLater, _) => format!(
            "ending {} from now would not move the deadline later. Use `burst off` to end it \
             early.",
            length(asked)
        ),
        (other, _) => format!("the request is not one the captain accepts ({}).", other.as_str()),
    }
}

/// A refusal's closing sentence: the deadline that still stands.
fn standing(decision: &Decision) -> String {
    match &decision.status.interval {
        Some(i) => format!(" The burst still ends at {}.", stamp(i.until)),
        None => " No burst is active.".to_string(),
    }
}

fn off(
    site: &Site<'_>,
    ledger: &Ledger,
    request: &Request,
    now: DateTime<Utc>,
) -> Result<Reply, String> {
    let decision = ledger.off(request, now).map_err(io)?;
    let mut reply = match (decision.outcome, decision.status.last_ended.as_ref()) {
        (Outcome::Stopped, Some(i)) => Reply {
            stdout: format!(
                "burst stopped: it began {} and was due to end {}",
                stamp(i.started_at),
                stamp(i.until)
            ),
            ..Reply::default()
        },
        // Nothing is running, so ending it never needed the store. Whether
        // "not active" or a refusal is the honest answer does.
        _ => idle("off", site).unwrap_or_else(|| Reply {
            stdout: "burst is not active: nothing to end".to_string(),
            ..Reply::default()
        }),
    };
    // Kept whatever the reply: an expiry found on the way is in the history
    // now, and this is its one chance to be exported.
    reply.recorded = decision.recorded;
    Ok(reply)
}

fn status(
    site: &Site<'_>,
    ledger: &Ledger,
    json: bool,
    now: DateTime<Utc>,
) -> Result<Reply, String> {
    let observed = ledger.status(now).map_err(io)?;
    let unanswerable = if observed.status.active {
        None
    } else {
        idle("status", site)
    };
    let mut reply = match unanswerable {
        Some(reply) => reply,
        None => Reply {
            stdout: if json {
                serde_json::to_string_pretty(&observed.status).map_err(|e| e.to_string())?
            } else {
                render(&observed.status, now)
            },
            ..Reply::default()
        },
    };
    reply.recorded = observed.recorded;
    Ok(reply)
}

/// With no burst running, the reply that stands in for "inactive" when the
/// store gives this fleet no burst to be inactive: a refusal when it defines
/// none (or a malformed one), an error when it cannot be read. `None` when
/// it defines one.
fn idle(verb: &str, site: &Site<'_>) -> Option<Reply> {
    match (site.defined)().usable() {
        Ok(Ok(_)) => None,
        Ok(Err((_, why))) => Some(Reply::refused(verb, EX_REFUSED, why)),
        Err(why) => Some(Reply::failed(verb, why)),
    }
}

/// An instant as the history and `--json` write it: RFC 3339, UTC, seconds.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A length as `1h`, `1h30m`, `45m` or `30s`.
fn length(d: Duration) -> String {
    let s = d.num_seconds().max(0);
    let (h, m, s) = (s / 3600, s % 3600 / 60, s % 60);
    let mut out = String::new();
    for (n, unit) in [(h, 'h'), (m, 'm'), (s, 's')] {
        if n > 0 {
            out.push_str(&format!("{n}{unit}"));
        }
    }
    if out.is_empty() {
        out.push_str("0s");
    }
    out
}

/// `status` for a person. Every instant is printed exactly as `--json`
/// prints it, so the two can be compared by eye or by a script.
fn render(status: &Status, now: DateTime<Utc>) -> String {
    let mut out = Vec::new();
    match (&status.interval, &status.last_ended) {
        (Some(i), _) => {
            out.push("burst: active".to_string());
            out.push(format!("  started   {}", stamp(i.started_at)));
            out.push(format!("  until     {} ({} left)", stamp(i.until), length(i.until - now)));
            out.push(format!("  by        {} ({})", i.by, i.source));
            out.push(format!("  reason    {}", i.reason));
            if let Some(occurrence) = &i.occurrence {
                out.push(format!("  schedule  weekly occurrence {occurrence}"));
            }
            for e in &i.extensions {
                out.push(format!(
                    "  extended  {} by {} ({}), from {}: {}",
                    stamp(e.at),
                    e.by,
                    e.source,
                    stamp(e.previous_until),
                    e.reason
                ));
            }
        }
        (None, Some(i)) => {
            out.push("burst: inactive".to_string());
            out.push(format!("  last      {} to {}", stamp(i.started_at), stamp(i.until)));
            out.push(format!("  by        {} ({})", i.by, i.source));
            out.push(format!("  reason    {}", i.reason));
            match &i.ended {
                Some(End {
                    at,
                    cause: EndCause::Stopped,
                    by,
                    source,
                    reason,
                }) => out.push(format!("  stopped   {} by {by} ({source}): {reason}", stamp(*at))),
                Some(end) => out.push(format!("  expired   {}", stamp(end.at))),
                // Past its deadline with the expiry not yet written down.
                None => out.push(format!("  expired   {}", stamp(i.until))),
            }
        }
        (None, None) => {
            out.push("burst: inactive".to_string());
            out.push("  no burst has run on this captain".to_string());
        }
    }
    out.join("\n")
}

/// Read the burst definition for `workspace` from its fleet store.
fn read_definition(workspace: &Path, location: &store::StoreLocation, offline: bool) -> Defined {
    let load = || -> Result<fetch::Loaded> {
        let cache = store::default_cache_dir(location)?;
        let transport = GhTransport::new(workspace, &location.repo);
        let policy = if offline {
            Policy::Offline
        } else {
            Policy::AllowStale
        };
        fetch::load(&transport, &cache, location, policy, Utc::now())
    };
    let loaded = match load() {
        Ok(loaded) => loaded,
        Err(e) => return Defined::Unreadable(format!("cannot read the fleet store: {e:#}")),
    };
    if let Some(warning) = loaded.staleness_warning(Utc::now()) {
        eprintln!("{warning}");
    }
    defined_in(&loaded.snapshot)
}

/// This host's ledger of the fleet whose store is `location` (from
/// `fleet.repo` / `LOOM_FLEET_REPO`): `None` when no store is configured.
/// Shared with the captain's burst scheduler (#17559), which writes the same
/// ledger from `fleet-dispatch serve`.
///
/// # Errors
/// The ledger has no home to live in, or the store names no plain
/// `OWNER/REPO`.
pub(crate) fn ledger_for(location: Option<&store::StoreLocation>) -> Result<Option<Ledger>> {
    location
        .map(|location| {
            let loom_dir = crate::autonomy_marker::resolve_loom_dir()
                .ok_or_else(|| std::io::Error::other("no home directory to keep the ledger in"))?;
            fleet_burst::ledger_dir(&loom_dir, location)
                .map(Ledger::new)
                .map_err(anyhow::Error::from)
        })
        .transpose()
}

/// The burst CLI's ops-queue tag, distinct from every other one-shot
/// command's, so a queue a flush left behind is retried by the next burst
/// command and never mixed with theirs.
const QUEUE_TAG: &str = "burst";

/// Longest the one-shot export may hold the operator's shell: the filing
/// lock's bound. A slower exporter keeps the spans queued for the next call.
const FLUSH_TIMEOUT: StdDuration = StdDuration::from_secs(10);

/// Export `recorded` as `loom.burst` spans from this one-shot process: the
/// daemon's ops sink is never registered here, so this registers the
/// standalone one over the process's own queue files and drains them once.
fn export(workspace: &Path, recorded: &[Record]) {
    if recorded.is_empty() {
        return;
    }
    let config = crate::observability::read_config(workspace);
    if !crate::observability::standalone_ops::register_sink(&config, workspace, QUEUE_TAG) {
        return;
    }
    fleet_burst::telemetry::emit(recorded);
    // Best-effort: what does not drain stays queued for the next flush.
    let _ = crate::observability::standalone_ops::flush_pending(
        &config,
        workspace,
        QUEUE_TAG,
        FLUSH_TIMEOUT,
    );
}

/// What `burst` needs from the host it runs on, resolved for one workspace:
/// the captain gate, this host's identity, and the fleet's store and ledger.
/// One resolution for the CLI ([`dispatch`]) and for the daemon's
/// `Request::Burst` ([`serve`]), so a shell and an attended session on the
/// same host decide alike over one ledger.
struct Host {
    gate: CaptainGate,
    host_id: String,
    /// `None` when no fleet store is configured.
    ledger: Option<Ledger>,
    /// Reads the store's definition: from the cached snapshot alone when
    /// `offline`, otherwise asking the store when the cache is stale, as the
    /// CLI's default does.
    defined: Box<dyn Fn() -> Defined>,
}

impl Host {
    /// Resolve the host for `workspace`.
    ///
    /// # Errors
    /// `fleet.repo` names no plain `OWNER/REPO`, or the ledger has no home.
    fn resolve(workspace: &Path, offline: bool) -> Result<Self> {
        let host_id = crate::sweep_registry::host_identity();
        let gate = crate::fleet_captain::resolve_gate_for_root(workspace, &host_id);
        let effective = crate::config_resolver::resolve_effective_config(workspace);
        let location = store::resolve_location(&effective, &|k| std::env::var(k).ok())?;
        let ledger = ledger_for(location.as_ref())?;
        let defined: Box<dyn Fn() -> Defined> = match location {
            Some(location) => {
                let workspace = workspace.to_path_buf();
                Box::new(move || read_definition(&workspace, &location, offline))
            }
            None => Box::new(|| Defined::No),
        };
        Ok(Self {
            gate,
            host_id,
            ledger,
            defined,
        })
    }

    /// The site a verb runs on.
    fn site(&self) -> Site<'_> {
        Site {
            gate: self.gate.clone(),
            host_id: &self.host_id,
            ledger: self.ledger.clone(),
            defined: self.defined.as_ref(),
        }
    }
}

/// `loom-daemon burst` for the daemon (#17560): one verb on the host the
/// daemon serves, run through the same [`execute`] the CLI runs, with the
/// same gate, bounds, ledger and wording. Answered over IPC to an attended
/// MCP session: [`BurstReply::code`] is the code the CLI would exit with, and
/// the refusal an over-limit request or a store with no definition gets is
/// the CLI's, byte for byte; a host that cannot be read is the CLI's exit
/// `2`. The records it appends are exported from the daemon's own ops sink,
/// as the captain's scheduler exports its own. Never fails.
pub(crate) fn serve(workspace: &Path, verb: BurstVerb, now: DateTime<Utc>) -> BurstReply {
    match command(&verb) {
        Ok(_) => match Host::resolve(workspace, false) {
            Ok(host) => served(&host.site(), &verb, now),
            Err(e) => answered(Reply::failed(verb.as_str(), format!("{e:#}"))),
        },
        // An unusable `hours` is the CLI's unusable `--hours`: refused before
        // the host is read, let alone the ledger written.
        Err(why) => answered(Reply::failed(verb.as_str(), why)),
    }
}

/// One verb on a site already resolved: the reply as the wire carries it,
/// its records exported through the daemon's ops sink.
pub(crate) fn served(site: &Site<'_>, verb: &BurstVerb, now: DateTime<Utc>) -> BurstReply {
    let reply = match command(verb) {
        Ok(command) => execute(&command, site, now),
        Err(why) => Reply::failed(verb.as_str(), why),
    };
    answered(reply)
}

fn answered(reply: Reply) -> BurstReply {
    fleet_burst::telemetry::emit(&reply.recorded);
    BurstReply {
        code: reply.code,
        stdout: reply.stdout,
        stderr: reply.stderr,
    }
}

impl BurstVerb {
    /// The verb's name as the CLI's messages prefix it.
    fn as_str(&self) -> &'static str {
        match self {
            Self::On { .. } => "on",
            Self::Off { .. } => "off",
            Self::Status { .. } => "status",
        }
    }
}

/// The CLI command a wire verb stands for.
///
/// # Errors
/// `hours` is not a number of hours above zero ([`parse_hours`]'s bound).
fn command(verb: &BurstVerb) -> Result<BurstCommand, String> {
    match verb {
        BurstVerb::On { hours, reason, by } => {
            let hours = hours
                .map(|h| {
                    definition::hours(h)
                        .ok_or_else(|| format!("`{h}` is not a number of hours above zero"))
                })
                .transpose()?;
            Ok(BurstCommand::On {
                hours,
                reason: reason.clone(),
                by: by.clone(),
            })
        }
        BurstVerb::Off { reason, by } => Ok(BurstCommand::Off {
            reason: reason.clone(),
            by: by.clone(),
        }),
        BurstVerb::Status { json } => Ok(BurstCommand::Status { json: *json }),
    }
}

/// Run `burst`, exiting with the documented code.
pub(crate) fn dispatch(args: BurstArgs) -> Result<()> {
    super::fleet_dispatch_cmd::init_stderr_logger();
    let workspace = match crate::worktree_ops::repo::resolve_repo_root(&args.workspace)
        .with_context(|| format!("resolving workspace {}", args.workspace))
    {
        Ok(workspace) => workspace,
        Err(e) => {
            eprintln!("burst: error: {e:#}");
            std::process::exit(EX_USAGE);
        }
    };
    let host = match Host::resolve(&workspace, args.offline) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("burst: error: {e:#}");
            std::process::exit(EX_USAGE);
        }
    };
    let reply = execute(&args.command, &host.site(), Utc::now());
    if !reply.stdout.is_empty() {
        println!("{}", reply.stdout);
    }
    if !reply.stderr.is_empty() {
        eprintln!("{}", reply.stderr);
    }
    export(&workspace, &reply.recorded);
    if reply.code != 0 {
        std::process::exit(reply.code);
    }
    Ok(())
}

#[cfg(test)]
#[path = "burst_cmd_tests.rs"]
mod tests;
