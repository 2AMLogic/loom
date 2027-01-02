//! The mirror's HTTP client: typed answers, the watermark verdict, and a
//! blocking bridge for the synchronous worklist fetch.
//!
//! Every request is a `GET` with `Authorization: Bearer <key>`, a bounded
//! timeout and **redirects disabled** (a redirect would re-send the key
//! somewhere the operator did not configure). The key never appears in a URL,
//! an error or a log line.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::Active;
use crate::http_bridge::{self, classify_reqwest_error, BridgeError};

/// One request's deadline for the client itself; the worklist fetch asks for
/// its own, longer one.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a mirror request did not produce an answer. Never carries the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorError {
    /// Connect, TLS, timeout or body read.
    Transport(String),
    /// `401` / `403`: the key is wrong or not scoped to the mirror.
    Auth(u16),
    /// Any other non-2xx.
    Status(u16),
    /// A 2xx whose body is not the expected shape.
    Malformed(String),
}

impl std::fmt::Display for MirrorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {e}"),
            Self::Auth(s) => write!(f, "refused the key (HTTP {s})"),
            Self::Status(s) => write!(f, "HTTP {s}"),
            Self::Malformed(e) => write!(f, "malformed answer: {e}"),
        }
    }
}

/// The freshness watermark the mirror stamps on every repo it reports: an
/// entry of the worklist, or a repo of a `/v1/changes` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Watermark {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub known: bool,
    #[serde(default)]
    pub last_event_at: Option<String>,
    #[serde(default)]
    pub last_reconciled_at: Option<String>,
    #[serde(default)]
    pub latest_seq: u64,
    #[serde(default)]
    pub served_at: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub gone: Option<String>,
}

/// How well the watermark vouches for one repo. Discovery accepts fresh or
/// stale rows when the repo's status is `ok`. Separately, the tick counts
/// every worklist repo with missing or over-age event/reconcile evidence in
/// `loom.discovery.stale_repos`, including repos with unknown freshness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Within the bound.
    Fresh,
    /// Known, reconciled, but its newest evidence is older than the bound
    /// (or the answer itself is older than the bound by our clock).
    Stale,
    /// The mirror cannot vouch for the repo at all: never heard of it, it
    /// moved or was deleted, it has never completed a reconcile (its holdings
    /// may be only what webhooks happened to name), or the answer names a
    /// different repo (or names none).
    Unknown,
}

fn parse_time(raw: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

impl Watermark {
    /// The discovery verdict for an answer about `repo` (lowercase
    /// `owner/name`) at this watermark, against `bound`, at local time `now`.
    ///
    /// Fresh needs all of: the mirror knows the repo, it has not moved, it has
    /// completed at least one reconcile (the backfill that makes its listing
    /// whole), and the newest of `last_event_at` / `last_reconciled_at` is
    /// within `bound` of `served_at`. The answer's own `served_at` must also
    /// be within `bound` of `now`, so a replayed or long-delayed answer, or a
    /// skewed clock, reads stale rather than fresh. `bound` never turns a
    /// vouched repo into [`Freshness::Unknown`].
    #[must_use]
    pub fn freshness(&self, repo: &str, bound: Duration, now: DateTime<Utc>) -> Freshness {
        let named = self.repo.as_deref().map(str::to_ascii_lowercase);
        if !self.known || self.gone.is_some() || named.as_deref() != Some(repo) {
            return Freshness::Unknown;
        }
        let Some(reconciled) = parse_time(self.last_reconciled_at.as_deref()) else {
            return Freshness::Unknown;
        };
        let Some(served) = parse_time(self.served_at.as_deref()) else {
            return Freshness::Stale;
        };
        let bound = chrono::Duration::from_std(bound).unwrap_or(chrono::Duration::MAX);
        if (now - served).abs() > bound {
            return Freshness::Stale;
        }
        let newest =
            parse_time(self.last_event_at.as_deref()).map_or(reconciled, |e| e.max(reconciled));
        if served - newest > bound {
            Freshness::Stale
        } else {
            Freshness::Fresh
        }
    }
}

/// One issue or PR as the mirror holds it: an `items[]` entry of a repo in the
/// worklist (`/v1/mirror/worklist`). Fields the mirror has not learned yet
/// are absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct MirrorItem {
    pub number: u64,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "crate::forge_listing::present_body")]
    pub body: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub author_association: Option<String>,
    #[serde(default)]
    pub comments: Option<u64>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub sub_issues_total: Option<u64>,
    #[serde(default)]
    pub sub_issues_completed: Option<u64>,
    /// When each current label was last applied (label name → RFC-3339
    /// time), the mirror's per-item `labels_at` (#11897). Values are kept as
    /// sent, so one malformed entry drops only itself ([`Self::to_rest`]),
    /// never the repo's rows; a field that is not an object at all (an array,
    /// a string, a number) reads as `None` for this item alone (#11924).
    #[serde(default, deserialize_with = "lenient_labels_at")]
    pub labels_at: Option<BTreeMap<String, Value>>,
}

/// `labels_at` as an object of label → value, or `None` for any other shape:
/// a wrong shape must not fail the item, which would fail the whole worklist
/// (#11924).
fn lenient_labels_at<'de, D>(de: D) -> Result<Option<BTreeMap<String, Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(de)? {
        Value::Object(map) => Some(map.into_iter().collect()),
        _ => None,
    })
}

impl MirrorItem {
    /// The REST listing row this item stands in for, or `None` when it
    /// cannot be one (a number past `u32`, no state).
    #[must_use]
    pub fn to_rest(&self) -> Option<crate::forge_listing::RestIssue> {
        let number = u32::try_from(self.number).ok().filter(|n| *n > 0)?;
        let state = self.state.clone()?;
        let open_sub_issues = match (self.sub_issues_total, self.sub_issues_completed) {
            (Some(t), Some(c)) if c <= t => u32::try_from(t - c).ok(),
            _ => None,
        };
        Some(crate::forge_listing::RestIssue {
            number,
            title: self.title.clone(),
            labels: self.labels.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            closed_at: self.closed_at.clone(),
            state,
            body: self.body.clone(),
            author: self.author.clone(),
            author_association: self.author_association.clone(),
            is_pull_request: self.kind.as_deref() == Some("pr"),
            comments: self.comments.and_then(|c| u32::try_from(c).ok()),
            open_sub_issues,
            // The mirror row carries no draft flag: a draft PR read through
            // it is treated as ready (#12499).
            draft: false,
            labels_at: self.labels_at.as_ref().map(|times| {
                times
                    .iter()
                    .filter_map(|(label, at)| Some((label.clone(), at.as_str()?.to_string())))
                    .collect()
            }),
        })
    }
}

/// One repo's part of a `/v1/changes` answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RepoChanges {
    #[serde(default)]
    pub next_after: u64,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub watermark: Watermark,
}

/// One change summary. Only the routing fields are read; the rest is never
/// carried into a decision.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Change {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub item_type: Option<String>,
}

/// A `/v1/changes` answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChangesPage {
    #[serde(default)]
    pub changes: Vec<Change>,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoChanges>,
}

/// Build the outbound client: bounded timeout, redirects disabled.
///
/// # Errors
///
/// When the client cannot be built.
pub fn build_http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("could not construct the mirror HTTP client: {e}"))
}

/// `GET <base>/<path>?<query>` and parse the JSON body.
///
/// # Errors
///
/// [`MirrorError`]; a `401` also asks the refresher to re-read the key.
pub async fn get_json(
    http: &reqwest::Client,
    active: &Active,
    path: &str,
    query: &[(String, String)],
) -> Result<Value, MirrorError> {
    let mut url = reqwest::Url::parse(&format!("{}{path}", active.base_url))
        .map_err(|e| MirrorError::Transport(format!("bad url: {e}")))?;
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in query {
            q.append_pair(k, v);
        }
    }
    let res = http
        .get(url)
        .bearer_auth(active.key())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| MirrorError::Transport(classify_reqwest_error(&e).to_string()))?;
    check_status(res.status().as_u16())?;
    res.json::<Value>()
        .await
        .map_err(|e| MirrorError::Malformed(classify_reqwest_error(&e).to_string()))
}

/// `POST <base>/<path>` with a JSON `body`; the answer's body is ignored.
/// Same bearer-only, no-redirect, bounded-timeout rules as [`get_json`].
///
/// # Errors
///
/// [`MirrorError`]; a `401` also asks the refresher to re-read the key.
pub async fn post_json(
    http: &reqwest::Client,
    active: &Active,
    path: &str,
    body: &Value,
) -> Result<(), MirrorError> {
    let url = reqwest::Url::parse(&format!("{}{path}", active.base_url))
        .map_err(|e| MirrorError::Transport(format!("bad url: {e}")))?;
    let res = http
        .post(url)
        .bearer_auth(active.key())
        .header(reqwest::header::ACCEPT, "application/json")
        .json(body)
        .send()
        .await
        .map_err(|e| MirrorError::Transport(classify_reqwest_error(&e).to_string()))?;
    check_status(res.status().as_u16())
}

/// A conditional `GET`'s answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Conditional {
    /// `304`: the caller's copy is current.
    NotModified,
    /// `200`: a new body, and the `ETag` to send next time. `None` when the
    /// answer had no single valid one: the next read is unconditional.
    Modified { etag: Option<String>, body: Value },
}

/// One conditional read of a batch (#18139): the comma-joined slugs its
/// `repos` query names (`None` for the bare path, which names none and is
/// answered with every repo the key reads), and the `ETag` it revalidates
/// when it holds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalGet {
    pub repos: Option<String>,
    pub etag: Option<String>,
}

/// `GET <base><path>` with `repos=<slugs>` when named, and
/// `If-None-Match: <etag>` when one is held, bounded by `timeout`.
///
/// # Errors
///
/// [`MirrorError`]; a `401` also asks the refresher to re-read the key.
pub async fn get_json_conditional(
    http: &reqwest::Client,
    active: &Active,
    path: &str,
    repos: Option<&str>,
    etag: Option<&str>,
    timeout: Duration,
) -> Result<Conditional, MirrorError> {
    let mut url = reqwest::Url::parse(&format!("{}{path}", active.base_url))
        .map_err(|e| MirrorError::Transport(format!("bad url: {e}")))?;
    if let Some(repos) = repos {
        url.query_pairs_mut().append_pair("repos", repos);
    }
    let mut req = http
        .get(url)
        .timeout(timeout)
        .bearer_auth(active.key())
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(etag) = etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let res = req
        .send()
        .await
        .map_err(|e| MirrorError::Transport(classify_reqwest_error(&e).to_string()))?;
    let status = res.status().as_u16();
    if status == 304 {
        // A `304` may name the validator it confirmed. One naming another
        // confirms nothing the caller holds (#18139).
        let other = etag.is_some_and(|sent| {
            res.headers()
                .get_all(reqwest::header::ETAG)
                .iter()
                .any(|v| !v.to_str().is_ok_and(|got| same_tag(got, sent)))
        });
        if other {
            return Err(MirrorError::Malformed("a 304 named another ETag than was sent".into()));
        }
        return Ok(Conditional::NotModified);
    }
    check_status(status)?;
    let mut tags = res.headers().get_all(reqwest::header::ETAG).iter();
    let etag = match (tags.next(), tags.next()) {
        (Some(tag), None) => tag.to_str().ok().and_then(entity_tag),
        _ => None,
    }
    .map(str::to_string);
    let body = res
        .json::<Value>()
        .await
        .map_err(|e| MirrorError::Malformed(classify_reqwest_error(&e).to_string()))?;
    Ok(Conditional::Modified { etag, body })
}

/// `value` when it is one entity tag (RFC 9110 §8.8.3): an optional `W/` and
/// a quoted opaque part. Anything else means something other than a validator
/// in `If-None-Match`: a bare `*` matches whatever the mirror now holds, and
/// a list matches any of its tags (#18139).
pub(super) fn entity_tag(value: &str) -> Option<&str> {
    let value = value.trim();
    value
        .strip_prefix("W/")
        .unwrap_or(value)
        .strip_prefix('"')?
        .strip_suffix('"')?
        .bytes()
        .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
        .then_some(value)
}

/// `If-None-Match`'s weak comparison (RFC 9110 §8.8.3.2): `W/` is ignored, as
/// a proxy that recompresses the body adds it.
fn same_tag(a: &str, b: &str) -> bool {
    let opaque = |tag: &str| {
        let tag = tag.trim();
        tag.strip_prefix("W/").unwrap_or(tag).to_string()
    };
    opaque(a) == opaque(b)
}

/// The verdict on an answer's status line, shared by every call: a `401` or
/// `403` refused the key (a `401` also asks the refresher to re-read it), any
/// other non-2xx is a plain status. A `304` is the conditional read's own and
/// is decided before this.
///
/// # Errors
///
/// [`MirrorError::Auth`] for a `401` / `403`, [`MirrorError::Status`] for any
/// other non-2xx.
fn check_status(status: u16) -> Result<(), MirrorError> {
    if status == 401 || status == 403 {
        if status == 401 {
            super::note_key_rejected();
        }
        return Err(MirrorError::Auth(status));
    }
    if !(200..300).contains(&status) {
        return Err(MirrorError::Status(status));
    }
    Ok(())
}

/// Parse `value` as `T`.
///
/// # Errors
///
/// [`MirrorError::Malformed`].
pub fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, MirrorError> {
    serde_json::from_value(value).map_err(|e| MirrorError::Malformed(e.to_string()))
}

// ---------------------------------------------------------------------------
// The blocking bridge
// ---------------------------------------------------------------------------

/// The step tick fetches the worklist synchronously. Its request runs on the
/// daemon's shared HTTP bridge ([`crate::http_bridge`]), which is only ever
/// *built* and spawned onto, never entered with `block_on`, so first use is
/// safe from any thread, inside a tokio runtime or not. The client is built
/// once from [`build_http`] and never dropped, so its connections live as long
/// as the process.
fn http() -> Option<&'static reqwest::Client> {
    static HTTP: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    // Building a reqwest client needs no runtime.
    HTTP.get_or_init(|| {
        build_http()
            .map_err(|e| log::warn!("forge_mirror: {e}"))
            .ok()
    })
    .as_ref()
}

/// [`get_json_conditional`] from synchronous code, bounded by `deadline`
/// whatever the network does.
///
/// # Errors
///
/// [`MirrorError`]; a missed deadline is [`MirrorError::Transport`].
#[cfg(test)]
pub fn get_json_conditional_blocking(
    active: &Active,
    path: &str,
    repos: Option<&str>,
    etag: Option<&str>,
    deadline: Duration,
) -> Result<Conditional, MirrorError> {
    get_json_conditional_all_blocking(
        active,
        path,
        vec![ConditionalGet {
            repos: repos.map(str::to_string),
            etag: etag.map(str::to_string),
        }],
        deadline,
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| Err(MirrorError::Transport(BridgeError::NoRuntime.to_string())))
}

/// [`get_json_conditional`] for every one of `gets` at once, from
/// synchronous code (#18139): the requests go out together and share one
/// `deadline`, fixed before any is scheduled, so any number of slow batches
/// costs one wait, never one each. One answer per get, in the order given. An
/// answer is kept as it arrives; only a get still unanswered at the deadline
/// is a [`MirrorError::Transport`].
pub fn get_json_conditional_all_blocking(
    active: &Active,
    path: &str,
    gets: Vec<ConditionalGet>,
    deadline: Duration,
) -> Vec<Result<Conditional, MirrorError>> {
    let by = Instant::now() + deadline;
    let failed = |e: BridgeError| Err(MirrorError::Transport(e.to_string()));
    let Some(http) = http() else {
        return gets
            .iter()
            .map(|_| failed(BridgeError::NoRuntime))
            .collect();
    };
    let requests = gets
        .into_iter()
        .map(|get| {
            let (http, active, path) = (http.clone(), active.clone(), path.to_string());
            async move {
                get_json_conditional(
                    &http,
                    &active,
                    &path,
                    get.repos.as_deref(),
                    get.etag.as_deref(),
                    deadline,
                )
                .await
            }
        })
        .collect();
    http_bridge::run_all_blocking(by, requests)
        .into_iter()
        .map(|answer| answer.unwrap_or_else(failed))
        .collect()
}

/// [`post_json`] fired off the calling thread: this returns at once, and
/// `done` runs on the bridge runtime with the result. One attempt, never
/// retried; the caller never waits on the network.
pub fn post_json_detached(
    active: &Active,
    path: &str,
    body: Value,
    done: impl FnOnce(Result<(), MirrorError>) + Send + 'static,
) {
    let (Some(rt), Some(http)) = (http_bridge::runtime(), http()) else {
        return done(Err(MirrorError::Transport(BridgeError::NoRuntime.to_string())));
    };
    let (http, active, path) = (http.clone(), active.clone(), path.to_string());
    rt.spawn(async move {
        done(post_json(&http, &active, &path, &body).await);
    });
}
