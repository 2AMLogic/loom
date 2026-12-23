//! The fleet curation-write broker client (loom#14465; 2am#8390 / 2am#8397).
//!
//! In fleet mode `curation-complete` and `notify-cleared-blockers` — from
//! `loom-tools`, and from `loom-daemon` as well (#15254) — must not run
//! their label edits and comments on an ambient `gh` credential: the fleet
//! writer Apps hold no label or conversation scope, and the write-scope
//! probe would consult a reader that cannot answer for them. The operator
//! ruling of 2026-11-23 (`/fleet:decide` round 20261121-r19, r19-q339)
//! authorized exactly two purpose-built broker operations for these
//! workflows — `POST /v1/complete_curation` and
//! `POST /v1/notify_cleared_blocker` on the `github-write` broker, callable
//! by the `fleet-roles` caller profile only — and nothing else: no generic
//! label or comment grant.
//!
//! The operator ruling of 2026-12-06 (loom#14464, `/fleet:decide` round
//! 20261206-r27) adds one more purpose-built operation for the park and
//! decision workflows: `POST /v1/apply_marker_edit`
//! ([`Broker::apply_marker_edit`]), limited to park-record and decision
//! marker blocks in the body of an existing **issue** and to `loom:` labels
//! on it. A PR is refused (`pr_target_rejected`): the ruling's grant is for
//! existing issues, and the server is the authority on what the number is.
//! Loom composes the body itself and sends the whole edit; the server
//! verifies the caller, the repository, the target and the scope of the edit
//! before its first mutation, and applies the body before any label. A
//! resolution comment and a nested filing are not this operation and keep
//! their refusal.
//!
//! **Fail closed, no fallback** (the same contract
//! `forge.mergeQueue.statusCommand` holds, #12679): a transport failure, a
//! refusal, or an unreadable answer is an error; nothing here ever retries
//! as a local `gh` write. The server verifies the caller, the repository
//! (`curation-policy.json`, or `marker-edit-policy.json` for a marker edit)
//! and the target before its first mutation, so a refusal leaves nothing
//! written. The one error that may follow a write is a marker edit the
//! server could not finish; its answer names the steps it confirmed
//! ([`AppliedSteps`]), and the error carries them.
//!
//! # The error shape (2am#9336)
//!
//! Every non-2xx answer is `{error, detail, status, request_id}`: a 4xx
//! carries its reason in `detail`, and a 5xx keeps that for the operator's
//! log under `request_id`. A marker edit that failed after its first write
//! adds `applied`. [`BrokerError::Refused`] reads all three, so a refusal
//! reaches the person as the broker worded it.
//!
//! # Provisioning (the names the merge-queue status poster already uses)
//!
//! - URL: [`URL_ENV`] (`GITHUB_WRITE_BROKER_URL`), default
//!   <https://bot-issues.2amlogic.com>.
//! - Caller key: [`KEY_ENV`] (`FLEET_ROLES_GITHUB_WRITE_KEY`), else the first
//!   line of [`KEY_FILE_ENV`] ([`DEFAULT_KEY_FILE`]), which must be mode
//!   0600. The key travels only in the `Authorization` header — never in
//!   argv, a log line or an error.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

/// Where the broker answers, when the environment does not name it.
pub const DEFAULT_URL: &str = "https://bot-issues.2amlogic.com";

/// Environment override for the broker origin.
pub const URL_ENV: &str = "GITHUB_WRITE_BROKER_URL";

/// The `fleet-roles` caller key, when it is exported directly.
pub const KEY_ENV: &str = "FLEET_ROLES_GITHUB_WRITE_KEY";

/// Where [`KEY_ENV`] is not set: names the key file to read instead.
pub const KEY_FILE_ENV: &str = "FLEET_ROLES_GITHUB_WRITE_KEY_FILE";

/// The provisioned key file's default location
/// (`provision.sh apply --section fleetroleskey` writes it, 0600).
pub const DEFAULT_KEY_FILE: &str = "~/.config/2am/github-write-fleet-roles.key";

/// Bound on one broker call, matching the status poster's command timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One answer from the broker: its status, its body text, and the wait its
/// `Retry-After` header named in whole seconds, when it named one (#17593).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: String,
    pub retry_after_s: Option<u64>,
}

/// How one request reaches the broker. Injected so the request/response
/// contract is testable without a network.
pub trait Transport {
    /// `POST url` with `Authorization: Bearer <key>` and `body` as JSON.
    /// Returns the HTTP status and the response body text; `Err` is a
    /// transport-level failure (unreachable, timeout, malformed answer).
    fn post_json(&self, url: &str, key: &str, body: &str) -> Result<(u16, String), String>;

    /// [`Transport::post_json`] with the answer's `Retry-After` (#17593).
    /// A transport that cannot read headers keeps this default, which
    /// reports none.
    ///
    /// # Errors
    /// As [`Transport::post_json`].
    fn post_json_paced(&self, url: &str, key: &str, body: &str) -> Result<Answer, String> {
        self.post_json(url, key, body).map(|(status, body)| Answer {
            status,
            body,
            retry_after_s: None,
        })
    }
}

/// The production transport: `reqwest` on a private current-thread runtime,
/// no redirects (a redirect could carry the statement somewhere other than
/// the configured broker). Callers are synchronous CLI paths.
#[derive(Debug, Clone, Copy, Default)]
pub struct Reqwest;

impl Transport for Reqwest {
    fn post_json(&self, url: &str, key: &str, body: &str) -> Result<(u16, String), String> {
        self.post_json_paced(url, key, body)
            .map(|answer| (answer.status, answer.body))
    }

    fn post_json_paced(&self, url: &str, key: &str, body: &str) -> Result<Answer, String> {
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| format!("runtime: {e}"))?;
                    runtime.block_on(async move {
                        let client = reqwest::Client::builder()
                            .timeout(REQUEST_TIMEOUT)
                            .redirect(reqwest::redirect::Policy::none())
                            .build()
                            .map_err(|e| format!("client: {e}"))?;
                        let response = client
                            .post(url)
                            .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
                            .header(reqwest::header::CONTENT_TYPE, "application/json")
                            .body(body.to_owned())
                            .send()
                            .await
                            .map_err(|e| format!("send: {e}"))?;
                        let status = response.status().as_u16();
                        // Whole seconds only: an HTTP-date form is left to
                        // the body's own fields.
                        let retry_after_s = response
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.trim().parse::<u64>().ok());
                        let body = response.text().await.map_err(|e| format!("body: {e}"))?;
                        Ok(Answer {
                            status,
                            body,
                            retry_after_s,
                        })
                    })
                })
                .join()
                .map_err(|_| "transport thread panicked".to_string())?
        })
    }
}

/// A shared broker handle is a broker: the handlers hold `&Broker<T>`.
impl<T: Transport> Transport for &T {
    fn post_json(&self, url: &str, key: &str, body: &str) -> Result<(u16, String), String> {
        (**self).post_json(url, key, body)
    }

    fn post_json_paced(&self, url: &str, key: &str, body: &str) -> Result<Answer, String> {
        (**self).post_json_paced(url, key, body)
    }
}

/// Why a broker call did not produce its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerError {
    /// The broker could not be reached or its answer was transport-level
    /// unusable. Nothing was written.
    Transport(String),
    /// The broker refused or failed (any non-2xx): `code` is its `error`
    /// field. A 4xx carries its reason in `detail`; a 5xx keeps that for the
    /// operator's log and names it by `request_id` instead. `applied` is
    /// what a marker edit confirmed on the issue before it failed — the one
    /// answer after which something was written.
    Refused {
        status: u16,
        code: String,
        detail: String,
        request_id: Option<String>,
        applied: Option<Box<AppliedSteps>>,
    },
    /// A 2xx whose body is not the documented shape.
    Unreadable(String),
}

/// What a marker edit confirmed on the issue before it failed: the broker's
/// `applied` on a `502` after its first write, or on a `409` after one.
/// `body` is `true` only once the broker observed the requested body in
/// place — `false` when none was requested or none was confirmed — and the
/// label lists name only the writes it knows succeeded.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct AppliedSteps {
    #[serde(default)]
    pub body: bool,
    #[serde(default)]
    pub labels_added: Vec<String>,
    #[serde(default)]
    pub labels_removed: Vec<String>,
}

impl AppliedSteps {
    /// Whether the broker confirmed any write at all.
    #[must_use]
    pub fn any(&self) -> bool {
        self.body || !self.labels_added.is_empty() || !self.labels_removed.is_empty()
    }
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(why) => write!(f, "fleet broker unreachable: {why}"),
            Self::Refused {
                status,
                code,
                detail,
                request_id,
                applied,
            } => {
                write!(f, "fleet broker refused ({status} {code})")?;
                if detail.is_empty() {
                    if let Some(id) = request_id {
                        write!(
                            f,
                            "; the broker kept its reason for its log, under request_id {id}"
                        )?;
                    }
                } else {
                    write!(f, ": {detail}")?;
                }
                if let Some(a) = applied.as_ref().filter(|a| a.any()) {
                    write!(
                        f,
                        "; confirmed on the issue before the failure: body {}, labels added \
                         [{}], labels removed [{}]; re-run the command to finish the edit",
                        if a.body { "written" } else { "not confirmed" },
                        a.labels_added.join(","),
                        a.labels_removed.join(","),
                    )?;
                }
                Ok(())
            }
            Self::Unreadable(why) => write!(f, "fleet broker answer unreadable: {why}"),
        }
    }
}

impl BrokerError {
    /// What a marker edit confirmed on the issue before it failed, when the
    /// broker reported any step. `None` for every other outcome, and for a
    /// failure that confirmed no write.
    #[must_use]
    pub fn applied(&self) -> Option<&AppliedSteps> {
        match self {
            Self::Refused { applied, .. } => applied.as_deref(),
            _ => None,
        }
    }
}

impl std::error::Error for BrokerError {}

/// The `complete_curation` outcome, read back by the broker from GitHub.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CompleteCuration {
    pub number: i64,
    pub points: String,
    #[serde(default)]
    pub previous_points: Vec<String>,
    #[serde(default)]
    pub curated: bool,
    #[serde(default)]
    pub changed: bool,
    #[serde(default)]
    pub replayed: bool,
}

/// The `notify_cleared_blocker` outcome.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct NotifyCleared {
    pub number: i64,
    pub closed: i64,
    #[serde(default)]
    pub unblocked: bool,
    /// Older brokers confirm only `unblocked`, without a destination or delta.
    #[serde(default)]
    pub unpark: Option<NotifyUnpark>,
    #[serde(default)]
    pub comment: Option<CommentRef>,
    #[serde(default)]
    pub replayed: bool,
}

/// The broker's confirmed destination and changes for this unpark.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct NotifyUnpark {
    pub destination: UnparkDestination,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// The stage an unpark leaves on the dependent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UnparkDestination {
    #[serde(rename = "loom:triage")]
    Triage,
    #[serde(rename = "loom:curated")]
    Curated,
}

/// The one marker comment the op guarantees (existing or freshly posted).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CommentRef {
    pub id: i64,
    pub url: String,
}

/// The `apply_marker_edit` outcome (loom#14464), read back by the broker
/// from GitHub after the edit: what the issue now carries, not what was
/// asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct MarkerEdit {
    pub number: i64,
    #[serde(default)]
    pub body_changed: bool,
    #[serde(default)]
    pub labels_added: Vec<String>,
    #[serde(default)]
    pub labels_removed: Vec<String>,
    #[serde(default)]
    pub replayed: bool,
}

/// A broker handle: where it answers and with whose key. Cloned only to
/// hand the same handle to more than one handler; never printed (the key
/// travels only in the `Authorization` header).
#[derive(Clone)]
pub struct Broker<T: Transport = Reqwest> {
    url: String,
    key: String,
    transport: T,
}

impl Broker<Reqwest> {
    /// Resolve the broker from the environment: the URL override, then the
    /// caller key by env or key file. `Err` is the actionable refusal text;
    /// resolving never touches the network, so a missing key fails before
    /// any forge read.
    ///
    /// # Errors
    /// The key is absent, empty, malformed, or its file is not 0600.
    pub fn resolve_from_env() -> Result<Self, String> {
        let url = match std::env::var(URL_ENV) {
            Ok(u) if !u.trim().is_empty() => u.trim().trim_end_matches('/').to_owned(),
            _ => DEFAULT_URL.to_owned(),
        };
        let key = resolve_key(
            std::env::var(KEY_ENV).ok().as_deref(),
            std::env::var(KEY_FILE_ENV).ok().as_deref(),
        )?;
        Ok(Self {
            url,
            key,
            transport: Reqwest,
        })
    }
}

impl<T: Transport> Broker<T> {
    /// Build a broker over an injected transport (tests, probes).
    #[must_use]
    pub fn with_transport(url: impl Into<String>, key: impl Into<String>, transport: T) -> Self {
        Self {
            url: url.into(),
            key: key.into(),
            transport,
        }
    }

    /// Complete curation on the admitted issue: the broker removes every
    /// stale `points:*` label, adds `points:N` and `loom:curated`, and reads
    /// the result back. A retry with the same arguments replays or finishes
    /// the cleanup; a refused or unreachable broker is an error, never a
    /// local label write.
    ///
    /// # Errors
    /// See [`BrokerError`]; nothing was written on any error path.
    pub fn complete_curation(
        &self,
        repo: &str,
        number: u32,
        points: u32,
    ) -> Result<CompleteCuration, BrokerError> {
        let (request, _replay_key) = curation_request(repo, number, points);
        self.call("complete_curation", &request).and_then(|v| {
            serde_json::from_value(v).map_err(|e| BrokerError::Unreadable(e.to_string()))
        })
    }

    /// Notify one dependent of one just-closed blocker: the broker verifies
    /// the trigger and the citation, performs the eligible issue's unpark
    /// first, and posts the one marker comment deduplicated by loom's own
    /// `<!-- loom:blocker-cleared:#N -->` marker — so a comment posted
    /// locally and one posted here suppress each other.
    ///
    /// The request is unchanged by #17441 and names no destination: the
    /// broker reads the dependent's own labels and routes the unpark by the
    /// local route's rule — `loom:blocked` goes, and exactly one stage label
    /// remains. `loom:triage` stays (a `loom:curated` beside it is removed),
    /// so a park that preceded a finished curation pass returns to Curator;
    /// with no `loom:triage`, `loom:curated` is restored.
    ///
    /// # Errors
    /// See [`BrokerError`]; an unreadable response may follow a write.
    pub fn notify_cleared_blocker(
        &self,
        repo: &str,
        number: i64,
        closed: i64,
    ) -> Result<NotifyCleared, BrokerError> {
        let (request, _replay_key) = notify_request(repo, number, closed);
        self.call("notify_cleared_blocker", &request).and_then(|v| {
            let outcome: NotifyCleared =
                serde_json::from_value(v).map_err(|e| BrokerError::Unreadable(e.to_string()))?;
            if (outcome.number, outcome.closed) != (number, closed) {
                return Err(BrokerError::Unreadable(
                    "notification outcome does not match the dependent and blocker".to_owned(),
                ));
            }
            Ok(outcome)
        })
    }

    /// Apply one park or decision edit to an existing issue (loom#14464):
    /// `body` replaces the body when `Some`, then the labels in `add` are
    /// added and those in `remove` dropped. The broker verifies — before its
    /// first mutation — that the number is an issue (a PR is refused), that
    /// the body change touches only park-record and decision marker blocks,
    /// that every label is a `loom:` label the repository already carries,
    /// and answers with what it read back. A refused or unreachable broker
    /// is an error, never a local `gh` write.
    ///
    /// # Errors
    /// See [`BrokerError`]; an answer about another number is `Unreadable`.
    /// A failed edit that [`AppliedSteps`] accompanies wrote those steps.
    pub fn apply_marker_edit(
        &self,
        repo: &str,
        number: u64,
        body: Option<&str>,
        add: &[String],
        remove: &[String],
    ) -> Result<MarkerEdit, BrokerError> {
        let (request, _replay_key) = marker_edit_request(repo, number, body, add, remove);
        let outcome: MarkerEdit = self.call(MARKER_EDIT_OP, &request).and_then(|v| {
            serde_json::from_value(v).map_err(|e| BrokerError::Unreadable(e.to_string()))
        })?;
        if outcome.number != i64::try_from(number).unwrap_or(i64::MAX) {
            return Err(BrokerError::Unreadable(format!(
                "the answer is about issue {}",
                outcome.number
            )));
        }
        Ok(outcome)
    }

    fn call(&self, op: &str, request: &Value) -> Result<Value, BrokerError> {
        let url = format!("{}/v1/{op}", self.url.trim_end_matches('/'));
        let (status, text) = self
            .transport
            .post_json(&url, &self.key, &request.to_string())
            .map_err(BrokerError::Transport)?;
        if (200..300).contains(&status) {
            serde_json::from_str(&text).map_err(|e| BrokerError::Unreadable(e.to_string()))
        } else {
            Err(refusal(status, &text))
        }
    }

    /// One exchange for a caller that reads the answer itself (#17593): the
    /// status, the body and the `Retry-After` the broker named. A non-2xx is
    /// an [`Answer`], not an error, so the caller can tell a throttle from a
    /// policy refusal; [`refusal`] words it. Nothing here retries.
    ///
    /// # Errors
    /// [`BrokerError::Transport`] when the broker could not be reached.
    pub fn exchange(&self, op: &str, request: &Value) -> Result<Answer, BrokerError> {
        let url = format!("{}/v1/{op}", self.url.trim_end_matches('/'));
        self.transport
            .post_json_paced(&url, &self.key, &request.to_string())
            .map_err(BrokerError::Transport)
    }
}

/// The broker's one error shape (2am#9336) as a [`BrokerError::Refused`]:
/// `{error, detail, status, request_id}`, plus `applied` on a marker edit
/// that failed after a write. A 4xx carries `detail`; a 5xx leaves it out
/// and keeps it for the log. An answer that is not JSON, or names no
/// `error`, is still a refusal at its status.
#[must_use]
pub fn refusal(status: u16, text: &str) -> BrokerError {
    let body: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let field = |name: &str| {
        body.get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    BrokerError::Refused {
        status,
        code: field("error").unwrap_or_else(|| "unknown".to_owned()),
        detail: field("detail").unwrap_or_default(),
        request_id: field("request_id"),
        applied: body
            .get("applied")
            .and_then(|a| serde_json::from_value::<Box<AppliedSteps>>(a.clone()).ok()),
    }
}

/// The `complete_curation` request and its stable idempotency key. The key
/// names the points value: a re-estimate is a new call (the broker's record
/// is payload-hashed), while a retry of the same projection replays or
/// finishes a partial cleanup.
#[must_use]
pub fn curation_request(repo: &str, number: u32, points: u32) -> (Value, String) {
    let repo = repo.to_ascii_lowercase();
    let key =
        hashed(b"loom:curation-complete\0", &[&repo, &number.to_string(), &points.to_string()]);
    (
        serde_json::json!({
            "repo": repo,
            "number": number,
            "points": points.to_string(),
            "idempotency_key": key,
        }),
        key,
    )
}

/// The `notify_cleared_blocker` request and its stable idempotency key: one
/// key per (dependent, closed) pair, so a retried notification replays
/// instead of double-posting. The scoped operation's shape (#14465); the
/// unpark's destination is not part of it, because the broker derives that
/// from the dependent's own labels (#17441).
#[must_use]
pub fn notify_request(repo: &str, number: i64, closed: i64) -> (Value, String) {
    let repo = repo.to_ascii_lowercase();
    let key = hashed(
        b"loom:notify-cleared-blocker\0",
        &[&repo, &number.to_string(), &closed.to_string()],
    );
    (
        serde_json::json!({
            "repo": repo,
            "number": number,
            "closed": closed,
            "idempotency_key": key,
        }),
        key,
    )
}

pub(crate) fn hashed(domain: &[u8], parts: &[&str]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(domain);
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

/// The broker operation that applies a park or decision edit (loom#14464).
pub const MARKER_EDIT_OP: &str = "apply_marker_edit";

/// The `apply_marker_edit` request and its stable idempotency key (loom#14464).
/// The key names the whole intended edit — repository, number, body and both
/// label lists — so a re-send of one edit replays its recorded result, and an
/// edit that composes a different body (a park carries its own timestamp) is
/// a new call. `body` is `null` when the edit leaves the body alone.
#[must_use]
pub fn marker_edit_request(
    repo: &str,
    number: u64,
    body: Option<&str>,
    add: &[String],
    remove: &[String],
) -> (Value, String) {
    let repo = repo.to_ascii_lowercase();
    let number_key = number.to_string();
    // A label may contain a comma; nothing may contain NUL, the separator
    // `hashed` already uses between parts.
    let (added, removed) = (add.join("\0"), remove.join("\0"));
    let key = hashed(
        b"loom:apply-marker-edit\0",
        &[&repo, &number_key, body.unwrap_or(""), &added, &removed],
    );
    (
        serde_json::json!({
            "repo": repo,
            "number": number,
            "body": body,
            "add_labels": add,
            "remove_labels": remove,
            "idempotency_key": key,
        }),
        key,
    )
}

/// The caller key: the env value when it is non-blank, else the first line
/// of the key file (mode 0600). Mirrors `post-merge-status.py` (2am#5102),
/// the other consumer of the `fleet-roles` key, so one provisioning section
/// serves both.
fn resolve_key(env_key: Option<&str>, key_file_env: Option<&str>) -> Result<String, String> {
    if let Some(key) = env_key.map(str::trim).filter(|k| !k.is_empty()) {
        return check_key_chars(key);
    }
    let raw = key_file_env
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_home(DEFAULT_KEY_FILE));
    let missing = || {
        format!(
            "no fleet-roles caller key: set {KEY_ENV} or provide {} (0600); \
             provision.sh apply --section fleetroleskey pulls this host's own key",
            raw.display()
        )
    };
    let meta = std::fs::metadata(&raw).map_err(|_| missing())?;
    if std::os::unix::fs::MetadataExt::mode(&meta) & 0o777 != 0o600 {
        return Err(format!("{} must be mode 0600", raw.display()));
    }
    let first = std::fs::read_to_string(&raw)
        .map_err(|_| missing())?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if first.is_empty() {
        return Err(format!("{} is empty", raw.display()));
    }
    check_key_chars(&first)
}

/// A key with whitespace or a control character would make the HTTP layer
/// raise with the key in its message. Refuse without naming it.
fn check_key_chars(key: &str) -> Result<String, String> {
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{KEY_ENV} contains whitespace or control characters"));
    }
    Ok(key.to_owned())
}

/// Prefix-only `~/` expansion for the default key file: a bare `~` stays
/// literal (issue #15372 — delegates to the shared
/// [`crate::fs_util::expand_tilde_with_home`] for the `~/` form only).
fn expand_home(path: &str) -> PathBuf {
    if !path.starts_with("~/") {
        return PathBuf::from(path);
    }
    crate::fs_util::expand_tilde_with_home(path, dirs::home_dir().as_deref())
}

#[cfg(test)]
mod tests;
