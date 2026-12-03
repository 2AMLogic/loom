//! Tests for the worktree-add lock.
//!
//! The #6014 ownership cases come first: they are the reason `release` takes a
//! token at all, and they are what a future simplification would delete.

use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().expect("tempdir");
    // A real repo, so `locks_dir` exercises the `--git-common-dir` path rather
    // than its fallback — the fallback is what a test would silently measure
    // otherwise.
    crate::test_git_helpers::run(d.path(), &["init", "-q"]);
    d
}

const FAST: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(10);

// --- #6014: release must prove ownership ---

#[test]
fn a_stale_holders_late_release_leaves_the_live_holders_lock_intact() {
    // The incident: holder A is cleared, the lock is reassigned to live holder
    // B, and A's late release then deleted B's lock. Two sessions proceeded
    // into `git worktree add` at once.
    let d = repo();
    let token_a = acquire(d.path(), 90, std::process::id(), FAST, POLL).expect("A acquires");
    release(d.path(), &token_a);

    let token_b = acquire(d.path(), 91, std::process::id(), FAST, POLL).expect("B acquires");
    assert_ne!(token_a, token_b, "two acquisitions must not share a token");

    // A releases late, with its now-stale token.
    release(d.path(), &token_a);

    assert!(lock_path(d.path()).is_dir(), "B's lock must survive A's stale release");
    let still = recorded(&lock_path(d.path())).expect("B's owner.json readable");
    assert_eq!(still.token, token_b, "the lock must still be B's");
}

#[test]
fn an_empty_token_releases_nothing() {
    // A caller that never held the lock, or already released it, cannot prove
    // ownership of anything — so it must remove nothing.
    let d = repo();
    let held = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("acquire");
    release(d.path(), "");
    assert!(lock_path(d.path()).is_dir(), "empty token must be a no-op");
    release(d.path(), &held);
    assert!(!lock_path(d.path()).is_dir());
}

#[test]
fn a_lock_with_unreadable_metadata_is_not_ours_to_remove() {
    // We cannot prove it is ours, so we leave it. `acquire`'s stale-PID path
    // is what reclaims a genuinely abandoned lock — not `release` guessing.
    let d = repo();
    let token = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("acquire");
    std::fs::write(lock_path(d.path()).join("owner.json"), "{ not json").unwrap();
    release(d.path(), &token);
    assert!(lock_path(d.path()).is_dir(), "a lock we cannot read is a lock we cannot claim");
}

// --- mutual exclusion ---

#[test]
fn a_second_acquisition_blocks_until_the_first_releases() {
    let d = repo();
    let first = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("first");
    let err = acquire(d.path(), 2, std::process::id(), Duration::from_millis(80), POLL)
        .expect_err("second must not get the lock");
    match err {
        AcquireError::Timeout { holder_pid } => {
            assert_eq!(
                holder_pid,
                Some(std::process::id()),
                "the timeout must name the holder so an operator can find it"
            );
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    release(d.path(), &first);
    let second = acquire(d.path(), 2, std::process::id(), FAST, POLL).expect("lock is free again");
    release(d.path(), &second);
}

#[test]
fn the_lock_is_repo_global_not_per_issue() {
    // `git worktree add` mutates `.git/worktrees/` for the whole repository,
    // so two adds for DIFFERENT issues still race. A per-issue lock would look
    // correct and serialise nothing.
    let d = repo();
    let a = acquire(d.path(), 100, std::process::id(), FAST, POLL).expect("issue 100");
    assert!(
        acquire(d.path(), 200, std::process::id(), Duration::from_millis(60), POLL).is_err(),
        "a different issue must still block"
    );
    release(d.path(), &a);
}

// --- stale-PID recovery ---

#[test]
fn a_lock_owned_by_a_dead_pid_is_broken_once() {
    let d = repo();
    std::fs::create_dir_all(lock_path(d.path())).unwrap();
    // pid 0x7FFFFFFE is not a live process on any platform Loom runs on.
    let dead = Owner {
        issue: 7,
        owner_pid: 0x7fff_fffe,
        token: "someone-elses".to_string(),
        script: "worktree.sh".to_string(),
        acquired_at: crate::script_helpers::now_iso(),
    };
    std::fs::write(lock_path(d.path()).join("owner.json"), serde_json::to_string(&dead).unwrap())
        .unwrap();

    let token = acquire(d.path(), 7, std::process::id(), FAST, POLL)
        .expect("a dead owner's lock is reclaimable");
    let now = recorded(&lock_path(d.path())).expect("readable");
    assert_eq!(now.token, token, "the reclaimed lock must record OUR token");
    assert_eq!(now.owner_pid, std::process::id());
    release(d.path(), &token);
}

#[test]
fn a_live_holder_is_never_broken_even_on_a_long_wait() {
    // The counterpart that makes the previous test mean something: a suite
    // that only proves stale locks are broken would pass an implementation
    // that breaks every lock.
    let d = repo();
    let held = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("hold it");
    let err = acquire(d.path(), 2, std::process::id(), Duration::from_millis(150), POLL)
        .expect_err("must not break");
    assert!(matches!(err, AcquireError::Timeout { .. }));
    let still = recorded(&lock_path(d.path())).expect("readable");
    assert_eq!(still.token, held, "the live holder's lock is untouched");
    release(d.path(), &held);
}

#[test]
fn an_unsignalable_pid_is_treated_as_alive() {
    // `kill(pid, 0)` failing with EPERM means the process EXISTS and is not
    // ours. Reading that as "dead" would break a live lock owned by another
    // user — the unsafe direction.
    use crate::sweep_registry::is_pid_alive;
    assert!(is_pid_alive(1), "pid 1 exists and is typically not signalable by us");
    assert!(!is_pid_alive(0x7fff_fffe), "a genuinely absent pid is dead");
}

#[test]
fn a_partial_owner_json_still_yields_its_pid() {
    // The retained suite writes an owner.json with no `token` (so did every
    // lock taken before #6014). All-or-nothing deserialisation made the port
    // stricter than the shell's field-at-a-time `awk`: the file failed to
    // parse, `owner_pid` was never read, and BOTH the holder-PID diagnostic
    // and stale-lock recovery stopped working — so a dead owner's lock was
    // never reclaimed and every acquisition timed out.
    let d = repo();
    std::fs::create_dir_all(lock_path(d.path())).unwrap();
    std::fs::write(
        lock_path(d.path()).join("owner.json"),
        r#"{
  "issue": 97,
  "owner_pid": 2147483646,
  "script": "worktree.sh",
  "acquired_at": "1970-01-01T00:00:00Z"
}"#,
    )
    .unwrap();

    let got = recorded(&lock_path(d.path())).expect("a token-less owner.json must still parse");
    assert_eq!(got.owner_pid, 0x7fff_fffe);
    assert_eq!(got.token, "", "the absent field defaults, it does not fail the parse");

    // And the behaviour that depended on it: this owner is dead, so the lock
    // must be reclaimable rather than timing out.
    let token = acquire(d.path(), 97, std::process::id(), FAST, POLL)
        .expect("a dead owner's token-less lock is still reclaimable");
    release(d.path(), &token);
}

#[test]
fn a_timeout_names_the_holder_from_a_partial_record() {
    // The diagnostic half: --json output carries holderPid so an operator can
    // find the process. A token-less record must not blank it.
    let d = repo();
    std::fs::create_dir_all(lock_path(d.path())).unwrap();
    // A LIVE pid, so the lock is not reclaimed and we reach the timeout path.
    std::fs::write(
        lock_path(d.path()).join("owner.json"),
        format!(
            r#"{{ "issue": 97, "owner_pid": {}, "script": "worktree.sh" }}"#,
            std::process::id()
        ),
    )
    .unwrap();

    match acquire(d.path(), 97, std::process::id(), Duration::from_millis(60), POLL) {
        Err(AcquireError::Timeout { holder_pid }) => {
            assert_eq!(holder_pid, Some(std::process::id()));
        }
        other => panic!("expected a Timeout naming the holder, got {other:?}"),
    }
}

// --- #15836: a lock nobody can read ---

/// Set `path`'s mtime to `secs` ago, which is what makes a lock "aged"
/// without a test sleeping through a whole timeout. Read-only is the only way
/// a directory opens, and `set_modified` needs no write access.
fn backdate(path: &Path, secs: u64) {
    let f = std::fs::File::open(path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

/// Stage a lock directory whose owner record cannot be read, in each shape
/// the incident can leave behind.
fn stage_unreadable(lock: &Path, shape: &str) {
    std::fs::create_dir_all(lock).unwrap();
    match shape {
        "missing" => {}
        "empty" => std::fs::write(lock.join("owner.json"), "").unwrap(),
        "corrupt" => {
            std::fs::write(lock.join("owner.json"), "{ \"issue\": 7, \"owner_p").unwrap();
        }
        other => panic!("unknown shape {other}"),
    }
}

#[test]
fn an_aged_lock_nobody_can_read_is_reclaimed() {
    // The wedge (#15836): a full disk left a 0-byte owner.json. No pid to
    // probe and no token to match, so neither stale-PID recovery nor
    // `release` could clear it, and every worktree.sh on the host timed out
    // until someone deleted the directory by hand. Age is the only evidence
    // such a lock offers, and once it is older than the caller's whole wait
    // that is enough.
    for shape in ["missing", "empty", "corrupt"] {
        let d = repo();
        let lock = lock_path(d.path());
        stage_unreadable(&lock, shape);
        backdate(&lock, 3600);

        let token = acquire(d.path(), 7, std::process::id(), FAST, POLL).unwrap_or_else(|e| {
            panic!("{shape}: an aged unreadable lock must be reclaimed, got {e:?}")
        });
        let now = recorded(&lock).expect("the reclaimed lock carries a readable record");
        assert_eq!(now.token, token, "{shape}: the reclaimed lock must record OUR token");
        assert_eq!(now.owner_pid, std::process::id());
        release(d.path(), &token);
        assert!(!lock.exists(), "{shape}: the reclaimed lock must be releasable by its token");
    }
}

#[test]
fn a_fresh_lock_nobody_can_read_is_not_broken_before_the_timeout() {
    // The counterpart that keeps the age leg honest. `mkdir` and the rename
    // of owner.json into place are two steps, so a FRESH unreadable lock is
    // most likely a claimant between them, not an abandoned one. It must
    // outlive (almost) the whole timeout; only at the deadline, having been
    // unreadable for the caller's entire wait, is it old enough to reclaim.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    let timeout = Duration::from_millis(400);

    let started = Instant::now();
    let outcome = acquire(d.path(), 7, std::process::id(), timeout, POLL);
    let waited = started.elapsed();
    assert!(
        waited >= timeout / 2,
        "a fresh unreadable lock was broken after only {waited:?} (timeout {timeout:?})"
    );
    match outcome {
        Ok(token) => release(d.path(), &token),
        Err(AcquireError::Timeout { holder_pid: None }) => {}
        other => panic!("expected a late reclaim or a Timeout naming no holder, got {other:?}"),
    }
}

#[test]
fn an_aged_lock_with_a_live_owner_is_never_broken() {
    // Age is evidence only when nothing else is known. A readable record
    // naming a live pid outranks it, however old the directory is — or the
    // age leg would break every lock held for longer than one timeout.
    let d = repo();
    let held = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("hold it");
    backdate(&lock_path(d.path()), 3600);

    let err = acquire(d.path(), 2, std::process::id(), Duration::from_millis(80), POLL)
        .expect_err("an aged lock with a live owner must not be broken");
    assert!(
        matches!(err, AcquireError::Timeout { holder_pid: Some(pid) } if pid == std::process::id()),
        "got {err:?}"
    );
    let still = recorded(&lock_path(d.path())).expect("readable");
    assert_eq!(still.token, held, "the live holder's lock is untouched");
    release(d.path(), &held);
}

#[test]
fn a_zero_timeout_ages_nothing() {
    // Every lock is at least 0s old, so with no wait budget at all the age
    // leg must stay out of it rather than break an unreadable lock on sight.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    backdate(&lock, 3600);

    match acquire(d.path(), 7, std::process::id(), Duration::ZERO, POLL) {
        Err(AcquireError::Timeout { holder_pid: None }) => {}
        other => panic!("expected a Timeout naming no holder, got {other:?}"),
    }
    assert!(lock.is_dir(), "the lock must be left exactly as it was found");
}

#[test]
fn a_failed_owner_write_gives_the_lock_back() {
    // The other half of #15836. `acquire` wrote owner.json best-effort and
    // reported `Ok` regardless; on a full disk that handed out a lock no
    // `release` could remove (its token was never recorded) and no `acquire`
    // could reclaim. A lock whose owner cannot be recorded is not held.
    let d = repo();
    let lock = lock_path(d.path());
    let err = acquire_with(
        d.path(),
        1,
        std::process::id(),
        FAST,
        POLL,
        |_, _| Err(std::io::Error::other("simulated ENOSPC")),
        &|| {},
    )
    .expect_err("a lock whose owner could not be recorded must not be reported as held");
    assert!(matches!(err, AcquireError::Unusable(_)), "got {err:?}");
    assert!(!lock.exists(), "the unrecorded lock directory must be removed, not left wedged");

    // So the next caller is not blocked by a lock nobody owns.
    let token =
        acquire(d.path(), 2, std::process::id(), FAST, POLL).expect("the lock is free again");
    release(d.path(), &token);
}

#[test]
fn an_acquired_lock_holds_exactly_its_owner_record() {
    // The record is staged in a temp file BESIDE owner.json and renamed into
    // place; nothing may be left beside it, or every reader that treats the
    // directory's entries as its contract sees a stray file.
    let d = repo();
    let token = acquire(d.path(), 1, std::process::id(), FAST, POLL).expect("acquire");
    let mut entries: Vec<String> = std::fs::read_dir(lock_path(d.path()))
        .expect("lock dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, ["owner.json"]);
    release(d.path(), &token);
}

// --- lock location ---

#[test]
fn every_linked_worktree_of_a_repo_resolves_to_the_same_lock() {
    // The property that makes it repo-global. `--git-common-dir` is what
    // delivers it; `--git-dir` would give each linked worktree its own lock
    // and serialise nothing across them.
    let d = repo();
    let main_lock = lock_path(d.path());
    let sub = d.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    // A plain subdirectory of the repo resolves to the same common dir.
    assert_eq!(lock_path(&sub), main_lock);
}

#[test]
fn owner_json_field_names_are_contract() {
    // The retained suite and merge-pr.sh's diagnostics both read this file by
    // key name; renaming a field is a silent break for them.
    let d = repo();
    let token = acquire(d.path(), 42, std::process::id(), FAST, POLL).expect("acquire");
    let raw = std::fs::read_to_string(lock_path(d.path()).join("owner.json")).unwrap();
    for key in ["issue", "owner_pid", "token", "script", "acquired_at"] {
        assert!(raw.contains(&format!("\"{key}\"")), "missing key {key} in {raw}");
    }
    assert!(raw.contains("\"worktree.sh\""), "script name is contract too");
    release(d.path(), &token);
}

// --- #15838: a stale verdict must not outlive the lock it was about ---

/// Not a live process on any platform Loom runs on.
const DEAD: u32 = 0x7fff_fffe;

/// Write a lock record naming `owner_pid` and `token` into `lock`.
fn write_record(lock: &Path, owner_pid: u32, token: &str) {
    let owner = Owner {
        issue: 7,
        owner_pid,
        token: token.to_string(),
        script: "worktree.sh".to_string(),
        acquired_at: crate::script_helpers::now_iso(),
    };
    std::fs::write(lock.join("owner.json"), serde_json::to_string(&owner).unwrap()).unwrap();
}

/// Stage the lock every case below starts from: one whose recorded owner is
/// dead — what a crashed `worktree.sh` leaves behind.
fn stage_dead_lock(d: &Path) -> PathBuf {
    let lock = lock_path(d);
    std::fs::create_dir_all(&lock).unwrap();
    write_record(&lock, DEAD, "the-dead-acquisition");
    lock
}

#[test]
fn a_stale_verdict_cannot_remove_the_lock_another_waiter_took_in_its_gap() {
    // The interleaving of #15838. Waiters A and B both read the same dead
    // record. A breaks the lock and takes it. B must not then act on the
    // record IT read by removing what is now A's live lock.
    let d = repo();
    let lock = stage_dead_lock(d.path());
    let token_a = OnceLock::new();

    let b = acquire_with(d.path(), 2, std::process::id(), FAST, POLL, record_owner, &|| {
        // B has read the dead record. Before it acts on that, A does the
        // whole of what the winner does: break the stale lock, take it.
        let won = acquire(d.path(), 1, std::process::id(), FAST, POLL)
            .expect("A breaks the stale lock and takes it");
        token_a
            .set(won)
            .expect("B judges the lock stale only once: A's is alive");
    });

    let token_a = token_a.get().expect("A took the lock");
    match b {
        Err(AcquireError::Timeout { holder_pid }) => assert_eq!(
            holder_pid,
            Some(std::process::id()),
            "B must wait behind A and name A, the holder it can see, when it gives up"
        ),
        other => panic!(
            "B must not hold the lock A holds — two concurrent `git worktree add`: {other:?}"
        ),
    }
    let still = recorded(&lock).expect("A's lock must have survived B's stale verdict");
    assert_eq!(still.token, *token_a, "the lock must still be A's");
    assert!(
        !break_guard_path(&lock).exists(),
        "B must take the guard back off the disk when it declines"
    );
    release(d.path(), token_a);
    assert!(!lock.exists(), "A's own release still works");
}

// --- #16312: an age verdict must not outlive the lock it was about ---

#[test]
fn an_age_verdict_cannot_remove_the_lock_another_waiter_took_in_its_gap() {
    // The interleaving of #16312, on the leg #15838 did not cover. Waiter B
    // has read the age of a lock nobody can read and judged it stale on age
    // alone; before it acts on that, waiter A breaks the lock and takes it.
    // B must not then act on the age IT read by removing what is now A's
    // live lock.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    backdate(&lock, 3600);
    let token_a = OnceLock::new();

    let b = acquire_with(d.path(), 2, std::process::id(), FAST, POLL, record_owner, &|| {
        // B has judged the lock stale on its age. Before it acts on that, A
        // does the whole of what the winner does: break the aged lock, take
        // it.
        let won = acquire(d.path(), 1, std::process::id(), FAST, POLL)
            .expect("A breaks the aged lock and takes it");
        token_a
            .set(won)
            .expect("B judges the lock stale only once: A's is readable and names a live pid");
    });

    let token_a = token_a.get().expect("A took the lock");
    match b {
        Err(AcquireError::Timeout { holder_pid }) => assert_eq!(
            holder_pid,
            Some(std::process::id()),
            "B must wait behind A and name A, the holder it can see, when it gives up"
        ),
        other => panic!(
            "B must not hold the lock A holds — two concurrent `git worktree add`: {other:?}"
        ),
    }
    let still = recorded(&lock).expect("A's lock must have survived B's age verdict");
    assert_eq!(still.token, *token_a, "the lock must still be A's");
    assert!(
        !break_guard_path(&lock).exists(),
        "B must take the guard back off the disk when it declines"
    );
    release(d.path(), token_a);
    assert!(!lock.exists(), "A's own release still works");
}

#[test]
fn an_aged_lock_nobody_can_read_is_not_stolen_from_under_a_held_guard() {
    // The age leg takes the same guard as the dead-PID leg (#16312), so it
    // waits on it the same way: a breaker inside its microsecond hold owns
    // the break, and the lock is neither removed nor taken from under it.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    backdate(&lock, 3600);
    let guard = break_guard_path(&lock);
    std::fs::create_dir(&guard).unwrap();

    let err = acquire(d.path(), 2, std::process::id(), FAST, POLL)
        .expect_err("an aged lock is not this waiter's to break while another holds the guard");
    assert!(matches!(err, AcquireError::Timeout { holder_pid: None }), "got {err:?}");
    assert!(lock.is_dir(), "the lock is untouched");
    assert!(recorded(&lock).is_none(), "and still records nobody");
    assert!(guard.is_dir(), "a guard in use is left alone");
}

#[test]
fn an_aged_lock_that_vanished_in_the_gap_is_simply_taken_on_the_next_round() {
    // The lock can also just be released between the age read and the guard.
    // Nothing is left to remove and nothing to match, so the verdict no
    // longer holds: B declines, takes its guard back off the disk, and takes
    // the free lock on its next round like any waiter — no error.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    backdate(&lock, 3600);

    let token_b = acquire_with(d.path(), 2, std::process::id(), FAST, POLL, record_owner, &|| {
        std::fs::remove_dir_all(&lock).unwrap();
    })
    .expect("a lock released in the gap is free to take");

    assert_eq!(
        recorded(&lock).expect("B's own record").token,
        token_b,
        "the lock is B's own acquisition"
    );
    assert!(!break_guard_path(&lock).exists(), "no guard left behind");
    release(d.path(), &token_b);
}

#[test]
fn an_aged_lock_under_a_guard_a_killed_breaker_left_behind_is_reclaimed() {
    // The age leg takes the guard too (#16312), so an abandoned one must not
    // wedge it — that would be #15836's wedge back in a new shape. A guard
    // held for this long was left by a breaker killed mid-break, and is
    // reclaimed the same way as on the dead-PID leg.
    let d = repo();
    let lock = lock_path(d.path());
    stage_unreadable(&lock, "empty");
    backdate(&lock, 3600);
    let guard = break_guard_path(&lock);
    std::fs::create_dir(&guard).unwrap();
    std::fs::File::open(&guard)
        .unwrap()
        .set_modified(SystemTime::now() - BREAK_GUARD_STALE_AFTER - Duration::from_secs(1))
        .unwrap();

    let token = acquire(d.path(), 2, std::process::id(), FAST, POLL)
        .expect("an abandoned guard must not wedge the age leg");
    assert_eq!(
        recorded(&lock).expect("readable").token,
        token,
        "the aged lock was broken and taken"
    );
    assert!(!guard.exists(), "and the guard, reclaimed, was taken back off the disk");
    release(d.path(), &token);
}

#[test]
fn a_lock_recreated_with_the_same_pid_is_not_the_one_judged_stale() {
    // What tells "the same acquisition" from "the same pid again" is the
    // token. A lock re-created by a holder whose pid happens to be the one
    // the dead record named is not the stale lock, and must survive exactly
    // as A's did above. Outside the test that pid is alive, so no later round
    // judges the lock stale either; here it cannot be made alive, so B is
    // given a single round.
    let d = repo();
    let lock = stage_dead_lock(d.path());

    let b =
        acquire_with(d.path(), 2, std::process::id(), Duration::ZERO, POLL, record_owner, &|| {
            // Another waiter broke the stale lock first; what is on disk now is a
            // new acquisition that records the same pid.
            std::fs::remove_dir_all(&lock).unwrap();
            std::fs::create_dir(&lock).unwrap();
            write_record(&lock, DEAD, "a-new-acquisition");
        });

    assert!(
        matches!(b, Err(AcquireError::Timeout { .. })),
        "B must neither take nor remove a lock that is not the one it judged stale: {b:?}"
    );
    let still = recorded(&lock).expect("the new lock must have survived B's stale verdict");
    assert_eq!(still.token, "a-new-acquisition");
    assert!(
        !break_guard_path(&lock).exists(),
        "B must take the guard back off the disk when it declines"
    );
}

#[test]
fn a_guard_another_breaker_holds_is_waited_on_not_stolen() {
    // The guard is how breakers take turns. A waiter that finds it taken —
    // a breaker is inside its microsecond hold — must wait, not take the
    // lock from under the breaker that holds the guard.
    let d = repo();
    let lock = stage_dead_lock(d.path());
    let guard = break_guard_path(&lock);
    std::fs::create_dir(&guard).unwrap();

    let err = acquire(d.path(), 2, std::process::id(), FAST, POLL)
        .expect_err("the stale lock is not this waiter's to break while another holds the guard");
    assert!(matches!(err, AcquireError::Timeout { .. }), "got {err:?}");
    assert_eq!(recorded(&lock).expect("the lock is untouched").token, "the-dead-acquisition");
    assert!(guard.is_dir(), "a guard in use is left alone");
}

#[test]
fn a_guard_a_killed_breaker_left_behind_is_reclaimed_by_age() {
    // A breaker can be killed inside the hold, and would otherwise wedge
    // stale recovery for good. The guard is held for microseconds, so one
    // that has been there for seconds is abandoned.
    let d = repo();
    let lock = stage_dead_lock(d.path());
    let guard = break_guard_path(&lock);
    std::fs::create_dir(&guard).unwrap();
    std::fs::File::open(&guard)
        .unwrap()
        .set_modified(SystemTime::now() - BREAK_GUARD_STALE_AFTER - Duration::from_secs(1))
        .unwrap();

    let token = acquire(d.path(), 2, std::process::id(), FAST, POLL)
        .expect("an abandoned guard must not wedge stale recovery");
    assert_eq!(
        recorded(&lock).expect("readable").token,
        token,
        "the stale lock was broken and taken"
    );
    assert!(!guard.exists(), "and the guard, reclaimed, was taken back off the disk");
    release(d.path(), &token);
}

#[test]
fn waiters_racing_to_break_one_stale_lock_never_hold_it_together() {
    // The interleaving above, produced by scheduling instead of by the hook.
    // Not what guards the fix — a loaded machine may never land the
    // preemption — but the only case here in which the guard is genuinely
    // contended.
    let d = repo();
    stage_dead_lock(d.path());
    let holding = AtomicUsize::new(0);
    let most_at_once = AtomicUsize::new(0);

    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                let token = acquire(d.path(), 3, std::process::id(), Duration::from_secs(10), POLL)
                    .expect("everyone gets a turn once the lock is free");
                let now = holding.fetch_add(1, Ordering::SeqCst) + 1;
                most_at_once.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
                // Counted out BEFORE the release: past this point the next
                // waiter may legitimately hold the lock.
                holding.fetch_sub(1, Ordering::SeqCst);
                release(d.path(), &token);
            });
        }
    });

    assert_eq!(
        most_at_once.load(Ordering::SeqCst),
        1,
        "two waiters held the worktree-add lock at once"
    );
}
