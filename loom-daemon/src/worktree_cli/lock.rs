//! The repo-global worktree-add lock (#8195, epic #7810 slice 1).
//!
//! # Why this first
//!
//! `worktree.sh` performs 32 irreversible operations and has taken 26
//! fix-commits in six months, three of them data-loss classes. This lock is
//! what every one of those destructive paths is supposed to be standing
//! behind, and it has been wrong before: #6014/#6017 — *"narrow worktree-add
//! lock scope and verify release ownership"*.
//!
//! It is also the right size and shape to go first: ~135 shell lines, no forge
//! I/O, and a dedicated retained suite (`test-worktree-concurrency.sh`).
//!
//! # The contract, and the incident behind each part
//!
//! - **`mkdir` is the acquisition primitive.** It is atomic on every
//!   filesystem Loom runs on; a check-then-create would not be.
//! - **The lock is repo-GLOBAL, not per-issue.** `git worktree add` mutates
//!   `.git/worktrees/` for the whole repository, so two adds for different
//!   issues still race. The issue number is recorded as owner metadata only.
//! - **Release is token-verified (#6014).** A holder that has already been
//!   cleared and whose lock has been REASSIGNED must not delete the new
//!   holder's lock. Release therefore removes the directory only when the
//!   token it was handed still matches the one recorded inside. An empty
//!   token releases nothing: a caller that cannot prove ownership must never
//!   remove a lock, because the thing it would remove is someone else's.
//! - **Stale-PID recovery happens exactly once per acquisition.** A lock whose
//!   recorded owner is dead is broken and retried; but only one retry, so two
//!   processes racing to break the same stale lock cannot livelock.
//! - **A stale verdict is acted on only under the break guard (#15838).** The
//!   verdict is reached on one read of `owner.json` and used a moment later to
//!   remove the lock directory. Two waiters that read the same dead record
//!   could both act on it: the first breaks the stale lock and takes it, and
//!   the second then removes the first's LIVE lock — two holders, two
//!   concurrent `git worktree add`. So a breaker first takes a sibling
//!   `<lock>.break` directory with the same atomic `create_dir`, re-reads the
//!   record under it, and removes only a lock that still records exactly the
//!   acquisition it judged stale. Only a guard holder breaks a lock, so the
//!   lock cannot be broken and re-taken between that re-read and the remove.
//! - **An unreadable lock is broken on age, never sooner (#15836).** `mkdir`
//!   and the rename of `owner.json` into the new directory are two steps, and
//!   the record can also go missing or be truncated — a full disk left a
//!   0-byte one behind. Such a lock names no pid to probe and no token to
//!   match, so neither stale-PID recovery nor `release` could clear it, and it
//!   wedged every acquisition on the host until someone deleted it by hand.
//!   `acquire` now breaks it once it is older than the caller's whole timeout
//!   (a claimant between the two steps owns a fresh one), never breaks a
//!   readable lock whose owner is alive, and takes the lock back itself when
//!   its own record cannot be written. That verdict gets the same guard and
//!   re-check as the dead-PID one (#16312): under the break guard the lock
//!   must still name nobody and still be as old, so a waiter cannot remove
//!   one that another waiter broke and re-took after its age read.

use crate::script_helpers::now_iso;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What `owner.json` carries. Field names are contract: the retained suite and
/// `merge-pr.sh`'s diagnostics both read this file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Owner {
    // Every field defaults. The shell read this file with `awk`, one field at
    // a time, so a partial or older-format owner.json still yielded whatever
    // it did contain. Serde's all-or-nothing default made the port STRICTER in
    // a way that silently lost function: a lock written without a `token`
    // (the retained suite writes exactly that, and so did every lock taken
    // before #6014) failed to deserialise, so `owner_pid` was never read —
    // which killed BOTH the holder-PID diagnostic and stale-lock recovery. A
    // lock whose owner is dead then never got reclaimed and every acquisition
    // timed out.
    //
    // An empty or truncated file is the remaining way into that same state —
    // no pid can be read from it at all — and the age leg in `acquire` is what
    // reclaims those (#15836).
    #[serde(default)]
    pub issue: u32,
    #[serde(default)]
    pub owner_pid: u32,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub script: String,
    #[serde(default)]
    pub acquired_at: String,
}

impl Owner {
    /// The pid this record names, or `None` when it names none. 0 is serde's
    /// default, i.e. "the file did not say" — not a pid.
    fn pid(&self) -> Option<u32> {
        (self.owner_pid != 0).then_some(self.owner_pid)
    }

    /// Whether this record and `other` describe the same acquisition: same
    /// pid AND same token (#15838). The token is what keeps a lock re-created
    /// by a holder that merely reused the dead pid from passing for the
    /// stale one.
    fn is_same_acquisition(&self, other: &Owner) -> bool {
        self.owner_pid == other.owner_pid && self.token == other.token
    }
}

/// Why an acquisition failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// The deadline passed. Carries the holder's pid when one was readable, so
    /// the caller can name it — the suite asserts the pid appears in the
    /// timeout output.
    Timeout { holder_pid: Option<u32> },
    /// The lock directory's parent could not be created, or the lock was
    /// taken but its owner record could not be written. In the second case
    /// the lock is released again before returning (#15836): a directory
    /// nobody can prove ownership of is one nobody can release.
    Unusable(String),
}

/// The lock directory for this repository.
///
/// Derived from `git rev-parse --git-common-dir` so every linked worktree of
/// the same repository resolves to the SAME lock — which is the entire point
/// of a repo-global lock, and would silently not hold if this used
/// `--git-dir` (per-worktree) instead.
#[must_use]
pub fn locks_dir(repo: &Path) -> PathBuf {
    match crate::git_utils::git_common_dir(repo) {
        Some(abs) => {
            let abs = abs.canonicalize().unwrap_or(abs);
            abs.parent()
                .unwrap_or(Path::new("."))
                .join(".loom")
                .join("locks")
        }
        None => PathBuf::from(".loom/locks"),
    }
}

/// The lock itself. One per repository, named for the operation rather than
/// the issue — see the module docs.
#[must_use]
pub fn lock_path(repo: &Path) -> PathBuf {
    locks_dir(repo).join("worktree-add")
}

/// A one-shot acquisition token: pid, a high-resolution timestamp, and
/// randomness. All three, because two acquisitions by the same pid within the
/// same clock tick must still differ — the suite explicitly asserts that two
/// tokens are not identical before testing that a mismatched one is refused.
fn mint_token(pid: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{pid}-{nanos}-{}", rand_suffix())
}

fn rand_suffix() -> u32 {
    // Address-derived entropy; this needs to be distinct, not unpredictable.
    let x = Box::new(0u8);
    let a = std::ptr::addr_of!(*x) as usize;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as usize);
    ((a ^ t) & 0x7fff) as u32
}

/// The pid recorded in a lock, if the file is readable and parseable.
fn recorded(lock: &Path) -> Option<Owner> {
    let text = std::fs::read_to_string(lock.join("owner.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// How long ago `path` was last modified, or `None` when that cannot be read
/// or lies in the future. `None` is the fail-closed answer: a guard that
/// cannot be aged is never reclaimed.
fn age_of(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    SystemTime::now().duration_since(modified).ok()
}

/// How long a break guard must have existed before a waiter treats it as
/// abandoned and takes it over (#15838).
///
/// A guard is held for microseconds — the re-read and the remove — so one
/// that has been there for seconds was left by a breaker that was killed
/// mid-break. Reclaiming it is the same read-then-remove shape one level
/// down, and is deliberately not closed: two waiters that both find an
/// abandoned guard can each remove it and each re-create it, and both then
/// believe they hold it, which re-opens the window in the module docs for as
/// long as they overlap. That takes a breaker killed inside a microsecond
/// hold, a wait of at least this long, and a second collision inside another
/// microsecond hold, so it is accepted rather than stacked with a third
/// guard.
const BREAK_GUARD_STALE_AFTER: Duration = Duration::from_secs(5);

/// The break guard of `lock` (#15838): a sibling directory, never a child,
/// so that removing the lock cannot remove the guard with it.
fn break_guard_path(lock: &Path) -> PathBuf {
    let mut guard = lock.as_os_str().to_owned();
    guard.push(".break");
    PathBuf::from(guard)
}

/// What a waiter found once it had judged a lock stale and tried to take the
/// break guard (#15838).
#[derive(Debug, Clone, Copy)]
enum Break {
    /// It removed the lock: the one break this acquisition is allowed.
    Broken,
    /// Under the guard the lock no longer was what this waiter had judged
    /// stale — another waiter broke that lock first and took it, or it was
    /// released. Nothing was removed.
    Reassigned,
    /// Another breaker holds the guard. Nothing was read or removed.
    GuardBusy,
}

/// Deletes a directory when dropped, so a guard is released on every path
/// out of the code that holds it.
struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

/// Take the break guard at `guard`: `true` when this caller holds it.
fn take_break_guard(guard: &Path) -> bool {
    if std::fs::create_dir(guard).is_ok() {
        return true;
    }
    // It exists: a breaker is inside its microsecond hold, or was killed
    // there. Age is the only evidence between the two. An owner pid written
    // into the guard would not remove the need for it — a guard whose owner
    // is not written yet reads the same as one whose owner never will be —
    // and a guard that cannot be aged is never reclaimed.
    if !age_of(guard).is_some_and(|age| age >= BREAK_GUARD_STALE_AFTER) {
        return false;
    }
    let _ = std::fs::remove_dir_all(guard);
    std::fs::create_dir(guard).is_ok()
}

/// The age leg's verdict on `lock` (#15836), given the pid its record named
/// when read — `None` when it named none. Such a lock offers no pid to probe
/// and no token to match, so age is the only evidence left, and it counts
/// only once the lock is older than this caller's ENTIRE wait: a claimant
/// that has `mkdir`ed but not yet renamed its record into place owns a fresh
/// one. A zero timeout ages nothing, since every lock is 0s old.
fn unreadable_and_aged(lock: &Path, holder_pid: Option<u32>, timeout: Duration) -> bool {
    holder_pid.is_none() && !timeout.is_zero() && age_of(lock).is_some_and(|age| age >= timeout)
}

/// Break the lock this waiter judged stale (#15838).
///
/// The guard comes first and the verdict is tested once more under it, on a
/// fresh read: only a lock that still is what it was judged to be is removed.
/// While the guard is held no other breaker can remove the lock, so it cannot
/// be broken and re-taken between that re-test and the remove.
///
/// `still_stale` is what tells the two legs apart. The dead-PID leg re-reads
/// the record and asks whether it is still the acquisition judged stale. The
/// age leg (#16312) has no acquisition to match, so it asks the verdict
/// itself again — the lock still names nobody, and is still as old. A lock
/// re-taken since the verdict is young and records its new owner, so it fails
/// both.
fn break_stale(lock: &Path, still_stale: impl Fn(&Path) -> bool) -> Break {
    let guard = break_guard_path(lock);
    if !take_break_guard(&guard) {
        return Break::GuardBusy;
    }
    let _held = RemoveOnDrop(&guard);
    if !still_stale(lock) {
        return Break::Reassigned;
    }
    let _ = std::fs::remove_dir_all(lock);
    Break::Broken
}

/// Take the lock on behalf of `owner_pid`, or fail when `timeout` elapses.
///
/// # Why the owner pid is a PARAMETER
///
/// A lock is only a lock for as long as some process is alive to hold it, and
/// `acquire`'s stale-PID recovery reclaims one whose owner has died. In the
/// shell that owner was `$$` — `worktree.sh` itself, alive for the whole
/// critical section.
///
/// Porting the acquisition into a subcommand breaks that by construction: the
/// CLI process exits the moment it prints the token, so recording
/// `std::process::id()` writes a lock owned by an already-dead pid, and the
/// very next `acquire` reclaims it as stale. Two callers then hold it at once,
/// which is the condition the lock exists to prevent — and it looks like it
/// works, because acquisition always succeeds.
///
/// Caught by driving the CLI twice in a row rather than by the unit tests,
/// which hold the lock inside one live test process and so cannot see it. The
/// caller passes its OWN pid.
///
/// # Errors
/// [`AcquireError::Timeout`] when the deadline passes, carrying the holder's
/// pid when readable; [`AcquireError::Unusable`] when the locks directory
/// cannot be created, or when the lock was taken but its owner record could
/// not be written — the lock is given back first, so nothing is left behind
/// for the next caller to wedge on.
pub fn acquire(
    repo: &Path,
    issue: u32,
    owner_pid: u32,
    timeout: Duration,
    poll: Duration,
) -> Result<String, AcquireError> {
    acquire_with(repo, issue, owner_pid, timeout, poll, record_owner, &|| {})
}

/// What [`acquire_with`] does in the gap #15838 is about: after it has judged
/// a lock stale — a record naming a dead owner, or an age read (#16312) — and
/// before it acts on that. A parameter for one reason — a unit test can let a
/// second waiter break the same stale lock and take it inside the gap, which
/// no arrangement of two threads can be relied on to produce.
type StaleVerdictHook<'a> = &'a dyn Fn();

/// How [`acquire_with`] writes a fresh lock's `owner.json`. A parameter for
/// one reason: a unit test can fail that write without having to fill a disk.
type RecordOwner = fn(&Path, &Owner) -> io::Result<()>;

/// Write `owner` into the lock directory `lock`, atomically: a staged temp
/// file renamed into place, so a concurrent reader sees the previous record
/// or the new one, never a half-written one.
fn record_owner(lock: &Path, owner: &Owner) -> io::Result<()> {
    let json = serde_json::to_string_pretty(owner).map_err(io::Error::other)?;
    crate::fs_util::write_atomic(
        &lock.join("owner.json"),
        (json + "\n").as_bytes(),
        crate::fs_util::AtomicOpts::default(),
    )
}

fn acquire_with(
    repo: &Path,
    issue: u32,
    owner_pid: u32,
    timeout: Duration,
    poll: Duration,
    record: RecordOwner,
    after_stale_verdict: StaleVerdictHook,
) -> Result<String, AcquireError> {
    let dir = locks_dir(repo);
    std::fs::create_dir_all(&dir).map_err(|e| AcquireError::Unusable(e.to_string()))?;
    let lock = lock_path(repo);

    let started = Instant::now();
    let mut stale_retry_done = false;

    loop {
        // `create_dir` (not `create_dir_all`) is the atomic primitive: it
        // fails when the directory already exists, which is what makes it a
        // lock at all.
        if std::fs::create_dir(&lock).is_ok() {
            let token = mint_token(owner_pid);
            let owner = Owner {
                issue,
                owner_pid,
                token: token.clone(),
                script: "worktree.sh".to_string(),
                acquired_at: now_iso(),
            };
            // A lock is HELD only once its owner is on disk. Before #15836
            // this write was best-effort and acquisition reported `Ok`
            // regardless: on a full disk it left a 0-byte owner.json — a lock
            // no `release` could remove (its token was never recorded) and no
            // `acquire` could reclaim, so every worktree.sh on the host timed
            // out until someone deleted the directory by hand. A failed write
            // now gives the lock straight back. Nobody else can have touched
            // a directory this fresh: it names no dead pid to break on, and
            // the age leg below waits a whole `timeout`.
            if let Err(e) = record(&lock, &owner) {
                let _ = std::fs::remove_dir_all(&lock);
                return Err(AcquireError::Unusable(format!(
                    "cannot record the owner of {}: {e}",
                    lock.display()
                )));
            }
            return Ok(token);
        }

        let mut holder = recorded(&lock);
        let mut holder_pid = holder.as_ref().and_then(Owner::pid);

        // Stale-lock recovery, ONCE. Two processes racing to break the same
        // dead lock must not livelock breaking each other's fresh one.
        //
        // #15838 / #16312: either verdict is about a read taken a moment ago,
        // and another waiter may have broken that lock and taken it since. It
        // is acted on only under the break guard, against a re-verification
        // made there.
        if !stale_retry_done {
            // Leg 1: a readable record naming a dead owner. Decisive, at once.
            let judged_stale = holder.as_ref().filter(|o| {
                o.pid()
                    .is_some_and(|pid| !crate::sweep_registry::is_pid_alive(pid))
            });
            // Leg 2 (#15836): no readable pid at all — the record is missing,
            // empty or truncated. Nothing here can probe such a holder.
            let judged_aged = unreadable_and_aged(&lock, holder_pid, timeout);
            let broken = if let Some(judged) = judged_stale {
                after_stale_verdict();
                Some(break_stale(&lock, |lock| {
                    recorded(lock).is_some_and(|now| now.is_same_acquisition(judged))
                }))
            } else if judged_aged {
                after_stale_verdict();
                Some(break_stale(&lock, |lock| {
                    unreadable_and_aged(lock, recorded(lock).as_ref().and_then(Owner::pid), timeout)
                }))
            } else {
                None
            };
            if let Some(broken) = broken {
                match broken {
                    Break::Broken => {
                        stale_retry_done = true;
                        continue;
                    }
                    Break::Reassigned => {
                        // The lock is somebody else's now. Name them, not the
                        // pid judged dead, should this be the iteration that
                        // runs out of time.
                        holder = recorded(&lock);
                        holder_pid = holder.as_ref().and_then(Owner::pid);
                    }
                    // Another breaker is mid-break. Wait like any other
                    // waiter rather than spin on the guard.
                    Break::GuardBusy => {}
                }
            }
        }

        if started.elapsed() >= timeout {
            return Err(AcquireError::Timeout { holder_pid });
        }
        std::thread::sleep(poll);
    }
}

/// Release the lock, but ONLY if `token` still matches what the lock records.
///
/// Always succeeds from the caller's point of view: releasing a lock you no
/// longer own is not an error, it is a no-op, and that is the whole design.
/// An empty token releases nothing.
pub fn release(repo: &Path, token: &str) {
    if token.is_empty() {
        return;
    }
    let lock = lock_path(repo);
    if !lock.is_dir() {
        return;
    }
    // #6014: our acquisition may already have been cleared and the directory
    // REASSIGNED to a live holder. Removing it then would delete a lock we do
    // not own, which is the race this check exists for.
    match recorded(&lock) {
        Some(o) if o.token == token => {
            let _ = std::fs::remove_dir_all(&lock);
        }
        // A lock with unreadable or absent metadata is NOT ours to remove
        // either: we cannot prove it, so we leave it. The stale-PID and age
        // paths in `acquire` are what reclaim a genuinely abandoned one.
        _ => {}
    }
}

#[cfg(test)]
mod tests;
