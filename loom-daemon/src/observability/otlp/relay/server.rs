//! The receiver's HTTP/1.1 surface (Issue #10964).
//!
//! Hand-rolled over [`tokio::net::TcpListener`] for the same reason
//! `worker_spawn::egress_proxy::server` and `serve` are: the daemon has no
//! HTTP framework, and three `POST` paths do not justify adding one. The
//! framing itself — head, `Content-Length`, `chunked` — is
//! [`crate::http1_frame`], shared with the egress proxy; what is this
//! module's is who may speak and what is done with what they send.
//!
//! # What a request must be
//!
//! `POST /v1/logs`, `/v1/metrics` or `/v1/traces`, carrying
//! `Authorization: Bearer <token>` for a session this daemon launched and
//! that is still live, with an identity-encoded `application/x-protobuf` or
//! `application/json` body no larger than [`Limits::max_body`]. The token is
//! checked **before a byte of the body is read**, so an unauthenticated peer
//! cannot make the daemon buffer anything.
//!
//! Every refusal is an HTTP status, and nothing here indexes, unwraps or
//! trusts a length it did not check: a malformed request cannot panic the
//! daemon. Statuses follow OTLP/HTTP — `400` for a body that will never
//! decode (the client must not retry it), `503` when the connection cap is
//! reached (it may).
//!
//! # Time and memory
//!
//! A connection gets [`Limits::head_timeout`] (a few seconds) to present a
//! request head that passes authentication; only an authenticated request
//! gets the longer [`Limits::read_timeout`] for its body. A peer without a
//! token therefore holds one of the [`Limits::max_connections`] slots for
//! seconds, not half a minute. Connections past the cap are answered `503`
//! by at most as many short-lived tasks again, and simply closed beyond that.
//!
//! An authenticated body is then checked twice for size, because wire bytes
//! are not memory (see [`super::estimate`]): its decoded size is estimated
//! **before** decoding and refused past [`DecodeBudget::decoded`], and after
//! binding its encoded size is refused past [`DecodeBudget::bound`]. At most
//! [`Limits::decode_concurrency`] requests are decoded at once. Both refusals
//! are `413`.
//!
//! Each connection serves one request and is closed, which keeps the framing
//! trivial; an OTLP exporter batches, so it reconnects a few times a minute.
//!
//! The token never reaches a log line: refusals log a reason and the peer's
//! loopback port, nothing from the request.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::super::transport::Signal;
use super::forward::{Batch, RelayQueue};
use super::sanitize::{self, Encoding};
use crate::http1_frame::{read_body, read_head, FrameError, Head, MissingLength};
use crate::observability::agent_relay::Relay;

/// Per-request bounds.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Request line plus headers.
    pub max_head: usize,
    /// Decoded body.
    pub max_body: usize,
    /// Connections served at once.
    pub max_connections: usize,
    /// Wall-clock budget to receive and authenticate the request head.
    pub head_timeout: Duration,
    /// Wall-clock budget to receive an authenticated request's body.
    pub read_timeout: Duration,
    /// Requests decoded and sanitized at once.
    pub decode_concurrency: usize,
    /// Size budgets relative to the wire size.
    pub budget: DecodeBudget,
}

/// How large a request may become, relative to the bytes it arrived in.
#[derive(Debug, Clone, Copy)]
pub(super) struct DecodeBudget {
    /// Decoded-size estimate allowed per wire byte.
    pub decoded_factor: usize,
    /// Added to every request's decoded allowance (headroom for small ones).
    pub decoded_slack: usize,
    /// Ceiling on any request's decoded-size estimate.
    pub decoded_max: usize,
    /// Encoded size after binding allowed per wire byte.
    pub bound_factor: usize,
    /// Added to every request's bound allowance: a small request gains a
    /// whole daemon-built resource.
    pub bound_slack: usize,
}

impl DecodeBudget {
    /// The decoded-size estimate a `wire`-byte request may reach.
    pub(super) fn decoded(&self, wire: usize) -> usize {
        wire.saturating_mul(self.decoded_factor)
            .saturating_add(self.decoded_slack)
            .min(self.decoded_max)
    }

    /// The encoded size after binding a `wire`-byte request may reach.
    pub(super) fn bound(&self, wire: usize) -> usize {
        wire.saturating_mul(self.bound_factor)
            .saturating_add(self.bound_slack)
    }
}

impl Default for DecodeBudget {
    fn default() -> Self {
        DecodeBudget {
            decoded_factor: 8,
            decoded_slack: 1024 * 1024,
            decoded_max: super::MAX_DECODED_BYTES,
            bound_factor: 4,
            bound_slack: 64 * 1024,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_head: 16 * 1024,
            max_body: super::MAX_BODY_BYTES,
            max_connections: super::MAX_CONNECTIONS,
            head_timeout: Duration::from_secs(3),
            read_timeout: Duration::from_secs(30),
            decode_concurrency: super::DECODE_CONCURRENCY,
            budget: DecodeBudget::default(),
        }
    }
}

/// Lifetime counters, for tests and the periodic refusal log line.
#[derive(Debug, Default)]
pub(super) struct Counters {
    pub accepted: AtomicU64,
    pub unauthorized: AtomicU64,
    pub malformed: AtomicU64,
    pub too_large: AtomicU64,
    pub busy: AtomicU64,
}

/// Everything a connection handler needs.
pub(super) struct Receiver {
    relay: Arc<Relay>,
    queues: Vec<Arc<RelayQueue>>,
    limits: Limits,
    permits: Arc<tokio::sync::Semaphore>,
    /// Tasks answering connections past the cap.
    refusals: Arc<tokio::sync::Semaphore>,
    decodes: Arc<tokio::sync::Semaphore>,
    pub(super) counters: Counters,
}

impl Receiver {
    pub(super) fn new(
        relay: Arc<Relay>,
        queues: Vec<Arc<RelayQueue>>,
        limits: Limits,
    ) -> Arc<Self> {
        Arc::new(Receiver {
            relay,
            queues,
            permits: Arc::new(tokio::sync::Semaphore::new(limits.max_connections.max(1))),
            refusals: Arc::new(tokio::sync::Semaphore::new(limits.max_connections.max(1))),
            decodes: Arc::new(tokio::sync::Semaphore::new(limits.decode_concurrency.max(1))),
            limits,
            counters: Counters::default(),
        })
    }

    /// Connection slots free right now.
    #[cfg(test)]
    pub(super) fn permits_available(&self) -> usize {
        self.permits.available_permits()
    }
}

/// Accept loop. Runs until the task is dropped.
pub(super) async fn serve(listener: TcpListener, receiver: Arc<Receiver>) {
    loop {
        let Ok((mut stream, peer)) = listener.accept().await else {
            // A transient accept failure (fd exhaustion) must not spin.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(permit) = receiver.permits.clone().try_acquire_owned() else {
            receiver.counters.busy.fetch_add(1, Ordering::Relaxed);
            // Answering takes a task; those are capped too. Past the cap the
            // connection is just closed (dropped here).
            if let Ok(refusal) = receiver.refusals.clone().try_acquire_owned() {
                tokio::spawn(async move {
                    let _refusal = refusal;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        respond(&mut stream, Refusal::Busy.status(), None),
                    )
                    .await;
                });
            }
            continue;
        };
        let receiver = receiver.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let refusal = match handle(&mut stream, &receiver).await {
                Ok(encoding) => {
                    receiver.counters.accepted.fetch_add(1, Ordering::Relaxed);
                    let _ = respond(&mut stream, 200, Some(encoding)).await;
                    return;
                }
                Err(refusal) => refusal,
            };
            refusal.count(&receiver.counters);
            log::debug!("agent-relay: refused a request from {peer}: {}", refusal.reason());
            let _ = respond(&mut stream, refusal.status(), None).await;
        });
    }
}

/// Why a request was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    Closed,
    BadRequest,
    NotFound,
    MethodNotAllowed,
    Unauthorized,
    LengthRequired,
    TooLarge,
    UnsupportedMedia,
    Timeout,
    Busy,
}

impl Refusal {
    pub(super) fn status(self) -> u16 {
        match self {
            Refusal::Closed | Refusal::BadRequest => 400,
            Refusal::Unauthorized => 401,
            Refusal::NotFound => 404,
            Refusal::MethodNotAllowed => 405,
            Refusal::Timeout => 408,
            Refusal::LengthRequired => 411,
            Refusal::TooLarge => 413,
            Refusal::UnsupportedMedia => 415,
            Refusal::Busy => 503,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Refusal::Closed => "connection closed mid-request",
            Refusal::BadRequest => "malformed request",
            Refusal::NotFound => "unknown path",
            Refusal::MethodNotAllowed => "method not allowed",
            Refusal::Unauthorized => "no live session for the presented credential",
            Refusal::LengthRequired => "no body length",
            Refusal::TooLarge => "request too large, or out of proportion to its wire size",
            Refusal::UnsupportedMedia => "unsupported content type or encoding",
            Refusal::Timeout => "request not received in time",
            Refusal::Busy => "connection limit reached",
        }
    }

    fn count(self, counters: &Counters) {
        let counter = match self {
            Refusal::Unauthorized => &counters.unauthorized,
            Refusal::TooLarge => &counters.too_large,
            Refusal::Busy => &counters.busy,
            _ => &counters.malformed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl From<FrameError> for Refusal {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::Closed => Refusal::Closed,
            FrameError::BadRequest => Refusal::BadRequest,
            FrameError::LengthRequired => Refusal::LengthRequired,
            FrameError::TooLarge => Refusal::TooLarge,
        }
    }
}

/// What an authenticated request head established.
struct Admitted {
    head: Head,
    leftover: Vec<u8>,
    signal: Signal,
    encoding: Encoding,
    bound: crate::observability::agent_relay::BoundIdentity,
}

/// Read the head and authenticate it. Nothing of the body is read.
async fn admit(stream: &mut TcpStream, receiver: &Receiver) -> Result<Admitted, Refusal> {
    let (raw, leftover) = read_head(stream, receiver.limits.max_head).await?;
    let head = Head::parse(&raw).ok_or(Refusal::BadRequest)?;
    let signal = match head.path() {
        "/v1/logs" => Signal::Logs,
        "/v1/metrics" => Signal::Metrics,
        "/v1/traces" => Signal::Traces,
        _ => return Err(Refusal::NotFound),
    };
    if !head.method.eq_ignore_ascii_case("POST") {
        return Err(Refusal::MethodNotAllowed);
    }
    // Attribution: the token, and only the token, names the session.
    let bound = bearer(&head)
        .and_then(|token| receiver.relay.authorize(token))
        .ok_or(Refusal::Unauthorized)?;
    if head
        .single_header("content-encoding")?
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("identity"))
    {
        return Err(Refusal::UnsupportedMedia);
    }
    let encoding = head
        .single_header("content-type")?
        .and_then(Encoding::from_content_type)
        .ok_or(Refusal::UnsupportedMedia)?;
    Ok(Admitted {
        head,
        leftover,
        signal,
        encoding,
        bound,
    })
}

/// Serve one request: authenticate, read, size-check, sanitize, enqueue.
async fn handle(stream: &mut TcpStream, receiver: &Receiver) -> Result<Encoding, Refusal> {
    let admitted = tokio::time::timeout(receiver.limits.head_timeout, admit(stream, receiver))
        .await
        .map_err(|_| Refusal::Timeout)??;
    let Admitted {
        head,
        leftover,
        signal,
        encoding,
        bound,
    } = admitted;
    let body = tokio::time::timeout(
        receiver.limits.read_timeout,
        read_body(stream, &head, leftover, receiver.limits.max_body, MissingLength::RequireLength),
    )
    .await
    .map_err(|_| Refusal::Timeout)??;
    let budget = receiver.limits.budget;
    // One decode at a time per permit: the estimate below bounds each
    // decode, this bounds how many run together.
    let _decode = receiver
        .decodes
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Refusal::Busy)?;
    // Estimating, decoding and the regex pass are CPU work proportional to
    // the body, so they run off the async workers.
    let batch = tokio::task::spawn_blocking(move || {
        let wire = body.len();
        let estimate = match encoding {
            Encoding::Protobuf => {
                super::estimate::protobuf(signal, &body).map_err(|()| Refusal::BadRequest)?
            }
            Encoding::Json => super::estimate::json(&body),
        };
        if estimate > budget.decoded(wire) {
            return Err(Refusal::TooLarge);
        }
        let mut payload =
            sanitize::decode(signal, encoding, &body).map_err(|()| Refusal::BadRequest)?;
        drop(body);
        let items = sanitize::bind_and_scrub(&mut payload, &bound);
        if payload.encoded_len() > budget.bound(wire) {
            return Err(Refusal::TooLarge);
        }
        Ok(Batch::new(
            &payload,
            items,
            bound.label(),
            sanitize::bound_resource(None, &bound),
        ))
    })
    .await
    .map_err(|_| Refusal::BadRequest)??;
    if batch.items > 0 {
        if let Some((last, rest)) = receiver.queues.split_last() {
            for queue in rest {
                queue.offer(batch.clone());
            }
            last.offer(batch);
        }
    }
    Ok(encoding)
}

/// The `Authorization: Bearer` credential, when there is exactly one.
fn bearer(head: &Head) -> Option<&str> {
    let value = head.single_header("authorization").ok()??;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Write a response and close. A success answers in the request's own
/// encoding with an empty `Export*ServiceResponse` (`{}` in JSON, zero bytes
/// in protobuf), as OTLP/HTTP specifies.
async fn respond(
    stream: &mut TcpStream,
    status: u16,
    encoding: Option<Encoding>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        _ => "Service Unavailable",
    };
    let (content_type, body): (&str, &[u8]) = match encoding {
        Some(Encoding::Json) => (Encoding::Json.content_type(), b"{}"),
        Some(Encoding::Protobuf) => (Encoding::Protobuf.content_type(), b""),
        None => ("text/plain", b""),
    };
    let retry = if status == 503 {
        "Retry-After: 1\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         {retry}Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;
    if status != 200 {
        discard_unread(stream).await;
    }
    Ok(())
}

/// After a refusal, read and discard a little of what the client is still
/// sending before the socket is closed. Closing with unread input makes the
/// kernel reset the connection, which can destroy the status line the client
/// has not read yet — it would see a broken pipe instead of the `401`/`413`
/// that explains it. Bounded in bytes and in time, so a refused peer cannot
/// hold the connection open by trickling.
async fn discard_unread(stream: &mut TcpStream) {
    const MAX_BYTES: usize = 256 * 1024;
    const IDLE: Duration = Duration::from_millis(20);
    const TOTAL: Duration = Duration::from_millis(250);
    let deadline = tokio::time::Instant::now() + TOTAL;
    let mut chunk = [0u8; 16 * 1024];
    let mut discarded = 0usize;
    while discarded < MAX_BYTES && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(IDLE, stream.read(&mut chunk)).await {
            Ok(Ok(read)) if read > 0 => discarded += read,
            _ => break,
        }
    }
}
