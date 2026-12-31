//! Daemon comments a content-creation hold turned away, posted once after it
//! (#18046).
//!
//! Most daemon comment writers are retried by their own next pass: the
//! comment is their first write, so a held one leaves the state as it was. A
//! writer that has already moved the state (labels first, then the comment
//! saying why), or that runs once, would lose the comment. It posts through
//! [`run`], which keeps a held comment here and posts it after the hold.
//!
//! Only two answers queue a write: the captain's "wait" (nothing was sent)
//! and GitHub's content-creation block (it was refused), so posting it later
//! cannot post it twice. Any other failure stays the caller's, as before.
//!
//! The queue is one FIFO per process and stops at the first write still held,
//! so while the hold stands only the captain is asked, and only its one probe
//! reaches GitHub. It is in memory: a daemon restart drops what is queued.
//! The labels are the state; these comments explain them.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::GhInvocation;
use crate::cmd_out::{CmdOutcome, Unavailable};
use crate::fleet_dispatch::write_hold;

/// How often the queue is tried when nothing named a longer wait.
pub const RETRY: Duration = Duration::from_secs(30);

/// A queue this long is logged. Nothing is dropped: for some writers the
/// queued copy is the only retry there is.
pub const BACKLOG_WARN: usize = 256;

/// How one try at a queued write ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// It landed.
    Posted,
    /// Still held: try again, no sooner than `wait`.
    Held { wait: Duration },
    /// What it says is no longer true. Dropped unsent.
    Moot,
    /// It failed for a reason the hold does not explain. Not retried.
    Failed(String),
}

type Post = Box<dyn FnMut() -> Attempt + Send>;

struct Owed {
    key: String,
    not_before: Instant,
    post: Post,
}

fn queue() -> MutexGuard<'static, VecDeque<Owed>> {
    static QUEUE: Mutex<VecDeque<Owed>> = Mutex::new(VecDeque::new());
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep `post` to be tried after `wait`. A write already queued under `key`
/// is replaced, in its place: one write is owed once.
pub fn owe(key: String, wait: Duration, post: impl FnMut() -> Attempt + Send + 'static) {
    let entry = Owed {
        key,
        not_before: Instant::now() + wait,
        post: Box::new(post),
    };
    let mut queue = queue();
    if let Some(queued) = queue.iter_mut().find(|o| o.key == entry.key) {
        *queued = entry;
    } else {
        queue.push_back(entry);
        if queue.len().is_multiple_of(BACKLOG_WARN) {
            log::warn!("owed_writes: {} comments are held (#18046)", queue.len());
        }
    }
    drop(queue);
    start_worker();
}

/// The write under `key` landed by another road: nothing is owed for it.
pub fn paid(key: &str) {
    queue().retain(|o| o.key != key);
}

/// How many writes are queued.
#[must_use]
pub fn pending() -> usize {
    queue().len()
}

/// Post what is due, oldest first, stopping at the first one still held.
/// Returns how many landed. Blocking: never on a tokio runtime worker.
pub fn flush() -> usize {
    flush_at(Instant::now())
}

/// [`flush`] on the clock reading `now`.
pub(crate) fn flush_at(now: Instant) -> usize {
    let mut posted = 0;
    loop {
        // Taken out of the queue so it is not locked while the write runs.
        let next = {
            let mut queue = queue();
            match queue.front() {
                Some(owed) if owed.not_before <= now => queue.pop_front(),
                _ => None,
            }
        };
        let Some(mut owed) = next else { return posted };
        match (owed.post)() {
            Attempt::Posted => posted += 1,
            Attempt::Held { wait } => {
                owed.not_before = now + wait;
                let mut queue = queue();
                if !queue.iter().any(|o| o.key == owed.key) {
                    queue.push_front(owed);
                }
                return posted;
            }
            Attempt::Moot => {
                log::info!("owed_writes: a held comment was overtaken; not posted (#18046)");
            }
            Attempt::Failed(why) => {
                log::warn!("owed_writes: a held comment could not be posted: {why} (#18046)");
            }
        }
    }
}

/// The one thread that drains the queue, started by the first write owed.
/// A test drains it itself ([`flush_at`]).
fn start_worker() {
    #[cfg(not(test))]
    {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("owed-writes".to_string())
                .spawn(|| loop {
                    std::thread::sleep(RETRY);
                    flush();
                });
            if let Err(e) = spawned {
                log::warn!("owed_writes: no thread to post held comments: {e} (#18046)");
            }
        });
    }
}

/// How long a refusal or a deferral says to wait, `None` for any other
/// `error` text (a `String`-typed caller's).
#[must_use]
pub fn held_wait(error: &str) -> Option<Duration> {
    if crate::fleet_dispatch::write_permit::Settled::is_deferral(error) {
        return Some(RETRY);
    }
    // GitHub refused it: nothing sooner than the hold it arms.
    crate::writer_limit::ContentBlock::classify(crate::writer_limit::WriterStage::LeasePost, error)
        .map(|block| {
            block
                .retry_after_s
                .map_or(write_hold::DEFAULT_HOLD, Duration::from_secs)
        })
}

/// What a `String`-typed post says ([`held_wait`] of its error).
#[must_use]
pub fn attempt_of_post(posted: Result<(), String>) -> Attempt {
    match posted {
        Ok(()) => Attempt::Posted,
        Err(e) => held_wait(&e).map_or(Attempt::Failed(e), |wait| Attempt::Held { wait }),
    }
}

/// What a `gh` run says about the write it carried.
#[must_use]
pub fn attempt_of(outcome: &CmdOutcome) -> Attempt {
    match outcome {
        CmdOutcome::Ran(out) if out.status.success() => Attempt::Posted,
        CmdOutcome::Ran(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            match held_wait(&stderr) {
                Some(wait) => Attempt::Held { wait },
                None => Attempt::Failed(stderr.trim().to_string()),
            }
        }
        CmdOutcome::Unavailable(Unavailable::WriteDeferred { retry_after_s, .. }) => {
            Attempt::Held {
                wait: retry_after_s
                    .map_or(RETRY, Duration::from_secs)
                    .min(write_hold::MAX_HOLD),
            }
        }
        CmdOutcome::Unavailable(why) => Attempt::Failed(why.to_string()),
    }
}

/// Run the comment `inv`, whose writer will not try it again: held, it is
/// queued and posted after the hold. The caller gets this run's outcome.
///
/// The queued write is this argv run again, so it must carry its own body:
/// not one in a temp file the caller removes (`--input <file>`).
pub fn run(inv: GhInvocation) -> CmdOutcome {
    run_if(inv, || Box::new(|| Some(true)))
}

/// Whether a queued write should still be sent: `None` when that cannot be
/// read now.
pub type Stands = Box<dyn FnMut() -> Option<bool> + Send>;

/// [`run`] for a comment a later event can overtake. `bind` is called only
/// when the write is held, to record what it answers; the [`Stands`] it
/// returns is asked before each replay.
pub fn run_if(inv: GhInvocation, bind: impl FnOnce() -> Stands) -> CmdOutcome {
    // One write: the same argv from the same checkout.
    let key = format!("{:?} {:?}", inv.cwd, inv.args);
    let again = inv.clone();
    let operation = inv.operation().as_str();
    let outcome = inv.run();
    match attempt_of(&outcome) {
        Attempt::Posted => paid(&key),
        Attempt::Held { wait } => {
            log::info!("owed_writes: {operation} is held; it is posted after the hold (#18046)");
            let mut stands = bind();
            owe(key, wait, move || match stands() {
                Some(true) => attempt_of(&again.clone().run()),
                Some(false) => Attempt::Moot,
                None => Attempt::Held { wait: RETRY },
            });
        }
        // `attempt_of` never calls a run moot.
        Attempt::Failed(_) | Attempt::Moot => {}
    }
    outcome
}

/// [`run`] for a comment posted through [`crate::forge_comment`]: held, it is
/// queued. The caller gets this post's answer.
///
/// # Errors
///
/// As [`crate::forge_comment::post_comment`].
pub fn post_comment(
    gh: &Path,
    root: &Path,
    nwo: &str,
    number: u32,
    is_pr: bool,
    body: &str,
) -> Result<(), String> {
    let (gh, root) = (gh.to_path_buf(), root.to_path_buf());
    let (nwo, body) = (nwo.to_string(), body.to_string());
    let key = format!("{nwo}#{number} {body}");
    let post = move || {
        crate::forge_comment::post_comment(&gh, Some(&root), &nwo, number, is_pr, &body).map(|_| ())
    };
    let posted = post();
    match &posted {
        Ok(()) => paid(&key),
        Err(e) => {
            if let Some(wait) = held_wait(e) {
                log::info!("owed_writes: a comment on #{number} is held; it is posted after the hold (#18046)");
                owe(key, wait, move || attempt_of_post(post()));
            }
        }
    }
    posted
}

/// Drop everything queued, between tests.
#[cfg(test)]
pub(crate) fn clear_for_test() {
    queue().clear();
}

#[cfg(test)]
#[path = "owed_tests.rs"]
mod tests;
