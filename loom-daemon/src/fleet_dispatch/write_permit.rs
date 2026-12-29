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
use crate::gh_invocation::route;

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

    /// The grant to answer with [`settle`] once the write is done, when the
    /// captain granted one and named it.
    #[must_use]
    pub fn permit(&self) -> Option<&Permit> {
        match self {
            Self::Granted { permit } => permit.as_ref(),
            _ => None,
        }
    }

    /// The deferral, when the captain said to wait.
    #[must_use]
    pub fn wait(&self) -> Option<(&str, Option<u64>)> {
        match self {
            Self::Wait {
                reason,
                retry_after_s,
            } => Some((reason.as_str(), *retry_after_s)),
            _ => None,
        }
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

/// What an error text begins with when a write was not sent because the
/// captain said to wait (#17578): the one a `String`-typed caller (the
/// `forge comment` and `forge create-issue` verbs) recognizes to exit
/// [`EXIT_DEFERRED`].
pub const DEFERRED_TOKEN: &str = crate::cmd_out::WRITE_DEFERRED_PREFIX;

/// `EX_TEMPFAIL`, the exit code of a write that must wait (the code
/// `create-issue.sh` and the `write-permit` verb already use).
pub const EXIT_DEFERRED: i32 = 75;

/// Set to `1` on a `gh` child whose content-creating write its parent
/// already asked the captain about — the daemon facade, which asked for its
/// own permit, or the claim, whose lease comment spent one on `/v1/claim`.
/// The agent `gh` front (`agent_gh`), when that child is itself `gh`, reads
/// it and does not ask again: one write, one permit.
pub const PERMITTED_ENV: &str = "LOOM_GH_WRITE_PERMITTED";

/// How long a write the daemon facade or the `gh` front gates waits for a
/// permit, from `LOOM_WRITE_PERMIT_WAIT_SECS` (a positive whole number of
/// seconds), else [`DEFAULT_WAIT`].
#[must_use]
pub fn wait_from_env() -> Duration {
    std::env::var("LOOM_WRITE_PERMIT_WAIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map_or(DEFAULT_WAIT, Duration::from_secs)
}

/// The class a `gh` argv's write asks a permit for, `None` when it creates
/// no content (`route::permit_class`): the one rule the daemon facade and
/// the `gh` front share, so a write cannot be paced on one path and free on
/// the other.
#[must_use]
pub fn class_for_argv(
    args: &[String],
    intent: crate::gh_invocation::AccessIntent,
    forge_op: Option<&str>,
) -> Option<Class> {
    class_of(route::permit_class(args, intent, forge_op)?)
}

/// Whether a daemon facade spawn or a `gh` front write may ask the captain
/// at all. `LOOM_WRITE_PERMIT=off` turns the asking off for a process (an
/// operator's escape hatch: the writes go unpaced, as before #17578). In
/// the unit-test binary it is also off unless the test opted in
/// ([`enable_for_test`]): a fleet host's own host-tier config says fleet
/// mode is on, so a test that spawns a content-creating `gh` through the
/// facade would otherwise ask the real captain and spend the fleet's
/// permits.
#[must_use]
pub fn asking_enabled() -> bool {
    if std::env::var("LOOM_WRITE_PERMIT").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return false;
    }
    #[cfg(test)]
    {
        TEST_ASKING.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// Opt this thread into the asking ([`asking_enabled`]) for one test.
#[cfg(test)]
pub(crate) fn enable_for_test() {
    TEST_ASKING.with(|c| c.set(true));
}

#[cfg(test)]
thread_local! {
    static TEST_ASKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The workspace whose config says whether this host is in fleet mode: the
/// one the filing lock uses (`LOOM_WORKSPACE_ROOT`, else the cwd).
#[must_use]
pub fn ambient_root() -> std::path::PathBuf {
    super::filing::workspace_root()
}

/// How a granted write ended, for [`settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// The write reached GitHub: it landed, or GitHub refused it for a
    /// reason that is not the content-creation block (an ordinary error the
    /// caller reports through its own path). A probe's end lifts the hold.
    Landed,
    /// GitHub refused it as content creation: the hold arms, for
    /// `retry_after_s` when the refusal named it.
    Blocked { retry_after_s: Option<u64> },
}

impl Settled {
    /// What a `gh` call's exit and stderr say: the content-creation block
    /// (`writer_limit::ContentBlock`) when its text carries one, else
    /// [`Settled::Landed`] — GitHub answered the request, whatever else it
    /// said, so content creation is not blocked.
    #[must_use]
    pub fn of(success: bool, stderr: &str) -> Self {
        if !success {
            if let Some(block) = crate::writer_limit::ContentBlock::classify(
                crate::writer_limit::WriterStage::LeasePost,
                stderr,
            ) {
                return Self::Blocked {
                    retry_after_s: block.retry_after_s,
                };
            }
        }
        Self::Landed
    }

    /// Whether `text` (an error a caller received) says a write was not sent
    /// because the captain said to wait.
    #[must_use]
    pub fn is_deferral(text: &str) -> bool {
        text.contains(DEFERRED_TOKEN)
    }

    /// What a facade run ([`crate::gh_invocation::GhInvocation::execute`])
    /// says: a captured run's exit and stderr ([`Self::of`]); anything else
    /// reached GitHub or may have ([`Self::Landed`]). `None` when `gh` could
    /// not be started: nothing was sent, so the permit is left to lapse at
    /// the captain rather than answered as landed.
    #[must_use]
    pub fn of_run(
        result: &Result<crate::gh_invocation::GhCompletion, crate::proc_exec::ExecError>,
    ) -> Option<Self> {
        use crate::gh_invocation::GhCompletion;
        use crate::proc_exec::{Completion, ExecError};
        match result {
            Ok(GhCompletion::Captured(Completion::Exited(out))) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                Some(Self::of(out.status.success(), &stderr))
            }
            Ok(GhCompletion::Captured(Completion::TimedOut { stderr, .. })) => {
                let text = String::from_utf8_lossy(stderr);
                Some(Self::of(false, &text))
            }
            Ok(_) => Some(Self::Landed),
            Err(ExecError::Spawn(_)) => None,
            Err(ExecError::Collect(_)) => Some(Self::Landed),
        }
    }
}

/// Answer a granted permit once its write is done (#17575): [`done`] with
/// `landed`, or with the block and its `Retry-After`. `None` (fleet mode
/// off, a fail-open, a grant that named no permit) answers nothing.
pub fn settle(permit: &Option<Permit>, settled: Settled) {
    let Some(permit) = permit else { return };
    match settled {
        Settled::Landed => done(permit, true, None),
        Settled::Blocked { retry_after_s } => done(permit, false, retry_after_s),
    }
}

/// Ask the captain for `writer`'s `class` write, waiting at most `wait`
/// while the identity is out (one request is always made, even at a zero
/// wait). Blocking: never call it inline on a tokio runtime worker.
#[must_use]
pub fn acquire(root: &Path, writer: &str, class: Class, wait: Duration) -> Answer {
    acquire_for(root, writer, class, None, wait)
}

/// [`acquire`] naming the write's `operation`, which the call's span carries
/// beside its class (#18046).
#[must_use]
pub fn acquire_for(
    root: &Path,
    writer: &str,
    class: Class,
    operation: Option<&str>,
    wait: Duration,
) -> Answer {
    let Some(url) = worker::host_endpoint(root) else {
        return Answer::Off;
    };
    ask(&url, writer, class, operation, wait)
}

/// [`acquire`] against a known captain `url`.
#[must_use]
pub fn acquire_at(url: &str, writer: &str, class: Class, wait: Duration) -> Answer {
    ask(url, writer, class, None, wait)
}

fn ask(url: &str, writer: &str, class: Class, operation: Option<&str>, wait: Duration) -> Answer {
    let started = Instant::now();
    let mut facts = CallFacts {
        endpoint: proto::WRITE_PERMIT_PATH,
        write_class: Some(class.as_str()),
        operation: operation.map(str::to_string),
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
        "write_permit: the captain could not be asked ({}); writing a {} write ({}) unpaced \
         (fallback #{}, #17578)",
        detail.unwrap_or(token),
        facts.write_class.unwrap_or("?"),
        facts.operation.as_deref().unwrap_or("unnamed"),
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
            relaunch_in_s: None,
            gate: None,
            daemon_version: None,
        };
        client::post_blocking::<_, AckResponse>(&permit.url, proto::RELEASE_PATH, &request)
    } else {
        let request = proto::RefuseRequest {
            host_id: worker::host_id(),
            assignment_id: permit.id.clone(),
            reason: crate::writer_limit::CONTENT_BLOCK_OUTCOME.to_string(),
            retry_after_s,
            relaunch_in_s: None,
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
