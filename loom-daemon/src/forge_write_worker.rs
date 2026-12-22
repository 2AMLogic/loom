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
//! | an ordinary filing with only priority labels in the Loom namespace | `create_issue` |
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
//! - **A transport failure, timeout or server error** can follow a write.
//!   Retry on the same broker handle and key. Only a successful response
//!   can subsequently confirm the write. An unresolved attempt requires
//!   reconciliation, even if a later request was refused before writing.
//! - **Recognized pre-write policy refusals** allow a direct fallback only
//!   when every attempt is known to be unwritten. Authentication failures,
//!   conflicts and unknown responses never trigger a direct write.
//!
//! # Idempotency and handoff
//!
//! The content key is stable across sweeps. Replay is scoped to the Worker
//! caller and expires after 24 hours. Each new submission first checks GitHub
//! for a matching write by the Worker App, across callers. Exit 75 defers only an unwritten
//! request. A possible write exits 1 with reconciliation instructions, so a
//! replacement host cannot mistake it for a deferred write.
//!
//! # Proposal authorship
//!
//! Intake and proposal filings need a trusted issue author for promotion.
//! Enabling additional Worker labels does not confer that provenance.
//!
//! # Off by default
//!
//! [`ENABLED_KEY`] (`forge.writeWorker.enabled`, default `false`) turns the
//! route on; [`ENV_OVERRIDE`] overrides it either way for one process tree.
//! With the route off nothing here reads a key or opens a connection. With
//! it on and no caller key on the host, writes stay direct and say so.

mod reconcile;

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

/// `EX_TEMPFAIL`: every attempt was refused before writing and the command may be
/// run again (`create-issue.sh`'s "deferred" code, the front's shed code).
pub const EX_TEMPFAIL: i32 = 75;

/// The longest one call spends before its last request, over all its
/// requests and waits.
pub const MAX_WAIT: Duration = Duration::from_secs(45);

/// Requests one call sends at most.
const MAX_ATTEMPTS: u32 = 4;

const LOOM_PREFIX: &str = concat!("loom", ":");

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
    // Champion consumes the leading release clause, including courtesy
    // prefixes and the bare imperative variants in champion-pr-merge.md.
    // Routing may conservatively keep quoted or ambiguous phrases direct.
    static RELEASE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?imx)
            (?:\b|please\s*,?\s*)
            (?:
                (?:clear|clearing|cleared|lift|lifting|lifted|override|overriding)
                (?:\s+(?:(?:this|the)\s+)?hold\b|\s*[:,.?!—-]|\s*$)
              | merge\s+(?:it\s+)?anyway\b
              | ok\s+to\s+merge\b
              | proceed\s+with\s+(?:the\s+)?merge\b
            )",
        )
        .expect("static release vocabulary")
    });
    if RELEASE.is_match(body) {
        return true;
    }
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
        .strip_prefix(LOOM_PREFIX)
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
    let loom = body.match_indices(LOOM_PREFIX).any(|(at, _)| {
        let rest = &body[at + LOOM_PREFIX.len()..];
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
    /// The Worker cannot establish the proposal author expected at promotion.
    ProposalAuthor(String),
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
            Self::ProposalAuthor(source) => {
                format!("{source} needs a trusted proposal author for promotion")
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
            Self::ProposalAuthor(_) => "proposal_author",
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
    /// Each attempt was refused before writing. The caller may defer to a later tick.
    Retryable {
        retry_after_s: Option<u64>,
        detail: String,
    },
    /// At least one attempt may have written. Require reconciliation on GitHub
    /// before resubmission, including by a replacement sweep or caller.
    MayExist(String),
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

/// A replacement sweep sends the same content key. Worker replay records
/// are scoped to the authenticated caller, so only in-call retries rely on them.
#[must_use]
pub fn comment_request(nwo: &str, number: u64, is_pr: bool, body: &str) -> (Value, String) {
    let op = comment_op(is_pr);
    let key = hashed(
        b"loom:write-worker-comment\0",
        &[&nwo.to_ascii_lowercase(), &number.to_string(), op, body],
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
    for label in labels {
        let name: String = label
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if !name.starts_with(LOOM_PREFIX) {
            continue;
        }
        if !settings.create_labels.contains(&name) {
            return Err(Direct::Label(label.clone()));
        }
        // Only the ordinary priority labels are independent of the proposal
        // lifecycle. A broader Worker label policy cannot supply authorship.
        if !DEFAULT_CREATE_LABELS.contains(&name.as_str()) {
            return Err(Direct::ProposalAuthor(format!("a filing with {label}")));
        }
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
    let started = std::time::Instant::now();
    let mut waited = Duration::ZERO;
    let mut backoff = FIRST_BACKOFF;
    let mut uncertain = false;
    let reconcile = |detail: String| {
        let key = request["idempotency_key"].as_str().unwrap_or_default();
        let repo = request["repo"].as_str().unwrap_or_default();
        Outcome::MayExist(format!(
            "{detail}. The write may already exist. Reconcile {op} on {repo} with Worker marker key {key} before resubmitting on any host."
        ))
    };

    for attempt in 1..=MAX_ATTEMPTS {
        let (delay, retry_after, detail) = match broker.exchange(op, request) {
            Err(e) => {
                uncertain = true;
                (Some(backoff), Some(backoff), e.to_string())
            }
            Ok(answer) => {
                let code = error_code(&answer);
                let detail = refusal(answer.status, &answer.body).to_string();
                match answer.status {
                    200..=299 => {
                        return match serde_json::from_str(&answer.body) {
                            Ok(value) => Outcome::Done(value),
                            Err(e) => reconcile(format!("unreadable success response ({e})")),
                        }
                    }
                    429 => {
                        let named = retry_after(&answer);
                        let delay = named.filter(|_| code != "quota_exceeded");
                        let detail = reset_at(&answer)
                            .map_or(detail.clone(), |r| format!("{detail}; until {r}"));
                        (delay, named, detail)
                    }
                    _ if pre_write_refusal(answer.status, &code) => {
                        return if uncertain {
                            reconcile(detail)
                        } else {
                            policy_refusal(&answer)
                        }
                    }
                    408 | 500..=599 => {
                        uncertain |= !(answer.status == 503 && code == "pacing_unavailable");
                        let wait = retry_after(&answer).unwrap_or(backoff);
                        (Some(wait), Some(wait), detail)
                    }
                    401 | 409 if !uncertain => return Outcome::Failed(detail),
                    // Unknown responses do not establish whether GitHub received the write.
                    _ => return reconcile(detail),
                }
            }
        };
        // Compare with the remaining budget so even a maximal Retry-After fits.
        let remaining = MAX_WAIT.saturating_sub(started.elapsed().max(waited));
        if let Some(wait) = delay.filter(|w| *w <= remaining && attempt < MAX_ATTEMPTS) {
            sleep(wait);
            waited += wait;
            backoff *= 2;
        } else if uncertain {
            return reconcile(detail);
        } else {
            return Outcome::Retryable {
                retry_after_s: retry_after.map(|w| w.as_secs()),
                detail,
            };
        }
    }
    unreachable!("the last attempt always returns")
}

/// Only protocol-defined refusals before the GitHub write permit a direct fallback.
fn pre_write_refusal(status: u16, code: &str) -> bool {
    matches!(
        (status, code),
        (400, "pr_target_rejected" | "not_a_pull_request" | "bad_request")
            | (
                403,
                "repo_not_allowed"
                    | "owner_not_allowed"
                    | "repo_not_installed"
                    | "private_repo_scope"
                    | "label_refused"
                    | "op_not_allowed"
                    | "control_comment_refused"
            )
            | (404, "unknown_op" | "pr_not_found")
            | (503, "not_configured")
    )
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

/// Check for an existing GitHub write before entering this caller's Worker replay scope.
fn submit(cwd: &Path, broker: &Broker, op: &str, request: &Value) -> Outcome<Value> {
    match reconcile::existing(cwd, op, request) {
        Ok(Some(found)) => Outcome::Done(found),
        Ok(None) => send(broker, &std::thread::sleep, op, request),
        Err(detail) => Outcome::MayExist(detail),
    }
}

fn comment_result(result: Outcome<Value>) -> Outcome<Commented> {
    match result {
        Outcome::Done(v) => match v.get("url").and_then(Value::as_str) {
            Some(url) if !url.is_empty() => Outcome::Done(Commented {
                url: url.to_owned(),
                replayed: v.get("replayed").and_then(Value::as_bool).unwrap_or(false),
            }),
            _ => Outcome::MayExist(
                "github-write posted the comment but its answer names no url; reconcile the comment before resubmitting".to_owned(),
            ),
        },
        Outcome::Direct(why) => Outcome::Direct(why),
        Outcome::Retryable {
            retry_after_s,
            detail,
        } => Outcome::Retryable {
            retry_after_s,
            detail,
        },
        Outcome::MayExist(why) => Outcome::MayExist(why),
        Outcome::Failed(why) => Outcome::Failed(why),
    }
}

fn issue_result(result: Outcome<Value>) -> Outcome<Filed> {
    match result {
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
                _ => Outcome::MayExist(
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
        } => Outcome::Retryable {
            retry_after_s,
            detail,
        },
        Outcome::MayExist(why) => Outcome::MayExist(why),
        Outcome::Failed(why) => Outcome::Failed(why),
    }
}

/// The settings and broker for a write from `cwd`, or why it stays direct.
fn gate(cwd: &Path, nwo: &str) -> Result<(Settings, Broker), Direct> {
    let settings = Settings::resolve(cwd);
    if !settings.enabled {
        return Err(Direct::Disabled);
    }
    if crate::forge_cmd::detect_forge(Some(cwd)) != crate::forge_cmd::ForgeType::GitHub {
        return Err(Direct::NotGithub);
    }
    // The permission probe and the Worker must name the same host. A forge
    // type or an owner/repo alone cannot distinguish Enterprise from github.com.
    let host = std::env::var_os("GH_HOST");
    if host.is_some_and(|h| {
        !h.is_empty()
            && !h
                .to_str()
                .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    }) || std::env::var_os("GH_REPO")
        .is_some_and(|r| !r.is_empty() && !r.to_str().is_some_and(crate::forge_slug::valid_slug))
    {
        return Err(Direct::NotGithub);
    }
    let origin = crate::git_utils::origin_url_bounded(cwd, Duration::from_secs(5))
        .and_then(|url| crate::forge_slug::github_slug_from_url(&url, "github.com"));
    // Check both the effective Git URL (including insteadOf) and gh's remote
    // selection (including set-default). Leave ambiguous checkouts to gh.
    let target = crate::agent_gh::git_remote_config(cwd)
        .and_then(|config| crate::agent_gh::implicit_repo(&config));
    if !origin
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case(nwo))
        || !target
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(nwo))
    {
        return Err(Direct::Scope(
            "could not bind the target to the checkout's github.com repository".into(),
        ));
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
    let (_, broker) = match gate(cwd, nwo) {
        Ok(ready) => ready,
        Err(why) => return Outcome::Direct(why),
    };
    // Eligibility first: a control comment costs no probe and no request.
    if let Err(why) = comment_eligible(caller_body, sent).and_then(|()| in_scope(cwd, nwo)) {
        return Outcome::Direct(why);
    }
    let (request, _) = comment_request(nwo, number, is_pr, sent);
    comment_result(submit(cwd, &broker, comment_op(is_pr), &request))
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
    let (settings, broker) = match gate(cwd, nwo) {
        Ok(ready) => ready,
        Err(why) => return Outcome::Direct(why),
    };
    // The proposal-generating roles also need their authorship when a caller
    // supplies only priority labels. Labels cannot attest who filed the issue.
    let role = std::env::var("LOOM_ROLE").ok();
    if let Some(role @ ("architect" | "hermit" | "auditor")) = role
        .as_deref()
        .and_then(crate::runtime_admission::canonical_role)
    {
        return Outcome::Direct(Direct::ProposalAuthor(format!("a filing by {role}")));
    }
    if let Err(why) =
        issue_eligible(&settings, title, body, labels).and_then(|()| in_scope(cwd, nwo))
    {
        return Outcome::Direct(why);
    }
    let (request, _) = issue_request(nwo, title, body, labels);
    issue_result(submit(cwd, &broker, "create_issue", &request))
}

/// The stderr line for a write that is neither made nor to be made direct.
#[must_use]
pub fn retryable_message(what: &str, retry_after_s: Option<u64>, detail: &str) -> String {
    let when = retry_after_s.map_or_else(String::new, |s| format!(" in about {s}s"));
    format!(
        "github-write: {what} was refused before writing and was not sent direct (the Worker paces \
         these writes): {detail}. Run the same command again{when}; it sends the same idempotency key."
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
    let number = if target.bytes().all(|b| b.is_ascii_digit()) {
        target.parse::<u64>().ok()?
    } else {
        // A URL names its own repository; only github.com, and only when no
        // `--repo` could disagree with it.
        let tail = target
            .strip_prefix("https://github.com/")
            .filter(|_| repo.is_none())?;
        let (slug, resource) = tail.rsplit_once(if is_pr { "/pull/" } else { "/issues/" })?;
        repo = Some(slug.to_string());
        if !resource.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        resource.parse().ok()?
    };
    if number == 0 {
        return None;
    }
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
