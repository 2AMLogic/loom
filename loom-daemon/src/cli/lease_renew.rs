//! `loom-daemon lease renewer start | renew-once | loop` — the issue lease's
//! renewal, in Rust (#17629, child of #17627).
//!
//! `defaults/scripts/sweep-lease-renew.sh` is a consumer contract (its name,
//! flags, stdout, stderr diagnostics and exit codes), so the script keeps
//! them and, when the binary it selected serves these verbs, `exec`s them
//! (ADR-0018). The behaviour that used to live in that shell lives here: the
//! one-cycle PATCH (`renew-once`), the detached loop (`start` forking `loop`),
//! its watched-process and age-cap stops, the heartbeat the pre-push fence
//! reads (#16969), and the per-cycle gate and terminal receipt the
//! `lease renewer` bookkeeping already owns (#10229, #16947). Records are
//! parsed by the readers every other lease verb shares
//! (`SweepRegistry::parse_lease_marker_line`, `parse_yield_marker_line`).
//!
//! # Contract (unchanged from the script)
//!
//! * `start <issue> [--interval SECS] [--watch-pid PID] [--watch-ident TOKEN]
//!   [--max-age SECS] [--host HOST] [--sweep-id ID]` prints one owner PID on
//!   stdout; a usage error (a partial or whitespace-bearing host/sweep pair
//!   included) exits 1 before any loop is forked.
//! * `renew-once <issue> [--host HOST] [--sweep-id ID] [--cached-lease
//!   ID@SINCE]` exits 0 after the PATCH, 1 on a read, authentication or write
//!   failure, 2 for a missing lease and 4 for its owner's yield. Every
//!   diagnostic, `lease-cache=` included, goes to stderr.
//!
//! Once a verb has started its exit status is final: the script `exec`s it,
//! so no caller falls back to a second PATCH. The shell path stays wherever
//! no compatible binary is available; when it may be deleted is recorded in
//! the script and in `docs/design/loom-tools-cli-boundary.md` §15.1.3.

pub(crate) mod forge;
mod heartbeat;
mod liveness;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};

use super::lease_renewer::{self, Key, Store, EXIT_SKIP, EXIT_STOP};
use crate::sweep_registry::LEASE_MARKER_PREFIX;

/// Exit status of a usage error.
pub(crate) const EX_USAGE: i32 = 1;
/// Exit status of a failed renewal (read, authentication or write).
pub(crate) const EX_FAILED: i32 = 1;
/// Exit status of a missing lease comment.
pub(crate) const EX_NO_LEASE: i32 = 2;
/// Exit status of the own-yield guard.
pub(crate) const EX_YIELDED: i32 = 4;

/// The renewal cadence's knob and default, as the script reads them.
const INTERVAL_ENV: &str = "SWEEP_LEASE_RENEW_INTERVAL_SECS";
const DEFAULT_INTERVAL_SECS: &str = "300";
/// The absolute lifetime cap's knob and default (`0` = unbounded).
const MAX_AGE_ENV: &str = "SWEEP_LEASE_RENEW_MAX_AGE_SECS";
const DEFAULT_MAX_AGE_SECS: &str = "86400";
const TERMINAL_ID_ENV: &str = "LOOM_TERMINAL_ID";
const DISPATCH_SOURCE: &str = "LOOM_SWEEP_LEASE_RENEW_SOURCE";
const ROLE_ENV: &str = "LOOM_ROLE";
const SWEEP_ID_ENV: &str = "LOOM_SWEEP_ID";

/// The trailer line a renewal rewrites so the body genuinely changes.
const RENEWED_MARKER_PREFIX: &str = "<!-- loom:lease-renewed ";
/// The window a cached cycle reads is one page; a full one may be truncated.
const WINDOW_PAGE: usize = 100;
/// Consecutive cycles without a lease before the loop stops.
const MISS_LIMIT: u32 = 2;
/// How often a sleeping loop re-checks its watch.
const POLL: Duration = Duration::from_secs(5);
/// How long a loop that ended before its owner record was published waits
/// for that publication (#16947).
const NOTICE_WAIT: Duration = Duration::from_secs(10);

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_or(key: &str, default: &str) -> String {
    env_non_empty(key).unwrap_or_else(|| default.to_string())
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The argv after `start` or `renew-once`, as typed. It is parsed here rather
/// than by clap so a usage error keeps the script's exit 1 and its messages;
/// a flag before the issue number is a value of this positional, not an
/// unknown option.
#[derive(clap::Args)]
pub(crate) struct VerbArgs {
    /// `<issue> [flags]`, exactly as `sweep-lease-renew.sh` takes them.
    #[arg(value_name = "ARGS", trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    pub(crate) args: Vec<String>,
}

/// The flag reader the script's `while [[ $# -gt 0 ]]` loops are: a flag takes
/// the next word, a missing value reading as empty.
struct Flags<'a> {
    words: &'a [String],
    at: usize,
}

impl<'a> Flags<'a> {
    fn new(words: &'a [String]) -> Self {
        Self { words, at: 0 }
    }

    /// The next `(flag, value)`; `Err` names an unknown flag.
    fn next(&mut self, verb: &str, known: &[&str]) -> Result<Option<(&'a str, String)>, String> {
        let Some(flag) = self.words.get(self.at) else {
            return Ok(None);
        };
        self.at += 1;
        if !known.contains(&flag.as_str()) {
            return Err(format!("ERROR: {verb}: unknown flag '{flag}'"));
        }
        let value = self.words.get(self.at).cloned().unwrap_or_default();
        self.at += 1;
        Ok(Some((flag.as_str(), value)))
    }
}

/// The `start` invocation as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartRequest {
    pub(crate) issue: u64,
    pub(crate) interval: String,
    pub(crate) watch_pid: Option<String>,
    pub(crate) watch_ident: Option<String>,
    pub(crate) max_age: String,
    pub(crate) host: Option<String>,
    pub(crate) sweep_id: Option<String>,
}

const START_FLAGS: [&str; 6] = [
    "--interval",
    "--watch-pid",
    "--watch-ident",
    "--max-age",
    "--host",
    "--sweep-id",
];
const IDENT_HINT: &str = "use 'read -r LEASE_HOST LEASE_SWEEP <<<\"$LEASE_IDENT\"' (bash AND zsh) to \
                          split sweep-lease-publish.sh's \"<host> <sweep-id>\" output, never 'set -- \
                          $LEASE_IDENT'";

impl StartRequest {
    /// Parse the argv after `start`; `Err` is the usage message (exit 1).
    pub(crate) fn parse(argv: &[String]) -> Result<Self, String> {
        let typed = argv.first().map_or("", String::as_str);
        let usage =
            || format!("ERROR: start requires a positive integer issue number (got: '{typed}')");
        if !is_digits(typed) {
            return Err(usage());
        }
        let issue = typed.parse().map_err(|_| usage())?;
        let mut request = Self {
            issue,
            interval: env_or(INTERVAL_ENV, DEFAULT_INTERVAL_SECS),
            watch_pid: None,
            watch_ident: None,
            max_age: env_or(MAX_AGE_ENV, DEFAULT_MAX_AGE_SECS),
            host: None,
            sweep_id: None,
        };
        let mut flags = Flags::new(&argv[1..]);
        while let Some((flag, value)) = flags.next("start", &START_FLAGS)? {
            match flag {
                "--interval" => request.interval = value,
                "--max-age" => request.max_age = value,
                _ => {
                    let slot = match flag {
                        "--watch-pid" => &mut request.watch_pid,
                        "--watch-ident" => &mut request.watch_ident,
                        "--host" => &mut request.host,
                        _ => &mut request.sweep_id,
                    };
                    *slot = Some(value);
                }
            }
        }
        Ok(request)
    }

    /// The usage checks the script makes before resolving anything, in its
    /// order: the interval, the identity pair, the age cap. `Err` is the
    /// usage message (exit 1).
    pub(crate) fn validate(&self) -> Result<(), String> {
        let interval = self.interval.as_str();
        if !is_digits(interval) || interval.parse::<u64>() == Ok(0) {
            return Err(format!(
                "ERROR: --interval must be a positive integer (got: '{interval}')"
            ));
        }
        let host = self.host.as_deref().unwrap_or("");
        let sweep_id = self.sweep_id.as_deref().unwrap_or("");
        if host.chars().any(char::is_whitespace) {
            return Err(format!(
                "ERROR: start: --host must not contain whitespace (got: '{host}') -- {IDENT_HINT}"
            ));
        }
        if sweep_id.chars().any(char::is_whitespace) {
            return Err(format!(
                "ERROR: start: --sweep-id must not contain whitespace (got: '{sweep_id}') -- \
                 {IDENT_HINT}"
            ));
        }
        if !host.is_empty() && sweep_id.is_empty() {
            return Err(format!(
                "ERROR: start: --host '{host}' given without a non-empty --sweep-id -- {IDENT_HINT}"
            ));
        }
        if !sweep_id.is_empty() && host.is_empty() {
            return Err(format!(
                "ERROR: start: --sweep-id '{sweep_id}' given without a non-empty --host -- \
                 {IDENT_HINT}"
            ));
        }
        let max_age = self.max_age.as_str();
        if !is_digits(max_age) {
            return Err(format!(
                "ERROR: max age must be a non-negative integer (0 = unbounded); got: '{max_age}' \
                 (--max-age / SWEEP_LEASE_RENEW_MAX_AGE_SECS)"
            ));
        }
        Ok(())
    }

    /// Everything the loop runs with: the request, its watch resolved the way
    /// the script resolves it (the ancestor walk, then the start identity),
    /// and the identity pair defaulted from a daemon child's terminal id.
    /// `Err` is the usage message (exit 1).
    pub(crate) fn resolve(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
        parent: u32,
    ) -> Result<LoopPlan, String> {
        let watch_pid = match self.watch_pid.as_deref().filter(|p| !p.is_empty()) {
            Some(pid) => pid.to_string(),
            None => liveness::resolve_liveness_pid(parent).to_string(),
        };
        let usage = || "ERROR: could not resolve a watch PID".to_string();
        let watch_pid: u32 = watch_pid.parse().map_err(|_| usage())?;
        let watch_ident = match self.watch_ident.as_deref().filter(|t| !t.is_empty()) {
            Some(token) => Some(token.to_string()),
            None => lease_renewer::start_identity(watch_pid),
        };
        let (mut host, mut sweep_id) = (self.host.clone(), self.sweep_id.clone());
        let daemon_sweep = env(TERMINAL_ID_ENV)
            .and_then(|t| t.strip_prefix("daemon-").map(str::to_string))
            .filter(|s| !s.is_empty());
        let untargeted = host.as_deref().unwrap_or("").is_empty()
            && sweep_id.as_deref().unwrap_or("").is_empty();
        if let (Some(sweep), true) = (daemon_sweep, untargeted) {
            let auto_host = super::pr_lease::published_host();
            if !auto_host.is_empty() {
                host = Some(auto_host);
                sweep_id = Some(sweep);
            }
        }
        Ok(LoopPlan {
            issue: self.issue,
            interval: self.interval.parse().unwrap_or(u64::MAX),
            watch_pid,
            watch_ident,
            max_age: self.max_age.parse().unwrap_or(0),
            host: host.unwrap_or_default(),
            sweep_id: sweep_id.unwrap_or_default(),
        })
    }
}

/// A validated `start`, with every default resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoopPlan {
    pub(crate) issue: u64,
    pub(crate) interval: u64,
    pub(crate) watch_pid: u32,
    pub(crate) watch_ident: Option<String>,
    pub(crate) max_age: u64,
    pub(crate) host: String,
    pub(crate) sweep_id: String,
}

/// The loop's own argv: what `start` hands the detached process.
#[derive(clap::Args, Debug, Clone)]
pub(crate) struct LoopArgs {
    #[arg(value_name = "ISSUE")]
    pub(crate) issue: u64,
    #[arg(long)]
    pub(crate) interval: u64,
    #[arg(long)]
    pub(crate) watch_pid: u32,
    #[arg(long)]
    pub(crate) watch_ident: Option<String>,
    #[arg(long)]
    pub(crate) max_age: u64,
    #[arg(long)]
    pub(crate) host: Option<String>,
    #[arg(long)]
    pub(crate) sweep_id: Option<String>,
    /// The token the loop presents to its per-cycle `check`.
    #[arg(long)]
    pub(crate) token: String,
}

impl LoopArgs {
    fn plan(&self) -> LoopPlan {
        LoopPlan {
            issue: self.issue,
            interval: self.interval,
            watch_pid: self.watch_pid,
            watch_ident: self.watch_ident.clone(),
            max_age: self.max_age,
            host: self.host.clone().unwrap_or_default(),
            sweep_id: self.sweep_id.clone().unwrap_or_default(),
        }
    }
}

/// The `renew-once` invocation as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OnceRequest {
    pub(crate) issue: u64,
    pub(crate) host: Option<String>,
    pub(crate) sweep_id: Option<String>,
    pub(crate) cached: Option<String>,
}

const ONCE_FLAGS: [&str; 3] = ["--host", "--sweep-id", "--cached-lease"];

impl OnceRequest {
    /// Parse the argv after `renew-once`; `Err` is the usage message (exit 1).
    pub(crate) fn parse(argv: &[String]) -> Result<Self, String> {
        let typed = argv.first().map_or("", String::as_str);
        let usage = || {
            format!("ERROR: renew-once requires a positive integer issue number (got: '{typed}')")
        };
        if !is_digits(typed) {
            return Err(usage());
        }
        let issue = typed.parse().map_err(|_| usage())?;
        let mut request = Self {
            issue,
            host: None,
            sweep_id: None,
            cached: None,
        };
        let mut flags = Flags::new(&argv[1..]);
        while let Some((flag, value)) = flags.next("renew-once", &ONCE_FLAGS)? {
            let slot = match flag {
                "--host" => &mut request.host,
                "--sweep-id" => &mut request.sweep_id,
                _ => &mut request.cached,
            };
            *slot = Some(value);
        }
        Ok(request)
    }

    /// The cycle's `renew-once` exit status.
    fn code(outcome: &Outcome) -> i32 {
        match outcome {
            Outcome::Renewed { .. } => 0,
            Outcome::NoLease => EX_NO_LEASE,
            Outcome::Yielded => EX_YIELDED,
            Outcome::Failed => EX_FAILED,
        }
    }
}

/// The shape `--cached-lease` accepts, as the script's regex: the cursor is
/// spliced into a URL.
pub(crate) fn cache_is_well_formed(cache: &str) -> bool {
    let Some((id, since)) = cache.split_once('@') else {
        return false;
    };
    is_digits(id)
        && !since.is_empty()
        && since
            .bytes()
            .all(|b| b.is_ascii_digit() || b"TZ:-".contains(&b))
}

fn cache_parts(cache: &str) -> (Option<u64>, &str) {
    match cache.split_once('@') {
        Some((id, since)) => (id.parse().ok(), since),
        None => (None, ""),
    }
}

/// One trusted comment of the issue, as the forge listed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Comment {
    pub(crate) id: Option<u64>,
    pub(crate) body: String,
    pub(crate) updated_at: Option<String>,
    pub(crate) created_at: Option<String>,
}

impl Comment {
    /// The row of one comment object whose body is a string; `None` otherwise.
    pub(crate) fn of(row: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| {
            row.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        Some(Self {
            id: row.get("id").and_then(serde_json::Value::as_u64),
            body: text("body")?,
            updated_at: text("updated_at"),
            created_at: text("created_at"),
        })
    }

    /// The cursor the next cycle reads from: the listed `updated_at`, else
    /// `created_at` (the sliding window, #10229).
    fn cursor(&self) -> String {
        format!(
            "{}@{}",
            self.id
                .map_or_else(|| "null".to_string(), |id| id.to_string()),
            self.updated_at
                .as_deref()
                .or(self.created_at.as_deref())
                .unwrap_or("null")
        )
    }
}

/// One comment listing, as the forge answered it.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// The trusted comments that carry a body.
    pub(crate) comments: Vec<Comment>,
    /// The rows the forge listed, before any was filtered out: what says a
    /// windowed page was full, and so possibly truncated (#10021).
    pub(crate) listed: usize,
}

/// The forge I/O of a cycle, behind a trait so the decision is testable
/// against an in-memory forge while the real one is exercised end to end.
/// Every diagnostic goes to `notes`, in order, as the script wrote it to
/// stderr.
pub(crate) trait RenewForge {
    /// The issue's trusted comments; with `window`, the one page updated
    /// since that cursor. `Err` after the failure's own diagnostic.
    fn comments(
        &mut self,
        issue: u64,
        window: Option<&str>,
        notes: &mut Vec<String>,
    ) -> Result<Listing, ()>;
    /// The issue's state word; `None` when unreadable.
    fn issue_state(&mut self, issue: u64, notes: &mut Vec<String>) -> Option<String>;
    /// Replace a comment's body. `Err(NotFound)`: the comment is gone.
    fn patch(
        &mut self,
        issue: u64,
        comment_id: u64,
        body: &str,
        notes: &mut Vec<String>,
    ) -> Result<(), PatchFailure>;
}

/// Why a PATCH did not land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchFailure {
    /// The comment is gone (HTTP 404).
    NotFound,
    /// Anything else: refused, failed or unsent.
    Failed,
}

/// How one cycle ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The lease comment was PATCHed; the next cycle's cursor when the forge
    /// listed a usable one.
    Renewed { cache: Option<String> },
    /// No trusted lease comment matches: nothing to renew.
    NoLease,
    /// The candidate lease's own owner posted a yield record (#6485).
    Yielded,
    /// A read, authentication or write failed (its diagnostic is in `notes`).
    Failed,
}

/// The candidate lease: among the trusted lease comments, the newest id that
/// matches the exact marker (when given) and the cached id (when given).
fn candidate<'a>(
    comments: &'a [Comment],
    exact: Option<&str>,
    cached_id: Option<u64>,
) -> Option<&'a Comment> {
    comments
        .iter()
        .filter(|c| c.body.starts_with(LEASE_MARKER_PREFIX))
        .filter(|c| exact.is_none_or(|e| c.body.starts_with(e)))
        .filter(|c| cached_id.is_none_or(|id| c.id == Some(id)))
        .max_by_key(|c| c.id)
}

/// The body one renewal writes: every earlier `loom:lease-renewed` trailer
/// line removed, then one fresh trailer (#6180). The first-line marker is
/// left byte-identical, so a `startswith` reader never sees it move.
pub(crate) fn renewed_body(old_body: &str, now: DateTime<Utc>) -> String {
    let mut kept: Vec<&str> = old_body
        .lines()
        .filter(|line| !line.starts_with(RENEWED_MARKER_PREFIX))
        .collect();
    while kept.last().is_some_and(|line| line.is_empty()) {
        kept.pop();
    }
    format!(
        "{}\n\n{RENEWED_MARKER_PREFIX}at={} by=sweep-lease-renew.sh (#6180) -->",
        kept.join("\n"),
        now.format("%Y-%m-%dT%H:%M:%SZ")
    )
}

fn no_lease_line(issue: u64, exact: Option<&str>) -> String {
    format!(
        "no lease comment found for issue #{issue} (marker={LEASE_MARKER_PREFIX}...{}); nothing \
         to renew (#6180)",
        exact.map_or_else(String::new, |e| format!(", exact={e}"))
    )
}

/// One renewal cycle: the whole `renew-once` decision over `forge`, with
/// every diagnostic the script printed, in order. A cached cycle that finds
/// a full window, a missing comment or a PATCH 404 re-lists once without the
/// cache (#10021), exactly as the script re-executed itself.
pub(crate) fn renew_once(
    request: &OnceRequest,
    forge: &mut dyn RenewForge,
    now: DateTime<Utc>,
    notes: &mut Vec<String>,
) -> Outcome {
    let issue = request.issue;
    let exact = match (&request.host, &request.sweep_id) {
        (Some(host), Some(sweep_id)) => {
            Some(format!("{LEASE_MARKER_PREFIX}{host} sweep={sweep_id} -->"))
        }
        (None, None) => None,
        _ => {
            notes.push(
                "ERROR: renew-once: --host and --sweep-id must both be given, or neither"
                    .to_string(),
            );
            return Outcome::Failed;
        }
    };
    if let Some(cache) = request
        .cached
        .as_deref()
        .filter(|c| !cache_is_well_formed(c))
    {
        notes.push(format!(
            "ERROR: renew-once: --cached-lease must be <comment-id>@<since> (got: '{cache}')"
        ));
        return Outcome::Failed;
    }
    let mut cached = request.cached.clone();
    loop {
        let (cached_id, since) = cache_parts(cached.as_deref().unwrap_or(""));

        let Ok(Listing { comments, listed }) =
            forge.comments(issue, (!since.is_empty()).then_some(since), notes)
        else {
            return Outcome::Failed;
        };
        if cached.is_some() && listed >= WINDOW_PAGE {
            notes.push(format!(
                "cached lease comment window for issue #{issue} is a full page; re-listing all \
                 comments (#10021) lease-fallback=full-window"
            ));
            cached = None;
            continue;
        }
        let Some(found) =
            candidate(&comments, exact.as_deref(), cached_id.filter(|_| cached.is_some()))
        else {
            match &cached {
                Some(cache) => {
                    notes.push(format!(
                        "cached lease comment {} is gone from issue #{issue} (deleted or no \
                         longer matching); re-listing all comments (#10021) \
                         lease-fallback=missing-comment",
                        cache.split('@').next().unwrap_or("")
                    ));
                    cached = None;
                    continue;
                }
                None => {
                    notes.push(no_lease_line(issue, exact.as_deref()));
                    return Outcome::NoLease;
                }
            }
        };
        let Some(id) = found.id else {
            notes.push(no_lease_line(issue, exact.as_deref()));
            return Outcome::NoLease;
        };
        // Own-yield guard (#6485): the candidate's OWN (host, sweep), parsed
        // from its first line, may have already stood down.
        let own = crate::sweep_registry::SweepRegistry::parse_lease_marker_line(&found.body);
        let yielded = |(host, sweep_id): &(String, String)| {
            comments.iter().any(|other| {
                crate::forge_check_claim::parse_yield_marker_line(&other.body)
                    == Some((host.clone(), sweep_id.clone()))
            })
        };
        if own.as_ref().is_some_and(yielded) {
            let (host, sweep_id) = own.unwrap_or_default();
            notes.push(format!(
                "NOT renewing lease comment {id} for issue #{issue}: its own owner (host={host} \
                 sweep={sweep_id}) has already posted a loom:lease-yield standdown record for \
                 this issue (#6485 own-yield guard) -- a stood-down dispatcher must not keep a \
                 live-looking lease"
            ));
            return Outcome::Yielded;
        }
        let body = renewed_body(&found.body, now);
        match forge.patch(issue, id, &body, notes) {
            Ok(()) => {
                let cursor = found.cursor();
                notes.push(format!(
                    "renewed lease comment {id} for issue #{issue} at {} lease-cache={cursor}",
                    now.format("%Y-%m-%dT%H:%M:%SZ")
                ));
                return Outcome::Renewed {
                    cache: cache_is_well_formed(&cursor).then_some(cursor),
                };
            }
            Err(PatchFailure::NotFound) if cached.is_some() => {
                notes.push(format!(
                    "cached lease comment {id} on issue #{issue} returned 404; re-listing all \
                     comments (#10021) lease-fallback=patch-404"
                ));
                cached = None;
                continue;
            }
            Err(_) => {
                notes.push(format!("ERROR: PATCH of lease comment {id} on issue #{issue} failed"));
                return Outcome::Failed;
            }
        }
    }
}

/// Why the loop left. The token is the exit line's own (`reason=<token>`);
/// the receipt's is the gate's where it named one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    WatchEnded,
    AgeCap,
    Yielded,
    NoLease,
    /// The gate said stop for good, with the receipt token it answered.
    GateStop(Option<&'static str>),
}

impl Exit {
    fn token(self) -> &'static str {
        match self {
            Self::WatchEnded => "watch-ended",
            Self::AgeCap => "age-cap",
            Self::Yielded => "yielded",
            Self::NoLease => "no-lease",
            Self::GateStop(_) => "gate-stop",
        }
    }

    /// The receipt's reason, when this exit earns one.
    fn receipt(self) -> Option<&'static str> {
        match self {
            Self::WatchEnded => Some("watch-ended"),
            Self::AgeCap => Some("age-cap"),
            Self::Yielded => Some("yielded"),
            Self::NoLease => Some("no-lease"),
            Self::GateStop(token) => token,
        }
    }
}

/// Has a loop started at `started` outlived the cap `max_age`? A cap of 0
/// means unbounded (#7825).
fn age_cap_reached(started: DateTime<Utc>, now: DateTime<Utc>, max_age: u64) -> bool {
    let cap = i64::try_from(max_age).unwrap_or(i64::MAX);
    cap > 0 && now.signed_duration_since(started).num_seconds() >= cap
}

const CAP_DETAIL: &str =
    "reached the {max_age}s absolute lifetime cap (SWEEP_LEASE_RENEW_MAX_AGE_SECS / \
                          --max-age, #7825). The lease now ages out and the claim becomes \
                          reclaimable; set the cap to 0 to disable it.";

/// The exit line every way out of the loop leaves on the caller's stderr.
fn exit_line(issue: u64, exit: Exit, watch_pid: u32, detail: &str) -> String {
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" {detail}")
    };
    format!(
        "sweep-lease-renew: renewal loop for issue #{issue} exiting: reason={} \
         watched_pid={watch_pid}{detail}",
        exit.token()
    )
}

fn say(log: &mut dyn Write, line: &str) {
    let _ = writeln!(log, "{line}");
}

/// A usage error, the way the script reported one: the message on stderr,
/// exit 1, nothing started.
fn usage(message: String) -> ! {
    eprintln!("{message}");
    std::process::exit(EX_USAGE)
}

/// The `start` verb: the script's argv in, the owning pid on stdout.
pub(crate) fn run_start(argv: &[String]) -> anyhow::Result<()> {
    let request = StartRequest::parse(argv).unwrap_or_else(|m| usage(m));
    request.validate().unwrap_or_else(|m| usage(m));
    let plan = request
        .resolve(&|key| std::env::var(key).ok(), liveness::parent_pid())
        .unwrap_or_else(|m| usage(m));
    match start(&plan) {
        Ok(owner) => {
            println!("{owner}");
            Ok(())
        }
        Err(why) => {
            eprintln!("sweep-lease-renew: {why}");
            std::process::exit(EX_FAILED)
        }
    }
}

/// Guard the whole read-modify-write, including cached relists and retries.
/// A late release can post a separate yield without waiting for the forge.
pub(crate) fn renew_for_key(
    store: &Store,
    key: &Key,
    request: &OnceRequest,
    forge: &mut dyn RenewForge,
    notes: &mut Vec<String>,
) -> Outcome {
    use lease_renewer::Renewal;

    if key.host.is_empty() || key.sweep.is_empty() {
        return renew_once(request, forge, Utc::now(), notes);
    }
    let tracked = match store.begin_builder_renewal(key) {
        Ok(Renewal::Stop) => return Outcome::Yielded,
        Ok(Renewal::Tracked) => true,
        Ok(Renewal::Untracked) => false,
        Err(e) => {
            notes.push(format!("cannot guard renewal for issue #{}: {e:#}", key.issue));
            return Outcome::Failed;
        }
    };
    let outcome = renew_once(request, forge, Utc::now(), notes);
    if tracked && outcome != Outcome::Failed {
        if let Err(e) = store.finish_builder_renewal(key) {
            notes.push(format!("cannot clear renewal for issue #{}: {e:#}", key.issue));
        }
    }
    outcome
}

/// The `renew-once` verb: one cycle, every diagnostic on stderr, the
/// contract's exit status.
pub(crate) fn run_renew_once(argv: &[String]) -> anyhow::Result<()> {
    let request = OnceRequest::parse(argv).unwrap_or_else(|m| usage(m));
    // gh-call attribution (#10139): telemetry only. An empty sweep id keeps
    // any inherited LOOM_SWEEP_ID (never invent or erase one).
    std::env::set_var(ROLE_ENV, "sweep-lease-renew");
    if let Some(sweep_id) = request.sweep_id.as_deref().filter(|s| !s.is_empty()) {
        std::env::set_var(SWEEP_ID_ENV, sweep_id);
    }
    let mut forge = forge::CheckoutForge::new();
    let mut notes = Vec::new();
    let outcome = match (&request.host, &request.sweep_id) {
        (Some(host), Some(sweep)) => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let key = Key {
                repo: lease_renewer::repo_identity(
                    std::env::var("LOOM_REPO").ok().as_deref(),
                    &cwd,
                ),
                host: host.clone(),
                sweep: sweep.clone(),
                issue: request.issue,
            };
            renew_for_key(&Store::from_env(), &key, &request, &mut forge, &mut notes)
        }
        _ => renew_once(&request, &mut forge, Utc::now(), &mut notes),
    };
    for note in &notes {
        eprintln!("{note}");
    }
    std::process::exit(OnceRequest::code(&outcome))
}

/// The running binary, when it is one of the two that serve the renewal
/// verbs. A test harness is neither, so a unit test never spawns itself in
/// their place.
pub(crate) fn running_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let named = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "loom-daemon" | "loom-tools"));
    named.then_some(exe)
}

/// The native `lease renewer start` the running binary serves: what an
/// installed tree without `sweep-lease-renew.sh` reaches instead of the
/// script (#17629). Same argv as `lease_ensure::start_renewal` hands the
/// script; the caller sets the working directory and the stdio.
pub(crate) fn start_command(
    issue: u64,
    host: &str,
    sweep_id: &str,
    watch_pid: u32,
    max_age: Option<u64>,
) -> Option<std::process::Command> {
    let mut command = std::process::Command::new(running_bin()?);
    command
        .args(["lease", "renewer", "start", &issue.to_string()])
        .args(["--watch-pid", &watch_pid.to_string()]);
    if let Some(max_age) = max_age {
        command.args(["--max-age", &max_age.to_string()]);
    }
    command.args(["--host", host, "--sweep-id", sweep_id]);
    Some(command)
}

/// The native `lease renewer renew-once` for a roll's one-shot refresh, on
/// the identity the dispatch published (#6485).
pub(crate) fn renew_once_command(
    issue: u32,
    host: &str,
    sweep_id: &str,
) -> Option<std::process::Command> {
    let mut command = std::process::Command::new(running_bin()?);
    command
        .args(["lease", "renewer", "renew-once", &issue.to_string()])
        .args(["--host", host, "--sweep-id", sweep_id]);
    Some(command)
}

/// `start`: fork the detached loop, publish its owner record and report the
/// owning pid, as the script's `cmd_start` did. `Err` is reported on stderr
/// with exit 1 and nothing running.
pub(crate) fn start(plan: &LoopPlan) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not resolve this binary: {e}"))?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let token = format!("{}.{}.%{}", std::process::id(), started.as_secs(), started.subsec_nanos());
    // The loop (and every child it spawns) must hold no fd the caller
    // leaked, so everything above 2 stops crossing the spawn (#10203).
    super::lease_ensure::mark_inherited_fds_cloexec();
    let (notice, publication) = notice_pipe();
    let mut command = std::process::Command::new(exe);
    command
        .args(["lease", "renewer", "loop", &plan.issue.to_string()])
        .args(["--interval", &plan.interval.to_string()])
        .args(["--watch-pid", &plan.watch_pid.to_string()])
        .args(
            plan.watch_ident
                .iter()
                .flat_map(|t| ["--watch-ident", t.as_str()]),
        )
        .args(["--max-age", &plan.max_age.to_string()])
        .args(["--host", &plan.host, "--sweep-id", &plan.sweep_id])
        .args(["--token", &token])
        .env(ROLE_ENV, "sweep-lease-renew")
        .stdin(notice)
        .stdout(dup_stderr())
        .stderr(Stdio::null());
    if !plan.sweep_id.is_empty() {
        command.env(SWEEP_ID_ENV, &plan.sweep_id);
    }
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not start the renewal loop: {e}"))?;
    let loop_pid = child.id();

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let key = key_of(plan, &cwd);
    let ident_of = |pid: u32| lease_renewer::start_identity(pid).unwrap_or_default();
    // A live renewer already owning this key wins: the loop just forked is
    // still in its first sleep and has made no forge call, so it is dropped
    // and the owner's pid reported instead. An unanswerable claim fails open.
    let owner = lease_renewer::claim(
        &Store::from_env(),
        &key,
        loop_pid,
        &token,
        &ident_of,
        &lease_renewer::owner_is_live,
    )
    .unwrap_or(loop_pid);
    if owner == loop_pid {
        let _ = publication.publish();
    }
    drop(publication);
    if owner != loop_pid {
        eprintln!(
            "sweep-lease-renew: a renewer (pid {owner}) already owns issue #{}; not starting a \
             duplicate (#10229)",
            plan.issue
        );
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok(owner)
}

/// The renewer key of a plan: the repo half is resolved here, never passed
/// by the caller, so `claim`, `check` and `release` agree on it.
fn key_of(plan: &LoopPlan, cwd: &std::path::Path) -> Key {
    Key {
        repo: lease_renewer::repo_identity(std::env::var("LOOM_REPO").ok().as_deref(), cwd),
        host: plan.host.clone(),
        sweep: plan.sweep_id.clone(),
        issue: plan.issue,
    }
}

/// The private pipe `start` and its loop share: the loop's end is its stdin,
/// so it holds no descriptor of the caller's. It carries only the
/// publication of the owner record, never a renewal's timing.
fn notice_pipe() -> (Stdio, Publication) {
    match std::io::pipe() {
        Ok((theirs, mine)) => (Stdio::from(theirs), Publication { stream: Some(mine) }),
        Err(_) => (Stdio::null(), Publication { stream: None }),
    }
}

struct Publication {
    stream: Option<std::io::PipeWriter>,
}

impl Publication {
    /// Tell a loop that ended before its record was published that the key
    /// is now its own (#16947). Dropping the other end without a word tells
    /// a duplicate it never owned the key.
    fn publish(&self) -> std::io::Result<()> {
        let mut stream = self
            .stream
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no publication pipe"))?;
        stream.write_all(b"owned\n")
    }
}

/// The caller's stderr, duplicated: the loop's own log (the script's fd 9),
/// while its ordinary stderr is discarded for detachment.
fn dup_stderr() -> Stdio {
    use std::os::fd::FromRawFd as _;
    // SAFETY: `dup` only duplicates this process's stderr descriptor, and
    // returns a new descriptor this `Stdio` comes to own; `fcntl` then only
    // sets that descriptor's own close-on-exec flag, so the copy crosses the
    // spawn as the loop's fd 1 alone and never as a stray higher number.
    let fd = unsafe { libc::dup(2) };
    if fd < 0 {
        return Stdio::null();
    }
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Stdio::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// `loop`: the detached renewal itself. Every diagnostic goes to the log
/// `start` handed over (its stdout); nothing is printed anywhere else.
pub(crate) fn run_loop(args: &LoopArgs) {
    let mut log = std::io::stdout();
    run_loop_with(args, &mut log, &forge::CheckoutForge::new);
}

/// The bookkeeping one loop carries between cycles.
#[derive(Default)]
struct LoopState {
    cache: Option<String>,
    misses: u32,
    observed_owner: bool,
    last_success: Option<DateTime<Utc>>,
    renewal_failed: bool,
}

/// [`run_loop`] with the log sink and the forge factory injected.
pub(crate) fn run_loop_with<Fg: RenewForge>(
    args: &LoopArgs,
    log: &mut dyn Write,
    open: &dyn Fn() -> Fg,
) {
    let plan = args.plan();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let store = Store::from_env();
    let key = key_of(&plan, &cwd);
    let mut forge = open();
    // gh-call attribution (#10139): the detached loop is reparented to init,
    // so these two variables are the only way its forge calls can be
    // attributed. Telemetry only; an empty sweep id keeps any inherited one.
    std::env::set_var(ROLE_ENV, "sweep-lease-renew");
    if !plan.sweep_id.is_empty() {
        std::env::set_var(SWEEP_ID_ENV, &plan.sweep_id);
    }
    let mut heartbeat = heartbeat::Heartbeat::of(&plan);
    heartbeat.prune(plan.interval);
    let cap_detail = CAP_DETAIL.replace("{max_age}", &plan.max_age.to_string());
    let alive = || {
        crate::live_claim::pid_is_live_process(plan.watch_pid)
            && plan.watch_ident.as_deref().is_none_or(|token| {
                lease_renewer::start_identity(plan.watch_pid).as_deref() == Some(token)
            })
    };
    // The dispatch's watched pid is the sweep child, which already bounds
    // the loop: no state read, and `open` asserted to the gate (#10348).
    let dispatched = env_non_empty(DISPATCH_SOURCE).as_deref() == Some("dispatch");
    // The attended terminal receipt is written for an in-session start on an
    // exact-match identity only (#16947): a dispatched start writes none.
    let report_receipt = !dispatched && !plan.sweep_id.is_empty();
    let mut state = LoopState::default();
    let started = Utc::now();
    let mut exit = Exit::WatchEnded;
    let mut detail = String::new();
    while alive() {
        if age_cap_reached(started, Utc::now(), plan.max_age) {
            exit = Exit::AgeCap;
            detail = cap_detail.clone();
            break;
        }
        sleep_while(plan.interval, &alive);
        if !alive() {
            break;
        }
        if age_cap_reached(started, Utc::now(), plan.max_age) {
            exit = Exit::AgeCap;
            detail = cap_detail.clone();
            break;
        }
        let mut notes = Vec::new();
        // An unreadable state reaches the gate as the empty word, exactly the
        // script's `|| issue_state=""`: the gate then skips this cycle's PATCH.
        let issue_state = if dispatched {
            Some("open".to_string())
        } else {
            let state = forge.issue_state(plan.issue, &mut notes);
            for note in &notes {
                say(log, note);
            }
            Some(state.unwrap_or_default())
        };
        notes.clear();
        let (gate, why, receipt) =
            lease_renewer::check_with_receipt(&store, &key, &args.token, issue_state.as_deref());
        if let Some(why) = why {
            say(
                log,
                &format!("sweep-lease-renew: renewal loop for issue #{}: {why}", plan.issue),
            );
        }
        if receipt == Some("owned") {
            state.observed_owner = true;
        }
        if gate == EXIT_STOP {
            exit = Exit::GateStop(receipt);
            detail = format!(
                "lease renewer check exit {gate} gate_receipt={}",
                receipt.unwrap_or("none")
            );
            break;
        }
        // An unreadable state read is a forge failure too: the cycle's PATCH
        // is skipped and the heartbeat says the lease was not renewed.
        if gate == EXIT_SKIP {
            heartbeat.write(&plan, "failed", "state-unverified", |warn| say(log, warn));
            continue;
        }
        let request = OnceRequest {
            issue: plan.issue,
            host: (!plan.host.is_empty()).then(|| plan.host.clone()),
            sweep_id: (!plan.sweep_id.is_empty()).then(|| plan.sweep_id.clone()),
            cached: state.cache.clone(),
        };
        let outcome = renew_for_key(&store, &key, &request, &mut forge, &mut notes);
        let code = OnceRequest::code(&outcome);
        match &outcome {
            Outcome::Renewed { cache } => {
                state.cache = cache.clone();
                state.renewal_failed = false;
                if cache.is_some() {
                    state.last_success = Some(Utc::now());
                }
            }
            Outcome::NoLease => {
                state.cache = None;
                state.renewal_failed = false;
            }
            Outcome::Yielded => {}
            // A failing cycle never ends the loop, but it is never silent.
            Outcome::Failed => {
                state.renewal_failed = true;
                say(
                    log,
                    &format!(
                        "sweep-lease-renew: renewal cycle for issue #{} FAILED (renew-once exit \
                         {code}): {}",
                        plan.issue,
                        notes.join("\n")
                    ),
                );
            }
        }
        match code {
            0 => heartbeat.write(&plan, "ok", "", |_| {}),
            EX_NO_LEASE => heartbeat.write(&plan, "ok", "no-lease", |_| {}),
            EX_YIELDED => {}
            other => heartbeat.write(&plan, "failed", &format!("renew-once-exit-{other}"), |_| {}),
        }
        if code == EX_YIELDED {
            exit = Exit::Yielded;
            detail = "renew-once reported the own-yield guard (exit 4, #6485)".to_string();
            break;
        }
        if code == EX_NO_LEASE {
            state.misses += 1;
            if state.misses >= MISS_LIMIT {
                exit = Exit::NoLease;
                detail = "no lease comment to renew on two consecutive cycles (#10229)".to_string();
                break;
            }
        } else if code == 0 {
            state.misses = 0;
        }
    }
    say(log, &exit_line(plan.issue, exit, plan.watch_pid, &detail));
    // No loop, no live-owner evidence.
    heartbeat.forget();
    if report_receipt {
        if let Some(reason) = exit.receipt() {
            // A loop that never saw its own ownership may simply have ended
            // before `start` published it: wait for that publication.
            let seen_owner = state.observed_owner || await_publication();
            heartbeat::record_receipt(
                &store,
                &key,
                &args.token,
                reason,
                seen_owner,
                state.last_success,
                state.renewal_failed,
                &cwd,
            );
        }
    }
}

/// Sleep `total`, waking every [`POLL`] to stop early once `alive` fails.
fn sleep_while(total: u64, alive: &impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(total.max(1));
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if left.is_zero() || !alive() {
            return;
        }
        std::thread::sleep(left.min(POLL));
    }
}

/// Read the owner publication `start` writes once the key is this loop's:
/// up to [`NOTICE_WAIT`], or until `start` closes its end without a word.
fn await_publication() -> bool {
    if !readable_within(NOTICE_WAIT) {
        return false;
    }
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .is_ok_and(|read| read > 0 && line.trim() == "owned")
}

/// Whether stdin has something to read within `within`.
fn readable_within(within: Duration) -> bool {
    let mut poll = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(within.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `poll` reads one `pollfd` this frame owns and writes only into it.
    unsafe { libc::poll(&mut poll, 1, ms) > 0 }
}

#[cfg(test)]
mod tests;
