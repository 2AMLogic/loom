//! Ordinary role comments and proposal issues through the `github-write`
//! Worker (#17593, child of #17573; operator ruling on 2AMLogic/2am#10014,
//! 2026-12-21).
//!
//! Every content-creating write used to go direct to GitHub as the one
//! dispatch App. On 2026-12-21 that App made about 600 of them in an hour,
//! GitHub refused more, and dispatch stopped for about 30 minutes. The Worker
//! writes as its own Apps, serialises each caller and paces per App, so the
//! writes that need no trusted author move there:
//!
//! | Write | Worker operation |
//! |---|---|
//! | an ordinary issue comment | `comment` |
//! | an ordinary PR conversation comment | `comment_pr` |
//! | a proposal issue | `create_issue` |
//!
//! The client, its configuration, its key and its error shape are
//! [`crate::fleet_curation_broker`]'s; this module adds only the decision of
//! what may be routed and what each answer means.
//!
//! # What is never routed
//!
//! Loom reads control text by **author** (`comment_trust`): a lease, a
//! verdict, a park record or a decision counts only from a trusted identity,
//! and the Worker's Apps are not trusted ones. A comment carrying a control
//! marker that went through the Worker would read as prose, so the lease
//! would not hold and the verdict would not count. [`control_marker`] is
//! therefore deliberately wide: any HTML comment, any `loom:name=` record, a
//! `decision` fence or a control phrase keeps the comment direct, quoted or
//! not. When a body is ambiguous it stays direct.
//!
//! PR creation, reviews, edits, labels and every comment the daemon composes
//! itself are not offered here at all: they stay on the dispatch credential,
//! under the captain's budget (#17578).
//!
//! # What each answer means
//!
//! - **2xx**: written by the Worker.
//! - **429**: the Worker is pacing (`write_paced`), GitHub has limited the
//!   Worker's App (`writer_held`), or the caller's daily cap is spent
//!   (`quota_exceeded`). `503 pacing_unavailable` is the same class. A
//!   named `Retry-After` that fits [`MAX_WAIT`] is waited on and the request
//!   re-sent with the **same** idempotency key; otherwise the write is
//!   reported retryable ([`EX_TEMPFAIL`]). It never falls back to the
//!   dispatch credential: that fallback is the burst the Worker exists to
//!   pace.
//! - **A transport failure or a 5xx**: the write may have landed. Re-sent
//!   with the same key within [`MAX_WAIT`], then reported retryable. Never
//!   direct, which could post twice.
//! - **A policy refusal** (any other 4xx but `401`/`409`, and `503
//!   not_configured`): the Worker decided before writing anything that it
//!   does not carry this write (repository not admitted, a private-tier
//!   issue that is not `bot-filed`, a label it will not set, an operation
//!   the caller's profile lacks, or its own backstop on a control comment,
//!   `control_comment_refused`). The write is made direct, exactly as
//!   before this module existed, with one stderr line naming the refusal.
//! - **`401` / `409`**: a rejected key or an idempotency conflict is an
//!   error, never a fallback.
//!
//! # Idempotency
//!
//! The key is a hash of the write itself, never a random value, so a retry
//! inside one call and a re-run of the same command after a lost response
//! send the same key and the Worker replays the first result. A comment's
//! key covers the repository, target, operation and body, and the run that
//! makes it (`LOOM_SWEEP_ID`): a later run that says the same thing posts a
//! new comment. An issue's key covers the repository, title, body and labels
//! and no run, because a deferred filing is re-sent by a later run.
//!
//! # Off by default
//!
//! [`ENABLED_KEY`] (`forge.writeWorker.enabled`, default `false`) turns the
//! route on; [`ENV_OVERRIDE`] overrides it either way for one process tree.
//! With the route off nothing here reads a key or opens a connection. With
//! it on and no caller key on the host, writes stay direct and say so.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::fleet_curation_broker::{hashed, refusal, Answer, Broker, Transport};

/// Config key that turns the route on. Default `false`.
pub const ENABLED_KEY: &str = "forge.writeWorker.enabled";

/// Config key listing the `loom:` labels the Worker's policy sets at create
/// for this fleet's caller. A filing that asks for any other `loom:` label
/// stays direct without a request. Default [`DEFAULT_CREATE_LABELS`].
pub const CREATE_LABELS_KEY: &str = "forge.writeWorker.createLabels";

/// The Worker's `label-policy.json` `priority_labels`: the only `loom:`
/// labels a basic caller's `create_issue` accepts.
pub const DEFAULT_CREATE_LABELS: [&str; 2] = ["loom:important", "loom:very-important"];

/// `1`/`true`/`on` routes, `0`/`false`/`off` does not, whatever the config
/// says. Anything else is ignored.
pub const ENV_OVERRIDE: &str = "LOOM_FORGE_WRITE_WORKER";

/// `EX_TEMPFAIL`: nothing certain was written and the same command may be
/// run again (`create-issue.sh`'s "deferred" code, the front's shed code).
pub const EX_TEMPFAIL: i32 = 75;

/// The longest one call spends before its last request, over all its
/// requests and waits.
pub const MAX_WAIT: Duration = Duration::from_secs(45);

/// Requests one call sends at most.
const MAX_ATTEMPTS: u32 = 4;

/// First wait after a transport failure or 5xx that named none; doubled each
/// time.
const FIRST_BACKOFF: Duration = Duration::from_secs(2);

/// The Worker's body and title limits (`MAX_BODY`, `MAX_TITLE`) and its
/// label count. A write past one of them stays direct without a request.
const WORKER_MAX_BODY_CHARS: usize = 60_000;
const WORKER_MAX_TITLE_CHARS: usize = 256;
const WORKER_MAX_LABELS: usize = 10;

/// What the route is configured to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// `loom:` labels the Worker is known to set at create, lower-cased.
    pub create_labels: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            create_labels: DEFAULT_CREATE_LABELS
                .iter()
                .map(|l| (*l).to_string())
                .collect(),
        }
    }
}

impl Settings {
    /// The settings in `config` (an effective config), with `env_override`
    /// ([`ENV_OVERRIDE`]'s value) applied. Pure.
    #[must_use]
    pub fn from_config(config: &Value, env_override: Option<&str>) -> Self {
        let mut settings = Self::default();
        if let Some(enabled) =
            crate::config_resolver::get_path(config, ENABLED_KEY).and_then(Value::as_bool)
        {
            settings.enabled = enabled;
        }
        if let Some(labels) =
            crate::config_resolver::get_path(config, CREATE_LABELS_KEY).and_then(Value::as_array)
        {
            settings.create_labels = labels
                .iter()
                .filter_map(Value::as_str)
                .map(|l| {
                    l.to_ascii_lowercase()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .concat()
                })
                .filter(|l| !l.is_empty())
                .collect();
        }
        if let Some(forced) = env_switch(env_override) {
            settings.enabled = forced;
        }
        settings
    }

    /// The settings of the workspace containing `cwd`.
    #[must_use]
    pub fn resolve(cwd: &Path) -> Self {
        let env = std::env::var(ENV_OVERRIDE).ok();
        // The explicit off switch reads no config at all.
        if env_switch(env.as_deref()) == Some(false) {
            return Self::default();
        }
        let root = crate::forge_cmd::canonical_repo_root(Some(cwd));
        let config = crate::config_resolver::resolve_effective_config(&root);
        Self::from_config(&config, env.as_deref())
    }
}

/// [`ENV_OVERRIDE`]'s value as a switch; `None` when unset or unrecognised.
fn env_switch(value: Option<&str>) -> Option<bool> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    }
}

/// Phrases Loom's readers match in a trusted author's comment
/// (`defaults/docs/comment-trust.md`, and the `.body | test(…)` filters in
/// the role prompts and scripts), matched without regard to case.
const CONTROL_PHRASES: [&str; 11] = [
    "champion review:",
    "changes requested",
    "**approved**",
    "blocked by:",
    "park withdrawn:",
    "orphan recovery",
    "hold-state head=",
    "conflict-route-disabled",
    "verdict=",
    "auto-quarantined by loom-daemon",
    "watchdog gave up on this sweep",
];

/// The words a dependency declaration opens with; with an issue reference
/// after them (`Blocked by #12`, `Depends on: #3`) a reader takes the comment
/// as one.
const DEPENDENCY_WORDS: [&str; 3] = ["blocked by", "depends on", "requires"];

/// Role namespaces whose `name:token` records are read as bare text too
/// (`champion:capped-pr`).
const ROLE_NAMESPACES: [&str; 5] = ["champion:", "guide:", "curator:", "judge:", "ratify:"];

fn has_control_phrase(body: &str) -> bool {
    let lower = body.to_lowercase();
    if CONTROL_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // `Automated by <Role> role`, the signature the role prompts filter on.
    if lower.lines().any(|line| {
        line.split_once("automated by ")
            .is_some_and(|(_, rest)| rest.contains(" role"))
    }) {
        return true;
    }
    // A verdict line: it opens with the mark the Judge's readers test for.
    if lower
        .lines()
        .any(|line| line.trim_start().starts_with(['\u{2705}', '\u{274c}']))
    {
        return true;
    }
    DEPENDENCY_WORDS.iter().any(|word| {
        lower.match_indices(word).any(|(at, _)| {
            lower[at + word.len()..]
                .trim_start_matches(['*', '_', ':', ' ', '\t'])
                .strip_prefix('#')
                .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
        })
    })
}

/// The family of the control marker `body` carries, or `None` for prose.
///
/// Wide on purpose (see the module doc). The families name what was seen,
/// for the stderr note and the tests; every one of them has the same
/// consequence, the comment stays direct:
///
/// - `lease`: `<!-- loom:lease …`, the PR-lease records, claim activity,
///   stand-down and reclaim records, roll releases.
/// - `verdict`: `<!-- loom:verdict-… -->` and the review records beside it.
/// - `park`: `<!-- loom:park …`, release conditions, hold records.
/// - `decision`: the operator-decision, resolution, attestation,
///   premise-check and ratification records, and a `decision` code fence.
/// - `loom`: any other `<!-- loom:… -->` / `<!-- loom-… -->` marker.
/// - `role`: a role-namespaced marker (`<!-- champion:…`, `guide:`,
///   `curator:`, `judge:`, `ratify:`, `RATIFY-KEY:`).
/// - `html-comment`: any other HTML comment. Loom's marker set grows; an
///   unknown hidden record is treated as one of them.
/// - `record`: a bare `loom:name=value` record (`loom:capability=`) or
///   role-namespaced token (`champion:capped-pr`).
/// - `phrase`: a control phrase ([`CONTROL_PHRASES`]), a role signature, a
///   verdict line, or a dependency declaration naming an issue.
#[must_use]
pub fn control_marker(body: &str) -> Option<&'static str> {
    let mut family: Option<&'static str> = None;
    // The strongest family named by any HTML comment wins the label; the
    // decision does not depend on which.
    for (at, _) in body.match_indices("<!--") {
        let name = body[at + 4..]
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == '=' || c == '>')
            .next()
            .unwrap_or("");
        let this = html_comment_family(name);
        if family.is_none() || family == Some("html-comment") {
            family = Some(this);
        }
    }
    if family.is_some() {
        return family;
    }
    if body.lines().any(|line| {
        let line = line.trim_start();
        (line.starts_with("```") || line.starts_with("~~~"))
            && line
                .trim_start_matches(['`', '~'])
                .trim()
                .eq_ignore_ascii_case("decision")
    }) {
        return Some("decision");
    }
    if has_bare_record(body) {
        return Some("record");
    }
    if has_control_phrase(body) {
        return Some("phrase");
    }
    None
}

fn html_comment_family(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("loom:")
        .or_else(|| lower.strip_prefix("loom-"))
    else {
        return if ROLE_NAMESPACES.iter().any(|r| lower.starts_with(r))
            || lower.starts_with("ratify-key")
        {
            "role"
        } else {
            "html-comment"
        };
    };
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| rest.starts_with(p));
    if starts(&[
        "lease",
        "pr-lease",
        "claim-activity",
        "standdown",
        "reclaim",
        "roll-",
    ]) {
        "lease"
    } else if starts(&["verdict", "ac-verified", "review-"]) {
        "verdict"
    } else if starts(&[
        "park",
        "release-condition",
        "no-change-hold",
        "noop-hold",
        "remainder-hold",
        "hold-restored",
        "permanent-block",
        "recheck-interval",
    ]) {
        "park"
    } else if starts(&[
        "operator-",
        "premise-check",
        "ratification",
        "direction-request",
    ]) {
        "decision"
    } else {
        "loom"
    }
}

/// A record outside an HTML comment: `loom:name=` (`loom:capability=…`),
/// or a role-namespaced token (`champion:capped-pr`). A label mention
/// (`loom:issue`) has no `=`, and `Champion: please look` has a space.
fn has_bare_record(body: &str) -> bool {
    let loom = body.match_indices("loom:").any(|(at, _)| {
        let rest = &body[at + 5..];
        let name_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        name_len > 0 && rest[name_len..].starts_with('=')
    });
    let lower = body.to_ascii_lowercase();
    loom || ROLE_NAMESPACES.iter().any(|ns| {
        lower
            .match_indices(ns)
            .any(|(at, _)| lower[at + ns.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
    })
}

/// Why a write is made direct, as it was before this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Direct {
    /// The route is off ([`ENABLED_KEY`]). Silent: this is every install
    /// without a Worker.
    Disabled,
    /// The checkout's forge is not GitHub. Silent.
    NotGithub,
    /// The route is on and this host has no usable caller key.
    NoKey(String),
    /// The body carries a control marker of this family.
    Control(&'static str),
    /// The filing asks for a `loom:` label the Worker does not set.
    Label(String),
    /// The write is outside the Worker's request limits.
    Shape(&'static str),
    /// [`crate::write_scope`] does not allow this checkout to write the
    /// target (#9548). The Worker's key reaches every repository its policy
    /// admits, so the route asks the same question a direct write is asked
    /// and never widens where a role can write.
    Scope(String),
    /// The Worker's policy refused it before writing anything.
    Refused {
        status: u16,
        code: String,
        detail: String,
    },
}

impl Direct {
    /// The stderr line for a write that stayed direct for a reason worth
    /// saying; `None` for the silent ones.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        let why = match self {
            Self::Disabled | Self::NotGithub => return None,
            // A control comment staying direct is the design, not news.
            Self::Control(_) => return None,
            Self::NoKey(why) => format!("{ENABLED_KEY} is on but {why}"),
            Self::Label(label) => {
                format!("the Worker does not set {label} at create ({CREATE_LABELS_KEY})")
            }
            Self::Shape(what) => format!("{what} is outside the Worker's limits"),
            Self::Scope(why) => format!("the target is outside this checkout's write scope: {why}"),
            Self::Refused {
                status,
                code,
                detail,
            } => {
                if detail.is_empty() {
                    format!("the Worker's policy refused it ({status} {code})")
                } else {
                    format!("the Worker's policy refused it ({status} {code}: {detail})")
                }
            }
        };
        Some(format!("github-write: writing direct: {why}"))
    }

    /// A short token for telemetry and tests.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotGithub => "not_github",
            Self::NoKey(_) => "no_key",
            Self::Control(_) => "control_marker",
            Self::Label(_) => "label",
            Self::Shape(_) => "shape",
            Self::Scope(_) => "write_scope",
            Self::Refused { .. } => "policy_refused",
        }
    }
}

/// What became of a write offered to the route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome<T> {
    /// The Worker wrote it (or replayed the write it already made).
    Done(T),
    /// Not routed: the caller makes the direct write, as before.
    Direct(Direct),
    /// Nothing certain was written and the dispatch credential must not be
    /// used instead. The caller exits [`EX_TEMPFAIL`]; running the same
    /// command again sends the same idempotency key.
    Retryable {
        retry_after_s: Option<u64>,
        detail: String,
        /// `false` for a throttle (nothing was written); `true` when the
        /// answer was lost, so the write may exist until a re-run replays it.
        may_have_landed: bool,
    },
    /// A rejected key, an idempotency conflict or an unreadable success.
    /// Never a fallback.
    Failed(String),
}

/// A comment the Worker posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commented {
    pub url: String,
    pub replayed: bool,
}

/// An issue the Worker filed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filed {
    pub number: u64,
    pub url: String,
    pub replayed: bool,
    /// Labels the Worker left off because the repository does not have them.
    pub dropped_labels: Vec<String>,
}

/// The Worker operation for a comment on an issue or a PR.
#[must_use]
pub fn comment_op(is_pr: bool) -> &'static str {
    if is_pr {
        "comment_pr"
    } else {
        "comment"
    }
}

/// The comment request and its idempotency key: one key per (repository,
/// number, operation, body, run), so a retry replays and a later run that
/// says the same thing is a new comment.
#[must_use]
pub fn comment_request(
    nwo: &str,
    number: u64,
    is_pr: bool,
    body: &str,
    scope: &str,
) -> (Value, String) {
    let op = comment_op(is_pr);
    let key = hashed(
        b"loom:write-worker-comment\0",
        &[
            &nwo.to_ascii_lowercase(),
            &number.to_string(),
            op,
            scope,
            body,
        ],
    );
    (
        serde_json::json!({
            "repo": nwo,
            "number": number,
            "body": body,
            "idempotency_key": key,
        }),
        key,
    )
}

/// The `create_issue` request and its idempotency key: one key per
/// (repository, title, body, labels), with no run in it. A filing deferred
/// to a later tick is re-sent by another run, and the same title and body
/// twice in the Worker's 24 hours is the same issue.
#[must_use]
pub fn issue_request(nwo: &str, title: &str, body: &str, labels: &[String]) -> (Value, String) {
    let key = hashed(
        b"loom:write-worker-create-issue\0",
        &[&nwo.to_ascii_lowercase(), title, body, &labels.join("\0")],
    );
    (
        serde_json::json!({
            "repo": nwo,
            "title": title,
            "body": body,
            "labels": labels,
            "idempotency_key": key,
        }),
        key,
    )
}

/// The run a write belongs to, for its idempotency key.
fn run_scope() -> String {
    std::env::var("LOOM_SWEEP_ID").unwrap_or_default()
}

/// Whether a comment may be offered to the Worker at all. `caller_body` is
/// what the caller wrote, before any footer the chokepoint adds; `sent` is
/// what would be sent.
///
/// # Errors
/// The [`Direct`] reason it stays direct.
pub fn comment_eligible(caller_body: &str, sent: &str) -> Result<(), Direct> {
    if let Some(family) = control_marker(caller_body) {
        return Err(Direct::Control(family));
    }
    if sent.trim().is_empty() {
        return Err(Direct::Shape("an empty body"));
    }
    if sent.chars().count() > WORKER_MAX_BODY_CHARS {
        return Err(Direct::Shape("the body's length"));
    }
    Ok(())
}

/// Whether a filing may be offered to the Worker. `labels` are the final
/// labels (after the `loom:triage` default).
///
/// # Errors
/// The [`Direct`] reason it stays direct.
pub fn issue_eligible(
    settings: &Settings,
    title: &str,
    body: &str,
    labels: &[String],
) -> Result<(), Direct> {
    // Read as the Worker reads a label: without regard to case or to the
    // spaces around the colon.
    if let Some(refused) = labels.iter().find(|l| {
        let name: String = l
            .to_ascii_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .concat();
        name.starts_with("loom:") && !settings.create_labels.contains(&name)
    }) {
        return Err(Direct::Label(refused.clone()));
    }
    if title.chars().count() > WORKER_MAX_TITLE_CHARS {
        return Err(Direct::Shape("the title's length"));
    }
    if body.chars().count() > WORKER_MAX_BODY_CHARS {
        return Err(Direct::Shape("the body's length"));
    }
    if labels.len() > WORKER_MAX_LABELS {
        return Err(Direct::Shape("the label count"));
    }
    Ok(())
}

/// Send `request` to `op`, waiting and re-sending the same request (so the
/// same idempotency key) as the module doc describes. `sleep` is the wait,
/// injected so tests do not.
pub fn send<T: Transport>(
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    op: &str,
    request: &Value,
) -> Outcome<Value> {
    // The bound covers the requests' own time too: a Worker that hangs to
    // its timeout is not asked again.
    let started = std::time::Instant::now();
    let mut waited = Duration::ZERO;
    let mut backoff = FIRST_BACKOFF;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let last = attempt >= MAX_ATTEMPTS;
        // What to do with an attempt that did not settle: wait and go round
        // again, or report it retryable.
        let mut again =
            |wait: Option<Duration>, detail: String, landed: bool| -> Option<Outcome<Value>> {
                match wait {
                    Some(wait) if !last && started.elapsed().max(waited) + wait <= MAX_WAIT => {
                        sleep(wait);
                        waited += wait;
                        None
                    }
                    _ => Some(Outcome::Retryable {
                        retry_after_s: wait.map(|w| w.as_secs()),
                        detail,
                        may_have_landed: landed,
                    }),
                }
            };
        let lost = |said: &dyn std::fmt::Display| {
            format!("{said}; the write may have landed, and a re-run replays it")
        };
        let answer = match broker.exchange(op, request) {
            Ok(answer) => answer,
            Err(e) => {
                let wait = backoff;
                backoff *= 2;
                match again(Some(wait), lost(&e), true) {
                    Some(done) => return done,
                    None => continue,
                }
            }
        };
        let said = refusal(answer.status, &answer.body);
        match answer.status {
            200..=299 => {
                return match serde_json::from_str::<Value>(&answer.body) {
                    Ok(value) => Outcome::Done(value),
                    Err(e) => Outcome::Failed(format!(
                        "github-write answered {} with an unreadable body ({e}); the write was \
                         made",
                        answer.status
                    )),
                }
            }
            429 => {
                let named = retry_after(&answer);
                // A spent daily cap names a reset, not a wait worth holding
                // a role for.
                let wait = named.filter(|_| error_code(&answer) != "quota_exceeded");
                let detail = match reset_at(&answer) {
                    Some(reset) => format!("{said}; until {reset}"),
                    None => said.to_string(),
                };
                match again(wait, detail, false) {
                    Some(Outcome::Retryable {
                        detail,
                        may_have_landed,
                        ..
                    }) => {
                        return Outcome::Retryable {
                            retry_after_s: named.map(|w| w.as_secs()),
                            detail,
                            may_have_landed,
                        }
                    }
                    Some(done) => return done,
                    None => continue,
                }
            }
            401 | 409 => return Outcome::Failed(said.to_string()),
            503 if error_code(&answer) == "not_configured" => return policy_refusal(&answer),
            408 | 500..=599 => {
                let wait = retry_after(&answer).unwrap_or(backoff);
                backoff *= 2;
                // The Worker's pacing store was unreachable before any
                // write: retryable like a throttle, and as certain.
                let unwritten = error_code(&answer) == "pacing_unavailable";
                let detail = if unwritten {
                    said.to_string()
                } else {
                    lost(&said)
                };
                match again(Some(wait), detail, !unwritten) {
                    Some(done) => return done,
                    None => continue,
                }
            }
            _ => return policy_refusal(&answer),
        }
    }
}

fn policy_refusal(answer: &Answer) -> Outcome<Value> {
    let body: Value = serde_json::from_str(&answer.body).unwrap_or(Value::Null);
    Outcome::Direct(Direct::Refused {
        status: answer.status,
        code: error_code(answer),
        detail: body
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

fn error_code(answer: &Answer) -> String {
    serde_json::from_str::<Value>(&answer.body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The wait an answer names: its `Retry-After` header, else a
/// `retry_after_s` / `retry_after` number in its body. At least one second.
fn retry_after(answer: &Answer) -> Option<Duration> {
    let body = || -> Option<u64> {
        let v: Value = serde_json::from_str(&answer.body).ok()?;
        ["retry_after_s", "retry_after"].iter().find_map(|k| {
            let field = v.get(*k)?;
            field
                .as_u64()
                .or_else(|| field.as_f64().map(|f| f.ceil().max(0.0) as u64))
        })
    };
    answer
        .retry_after_s
        .or_else(body)
        .map(|s| Duration::from_secs(s.max(1)))
}

fn reset_at(answer: &Answer) -> Option<String> {
    let v: Value = serde_json::from_str(&answer.body).ok()?;
    // A spent daily cap names `reset_at`; a held writer App, `hold_until`.
    match v.get("reset_at").or_else(|| v.get("hold_until"))? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Post an eligible comment through `broker`.
pub fn comment<T: Transport>(
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    number: u64,
    is_pr: bool,
    sent: &str,
    scope: &str,
) -> Outcome<Commented> {
    let (request, _key) = comment_request(nwo, number, is_pr, sent, scope);
    match send(broker, sleep, comment_op(is_pr), &request) {
        Outcome::Done(v) => match v.get("url").and_then(Value::as_str) {
            Some(url) if !url.is_empty() => Outcome::Done(Commented {
                url: url.to_owned(),
                replayed: v.get("replayed").and_then(Value::as_bool).unwrap_or(false),
            }),
            _ => Outcome::Failed(
                "github-write posted the comment but its answer names no url".to_owned(),
            ),
        },
        Outcome::Direct(why) => Outcome::Direct(why),
        Outcome::Retryable {
            retry_after_s,
            detail,
            may_have_landed,
        } => Outcome::Retryable {
            retry_after_s,
            detail,
            may_have_landed,
        },
        Outcome::Failed(why) => Outcome::Failed(why),
    }
}

/// File an eligible issue through `broker`.
pub fn create_issue<T: Transport>(
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    title: &str,
    body: &str,
    labels: &[String],
) -> Outcome<Filed> {
    let (request, _key) = issue_request(nwo, title, body, labels);
    match send(broker, sleep, "create_issue", &request) {
        Outcome::Done(v) => {
            let number = v.get("number").and_then(Value::as_u64);
            let url = v
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty());
            match (number, url) {
                (Some(number), Some(url)) => Outcome::Done(Filed {
                    number,
                    url: url.to_owned(),
                    replayed: v.get("replayed").and_then(Value::as_bool).unwrap_or(false),
                    dropped_labels: v
                        .get("dropped_labels")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                }),
                _ => Outcome::Failed(
                    "github-write filed the issue but its answer names no number and url; the \
                     issue exists, so look before re-filing"
                        .to_owned(),
                ),
            }
        }
        Outcome::Direct(why) => Outcome::Direct(why),
        Outcome::Retryable {
            retry_after_s,
            detail,
            may_have_landed,
        } => Outcome::Retryable {
            retry_after_s,
            detail,
            may_have_landed,
        },
        Outcome::Failed(why) => Outcome::Failed(why),
    }
}

/// The settings and broker for a write from `cwd`, or why it stays direct.
fn gate(cwd: &Path) -> Result<(Settings, Broker), Direct> {
    let settings = Settings::resolve(cwd);
    if !settings.enabled {
        return Err(Direct::Disabled);
    }
    if crate::forge_cmd::detect_forge(Some(cwd)) != crate::forge_cmd::ForgeType::GitHub {
        return Err(Direct::NotGithub);
    }
    let broker = Broker::resolve_from_env().map_err(Direct::NoKey)?;
    Ok((settings, broker))
}

/// The managed-repo and WRITE check every direct Loom write passes (#9548),
/// asked of the routed one too. Probed once per repository per TTL, so the
/// `forge` verbs, which vetted the target already, pay nothing more.
fn in_scope(cwd: &Path, nwo: &str) -> Result<(), Direct> {
    match crate::write_scope::may_write_from_at(cwd, Some(nwo), "forge_write_worker") {
        crate::write_scope::Verdict::Allow(_) => Ok(()),
        crate::write_scope::Verdict::Deny(why) => Err(Direct::Scope(why)),
    }
}

fn real_sleep(wait: Duration) {
    std::thread::sleep(wait);
}

/// Offer a comment made from `cwd` to the route. `caller_body` is what the
/// caller wrote and is what [`control_marker`] reads; `sent` is the body to
/// post.
#[must_use]
pub fn try_comment(
    cwd: &Path,
    nwo: &str,
    number: u64,
    is_pr: bool,
    caller_body: &str,
    sent: &str,
) -> Outcome<Commented> {
    let (_, broker) = match gate(cwd) {
        Ok(ready) => ready,
        Err(why) => return Outcome::Direct(why),
    };
    // Eligibility first: a control comment costs no probe and no request.
    if let Err(why) = comment_eligible(caller_body, sent).and_then(|()| in_scope(cwd, nwo)) {
        return Outcome::Direct(why);
    }
    offer_comment(&broker, &real_sleep, nwo, number, is_pr, caller_body, sent, &run_scope())
}

/// The whole decision for one comment once the route is on: eligibility
/// first, so a comment that must stay direct makes no request at all.
#[allow(clippy::too_many_arguments)]
pub fn offer_comment<T: Transport>(
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    number: u64,
    is_pr: bool,
    caller_body: &str,
    sent: &str,
    scope: &str,
) -> Outcome<Commented> {
    if let Err(why) = comment_eligible(caller_body, sent) {
        return Outcome::Direct(why);
    }
    comment(broker, sleep, nwo, number, is_pr, sent, scope)
}

/// The whole decision for one filing once the route is on.
pub fn offer_issue<T: Transport>(
    settings: &Settings,
    broker: &Broker<T>,
    sleep: &dyn Fn(Duration),
    nwo: &str,
    title: &str,
    body: &str,
    labels: &[String],
) -> Outcome<Filed> {
    if let Err(why) = issue_eligible(settings, title, body, labels) {
        return Outcome::Direct(why);
    }
    create_issue(broker, sleep, nwo, title, body, labels)
}

/// Offer a filing made from `cwd` to the route. `labels` are the final
/// labels.
#[must_use]
pub fn try_create_issue(
    cwd: &Path,
    nwo: &str,
    title: &str,
    body: &str,
    labels: &[String],
) -> Outcome<Filed> {
    let (settings, broker) = match gate(cwd) {
        Ok(ready) => ready,
        Err(why) => return Outcome::Direct(why),
    };
    if let Err(why) =
        issue_eligible(&settings, title, body, labels).and_then(|()| in_scope(cwd, nwo))
    {
        return Outcome::Direct(why);
    }
    offer_issue(&settings, &broker, &real_sleep, nwo, title, body, labels)
}

/// The stderr line for a write that is neither made nor to be made direct.
#[must_use]
pub fn retryable_message(what: &str, retry_after_s: Option<u64>, detail: &str) -> String {
    let when = retry_after_s.map_or_else(String::new, |s| format!(" in about {s}s"));
    format!(
        "github-write: {what} is not confirmed written and was not sent direct (the Worker paces \
         these writes): {detail}. Run the same command again{when}; it sends the same \
         idempotency key, so it cannot post twice."
    )
}

/// A `gh issue comment` / `gh pr comment` the agent front can offer to the
/// route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontComment {
    pub is_pr: bool,
    pub number: u64,
    /// `owner/repo` the argv names (`--repo`, or a URL target).
    pub repo: Option<String>,
    pub body: FrontBody,
}

/// Where a front comment's body comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontBody {
    Text(String),
    File(std::path::PathBuf),
}

/// Parse a `gh <issue|pr> comment` argv into a [`FrontComment`], or `None`
/// when it is anything else or any shape this does not reproduce exactly: an
/// edit or delete, an editor or browser, a body on stdin, a target named by
/// branch, an unknown flag, a host-qualified repository. `None` is the
/// direct path, untouched.
#[must_use]
pub fn parse_front_comment(args: &[String]) -> Option<FrontComment> {
    let is_pr = match (args.first()?.as_str(), args.get(1)?.as_str()) {
        ("issue", "comment") => false,
        ("pr", "comment") => true,
        _ => return None,
    };
    let (mut target, mut repo, mut body) = (None::<String>, None::<String>, None::<FrontBody>);
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| rest.next().cloned());
        match flag {
            "--body" | "-b" => {
                if body.replace(FrontBody::Text(value()?)).is_some() {
                    return None;
                }
            }
            "--body-file" | "-F" => {
                let path = value()?;
                if path == "-" || body.replace(FrontBody::File(path.into())).is_some() {
                    return None;
                }
            }
            "--repo" | "-R" => {
                if repo.replace(value()?).is_some() {
                    return None;
                }
            }
            _ if flag.starts_with('-') => return None,
            _ => {
                if target.replace(arg.clone()).is_some() {
                    return None;
                }
            }
        }
    }
    let target = target?;
    let number = if let Ok(n) = target.parse::<u64>() {
        n
    } else {
        // A URL names its own repository; only github.com, and only when no
        // `--repo` could disagree with it.
        let tail = target
            .strip_prefix("https://github.com/")
            .filter(|_| repo.is_none())?;
        let (slug, n) = crate::forge_comment::parse_issue_ref(tail)?;
        repo = slug;
        n
    };
    if let Some(r) = &repo {
        if !crate::forge_slug::valid_slug(r) {
            return None;
        }
    }
    Some(FrontComment {
        is_pr,
        number,
        repo,
        body: body?,
    })
}

#[cfg(test)]
#[path = "forge_write_worker_tests.rs"]
mod tests;
