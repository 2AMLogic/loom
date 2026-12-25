//! `loom-daemon lease publish <issue> [--host HOST] [--sweep-id ID]
//! [--ttl-minutes N] [--require-ownership]` — publish an issue's lease record
//! from an in-session run (#6320), in Rust (#17628, child of #17627).
//!
//! `defaults/scripts/sweep-lease-publish.sh publish` is a consumer contract
//! (its name, flags, stdout and exit codes), so the script keeps them and,
//! when the binary it selected serves this verb, `exec`s it (ADR-0018). The
//! decision that used to live in that shell lives here: the trusted read of
//! the issue's lease and yield records, the earlier-peer and
//! yielded-identity refusals, claim-then-verify-order (#14376) and the Gitea
//! path (#14941). Records are parsed by the readers every other lease verb
//! already shares (`SweepRegistry::parse_lease_marker_line`,
//! `parse_yield_marker_line`); no marker grammar is defined a second time.
//!
//! # Contract (unchanged from the script)
//!
//! * exit `0`: published, or a live lease for this `(host, sweep)` already
//!   exists. Stdout is exactly `<host> <sweep-id>`.
//! * exit `1`: usage error.
//! * exit `2`: publication failed, the strict prestate was unreadable, or the
//!   strict publisher could not find its own claim in the trusted listing.
//! * exit `4`: another fresh, non-yielded `(host, sweep)` holds the issue,
//!   this identity yielded, or strict publication lost to an earlier live
//!   peer after the POST.
//!
//! Once this verb has started its exit status is final: the script `exec`s
//! it, so no caller falls back to a second publisher and POSTs twice.
//!
//! The shell publisher stays wherever no compatible binary is available; when
//! it may be deleted is recorded in the script and in
//! `docs/design/loom-tools-cli-boundary.md` §15.1.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

pub(crate) use super::lease_co_occupancy::LeaseRecord;
use super::lease_co_occupancy::{read_records, LeaseRow};
use crate::comment_trust::TrustPolicy;
use crate::forge_check_claim::{is_lease_record, parse_yield_marker_line};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::sweep_registry::SweepRegistry;

/// Exit status of a usage error.
pub(crate) const EX_USAGE: i32 = 1;
/// Exit status of a failed or unconfirmed publication.
pub(crate) const EX_FAILED: i32 = 2;
/// Exit status of a refused publication (a live peer, this identity yielded,
/// or a lost claim order). The same value `lease ensure` reports as
/// `PEER_OWNED`.
pub(crate) const EX_REFUSED: i32 = 4;

/// The read-back bound the script and the daemon's own tie-break use
/// (`LEASE_ORDER_OWN_COMMENT_MAX_ATTEMPTS` / `_RETRY_DELAY`, #6816): a
/// listing lags an acknowledged write by well under a second.
const CONFIRM_ATTEMPTS: u32 = 3;
const CONFIRM_DELAY: Duration = Duration::from_millis(300);

/// Bound on one comments read, as `lease release` uses.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Bound on the one write that removes a losing publisher's own comment.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);

/// The TTL default when neither `--ttl-minutes` nor `LOOM_LEASE_TTL_MINUTES`
/// names one (Phase 2's default, as the script).
const DEFAULT_TTL_MINUTES: &str = "15";

/// The clock override the script's own fixtures use: epoch seconds.
const NOW_ENV: &str = "LOOM_LEASE_PUBLISH_NOW";
const RUN_ID_ENV: &str = "LOOM_SWEEP_RUN_ID";
const TTL_ENV: &str = "LOOM_LEASE_TTL_MINUTES";
const GH_BIN_ENV: &str = "LOOM_GH_BIN";
const REPO_ENV: &str = "LOOM_REPO";

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn env_non_empty(env: Env<'_>, key: &str) -> Option<String> {
    env(key).filter(|v| !v.is_empty())
}

/// The verb's argv after `publish`. It is parsed here rather than by clap so
/// a usage error keeps the script's exit `1` and its messages; a flag before
/// the issue number is a value of this positional, not an unknown option.
#[derive(clap::Args)]
pub(crate) struct LeasePublishArgs {
    /// `<issue> [--host HOST] [--sweep-id ID] [--ttl-minutes N]
    /// [--require-ownership]`, exactly as `sweep-lease-publish.sh publish`.
    #[arg(value_name = "ARGS", trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    pub(crate) args: Vec<String>,
}

/// The invocation as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) issue: u64,
    /// `--host`, used literally. `None` resolves this host's published id.
    pub(crate) host: Option<String>,
    /// `--sweep-id`. `None` takes `LOOM_SWEEP_RUN_ID`, else a generated id.
    pub(crate) sweep_id: Option<String>,
    /// `--ttl-minutes` as typed. `None` takes `LOOM_LEASE_TTL_MINUTES`, else
    /// `15`. Zero and fractional minutes are accepted.
    pub(crate) ttl_minutes: Option<String>,
    pub(crate) require_ownership: bool,
}

impl Request {
    /// Parse the argv after `publish`; `Err` is the usage message (exit 1).
    pub(crate) fn parse(argv: &[String]) -> Result<Self, String> {
        let issue = argv.first().map_or("", String::as_str);
        let usage = || format!("publish requires a positive integer issue number (got: '{issue}')");
        if issue.is_empty() || !issue.bytes().all(|b| b.is_ascii_digit()) {
            return Err(usage());
        }
        let issue = issue.parse().map_err(|_| usage())?;
        let mut request = Self {
            issue,
            host: None,
            sweep_id: None,
            ttl_minutes: None,
            require_ownership: false,
        };
        let mut flags = argv[1..].iter();
        while let Some(flag) = flags.next() {
            match flag.as_str() {
                "--host" | "--sweep-id" | "--ttl-minutes" => {
                    let value = flags
                        .next()
                        .ok_or_else(|| format!("publish: {flag} requires a value"))?;
                    let slot = match flag.as_str() {
                        "--host" => &mut request.host,
                        "--sweep-id" => &mut request.sweep_id,
                        _ => &mut request.ttl_minutes,
                    };
                    *slot = Some(value.clone());
                }
                "--require-ownership" => request.require_ownership = true,
                other => return Err(format!("publish: unknown flag '{other}'")),
            }
        }
        Ok(request)
    }
}

/// The invocation with every default resolved and validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) issue: u64,
    pub(crate) host: String,
    pub(crate) sweep_id: String,
    /// As typed, for messages.
    pub(crate) ttl_minutes: String,
    /// Whole seconds of freshness (`ttl_minutes * 60`, truncated, as awk).
    pub(crate) ttl_seconds: i64,
    pub(crate) require_ownership: bool,
}

/// Whether a typed TTL is a non-negative number (`^[0-9]+([.][0-9]+)?$`).
/// Shared with the native fence (`cli::lease_fence`), which takes the same
/// `--ttl-minutes` as the publisher's script.
pub(crate) fn ttl_is_well_formed(ttl: &str) -> bool {
    let mut parts = ttl.split('.');
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let integral = parts.next().is_some_and(digits);
    let fractional = parts.next().is_none_or(digits);
    integral && fractional && parts.next().is_none()
}

/// Resolve `request` against the environment. `host_default` is this host's
/// published id (the caller resolves it, see
/// `super::pr_lease::published_host`) and `generate_sweep_id` names an
/// unpinned in-session sweep.
pub(crate) fn resolve(
    request: &Request,
    host_default: String,
    env: Env<'_>,
    generate_sweep_id: impl FnOnce() -> String,
) -> Result<Resolved, String> {
    let typed = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    let ttl_minutes = ttl_minutes_of(request, env);
    request.validate(&ttl_minutes)?;
    let host = typed(&request.host).unwrap_or(host_default);
    let sweep_id = typed(&request.sweep_id)
        .or_else(|| env_non_empty(env, RUN_ID_ENV))
        .unwrap_or_else(generate_sweep_id);
    // A resolved identity that cannot be written as a marker is a usage error
    // too (a host id carrying whitespace).
    for field in [&host, &sweep_id] {
        if has_marker_space(field) {
            return Err(format!(
                "publish: --host/--sweep-id must not contain whitespace or '-->' (got host='{host}' \
                 sweep-id='{sweep_id}')"
            ));
        }
    }
    let minutes: f64 = ttl_minutes.parse().unwrap_or(f64::NAN);
    Ok(Resolved {
        issue: request.issue,
        host,
        sweep_id,
        ttl_seconds: (minutes * 60.0).trunc() as i64,
        ttl_minutes,
        require_ownership: request.require_ownership,
    })
}

/// The TTL as typed: `--ttl-minutes`, else `LOOM_LEASE_TTL_MINUTES`, else the
/// default. An explicit `--ttl-minutes ""` is a typed value and is refused by
/// [`Request::validate`], as the script's own regex does; only the
/// environment's empty counts as unset (`${VAR:-15}`).
fn ttl_minutes_of(request: &Request, env: Env<'_>) -> String {
    request
        .ttl_minutes
        .clone()
        .or_else(|| env_non_empty(env, TTL_ENV))
        .unwrap_or_else(|| DEFAULT_TTL_MINUTES.to_string())
}

/// Whether `s` contains a POSIX-space character or the marker's closing
/// `-->`: the marker's grammar is flat and space-delimited.
fn has_marker_space(s: &str) -> bool {
    s.contains("-->")
        || s.chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r'))
}

impl Request {
    /// [`Self::validate`] against the environment's TTL: whether this argv
    /// can only be a usage error whatever identity it resolves to. The
    /// `loom-tools` mode gate asks it first, so a usage error keeps exit 1
    /// there too: it reaches no forge.
    pub(crate) fn usage_error(&self, env: Env<'_>) -> Option<String> {
        self.validate(&ttl_minutes_of(self, env)).err()
    }

    /// The usage checks that need no identity resolution, in the script's
    /// order: the TTL must be a non-negative number, and an explicit
    /// `--host`/`--sweep-id` must be writable as a marker. `Err` is the usage
    /// message (exit 1).
    pub(crate) fn validate(&self, ttl_minutes: &str) -> Result<(), String> {
        if !ttl_is_well_formed(ttl_minutes) {
            return Err(format!(
                "publish: --ttl-minutes must be a non-negative number (got: '{ttl_minutes}')"
            ));
        }
        for typed in [&self.host, &self.sweep_id].into_iter().flatten() {
            if has_marker_space(typed) {
                return Err(format!(
                    "publish: --host/--sweep-id must not contain whitespace or '-->' (got \
                     host='{}' sweep-id='{}')",
                    self.host.as_deref().unwrap_or(""),
                    self.sweep_id.as_deref().unwrap_or("")
                ));
            }
        }
        Ok(())
    }
}

/// `sweep-insession-<UTC>-<pid>`, the script's own unpinned sweep id.
pub(crate) fn generated_sweep_id(now: DateTime<Utc>, pid: u32) -> String {
    format!("sweep-insession-{}-{pid}", now.format("%Y%m%dT%H%M%SZ"))
}

/// The clock the decision runs on: `LOOM_LEASE_PUBLISH_NOW` (epoch seconds)
/// when set, as the script's fixtures do, else now.
pub(crate) fn now(env: Env<'_>) -> DateTime<Utc> {
    env_non_empty(env, NOW_ENV)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .unwrap_or_else(Utc::now)
}

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

/// Exit `0`: the lease on the issue is this caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Held {
    /// A fresh lease for this `(host, sweep)` was already there.
    Already,
    /// Posted by this call; the forge's comment id when its answer had one.
    Posted { comment_id: Option<u64> },
}

/// Why a publication did not happen or did not count (exit 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The strict prestate could not be authenticated.
    UnreadablePrestate,
    /// `forge may-write` refused the repository (#9548).
    WriteScope(String),
    /// The POST itself failed.
    Post(String),
    /// Strict: the POST's answer carried no readable comment id.
    NoCommentId,
    /// Strict: no trusted read within the bound carried the claim just
    /// posted, for the reason carried.
    Unconfirmed(String),
}

/// Everything that stops a publication short of success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Exit 1.
    Usage(String),
    /// Exit 2.
    Failed(Failure),
    /// Exit 4: this `(host, sweep)` posted a yield on the issue.
    Yielded,
    /// Exit 4: a live peer holds the issue; nothing was posted.
    Peer {
        host: String,
        sweep_id: String,
        updated_at: DateTime<Utc>,
        same_host: bool,
    },
    /// Exit 4: strict publication lost the claim order to an earlier live
    /// peer. The loser's own comment was removed on GitHub.
    LostToEarlier { host: String, sweep_id: String },
}

impl Stop {
    pub(crate) fn code(&self) -> i32 {
        match self {
            Self::Usage(_) => EX_USAGE,
            Self::Failed(_) => EX_FAILED,
            Self::Yielded | Self::Peer { .. } | Self::LostToEarlier { .. } => EX_REFUSED,
        }
    }
}

/// One publish: the stderr lines in order, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) notes: Vec<String>,
    pub(crate) result: Result<Held, Stop>,
}

/// One publish over a resolved request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub(crate) resolved: Option<Resolved>,
    pub(crate) run: Run,
}

impl Run {
    /// The contract's exit status: `0` when the lease is this caller's.
    pub(crate) fn code(&self) -> i32 {
        self.result.as_ref().map_or_else(Stop::code, |_| 0)
    }
}

impl Attempt {
    /// The contract's exit status.
    pub(crate) fn code(&self) -> i32 {
        self.run.code()
    }

    /// Stdout on exit 0: the identity line. Nothing on any other exit.
    pub(crate) fn stdout(&self) -> Option<String> {
        let resolved = self.resolved.as_ref()?;
        self.run
            .result
            .as_ref()
            .ok()
            .map(|_| format!("{} {}", resolved.host, resolved.sweep_id))
    }
}

/// The forge I/O of one publish, behind a trait so the decision is testable
/// against an in-memory forge while the real one is exercised end to end.
pub(crate) trait LeaseForge {
    /// The issue's trusted lease and lease-yield records with their comment
    /// ids. `None` = unreadable or unauthenticated.
    fn read(&mut self) -> Option<Vec<LeaseRecord>>;
    /// Post `body` as a new comment on the issue. `Ok(Some(id))` when the
    /// forge's answer carried the comment's id.
    fn post(&mut self, body: &str) -> Result<Option<u64>, PostFailure>;
    /// Remove the comment `id` this caller just posted. Best effort, and
    /// only on GitHub: the script never deletes on Gitea.
    fn remove_own(&mut self, id: u64);
}

/// Why a POST did not land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PostFailure {
    /// The write scope refused the repository before anything was sent.
    Scope(String),
    /// The POST was sent and failed, or could not be sent.
    Post(String),
}

/// Makes the forge one native publish talks to, and — for an install that
/// carries no renew script — starts this binary's own renewal loop.
pub(crate) trait LeaseForgeFactory {
    fn forge(&mut self, root: &Path, issue: u64, require_ownership: bool) -> Box<dyn LeaseForge>;

    /// Start the native renewal loop for the identity publish resolved
    /// (#17629), with the outcome folded into an `Outcome` exactly as the
    /// script's exit status is. A test that reaches it substitutes its own.
    fn start_renewal(
        &mut self,
        _args: &super::lease_ensure::LeaseEnsureArgs,
        _root: &Path,
        host: &str,
        sweep_id: &str,
        _watch_pid: u32,
    ) -> super::lease_ensure::Outcome {
        super::lease_ensure::Outcome::Renewing {
            host: host.to_string(),
            sweep_id: sweep_id.to_string(),
            loop_pid: None,
        }
    }
}

/// The forges of a real checkout.
pub(crate) struct CheckoutForges;

impl LeaseForgeFactory for CheckoutForges {
    fn forge(&mut self, root: &Path, issue: u64, require_ownership: bool) -> Box<dyn LeaseForge> {
        Box::new(CheckoutForge::new(root, issue, require_ownership, &process_env))
    }

    fn start_renewal(
        &mut self,
        args: &super::lease_ensure::LeaseEnsureArgs,
        root: &Path,
        host: &str,
        sweep_id: &str,
        watch_pid: u32,
    ) -> super::lease_ensure::Outcome {
        super::lease_ensure::start_renewal_natively(args, root, host, sweep_id, watch_pid)
    }
}

/// The body of a lease record: the marker is the literal first line
/// (`defaults/docs/lease-record.md`); everything after it is prose no reader
/// parses. The script's own text, so the two publishers write the same
/// record while both are in service.
pub(crate) fn lease_body(host: &str, sweep_id: &str, at: DateTime<Utc>) -> String {
    format!(
        "<!-- loom:lease host={host} sweep={sweep_id} -->\nThis issue is being worked by an \
         **in-session** `/loom:sweep` run `{sweep_id}` on host `{host}`, published at {}. This \
         comment is a **lease record** (Issue #6320, Epic #6165) in the identical format \
         `loom-daemon`'s dispatch-time write uses (#6179) — its liveness signal is this \
         comment's own forge-assigned `updated_at`, never the timestamp in this text. It is \
         renewed by `sweep-lease-renew.sh` (#6180) for as long as this sweep's own process is \
         alive, and simply ages out afterwards. Readers: the daemon's reclamation gate (#6286) \
         refuses to reclaim this claim while the lease is fresh, dispatch-time ordering (#6287) \
         yields to it, and `sweep-lease-fence.sh` (#6309) fences this sweep's own push/PR-open \
         against it. See `defaults/docs/lease-record.md`.",
        at.format("%Y-%m-%dT%H:%M:%SZ")
    )
}

/// Every `(host, sweep)` that posted a stand-down record on the issue.
fn yielded(records: &[LeaseRecord]) -> Vec<(String, String)> {
    records
        .iter()
        .filter_map(|record| parse_yield_marker_line(&record.row.body))
        .collect()
}

/// Whether the record is within `ttl_seconds` of `now`, by the script's
/// rule: a future stamp counts as fresh, and exactly the TTL is still fresh.
fn is_fresh(record: &LeaseRecord, now: DateTime<Utc>, ttl_seconds: i64) -> bool {
    now.signed_duration_since(record.row.updated_at)
        .num_seconds()
        <= ttl_seconds
}

/// The first live, non-yielded lease from ANOTHER `(host, sweep)`: the peer
/// a publisher must never supersede. Only records whose id `admits` are
/// looked at: every record for the prestate scan, and the ones posted
/// EARLIER than this caller's own for the claim-order check (#14376).
fn live_peer(
    records: &[LeaseRecord],
    r: &Resolved,
    now: DateTime<Utc>,
    admits: impl Fn(Option<u64>) -> bool,
) -> Option<(String, String, DateTime<Utc>)> {
    let yielded = yielded(records);
    records
        .iter()
        .filter(|record| admits(record.id) && is_fresh(record, now, r.ttl_seconds))
        .filter_map(|record| {
            let pair = SweepRegistry::parse_lease_marker_line(&record.row.body)?;
            Some((record, pair))
        })
        .find(|(_, (host, sweep_id))| {
            (host.as_str(), sweep_id.as_str()) != (r.host.as_str(), r.sweep_id.as_str())
                && !yielded.contains(&(host.clone(), sweep_id.clone()))
        })
        .map(|(record, (host, sweep_id))| (host, sweep_id, record.row.updated_at))
}

/// Whether the issue carries a fresh, non-yielded lease for exactly this
/// `(host, sweep)`.
fn own_fresh(records: &[LeaseRecord], r: &Resolved, now: DateTime<Utc>) -> bool {
    let yielded = yielded(records);
    records
        .iter()
        .filter(|record| is_fresh(record, now, r.ttl_seconds))
        .filter_map(|record| SweepRegistry::parse_lease_marker_line(&record.row.body))
        .any(|pair| pair.0 == r.host && pair.1 == r.sweep_id && !yielded.contains(&pair))
}

/// The first trusted read that carries the claim just published: the record
/// whose comment id is the POST's answer AND whose marker names this
/// `(host, sweep)`. A listing that lags the write may lag an earlier peer's
/// too, so "no earlier peer" in any other listing proves nothing. `Err` is
/// why no read within the bound did, after `pause` between reads.
fn confirm_own_claim(
    forge: &mut dyn LeaseForge,
    r: &Resolved,
    comment_id: u64,
    mut pause: impl FnMut(),
) -> Result<Vec<LeaseRecord>, Failure> {
    let mut readable = false;
    for attempt in 1..=CONFIRM_ATTEMPTS {
        if let Some(records) = forge.read() {
            readable = true;
            for record in records.iter().filter(|l| l.id == Some(comment_id)) {
                let Some((host, sweep_id)) =
                    SweepRegistry::parse_lease_marker_line(&record.row.body)
                else {
                    continue;
                };
                if host == r.host && sweep_id == r.sweep_id {
                    return Ok(records);
                }
                // A comment id names one immutable comment: another identity
                // under it is a contradiction, not a lag to wait out.
                return Err(Failure::Unconfirmed(format!(
                    "comment {comment_id} carries another identity (host={host} \
                     sweep={sweep_id}), not the lease this sweep published (host={} sweep={})",
                    r.host, r.sweep_id
                )));
            }
        }
        if attempt < CONFIRM_ATTEMPTS {
            pause();
        }
    }
    Err(Failure::Unconfirmed(if readable {
        format!(
            "no lease carried comment {comment_id} with host={} sweep={}",
            r.host, r.sweep_id
        )
    } else {
        "the trusted listing was unreadable".to_string()
    }))
}

/// The whole publish decision over `forge`, with every diagnostic the script
/// printed, in order.
pub(crate) fn publish(
    r: &Resolved,
    forge: &mut dyn LeaseForge,
    now: DateTime<Utc>,
    pause: impl FnMut(),
) -> Run {
    let mut notes = Vec::new();
    let result = publish_inner(r, forge, now, pause, &mut notes);
    Run { notes, result }
}

fn publish_inner(
    r: &Resolved,
    forge: &mut dyn LeaseForge,
    now: DateTime<Utc>,
    mut pause: impl FnMut(),
    notes: &mut Vec<String>,
) -> Result<Held, Stop> {
    let issue = r.issue;
    let records = match forge.read() {
        Some(records) => Some(records),
        None if r.require_ownership => {
            notes
                .push(format!("SKIP: issue #{issue}: ownership indeterminate; nothing published."));
            return Err(Stop::Failed(Failure::UnreadablePrestate));
        }
        None => {
            notes.push(
                "WARN: publishing anyway (absence of evidence is not evidence of a peer)"
                    .to_string(),
            );
            None
        }
    };

    if let Some(records) = records.filter(|records| !records.is_empty()) {
        // A successful write under a yielded identity would remain invisible
        // to fence, renew and other publishers.
        if yielded(&records).contains(&(r.host.clone(), r.sweep_id.clone())) {
            notes.push(format!(
                "SKIP: issue #{issue}: host={} sweep={} already yielded; use a new sweep ID for \
                 a new claim. Nothing published.",
                r.host, r.sweep_id
            ));
            return Err(Stop::Yielded);
        }
        // A live peer outranks this caller's own fresh record: superseding it
        // is the failure this publisher exists to prevent.
        if let Some((host, sweep_id, updated_at)) = live_peer(&records, r, now, |_| true) {
            let same_host = host == r.host;
            notes.push(if same_host {
                format!(
                    "SKIP: issue #{issue} carries a FRESH lease held by a different sweep on THIS \
                     SAME host (host={host} sweep={sweep_id}, updated_at={}, within the {}m TTL). \
                     Not publishing -- another live sweep on this host is already working this \
                     issue, and superseding its lease would let both sweeps edit the same shared \
                     worktree concurrently (kicad-tools#5783). Skip this issue.",
                    updated_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    r.ttl_minutes
                )
            } else {
                format!(
                    "SKIP: issue #{issue} carries a FRESH lease held by a different host \
                     (host={host} sweep={sweep_id}, updated_at={}, within the {}m TTL). Not \
                     publishing -- a live peer worker holds this claim, and superseding its lease \
                     would hide it from every freshest-wins reader (#6320). Skip this issue.",
                    updated_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    r.ttl_minutes
                )
            });
            return Err(Stop::Peer {
                host,
                sweep_id,
                updated_at,
                same_host,
            });
        }
        if own_fresh(&records, r, now) {
            notes.push(format!(
                "OK: issue #{issue} already carries a fresh lease for this sweep (host={} \
                 sweep={}) -- not publishing a duplicate",
                r.host, r.sweep_id
            ));
            return Ok(Held::Already);
        }
    }

    let posted = forge.post(&lease_body(&r.host, &r.sweep_id, now));
    let comment_id = match posted {
        Ok(comment_id) => comment_id,
        Err(PostFailure::Scope(why)) => {
            notes.push(format!(
                "ERROR: not publishing a lease on issue #{issue}: loom-daemon forge may-write \
                 refused the repo (#9548): {why}"
            ));
            return Err(Stop::Failed(Failure::WriteScope(why)));
        }
        Err(PostFailure::Post(why)) => {
            notes.push(format!("ERROR: failed to publish lease comment on issue #{issue}: {why}"));
            notes.push(if r.require_ownership {
                "Ownership is indeterminate; Builder admission must stop.".to_string()
            } else {
                "Proceeding without a lease is safe but degrades reclaim evidence (best-effort, \
                 mirrors #6179's fail-open dispatch write)."
                    .to_string()
            });
            return Err(Stop::Failed(Failure::Post(why)));
        }
    };

    if r.require_ownership {
        // Claim-then-verify-order (#14376, the dispatcher's #6287 tie-break):
        // the scan above ran BEFORE the POST, so two publishers that both
        // read an empty list both post. Re-read: a live lease from another
        // sweep with an EARLIER comment id won.
        // Re-read: a live lease from another sweep with an EARLIER comment id
        // won; a later one is the peer that must yield, not this caller.
        let Some(comment_id) = comment_id else {
            notes.push(format!(
                "SKIP: issue #{issue}: published lease has no readable comment id; claim order \
                 unverifiable. Ownership is indeterminate."
            ));
            return Err(Stop::Failed(Failure::NoCommentId));
        };
        let after = match confirm_own_claim(forge, r, comment_id, &mut pause) {
            Ok(records) => records,
            Err(Failure::Unconfirmed(why)) => {
                notes.push(format!(
                    "SKIP: issue #{issue}: could not confirm the published lease \
                     (comment_id={comment_id} host={} sweep={}) within {CONFIRM_ATTEMPTS} \
                     read(s): {why}. Ownership is indeterminate.",
                    r.host, r.sweep_id
                ));
                return Err(Stop::Failed(Failure::Unconfirmed(why)));
            }
            Err(failure) => return Err(Stop::Failed(failure)),
        };
        if let Some((host, sweep_id, _)) =
            live_peer(&after, r, now, |id| id.is_some_and(|id| id < comment_id))
        {
            // The loser removes its own comment so it cannot shadow the
            // winner; only ever the one this call just posted.
            forge.remove_own(comment_id);
            notes.push(format!(
                "SKIP: issue #{issue}: lost the claim order to an earlier live lease (host={host} \
                 sweep={sweep_id}). Not reporting ownership."
            ));
            return Err(Stop::LostToEarlier { host, sweep_id });
        }
    }
    notes.push(format!(
        "OK: published lease record for issue #{issue} (host={} sweep={}{}) at {}",
        r.host,
        r.sweep_id,
        comment_id.map_or_else(String::new, |id| format!(" comment_id={id}")),
        now.format("%Y-%m-%dT%H:%M:%SZ")
    ));
    Ok(Held::Posted { comment_id })
}

/// One publish of `request`: resolve it, decide over `forge`, and collect
/// the diagnostics. A usage error is `Stop::Usage` with nothing resolved.
pub(crate) fn attempt(request: &Request, env: Env<'_>, forge: &mut dyn LeaseForge) -> Attempt {
    let now = now(env);
    let resolved =
        resolve(request, published_host(), env, || generated_sweep_id(now, std::process::id()));
    match resolved {
        Ok(resolved) => {
            let run = publish(&resolved, forge, now, || std::thread::sleep(CONFIRM_DELAY));
            Attempt {
                resolved: Some(resolved),
                run,
            }
        }
        Err(why) => Attempt {
            resolved: None,
            run: Run {
                notes: Vec::new(),
                result: Err(Stop::Usage(why)),
            },
        },
    }
}

/// This host's published lease id: opaque unless `LOOM_LEASE_PUBLISH_HOSTNAME`
/// opts into the raw name (#6322), the id every other lease writer publishes.
fn published_host() -> String {
    super::pr_lease::published_host_from_raw(&crate::host_identity::lease_host_identity())
}

/// Report an attempt the way the script did — diagnostics on stderr, the
/// identity line on stdout — and exit with the contract's status.
pub(crate) fn report(attempt: &Attempt) -> ! {
    for note in &attempt.run.notes {
        eprintln!("{note}");
    }
    match &attempt.run.result {
        Ok(_) => {
            if let Some(line) = attempt.stdout() {
                println!("{line}");
            }
        }
        Err(Stop::Usage(why)) => eprintln!("ERROR: {why}"),
        Err(_) => {}
    }
    std::process::exit(attempt.code())
}

impl LeasePublishArgs {
    pub(crate) fn run(self) -> Result<()> {
        let request = match Request::parse(&self.args) {
            Ok(request) => request,
            Err(why) => {
                eprintln!("ERROR: {why}");
                std::process::exit(EX_USAGE);
            }
        };
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut forge =
            CheckoutForge::new(&root, request.issue, request.require_ownership, &process_env);
        report(&attempt(&request, &process_env, &mut forge))
    }
}

// ---------------------------------------------------------------------------
// The real forge
// ---------------------------------------------------------------------------

/// How the Gitea credential is authenticated (`GET /user`): Gitea reports no
/// `author_association`, so the credential's own login is the identity a
/// lease record written with it is attributed to (#14941).
#[derive(Debug, Clone, PartialEq, Eq)]
enum GiteaLogin {
    Unasked,
    Login(String),
    Unauthenticated,
}

/// The issue on the checkout at `root`: comments through `gh` on GitHub, or
/// through the Gitea API on a Gitea checkout (#14941); one POST through the
/// shared comment writer (#14940), on the connection the write-scope check
/// approved (#9548).
pub(crate) struct CheckoutForge {
    root: PathBuf,
    gh_bin: PathBuf,
    issue: u64,
    /// `LOOM_REPO`, when set non-empty: the repository every call names.
    repo: Option<String>,
    /// The Gitea connection and `owner/repo` of a Gitea checkout.
    gitea: Option<(crate::forge_cmd::GiteaConfig, String)>,
    self_login: GiteaLogin,
    /// Whether an unauthenticated listing is unreadable (`--require-ownership`)
    /// rather than merely untrusted.
    strict: bool,
    /// The `owner/repo` the write scope approved, once a POST has asked.
    nwo: Option<String>,
}

impl CheckoutForge {
    pub(crate) fn new(root: &Path, issue: u64, strict: bool, env: Env<'_>) -> Self {
        let repo = env_non_empty(env, REPO_ENV);
        let gitea = (crate::forge_cmd::detect_forge(Some(root))
            == crate::forge_cmd::ForgeType::Gitea)
            .then(|| {
                let slug =
                    crate::forge_etag_store::resolve_target(Some(root), repo.as_deref()).repo?;
                let connection = crate::write_scope::probe::gitea_connection(root).ok()?;
                Some((connection, slug))
            })
            .flatten();
        Self {
            root: root.to_path_buf(),
            gh_bin: PathBuf::from(env(GH_BIN_ENV).unwrap_or_else(|| "gh".into())),
            issue,
            repo,
            gitea,
            self_login: GiteaLogin::Unasked,
            strict,
            nwo: None,
        }
    }

    /// Gitea's issue comments in one read: the listing is not paginated and
    /// one answer carries every comment (#14941). A server that advertises a
    /// count and answers fewer rows answered a truncated listing.
    fn read_gitea(&mut self) -> Option<Vec<LeaseRecord>> {
        let (connection, slug) = self.gitea.as_ref()?;
        if self.self_login == GiteaLogin::Unasked {
            self.self_login =
                gitea_self_login(connection).map_or(GiteaLogin::Unauthenticated, GiteaLogin::Login);
        }
        // Strict Builder admission has nothing to attribute a marker to
        // without the credential's own login: that is an unreadable prestate,
        // never "no peer" (#14376).
        if self.strict && self.self_login == GiteaLogin::Unauthenticated {
            return None;
        }
        let (status, body, count) = crate::write_scope::probe::gitea_get_counted(
            connection,
            &format!("repos/{slug}/issues/{}/comments", self.issue),
        )
        .ok()?;
        if status != 200 {
            return None;
        }
        let rows: Vec<Value> = serde_json::from_str(body.trim()).ok()?;
        if count.is_some_and(|count| count != rows.len()) {
            return None;
        }
        let login = match &self.self_login {
            GiteaLogin::Login(login) => Some(login.clone()),
            _ => None,
        };
        let policy = self.policy().with_self_login(login);
        Some(gitea_records(&rows, &policy))
    }

    fn read_github(&self) -> Option<Vec<LeaseRecord>> {
        read_records(&self.gh_bin, &self.root, self.issue, READ_TIMEOUT, &self.policy())
    }
}

/// The trusted lease and lease-yield records of a Gitea comment listing: an
/// untrusted author's marker is prose (#9548), and `original_author` marks a
/// migrated comment whose author is not the credential that wrote it.
fn gitea_records(rows: &[Value], policy: &TrustPolicy) -> Vec<LeaseRecord> {
    rows.iter()
        .filter(|row| {
            row.get("original_author")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        })
        .filter(|row| {
            row.get("body")
                .and_then(Value::as_str)
                .is_some_and(is_lease_record)
        })
        .filter(|row| policy.trusts_json(row))
        .filter_map(|row| {
            Some(LeaseRecord {
                id: row.get("id").and_then(Value::as_u64),
                row: LeaseRow::from_json(row)?,
            })
        })
        .collect()
}

/// The login the Gitea credential authenticates as (`GET /api/v1/user`).
pub(super) fn gitea_self_login(connection: &crate::forge_cmd::GiteaConfig) -> Option<String> {
    let (status, body) = crate::write_scope::probe::gitea_get(connection, "user").ok()?;
    if status != 200 {
        return None;
    }
    let user: Value = serde_json::from_str(body.trim()).ok()?;
    user.get("login")?
        .as_str()
        .map(str::trim)
        .filter(|login| !login.is_empty())
        .map(str::to_string)
}

impl CheckoutForge {
    /// Whose markers count: the rules of the workspace this checkout belongs
    /// to, resolved as `forge trusted-comments` resolved them for the shell
    /// publisher (a linked worktree reads its main checkout's config tier).
    fn policy(&self) -> TrustPolicy {
        TrustPolicy::for_root(&super::forge_identity_cmd::workspace_of(&self.root))
    }
}

impl LeaseForge for CheckoutForge {
    fn read(&mut self) -> Option<Vec<LeaseRecord>> {
        if self.gitea.is_some() {
            self.read_gitea()
        } else {
            self.read_github()
        }
    }

    fn post(&mut self, body: &str) -> Result<Option<u64>, PostFailure> {
        let (verdict, connection) =
            crate::write_scope::may_write_from_with_connection(&self.root, self.repo.as_deref());
        let nwo = match verdict {
            crate::write_scope::Verdict::Allow(nwo) => nwo,
            crate::write_scope::Verdict::Deny(why) => return Err(PostFailure::Scope(why)),
        };
        self.nwo = Some(nwo.clone());
        let response = crate::forge_comment::post_comment_authorized(
            &self.gh_bin,
            Some(&self.root),
            &nwo,
            self.issue,
            false,
            body,
            connection,
        )
        .map_err(PostFailure::Post)?;
        Ok(comment_id_of(&response))
    }

    fn remove_own(&mut self, id: u64) {
        // The script removes a losing comment on GitHub only: `gh` cannot
        // reach a Gitea forge, and nothing else here does.
        let (Some(nwo), None) = (&self.nwo, &self.gitea) else {
            return;
        };
        let removed = GhInvocation::new(
            Operation::new("lease.publish_remove"),
            AccessIntent::Write,
            GhTarget::repo(nwo).unwrap_or(GhTarget::None),
            REMOVE_TIMEOUT,
        )
        .forge_op(crate::forge_call_stats::ops::COMMENT_EDIT_DELETE)
        .program(&self.gh_bin)
        .current_dir(&self.root)
        .args([
            "api",
            "-X",
            "DELETE",
            &format!("repos/{nwo}/issues/comments/{id}"),
            "--silent",
        ])
        .run()
        .ok_output()
        .is_some();
        if !removed {
            eprintln!("WARN: could not remove the losing lease comment {id}");
        }
    }
}

/// The comment id in a comment-create answer, when it carries one (`jq -r
/// '.id // empty'` over the POST's output, as the script).
fn comment_id_of(response: &str) -> Option<u64> {
    serde_json::from_str::<Value>(response.trim())
        .ok()?
        .get("id")
        .and_then(Value::as_u64)
}

#[cfg(test)]
mod tests;
