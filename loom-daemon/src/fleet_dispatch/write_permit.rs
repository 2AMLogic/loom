//! The worker's side of the captain's content-creation budget (#17578).
//!
//! A content-creating write that stays direct — a verdict, a merge, a
//! proposal — asks the captain for a permit
//! ([`proto::WRITE_PERMIT_PATH`]) before it is made, as a claim's lease
//! comment does through the claim itself. The captain answers through the
//! one gate ([`super::write_gate`]): the fleet-wide hold, then the writer
//! identity's budget.
//!
//! - **Off** (`fleetDispatch.enabled` unset): no call, no span; the write
//!   goes as it did.
//! - **Granted**: the write may go. A grant carries a [`Permit`] the caller
//!   hands to [`done`]: always when GitHub blocked the write (it arms the
//!   fleet hold), and when it landed (which ends a probe, #17575).
//! - **Wait** ([`Answer::Wait`]): the identity has no permit free, or the
//!   hold stands, and none came within the bounded wait. The caller must
//!   not write yet. Once refused, a failed re-ask stays a wait.
//! - **Fail open**: no answer to the first ask, or this host is in fallback
//!   ([`super::fallback`], the hysteresis claims use): the write goes as it
//!   did, and the fallback is counted ([`fallbacks`]) and spanned.
//!
//! One `loom.fleet_dispatch.call` span per acquire and one per answer. The
//! shell path runs in the one-shot `fleet-dispatch write-permit` subcommand,
//! which registers the standalone ops sink itself (as `filing-lock` does,
//! #14129).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::client::{self, CallFacts};
use super::fallback::Mode;
use super::proto::{self, AckResponse, RefusalReason, WritePermitRequest, WritePermitResponse};
use super::worker;
use super::write_budget::Class;

/// The `reason` of an acquire that skipped the captain because this host
/// is in fallback.
pub const REASON_FALLBACK: &str = "fallback";
/// The `reason` of an acquire that gave up waiting.
pub const REASON_DEFERRED: &str = "deferred";

/// How long an acquire waits for a permit by default: about two refills at
/// the default rate, short enough for a step's path.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(30);

static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// How many acquires in this process fell open because the captain could
/// not be asked.
#[must_use]
pub fn fallbacks() -> u64 {
    FALLBACKS.load(Ordering::Relaxed)
}

/// A grant the caller answers with [`done`] once its write is made or
/// blocked (#17575).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permit {
    url: String,
    /// The captain's id for the grant, answered in place of an assignment
    /// id.
    pub id: String,
}

impl Permit {
    /// A permit `id` at the captain `url`, for a caller that took the
    /// grant in another process (the shell's `done`).
    #[must_use]
    pub fn new(url: &str, id: &str) -> Self {
        Self {
            url: url.to_string(),
            id: id.to_string(),
        }
    }
}

/// What the captain said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Fleet mode is off for this host.
    Off,
    /// The write may go; `permit` names the grant to answer. `None` only
    /// when the captain named none.
    Granted { permit: Option<Permit> },
    /// No permit within the wait: the write must wait.
    Wait {
        reason: String,
        retry_after_s: Option<u64>,
    },
    /// The captain could not be asked: the write goes as before.
    FailOpen { reason: String },
}

impl Answer {
    /// Whether the caller may write now.
    #[must_use]
    pub fn may_write(&self) -> bool {
        !matches!(self, Self::Wait { .. })
    }
}

/// `class` from its wire token.
#[must_use]
pub fn class_of(token: &str) -> Option<Class> {
    match token {
        "verdict" => Some(Class::Verdict),
        "proposal" => Some(Class::Proposal),
        _ => None,
    }
}

/// Ask the captain for `writer`'s `class` write, waiting at most `wait`
/// while the identity is out (one request is always made, even at a zero
/// wait). Blocking: never call it inline on a tokio runtime worker.
#[must_use]
pub fn acquire(root: &Path, writer: &str, class: Class, wait: Duration) -> Answer {
    let Some(url) = worker::host_endpoint(root) else {
        return Answer::Off;
    };
    acquire_at(&url, writer, class, wait)
}

/// [`acquire`] against a known captain `url`.
#[must_use]
pub fn acquire_at(url: &str, writer: &str, class: Class, wait: Duration) -> Answer {
    let started = Instant::now();
    let mut facts = CallFacts {
        endpoint: proto::WRITE_PERMIT_PATH,
        ..CallFacts::default()
    };
    if worker::mode() == Mode::Fallback {
        return fall_open(&mut facts, started, REASON_FALLBACK, None);
    }
    let request = WritePermitRequest {
        host_id: worker::host_id(),
        writer: writer.to_string(),
        class,
    };
    let deadline = started + wait;
    // The captain's last refusal: it stands until the captain says otherwise.
    let mut refused: Option<(String, Option<u64>)> = None;
    loop {
        match client::post_blocking::<_, WritePermitResponse>(
            url,
            proto::WRITE_PERMIT_PATH,
            &request,
        ) {
            Ok(answer) if answer.granted => {
                worker::observe(true, None);
                facts.status = Some(200);
                facts.result = client::RESULT_GRANTED;
                facts.reason = Some(class.as_str().to_string());
                facts.server_epoch = Some(answer.server_epoch);
                facts.assignment_id.clone_from(&answer.permit_id);
                facts.latency = started.elapsed();
                client::record(&facts);
                return Answer::Granted {
                    permit: answer
                        .permit_id
                        .filter(|id| !id.is_empty())
                        .map(|id| Permit::new(url, &id)),
                };
            }
            Ok(answer) => {
                worker::observe(true, None);
                let reason = answer
                    .reason
                    .unwrap_or(RefusalReason::Other)
                    .as_str()
                    .to_string();
                let retry = Duration::from_secs(answer.retry_after_s.unwrap_or(1).max(1));
                facts.status = Some(200);
                facts.result = client::RESULT_REFUSED;
                facts.reason = Some(reason.clone());
                facts.server_epoch = Some(answer.server_epoch);
                facts.retry_after_s = answer.retry_after_s;
                // Ask again no sooner than the captain said; a time past
                // the wait budget is the caller's to sit out.
                if retry > deadline.saturating_duration_since(Instant::now()) {
                    facts.latency = started.elapsed();
                    client::record(&facts);
                    log::warn!(
                        "write_permit: DEFERRING a {class:?} write as {writer} — {reason} (waited \
                         {}s)",
                        wait.as_secs()
                    );
                    return Answer::Wait {
                        reason,
                        retry_after_s: answer.retry_after_s,
                    };
                }
                refused = Some((reason, answer.retry_after_s));
                std::thread::sleep(retry);
            }
            Err(e) => {
                worker::observe(false, Some(&e));
                facts.status = e.status();
                let Some((reason, retry_after_s)) = refused else {
                    return fall_open(&mut facts, started, e.token(), Some(&e.to_string()));
                };
                facts.result = client::RESULT_ERROR;
                facts.reason = Some(e.token().to_string());
                facts.latency = started.elapsed();
                client::record(&facts);
                log::warn!(
                    "write_permit: DEFERRING a {class:?} write as {writer} — {reason}, and the \
                     re-ask failed ({e})"
                );
                return Answer::Wait {
                    reason,
                    retry_after_s,
                };
            }
        }
    }
}

/// Count and span a fallback to an unpaced write.
fn fall_open(facts: &mut CallFacts, started: Instant, token: &str, detail: Option<&str>) -> Answer {
    FALLBACKS.fetch_add(1, Ordering::Relaxed);
    facts.result = client::RESULT_ERROR;
    facts.reason = Some(token.to_string());
    facts.latency = started.elapsed();
    client::record(facts);
    log::warn!(
        "write_permit: the captain could not be asked ({}); writing unpaced (fallback #{}, #17578)",
        detail.unwrap_or(token),
        fallbacks()
    );
    Answer::FailOpen {
        reason: token.to_string(),
    }
}

/// Answer a permit (#17575): `landed` says its write landed (which lifts the
/// hold when it was the probe), else GitHub refused it as content creation,
/// `retry_after_s` being the refusal's `Retry-After` (the hold arms).
/// Best-effort: an unanswered probe lapses at the captain in 120 s.
pub fn done(permit: &Permit, landed: bool, retry_after_s: Option<u64>) {
    if worker::mode() == Mode::Fallback {
        return;
    }
    let started = Instant::now();
    let mut facts = CallFacts {
        endpoint: if landed {
            proto::RELEASE_PATH
        } else {
            proto::REFUSE_PATH
        },
        assignment_id: Some(permit.id.clone()),
        ..CallFacts::default()
    };
    let answer = if landed {
        let request = proto::ReleaseRequest {
            host_id: worker::host_id(),
            assignment_id: permit.id.clone(),
            outcome: "success".to_string(),
            fingerprint: None,
            kind: None,
        };
        client::post_blocking::<_, AckResponse>(&permit.url, proto::RELEASE_PATH, &request)
    } else {
        let request = proto::RefuseRequest {
            host_id: worker::host_id(),
            assignment_id: permit.id.clone(),
            reason: crate::writer_limit::CONTENT_BLOCK_OUTCOME.to_string(),
            retry_after_s,
        };
        client::post_blocking::<_, AckResponse>(&permit.url, proto::REFUSE_PATH, &request)
    };
    match answer {
        Ok(ack) => {
            worker::observe(true, None);
            facts.status = Some(200);
            facts.result = client::RESULT_OK;
            facts.reason = Some(
                if landed {
                    "success"
                } else {
                    "content_creation_blocked"
                }
                .to_string(),
            );
            facts.server_epoch = Some(ack.server_epoch);
        }
        Err(e) => {
            worker::observe(false, Some(&e));
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
            log::info!(
                "write_permit: the permit's answer got no reply ({e}); the captain lapses it"
            );
        }
    }
    facts.latency = started.elapsed();
    client::record(&facts);
}

#[cfg(test)]
#[path = "write_permit_tests.rs"]
mod tests;
