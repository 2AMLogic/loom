//! The host-side listener that swaps a placeholder for the real credential
//! (issue #8674).
//!
//! Hand-rolled HTTP/1.1 over [`tokio::net::TcpListener`], for the same reason
//! [`crate::serve`] is: this daemon has no HTTP framework and one narrow
//! forwarding surface does not justify adding one. The framing itself — head,
//! `Content-Length`, `chunked` — is [`crate::http1_frame`], shared with the
//! OTLP relay receiver (#16519). The outbound half reuses the `reqwest`
//! client already vendored for the observability exporter.
//!
//! # What this listener will and will not do
//!
//! - It **never chooses a destination from the request.** The upstream origin
//!   comes from the matched launch record, so there is no request shape that
//!   makes this an open relay. `CONNECT`/`TRACE` are refused outright, and a
//!   request that merely *names* another host is refused 403 so the attempt is
//!   visible rather than silently coerced.
//! - It **never follows a redirect** ([`reqwest::redirect::Policy::none`]): a
//!   `302` to another origin is exactly how a compromised-or-spoofed upstream
//!   would walk the real credential off the pinned host.
//! - It **strips every credential header the client sent**
//!   ([`registry::CREDENTIAL_HEADERS`]) before adding the record's own, so a
//!   container that presents its placeholder in one header and something else
//!   in another cannot smuggle the second value upstream.
//! - It **streams the response** chunk by chunk, because the provider traffic
//!   this carries is mostly `text/event-stream`; buffering would turn every
//!   token into a stall — **except** an error response (any non-2xx status),
//!   which is buffered whole instead. Error bodies are small JSON, never a
//!   token stream, and buffering them is what lets this listener read the
//!   provider's own words to decide whether to bad-mark the account (#8699,
//!   below).
//! - It **answers its own control path locally** ([`rotation::CONTROL_PREFIX`],
//!   #8818): every request under it is handled here, authorized by the same
//!   placeholder, and never forwarded — whatever method, sub-path or body.
//!
//! # Per-launch usage attribution and proxy-side bad-marking (issue #8699)
//!
//! Every forwarded request/response pair updates the launch's
//! [`registry::Usage`] tally (byte counts, plus the provider's own
//! rate-limit/usage response headers — an **allowlist**,
//! [`is_usage_header`], so nothing outside that fixed set, and in particular
//! never a [`CREDENTIAL_HEADERS`] entry, is ever captured).
//!
//! An error response is additionally run through
//! [`crate::api_keys_pool::classify::classify`] — the SAME text classifier
//! [`crate::api_keys_pool::ingest`] uses post-hoc on a whole launch log — plus
//! a plain HTTP 429 check ([`classify_response`]). A hit bad-marks the
//! account immediately, here, rather than waiting for the child to exit and a
//! log to be read. Both writers use the mark store's locked comparison of
//! evidence for the same account and scope, so duplicate evidence does not
//! rewrite a mark and a weaker signal cannot shorten a stronger hold.
//!
//! # Recovery, and the fleet (#16597)
//!
//! The same attribution makes a 2xx the opposite evidence: the provider
//! admitted a request on the key, at the instant its answer arrived
//! (`forward`'s `answered_at`) — not when the stream ended, so a request
//! taken *before* a later refusal proves nothing about it.
//! `recover_at_proxy` drops the automatic marks that admission proves over
//! ([`crate::api_keys_pool::fleet::recovered`]) and, for the fleet's shared
//! pool, `bad_mark_at_proxy` publishes a mark once it is written: the next
//! host reads it before it launches. A per-repo pool's marks never leave the
//! host, an operator's hold is never released, and a failed publication
//! leaves the mark in force here.

use super::observe;
use super::registry::{Record, Refusal, Registry, CREDENTIAL_HEADERS};
use super::rotation::{self, ControlRefusal, RotateRequest};
use crate::api_keys_pool::bad_marks::backoff;
use crate::api_keys_pool::bad_marks::normalize_model_class;
use crate::api_keys_pool::classify::{self, Classification};
use crate::api_keys_pool::fleet::{self, Delivery};
use crate::http1_frame::{self, FrameError, Head, MissingLength};
use std::net::SocketAddr;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

/// Cap on the request head (request line + headers). Generous for an LLM API
/// client, far below anything that could be used to exhaust memory.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Cap on a buffered request body. Prompts are large; uploads are not.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Cap on a buffered ERROR response body (never applied to a success
/// response, which is always streamed). Generous for a provider's JSON error
/// shape, far below anything a provider would plausibly send on a refusal.
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;

/// Headers that are connection-scoped and must not be forwarded, plus `host`
/// and `content-length`, which the outbound client recomputes.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "expect",
];

/// A bound, not-yet-serving listener.
///
/// Split from [`serve`] on purpose: the dispatcher must know the port **before**
/// it builds the `docker run` command (the port is part of the base URL the
/// container is given), which is one step before there is a tokio runtime to
/// serve on.
pub struct Bound {
    listener: std::net::TcpListener,
    addr: SocketAddr,
}

impl Bound {
    /// Bind an ephemeral port on `ip`.
    pub fn bind(ip: std::net::IpAddr) -> std::io::Result<Self> {
        let listener = std::net::TcpListener::bind(SocketAddr::new(ip, 0))?;
        let addr = listener.local_addr()?;
        Ok(Self { listener, addr })
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Hand the socket to tokio. Must be called from inside a runtime.
    pub fn into_tokio(self) -> std::io::Result<TcpListener> {
        self.listener.set_nonblocking(true)?;
        TcpListener::from_std(self.listener)
    }
}

/// Accept loop. Runs until the task is dropped; each connection is handled
/// once and closed (`Connection: close`), which keeps the framing trivial.
pub async fn serve(listener: TcpListener, registry: Registry) {
    let client = match build_client() {
        Ok(client) => client,
        Err(error) => {
            log::error!("egress-proxy: cannot build outbound client: {error}");
            return;
        }
    };
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            continue;
        };
        let registry = registry.clone();
        let client = client.clone();
        tokio::spawn(async move {
            if let Err(error) = handle(stream, peer, &registry, &client).await {
                log::debug!("egress-proxy: connection from {peer} ended: {error}");
            }
        });
    }
}

fn build_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        // A redirect is the one way a response can move the substituted
        // credential off the pinned origin. Never follow one.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()
}

async fn handle(
    mut stream: TcpStream,
    peer: SocketAddr,
    registry: &Registry,
    client: &reqwest::Client,
) -> std::io::Result<()> {
    let (raw, leftover) = match http1_frame::read_head(&mut stream, MAX_HEAD_BYTES).await {
        Ok(read) => read,
        // A peer that closed before presenting a head gets no answer.
        Err(FrameError::Closed) => return Ok(()),
        Err(error) => {
            return write_status(&mut stream, frame_status(error), "request head rejected").await
        }
    };
    let Some(request) = Head::parse(&raw) else {
        return refuse(&mut stream, Refusal::MethodNotAllowed, peer, None).await;
    };
    if is_control(&path_and_query(&request)) {
        return control(&mut stream, &request, leftover, peer, registry).await;
    }
    let presented = presented_credentials(&request);
    let record = match registry.authorize(
        &request.method,
        &presented,
        requested_authority(&request).as_deref(),
    ) {
        Ok(record) => record,
        Err(refusal) => {
            let launch = registry
                .authorize(&request.method, &presented, None)
                .ok()
                .map(|r| r.launch_id);
            return refuse(&mut stream, refusal, peer, launch.as_deref()).await;
        }
    };
    let body = match http1_frame::read_body(
        &mut stream,
        &request,
        leftover,
        MAX_BODY_BYTES,
        MissingLength::Empty,
    )
    .await
    {
        Ok(body) => body,
        Err(error) => {
            return write_status(&mut stream, frame_status(error), "request body rejected").await
        }
    };
    forward(&mut stream, &request, body, &record, client, registry).await
}

/// Is this origin-form target on the proxy's own control path? Case-insensitive
/// so no casing of the prefix reaches the upstream either.
fn is_control(path_and_query: &str) -> bool {
    path_and_query
        .get(..rotation::CONTROL_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(rotation::CONTROL_PREFIX))
}

/// Handle a control request (#8818). Never forwards anything upstream.
async fn control(
    stream: &mut TcpStream,
    head: &Head,
    leftover: Vec<u8>,
    peer: SocketAddr,
    registry: &Registry,
) -> std::io::Result<()> {
    let outcome = async {
        let presented = presented_credentials(head);
        registry
            .authorize(&head.method, &presented, requested_authority(head).as_deref())
            .map_err(ControlRefusal::Auth)?;
        if path_and_query(head) != rotation::ROTATE_PATH {
            return Err(ControlRefusal::NotFound);
        }
        if !head.method.eq_ignore_ascii_case("POST") {
            return Err(ControlRefusal::MethodNotAllowed);
        }
        let body = read_control_body(stream, head, leftover).await?;
        let request = RotateRequest::parse(&body)?;
        let registry = registry.clone();
        let rotated = tokio::task::spawn_blocking(move || registry.rotate(&presented, request))
            .await
            .map_err(|_| ControlRefusal::RotationUnavailable)??;
        Ok((request.reason, rotated))
    }
    .await;
    match outcome {
        Ok((reason, rotated)) => {
            // Secret-free: launch id, reason, account NAMES only.
            eprintln!("{}", rotated.marker(reason));
            let body = serde_json::json!({
                "rotated": true,
                "account": rotated.account,
                "marked": rotated.marked,
            })
            .to_string();
            write_json(stream, 200, &body).await
        }
        Err(refusal) => {
            log::warn!(
                "egress-proxy: refused control request reason={} peer={peer}",
                refusal.token()
            );
            write_status(stream, refusal.status(), refusal.token()).await
        }
    }
}

/// A control body must declare a small `Content-Length`; chunked or oversized
/// bodies are refused before a byte of them are buffered.
async fn read_control_body(
    stream: &mut TcpStream,
    head: &Head,
    leftover: Vec<u8>,
) -> Result<Vec<u8>, ControlRefusal> {
    match head.single_header("transfer-encoding") {
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => return Err(ControlRefusal::BadRequest),
    }
    http1_frame::read_body(
        stream,
        head,
        leftover,
        rotation::MAX_CONTROL_BODY,
        MissingLength::RequireLength,
    )
    .await
    .map_err(|error| match error {
        FrameError::TooLarge => ControlRefusal::PayloadTooLarge,
        _ => ControlRefusal::BadRequest,
    })
}

/// Every credential-shaped value the head carried, in header order. Both
/// `Bearer <x>` and a bare `<x>` are presented: the harness picks the shape,
/// and the placeholder is the same either way.
fn presented_credentials(head: &Head) -> Vec<String> {
    head.headers
        .iter()
        .filter(|(name, _)| CREDENTIAL_HEADERS.contains(&name.as_str()))
        .filter_map(|(_, value)| {
            let bare = value
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map_or(value.as_str(), |(_, rest)| rest.trim());
            (!bare.is_empty()).then(|| bare.to_string())
        })
        .collect()
}

/// The authority this request named for itself: the absolute-form target's
/// authority when it used one, else its `Host:` header.
fn requested_authority(head: &Head) -> Option<String> {
    if let Some(rest) = head
        .target
        .split_once("://")
        .map(|(_, rest)| rest)
        .filter(|_| !head.target.starts_with('/'))
    {
        return Some(rest.split('/').next().unwrap_or(rest).to_string());
    }
    // `CONNECT host:port` has no scheme but is refused before this runs.
    head.headers
        .iter()
        .find(|(name, _)| name == "host")
        .map(|(_, value)| value.clone())
}

/// Origin-form path + query, whatever form the client used.
fn path_and_query(head: &Head) -> String {
    if head.target.starts_with('/') {
        return head.target.clone();
    }
    match head.target.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(i) => rest[i..].to_string(),
            None => "/".to_string(),
        },
        None => format!("/{}", head.target.trim_start_matches('/')),
    }
}

/// The client-error status a framing failure answers with.
fn frame_status(error: FrameError) -> u16 {
    match error {
        FrameError::TooLarge => 413,
        _ => 400,
    }
}

async fn forward(
    stream: &mut TcpStream,
    head: &Head,
    body: Vec<u8>,
    record: &Record,
    client: &reqwest::Client,
    registry: &Registry,
) -> std::io::Result<()> {
    let request_bytes = body.len() as u64;
    let url = record.upstream.url_for(&path_and_query(head));
    let method = match reqwest::Method::from_bytes(head.method.as_bytes()) {
        Ok(method) => method,
        Err(_) => return write_status(stream, 405, "method not allowed").await,
    };
    let model = record
        .pool_account()
        .and_then(|_| reqwest::Url::parse(&url).ok())
        .and_then(|url| {
            let path = url.path().strip_prefix(record.upstream.base_path())?;
            generation_model(&head.method, path, &body)
        });
    let mut request = client.request(method, &url);
    for (name, value) in &head.headers {
        if HOP_BY_HOP.contains(&name.as_str()) || CREDENTIAL_HEADERS.contains(&name.as_str()) {
            continue;
        }
        request = request.header(name, value);
    }
    let (header, value) = record.upstream_header();
    request = request.header(header, value);
    if !body.is_empty() {
        request = request.body(body);
    }
    // Observe mode (#11300): timing starts when the request is handed to the
    // client. Off unless the record carries an observe context.
    let started = std::time::Instant::now();
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            // `error` renders the URL but never a header value, so the
            // substituted credential cannot reach the log through here.
            log::warn!(
                "egress-proxy: upstream request failed launch={} host={}: {error}",
                record.launch_id,
                record.upstream.host()
            );
            if let Some(context) = record.observe() {
                let observation = observe::Observation::unreachable(started);
                observe::publish(context, &record.provider, &record.launch_id, &observation);
            }
            return write_status(stream, 502, "upstream request failed").await;
        }
    };
    let status = response.status();
    // When the provider answered this request (#16597): the instant a refusal
    // is evidence from, and a 2xx is recovery evidence from. The answer, not
    // the end of the stream, is the evidence — so a request the provider took
    // before it refused a later one is ordered before that refusal, and
    // cannot clear its mark.
    // In milliseconds, for the Z.ai backoff (#16600), which must order two
    // answers inside one second; whole seconds everywhere else.
    let answered_at_ms = crate::api_keys_pool::bad_marks::epoch_now_millis();
    // Evidence for a later rotation request (#8818): what the upstream said
    // about THIS credential generation, observed here, never reported by the
    // container.
    registry.observe(&record.launch_id, record.generation, status.as_u16());
    // Captured before the body is consumed either way: the allowlisted
    // rate-limit/usage headers (#8699) and the forwarded header block, since
    // `response.headers()` borrows and both the error and success paths below
    // need it.
    let usage_headers = capture_usage_headers(response.headers());
    let clock_headers = capture_clock_headers(response.headers());
    let mut header_lines = String::new();
    for (name, value) in response.headers() {
        let name = name.as_str();
        if HOP_BY_HOP.contains(&name) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            header_lines.push_str(&format!("{name}: {value}\r\n"));
        }
    }

    if !status.is_success() {
        // Buffered, not streamed: an error body is small JSON, never a token
        // stream, and this is what lets #8699's classifier read it.
        let error_body = match read_capped(&mut response, MAX_ERROR_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => {
                log::warn!(
                    "egress-proxy: upstream error body failed launch={}: {error}",
                    record.launch_id
                );
                record.record_usage(request_bytes, 0, usage_headers);
                return write_status(stream, 502, "upstream response body failed").await;
            }
        };
        // #11286: the provider's own reset hint — the body plus any
        // `retry-after`/rate-limit-reset header — feeds the mark's horizon.
        let reset_text =
            reset_evidence(&String::from_utf8_lossy(&error_body), &usage_headers, &clock_headers);
        record.record_usage(request_bytes, error_body.len() as u64, usage_headers);
        let classification =
            classify_response(status.as_u16(), &String::from_utf8_lossy(&error_body));
        // Classified to a code and dropped: the body itself is never exported.
        let error_observation = record.observe().map(|context| {
            let observation =
                observe::Tap::new(started, false).finish(status.as_u16(), Some(&error_body));
            (context, observation)
        });
        // Reply first, mark second: the harness gets its 429 without waiting
        // on the pool's `mkdir` lock, and a client that already hung up still
        // gets its account marked.
        let replied = async {
            let mut out = format!("HTTP/1.1 {} \r\n{header_lines}", status.as_u16());
            out.push_str(&format!(
                "content-length: {}\r\nconnection: close\r\n\r\n",
                error_body.len()
            ));
            stream.write_all(out.as_bytes()).await?;
            stream.write_all(&error_body).await?;
            stream.flush().await?;
            stream.shutdown().await
        }
        .await;
        if let Some((context, observation)) = &error_observation {
            observe::publish(context, &record.provider, &record.launch_id, observation);
        }
        if let (Some(classification), Some(model)) = (classification, model) {
            bad_mark_at_proxy(record.clone(), classification, reset_text, answered_at_ms, &model)
                .await;
        }
        return replied;
    }

    // Passive tee (#11300): fed the same chunks the relay writes, never
    // consulted by it.
    let mut tap = record.observe().map(|_| {
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok());
        observe::Tap::new(started, observe::Tap::is_sse(content_type))
    });
    let mut response_bytes: u64 = 0;
    // Usage is recorded after this block whether or not it succeeds, so a
    // client that disconnects mid-stream still has its bytes counted.
    let streamed = async {
        let mut out = format!("HTTP/1.1 {} \r\n{header_lines}", status.as_u16());
        out.push_str("transfer-encoding: chunked\r\nconnection: close\r\n\r\n");
        stream.write_all(out.as_bytes()).await?;
        stream.flush().await?;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if !chunk.is_empty() => {
                    response_bytes += chunk.len() as u64;
                    if let Some(tap) = tap.as_mut() {
                        tap.feed(&chunk);
                    }
                    stream
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await?;
                    stream.write_all(&chunk).await?;
                    stream.write_all(b"\r\n").await?;
                    stream.flush().await?;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    log::warn!(
                        "egress-proxy: upstream stream ended early launch={}: {error}",
                        record.launch_id
                    );
                    break;
                }
            }
        }
        stream.write_all(b"0\r\n\r\n").await?;
        stream.flush().await?;
        stream.shutdown().await
    }
    .await;
    record.record_usage(request_bytes, response_bytes, usage_headers);
    if let (Some(context), Some(tap)) = (record.observe(), tap) {
        let observation = tap.finish(status.as_u16(), None);
        observe::publish(context, &record.provider, &record.launch_id, &observation);
    }
    // Reply first, weigh second: the weigh-in may ask the captain (a bounded
    // but multi-second round trip), which must never sit ahead of the first
    // byte the harness sees. This runs whether or not the client is still
    // connected, so a harness that exits on this response still has its
    // success weighed.
    if let Some(model) = model {
        recover_at_proxy(record.clone(), model, answered_at_ms).await;
    }
    streamed
}

/// The actual model of a generation request. Metadata, token counts and
/// other operations can use different allowances even for the same model.
fn generation_model(method: &str, path: &str, body: &[u8]) -> Option<String> {
    if !method.eq_ignore_ascii_case("POST") {
        return None;
    }
    let path = path.trim_end_matches('/');
    if let Some((_, resource)) = path.rsplit_once("/models/") {
        let (model, action) = resource.rsplit_once(':')?;
        if !model.contains('/') && matches!(action, "generateContent" | "streamGenerateContent") {
            return normalize_model_class(model);
        }
        return None;
    }
    let endpoint = path.strip_prefix("/v1").unwrap_or(path);
    if !matches!(endpoint, "/messages" | "/chat/completions" | "/completions" | "/responses") {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct GenerationRequest {
        model: String,
    }
    let request: GenerationRequest = serde_json::from_slice(body).ok()?;
    normalize_model_class(&request.model)
}

/// Buffer up to `cap` bytes of `response`'s body. Only ever called on an
/// error response (never a streamed success), so `cap` is a defensive limit
/// on a shape that is normally a few hundred bytes of JSON. A body that hits
/// the cap is forwarded truncated (with a matching `content-length`) and
/// logged, so the truncation is never silent.
async fn read_capped(response: &mut reqwest::Response, cap: usize) -> reqwest::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut complete = false;
    while buf.len() < cap {
        match response.chunk().await? {
            Some(chunk) => buf.extend_from_slice(&chunk),
            None => {
                complete = true;
                break;
            }
        }
    }
    if !complete || buf.len() > cap {
        log::warn!(
            "egress-proxy: upstream error body exceeded {cap} bytes; forwarding it truncated"
        );
    }
    buf.truncate(cap);
    Ok(buf)
}

/// Response header names worth keeping for per-launch usage attribution
/// (#8699): the provider's own rate-limit/quota telemetry. Deliberately an
/// **allowlist**, not a denylist — anything not named here, and in particular
/// every [`CREDENTIAL_HEADERS`] entry, is dropped rather than risking a future
/// provider header that happens to carry something sensitive.
fn is_usage_header(name: &str) -> bool {
    name.starts_with("anthropic-ratelimit-")
        || name.starts_with("x-ratelimit-")
        || name == "retry-after"
}

fn capture_usage_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str().to_ascii_lowercase();
            if !is_usage_header(&name) {
                return None;
            }
            value.to_str().ok().map(|v| (name, v.to_string()))
        })
        .collect()
}

/// The response headers [`crate::api_keys_pool::reset`] reads a provider's
/// wall-clock offset from (`date`, `x-log-id`). Kept apart from the usage
/// headers: these are not usage and are not exported.
fn capture_clock_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    crate::api_keys_pool::reset::CLOCK_HEADERS
        .iter()
        .filter_map(|name| {
            let value = headers.get(*name)?.to_str().ok()?;
            Some(((*name).to_string(), value.to_string()))
        })
        .collect()
}

/// What an error response says about the account's quota, if anything.
///
/// Reuses [`classify::classify`] — the SAME table
/// [`crate::api_keys_pool::ingest`] runs post-hoc over a whole launch log —
/// against just this one response body, so a provider's JSON error shape
/// (Anthropic's `{"error":{"type":"rate_limit_error",...}}`, OpenAI's
/// `insufficient_quota`, …) is recognised here exactly as it would be there. A
/// [`Classification::CredentialFailure`] hit — even on a `429` — must NOT
/// bad-mark (guard 4, mirrored from `ingest`'s module docs): an auth fault is
/// not an exhaustion signal. Only when the body carries no recognisable
/// classification at all does a bare `429` status fall back to
/// [`Classification::RateLimited`].
fn classify_response(status: u16, body: &str) -> Option<Classification> {
    if let Some(found) = classify::classify(body, 1) {
        return found.marks_bad().then_some(found);
    }
    (status == 429).then_some(Classification::RateLimited)
}

/// The text a proxy-side mark reads its reset horizon from (#11286): the
/// error body, then one `<header>: <value>` line per captured usage header —
/// so a `retry-after: 3600` is read by [`crate::api_keys_pool::reset`]'s
/// prose rule exactly as it would be in a log.
///
/// `clock_headers` follow in the same form. They name no reset themselves:
/// they are the response's own evidence of the provider's wall clock, which
/// is what a timezone-less reset stamp in the body is read in (#12395). They
/// are used for this and never recorded.
fn reset_evidence(
    body: &str,
    usage_headers: &[(String, String)],
    clock_headers: &[(String, String)],
) -> String {
    let mut text = body.to_string();
    for (name, value) in usage_headers.iter().chain(clock_headers) {
        text.push('\n');
        text.push_str(&format!("{name}: {value}"));
    }
    text
}

/// Bad-mark this launch's pool account at the proxy (#8699 AC2), the moment a
/// 429/quota-exhausted response is seen — never waiting for the child to
/// exit. Only a pool-selected credential produces a mark. The store checks
/// every observation against the current mark and any releases for its scope.
///
/// `observed_at` is when the provider gave this answer. It is what the mark
/// is ordered by: against a release of its scope, should this host have let
/// the key go since the evidence — and, for a fleet-shared pool (#16597),
/// what the captain orders it by once this host holds it. The publication
/// waits for the acknowledgement here, on the blocking thread: a launcher
/// process may `exec` or exit right after the reply, and a handed-off call
/// would not outlive it.
///
/// The horizon is [`crate::api_keys_pool::reset::resolve_cooldown`]'s
/// (#11286): a reset the provider named in `reset_text`, else the account's
/// configured plan window, else the classification's default. A Z.ai key's
/// plain rate limit takes the key's local backoff instead of that flat
/// default (#16600, [`backoff::refuse`]): each response is a distinct
/// refusal, so the ladder climbs while the refusals do.
///
/// Runs the actual pool write on a blocking thread:
/// [`crate::api_keys_pool::bad_marks::escalate_bad_until_for_class`] takes a filesystem
/// `mkdir` lock that can retry for seconds under
/// contention, which must never stall this listener's async reactor (it runs
/// on a two-worker-thread runtime, see [`super::run_with_proxy`]).
async fn bad_mark_at_proxy(
    record: Record,
    classification: Classification,
    reset_text: String,
    observed_at_ms: u64,
    model: &str,
) {
    use crate::api_keys_pool::{reset, MarkWrite};
    let observed_at = observed_at_ms / 1000;
    let (Some(site), Some(account)) =
        (record.site().cloned(), record.pool_account().map(str::to_string))
    else {
        return;
    };
    if !classification.marks_bad() {
        return;
    }
    let provider = record.provider.clone();
    let launch_id = record.launch_id.clone();
    // #15572: a weekly/monthly exhaustion is account-wide. A class refusal
    // stays with the model the request actually used.
    let model_class =
        classify::mark_scope_class(classification, &reset_text, Some(model)).map(str::to_string);
    let (marked_provider, marked_account) = (provider.clone(), account.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        // The window is read from the host's limits file merged with the
        // launch's workspace config (#14932). Resolved here on the blocking
        // thread, since reading every config tier can shell out to git.
        let configured =
            crate::api_keys_pool::limits::ConfiguredLimits::from_workspace(&site.workspace);
        let window =
            reset::configured_window(&site.root, &marked_provider, &marked_account, &configured);
        let Some((cooldown, source)) =
            reset::resolve_cooldown(classification, &reset_text, observed_at, window)
        else {
            return Ok::<Option<MarkWrite>, String>(None);
        };
        record.note_bad_mark(model_class.as_deref(), observed_at);
        let (written, resized) = mark_refusal(
            &site.root,
            &ProxyRefusal {
                provider: &marked_provider,
                account: &marked_account,
                model_class: model_class.as_deref(),
                classification,
                cooldown,
                source,
                observed_at_ms,
                launch_id: &record.launch_id,
            },
        )?;
        // #16600: other classes' refusals a late one moved up a step hold
        // longer now.
        for mark in &resized {
            if let MarkWrite::Written(mark) = mark {
                fleet::publish_mark(
                    &site,
                    &marked_provider,
                    mark,
                    classification,
                    Delivery::Awaited,
                );
            }
        }
        let Some(written) = written else {
            return Ok(None);
        };
        // #16597: the fleet learns of the mark once this host holds it — and
        // only of one actually written: a mark an active one already covered
        // was published when that mark was.
        if let MarkWrite::Written(mark) = &written {
            fleet::publish_mark(&site, &marked_provider, mark, classification, Delivery::Awaited);
        }
        Ok(Some(written))
    })
    .await;
    match outcome {
        Ok(Ok(None)) => {}
        Ok(Ok(Some(MarkWrite::Written(_)))) => {
            log::warn!(
                "egress-proxy: bad-marked {provider}/{account} as {} launch={launch_id}",
                classification.label()
            );
        }
        Ok(Ok(Some(MarkWrite::AlreadyCovered(_)))) => {
            log::info!(
                "egress-proxy: {provider}/{account} already bad-marked at least as long as {} \
                 — not re-marked launch={launch_id}",
                classification.label()
            );
        }
        Ok(Ok(Some(MarkWrite::Superseded(release)))) => {
            log::info!(
                "egress-proxy: {provider}/{account} was released at {} after this {} answer \
                 ({observed_at}) — not re-marked launch={launch_id}",
                release.released_at,
                classification.label()
            );
        }
        Ok(Err(error)) => {
            log::warn!("egress-proxy: could not bad-mark for launch={launch_id}: {error}");
        }
        Err(error) => log::warn!("egress-proxy: bad-mark task failed launch={launch_id}: {error}"),
    }
}

/// One refusal the proxy saw, as [`mark_refusal`] writes it.
#[derive(Clone, Copy)]
pub(super) struct ProxyRefusal<'a> {
    pub(super) provider: &'a str,
    pub(super) account: &'a str,
    pub(super) model_class: Option<&'a str>,
    pub(super) classification: Classification,
    /// The horizon resolved for this response alone, and where it came from.
    pub(super) cooldown: u64,
    pub(super) source: crate::api_keys_pool::reset::CooldownSource,
    /// When the provider answered, Unix milliseconds.
    pub(super) observed_at_ms: u64,
    pub(super) launch_id: &'a str,
}

/// The pool write for one refusal the proxy saw at `observed_at_ms`, with the
/// horizon [`bad_mark_at_proxy`] resolved for this response alone:
/// [`backoff::refuse`]'s ladder for a Z.ai key's plain rate limit (#16600),
/// else the flat [`escalate_bad_until_for_class`] it always was.
///
/// Returns the store's answer for this refusal's class — `None` when the
/// ladder says there is nothing to hold (lapsed, proved over, let go) — and
/// the holds of other classes it moved up a step. The flat default stands in for the
/// ladder only when its state cannot be read or written.
///
/// [`escalate_bad_until_for_class`]: crate::api_keys_pool::bad_marks::escalate_bad_until_for_class
pub(super) fn mark_refusal(
    root: &std::path::Path,
    refusal: &ProxyRefusal<'_>,
) -> Result<(Option<crate::api_keys_pool::MarkWrite>, Vec<crate::api_keys_pool::MarkWrite>), String>
{
    let ProxyRefusal {
        provider,
        account,
        model_class,
        classification,
        cooldown,
        source,
        observed_at_ms,
        launch_id,
    } = *refusal;
    let observed_at = observed_at_ms / 1000;
    let reason = |label: &str| {
        format!("{} (classified at the egress proxy; {label})", classification.label())
    };
    // The deadline is measured from the answer, as the log ingest's is.
    let flat = || {
        crate::api_keys_pool::bad_marks::escalate_bad_until_for_class(
            root,
            provider,
            account,
            &reason(source.label()),
            observed_at.saturating_add(cooldown),
            model_class,
            observed_at,
        )
    };
    if !backoff::applies(provider, classification, source) {
        return Ok((Some(flat()?), Vec::new()));
    }
    let refused = match backoff::refuse(
        root,
        account,
        model_class,
        observed_at_ms,
        &reason(backoff::LABEL),
    ) {
        Ok(refused) => refused,
        Err(error) => {
            log::warn!(
                "egress-proxy: {provider}/{account} has no usable local backoff state \
                     ({error}); holding for the default cooldown instead launch={launch_id}"
            );
            return Ok((Some(flat()?), Vec::new()));
        }
    };
    let written = match refused.outcome {
        backoff::Outcome::Held { mark, .. } => Some(mark),
        backoff::Outcome::Lapsed { cooldown } => {
            log::info!(
                "egress-proxy: {provider}/{account} refusal seen at {observed_at} was held for \
                 {cooldown}s ({}), already lapsed — not marked launch={launch_id}",
                backoff::LABEL
            );
            None
        }
        backoff::Outcome::ProvedOver => {
            log::info!(
                "egress-proxy: {provider}/{account} admitted a request after this refusal \
                 ({observed_at}) — not marked launch={launch_id}"
            );
            None
        }
        backoff::Outcome::Evicted | backoff::Outcome::Uninvolved => {
            log::info!(
                "egress-proxy: {provider}/{account} refusal seen at {observed_at} is older than \
                 the ones its backoff streak counts — not marked launch={launch_id}"
            );
            None
        }
    };
    Ok((written, refused.resized))
}

/// The provider accepted a request on this launch's pool account (#16597),
/// running `model`: let this host's matching automatic marks go, and tell
/// the fleet.
///
/// Evidence is the admission itself — a 2xx is the provider saying the key is
/// good — stamped [`forward`]'s `answered_at`, before the body streamed. What
/// it releases is [`crate::api_keys_pool::fleet::recovered`]'s: the automatic
/// marks of this account, on this class or account-wide, that were seen
/// strictly before it. An operator's hold and any newer refusal still stand.
/// For a Z.ai key the same admission is an event of its local backoff
/// (#16600, [`backoff::recover`]), on the class it ran: the refusals that
/// class's success speaks for stop counting, the ones that remain take their
/// steps from the first again, and their holds are rewritten to match —
/// however late the admission is recorded. A hold the ladder wrote on
/// another class is not this success's to release, and stands (#17764).
pub(super) async fn recover_at_proxy(record: Record, model: String, observed_at_ms: u64) {
    let observed_at = observed_at_ms / 1000;
    let (Some(site), Some(account)) =
        (record.site().cloned(), record.pool_account().map(str::to_string))
    else {
        return;
    };
    let provider = record.provider.clone();
    let launch_id = record.launch_id.clone();
    let (marked, key) = (provider.clone(), account.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        // The release first, so it records the scope it let go (#16597)
        // before the backoff rewrites the holds the admission shortens.
        let released = fleet::recovered(&site, &marked, &key, Some(&model), observed_at);
        // #16600: the backoff runs whatever the release did, and a damaged
        // streak file must not keep the release from running.
        let recovered = if marked == backoff::PROVIDER {
            backoff::recover(&site.root, &key, Some(&model), observed_at_ms)
        } else {
            Ok(())
        };
        released.map(drop).and(recovered)
    })
    .await;
    match outcome {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            log::warn!(
                "egress-proxy: could not release {provider}/{account} launch={launch_id}: \
                 {error}"
            );
        }
        Err(error) => {
            log::warn!("egress-proxy: release task failed launch={launch_id}: {error}");
        }
    }
}

async fn refuse(
    stream: &mut TcpStream,
    refusal: Refusal,
    peer: SocketAddr,
    launch: Option<&str>,
) -> std::io::Result<()> {
    let (status, _) = refusal.status();
    log::warn!(
        "egress-proxy: refused request reason={} peer={peer} launch={}",
        refusal.token(),
        launch.unwrap_or("-")
    );
    write_status(stream, status, refusal.token()).await
}

async fn write_status(stream: &mut TcpStream, status: u16, token: &str) -> std::io::Result<()> {
    let body = format!("{{\"error\":\"loom-egress-proxy\",\"reason\":\"{token}\"}}");
    write_json(stream, status, &body).await
}

async fn write_json(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} \r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    stream.shutdown().await
}

#[cfg(test)]
mod reset_evidence_tests {
    use super::*;
    use crate::api_keys_pool::reset::{resolve_cooldown, CooldownSource};

    /// #12395: the proxy sees a Z.ai 5-hour refusal as a bare body plus the
    /// response headers. The body and header values are the live capture's
    /// (2026-11-16T11:07:07Z, log id suffix redacted). The mark must run to
    /// the stated reset in the provider's clock, 2 min 51 s away, not 8 h.
    #[test]
    fn a_zai_limit_body_is_held_to_its_reset_in_the_providers_clock() {
        let body = r#"{"error":{"code":"1308","message":"Usage limit reached for 5 hour. Your limit will reset at 2026-11-16 19:09:58"}}"#;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("date", "Mon, 16 Nov 2026 11:07:07 GMT".parse().unwrap());
        headers.insert("x-log-id", "20261116190707REDACTED".parse().unwrap());
        headers.insert("set-cookie", "REDACTED".parse().unwrap());
        let clock = capture_clock_headers(&headers);
        assert_eq!(clock.len(), 2, "only the two clock headers: {clock:?}");
        assert!(capture_usage_headers(&headers).is_empty());

        let classification = classify_response(429, body).unwrap();
        assert_eq!(classification, Classification::Exhausted);
        let seen = 1_794_827_227;
        let text = reset_evidence(body, &[], &clock);
        assert_eq!(
            resolve_cooldown(classification, &text, seen, None),
            Some((171, CooldownSource::ProviderReset))
        );
    }
}

#[cfg(test)]
mod generation_model_tests {
    use super::*;

    #[test]
    fn generation_evidence_requires_a_supported_operation_and_uses_its_model() {
        let body = br#"{"model":"GLM-5.3-Flash#high","messages":[]}"#;
        for endpoint in ["/v1/messages", "/chat/completions", "/v1/responses"] {
            assert_eq!(generation_model("POST", endpoint, body).as_deref(), Some("glm-5.3-flash"));
        }
        for action in ["generateContent", "streamGenerateContent"] {
            let path = format!("/v1beta/models/gemini-3.5-flash:{action}");
            assert_eq!(generation_model("POST", &path, body).as_deref(), Some("gemini-3.5-flash"));
        }
        for (method, path) in [
            ("GET", "/v1/models"),
            ("POST", "/v1/messages/count_tokens"),
            ("POST", "/v1beta/models/gemini-3.5-flash:countTokens"),
            ("POST", "/v1/embeddings"),
            ("POST", "/v1/batches/responses"),
        ] {
            assert_eq!(generation_model(method, path, body), None, "{method} {path}");
        }
        assert_eq!(generation_model("POST", "/v1/messages", b"{}"), None);
    }
}
