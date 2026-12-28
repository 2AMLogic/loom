//! Tests for `loom-daemon lease ensure` (#8193).
//!
//! Every test drives the real `ensure()` decision against FAKE
//! `sweep-lease-publish.sh` / `sweep-lease-renew.sh` scripts in a temp
//! checkout. Faking the two scripts rather than mocking a Rust trait is
//! deliberate: what this subcommand contributes is entirely *the argv it hands
//! those two scripts and the conditions under which it hands it over*, so a
//! test that does not observe the argv observes nothing.

use super::*;
use crate::exec_test_support::{
    on_refused_exec, reset_refused_execs, take_refused_execs, write_executable,
};
use crate::worktree_ops::gh::OpenPrProbe;
use std::fs;
use std::time::Instant;
use tempfile::TempDir;

/// A publish fake that succeeds and prints the documented identity line, with
/// the `OK:`/`NOTE:` chatter the real script emits on stderr alongside it.
const PUBLISH_OK: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > publish-argv
echo "OK: published lease record for issue" >&2
echo "host-abc12345 sweep-insession-20260918-1234"
"#;

/// The real script's exit 4: another sweep (any host) holds a fresh lease.
const PUBLISH_PEER_HOLDS: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > publish-argv
echo "SKIP: a live peer holds this claim" >&2
exit 4
"#;

/// Exit 0 but an identity line nothing can be threaded out of.
const PUBLISH_GARBLED: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > publish-argv
echo "host-only-no-sweep-id"
"#;

const RENEW_OK: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > renew-argv
echo 424242
"#;

const RENEW_REFUSES: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > renew-argv
echo "ERROR: --host/--sweep-id pair cannot match" >&2
exit 1
"#;

/// A renew fake shaped like the real one's detachment: it dups the caller's
/// stderr onto fd 9 (`exec 9>&2`, #6541) and forks a long-lived child that
/// inherits it, then returns immediately. If `start_renewal` ever pipes stderr
/// again, that child holds the pipe's write end and `output()` blocks for the
/// child's whole lifetime — the four-hour hang this shape exists to catch.
const RENEW_DETACHES_HOLDING_FD9: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" > renew-argv
exec 9>&2
( sleep 20 ) < /dev/null > /dev/null 2>&1 &
loop_pid=$!
exec 9>&-
disown "$loop_pid" 2>/dev/null || true
echo "$loop_pid"
"#;

/// Above Linux's maximum `pid_max` (2^22), so never a live process: the
/// fixture's session identity is unreadable and publish keeps its own id.
const NO_SUCH_PID: u32 = 4_999_999;

/// A temp checkout that `resolve_repo_root` accepts: a `.git` directory and a
/// `.loom/` directory, with both lease scripts in place.
fn checkout(publish: &str, renew: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let scripts = dir.path().join(".loom").join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    write_executable(&scripts.join("sweep-lease-publish.sh"), publish);
    write_executable(&scripts.join("sweep-lease-renew.sh"), renew);
    dir
}

fn args(dir: &TempDir) -> LeaseEnsureArgs {
    LeaseEnsureArgs {
        issue: 8193,
        watch_pid: NO_SUCH_PID,
        max_age: DEFAULT_MAX_AGE_SECS,
        force: false,
        require_ownership: false,
        workspace: dir.path().to_string_lossy().into_owned(),
        deferred: false,
        retry_interval: 60,
    }
}

fn in_session() -> SessionEnv {
    SessionEnv {
        dispatched_issue: None,
        session_present: true,
        ..Default::default()
    }
}

/// [`SessionEnv::from_lookup`] over a single key/value pair.
fn env_with(key: &str, value: &str) -> SessionEnv {
    SessionEnv::from_lookup(|k| (k == key).then(|| value.to_string()))
}

fn argv(dir: &TempDir, name: &str) -> Option<String> {
    fs::read_to_string(dir.path().join(name)).ok()
}

#[test]
fn publishes_and_threads_the_identity_into_a_bounded_renewal_loop() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let outcome = args(&dir).ensure(&in_session());

    assert_eq!(
        outcome,
        Outcome::Renewing {
            host: "host-abc12345".to_string(),
            sweep_id: "sweep-insession-20260918-1234".to_string(),
            loop_pid: Some("424242".to_string()),
        }
    );
    assert_eq!(argv(&dir, "publish-argv").unwrap().trim(), "publish 8193");

    // The renewal argv is the whole contract: the identity publish resolved
    // (so the loop renews THIS lease rather than "newest wins", #7876), the
    // caller's durable pid (never `$$`, #8193 finding 1) and the 4h cap
    // (#8193 finding 3).
    let renew = argv(&dir, "renew-argv").unwrap();
    assert_eq!(
        renew.trim(),
        "start 8193 --watch-pid 4999999 --max-age 14400 --host host-abc12345 --sweep-id \
         sweep-insession-20260918-1234"
    );
}

#[test]
fn the_default_cap_is_four_hours_not_the_scripts_own_twenty_four() {
    assert_eq!(DEFAULT_MAX_AGE_SECS, 4 * 60 * 60);
}

#[test]
fn a_daemon_dispatched_issue_is_a_no_op() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let env = SessionEnv {
        dispatched_issue: Some("8193".to_string()),
        session_present: true,
        ..Default::default()
    };

    assert_eq!(args(&dir).ensure(&env), Outcome::AlreadyDispatched);
    // The acceptance criterion is "no DUPLICATE lease comment", so the check
    // that matters is that publish was never even invoked.
    assert!(argv(&dir, "publish-argv").is_none());
    assert!(argv(&dir, "renew-argv").is_none());
}

#[test]
fn a_marker_naming_a_different_issue_does_not_suppress_this_one() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let env = SessionEnv {
        dispatched_issue: Some("8116".to_string()),
        session_present: true,
        ..Default::default()
    };

    assert!(matches!(args(&dir).ensure(&env), Outcome::Renewing { .. }));
    assert!(argv(&dir, "publish-argv").is_some());
}

#[test]
fn nothing_is_published_outside_an_agent_session() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let outcome = args(&dir).ensure(&SessionEnv::default());

    assert_eq!(outcome, Outcome::NoAgentSession);
    assert!(argv(&dir, "publish-argv").is_none());
}

#[test]
fn force_opts_back_in_without_a_session_marker() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let mut a = args(&dir);
    a.force = true;

    assert!(matches!(a.ensure(&SessionEnv::default()), Outcome::Renewing { .. }));
}

/// #9453: the pi runtime — and any other non-Claude harness — exports none of
/// the Claude-specific markers, so a hand-claim lane on it was `--force`
/// territory. `LOOM_AGENT_SESSION_PID` alone must admit the publish: a marker
/// any long-lived harness can export is self-describing and needs no flag
/// discipline on every call.
#[test]
fn a_runtime_neutral_agent_marker_alone_admits_publication() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let env = env_with("LOOM_AGENT_SESSION_PID", "4242");

    let outcome = args(&dir).ensure(&env);
    assert!(matches!(outcome, Outcome::Renewing { .. }), "unexpected outcome: {outcome:?}");
    assert!(argv(&dir, "publish-argv").is_some());
    assert!(argv(&dir, "renew-argv").is_some());
}

/// Presence means a non-empty value: a blank `LOOM_AGENT_SESSION_PID` is no
/// more a session than a blank `CLAUDE_PID` would be, so the refusal (with its
/// `--force` hint) still fires.
#[test]
fn a_blank_runtime_neutral_marker_is_not_a_session() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let env = env_with("LOOM_AGENT_SESSION_PID", "  ");

    assert_eq!(args(&dir).ensure(&env), Outcome::NoAgentSession);
    assert!(argv(&dir, "publish-argv").is_none());
}

/// The refusal's one-line hint names every marker, so a foreign runtime
/// reading it learns the `LOOM_AGENT_SESSION_PID` path, not just `--force`.
#[test]
fn the_no_session_refusal_names_the_runtime_neutral_marker() {
    let line = Outcome::NoAgentSession.describe(8193);
    assert!(line.contains("LOOM_AGENT_SESSION_PID"), "hint lacks the marker: {line}");
}

#[test]
fn a_peer_held_lease_stops_short_of_renewal() {
    let dir = checkout(PUBLISH_PEER_HOLDS, RENEW_OK);

    assert_eq!(args(&dir).ensure(&in_session()), Outcome::PublishDeclined(Some(4)));
    // Renewing after a refused publish would keep a PEER's record fresh under
    // the script's "newest wins" fallback — so it must not run at all.
    assert!(argv(&dir, "renew-argv").is_none());
}

#[test]
fn an_unparseable_identity_line_does_not_start_a_loop_that_cannot_renew() {
    let dir = checkout(PUBLISH_GARBLED, RENEW_OK);

    assert_eq!(
        args(&dir).ensure(&in_session()),
        Outcome::PublishUnparseable("host-only-no-sweep-id".to_string())
    );
    assert!(argv(&dir, "renew-argv").is_none());
}

#[test]
fn a_refused_renewal_start_is_reported_not_fatal() {
    let dir = checkout(PUBLISH_OK, RENEW_REFUSES);

    assert_eq!(args(&dir).ensure(&in_session()), Outcome::RenewalFailed(Some(1)));
}

/// #17629: an installed tree with no renew script starts this binary's own
/// loop for the identity publish resolved — the script's argv, the native
/// verb's flag for flag.
#[test]
fn without_the_renew_script_ensure_starts_the_native_loop_for_the_same_identity() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let scripts = dir.path().join(".loom").join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    write_executable(&scripts.join("sweep-lease-publish.sh"), PUBLISH_OK);

    let a = LeaseEnsureArgs {
        workspace: dir.path().to_string_lossy().into_owned(),
        ..args(&checkout(PUBLISH_OK, RENEW_OK))
    };
    let forges = native(ForgeLog::default());
    let outcome = a.ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    assert_eq!(
        outcome,
        Outcome::Renewing {
            host: "host-abc12345".to_string(),
            sweep_id: "sweep-insession-20260918-1234".to_string(),
            loop_pid: Some("native".to_string()),
        }
    );
    assert_eq!(
        forges.0.borrow().native_starts,
        vec![(
            "host-abc12345".to_string(),
            "sweep-insession-20260918-1234".to_string(),
            NO_SUCH_PID
        )]
    );
    assert_eq!(forges.0.borrow().forges, 0, "the installed publisher answered");
}

#[test]
fn outside_a_loom_checkout_it_skips() {
    let dir = tempfile::tempdir().unwrap();
    let a = LeaseEnsureArgs {
        workspace: dir.path().to_string_lossy().into_owned(),
        ..args(&checkout(PUBLISH_OK, RENEW_OK))
    };
    assert!(matches!(a.ensure(&in_session()), Outcome::NoRepoRoot(_)));
}

/// Regression guard for the four-hour hang: `sweep-lease-renew.sh start` hands
/// its detached loop a dup of the caller's stderr on fd 9, so capturing stderr
/// into a pipe makes `output()` wait for the LOOP, not for `start`. The fake
/// here holds fd 9 for 20s; the margin below is wide enough that only a real
/// regression can trip it.
#[test]
fn starting_renewal_returns_before_the_detached_loop_exits() {
    let dir = checkout(PUBLISH_OK, RENEW_DETACHES_HOLDING_FD9);

    let started = Instant::now();
    let outcome = args(&dir).ensure(&in_session());
    let elapsed = started.elapsed();

    assert!(matches!(outcome, Outcome::Renewing { .. }));
    assert!(
        elapsed.as_secs() < 10,
        "lease ensure waited {elapsed:?} for a detached renewal loop — stderr must be \
         Stdio::null() so the loop's inherited fd 9 is /dev/null, not a pipe this process reads"
    );
}

/// A renew fake that reports exactly the fds above 2 it was handed, one number
/// per line in `renew-fds`. It probes each number with `-e /dev/fd/N` rather
/// than globbing `/dev/fd`, because the glob opens a directory fd of its own
/// and would report it.
///
/// Nothing here may be an fd the shell opens for itself, because the test
/// compares bare numbers against the report: a script-reading bash keeps its
/// script open on fd 255, and a redirected compound command makes it save
/// stdout on fd 10. With the report written by `for ...; done > renew-fds`, a
/// test process whose pipe happened to be allocated on fd 10 failed on bash's
/// own saved stdout, not on an inherited fd (#15635: in all three captured
/// failures the two pipes' `/proc/<pid>/fd/N` inodes differed). Hence `exec
/// bash -c` (no script fd) and `exec > renew-fds` before the loop (no saved
/// stdout).
const RENEW_RECORDS_FDS: &str = r#"#!/usr/bin/env bash
exec bash -c '
    exec > renew-fds
    for ((f = 3; f < 1024; f++)); do [[ -e /dev/fd/$f ]] && echo "$f"; done
    exit 0
'
"#;

/// #10203: `worktree.sh` calls `lease ensure` with its caller's stdout on fd 3,
/// and an inherited copy in the detached loop held a `worktree.sh N | tail`
/// pipe open for up to 4h. A non-CLOEXEC pipe open in this process must not
/// reach the renew script — and must still be open here afterwards.
#[test]
fn the_renewal_script_inherits_no_fd_from_the_caller() {
    let mut pipe_fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe` writes two fds into the 2-element array it is given.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    let dir = checkout(PUBLISH_OK, RENEW_RECORDS_FDS);

    let outcome = args(&dir).ensure(&in_session());
    assert!(matches!(outcome, Outcome::Renewing { .. }), "{outcome:?}");

    let seen = argv(&dir, "renew-fds").expect("the fake renew script ran");
    for fd in pipe_fds {
        assert!(
            !seen.lines().any(|l| l.trim() == fd.to_string()),
            "renew script inherited caller fd {fd}; it saw fds: {seen:?}"
        );
        // SAFETY: F_GETFD only reads the descriptor flag; close releases an fd
        // this test opened.
        unsafe {
            assert!(libc::fcntl(fd, libc::F_GETFD) >= 0, "fd {fd} must stay open here");
            libc::close(fd);
        }
    }
}

/// `run()` never fails the caller, whatever it decides — `worktree.sh` calls it
/// unconditionally and a builder's worktree setup must not hinge on it.
#[test]
fn run_always_reports_success() {
    let dir = tempfile::tempdir().unwrap();
    let a = LeaseEnsureArgs {
        workspace: dir.path().to_string_lossy().into_owned(),
        ..args(&checkout(PUBLISH_OK, RENEW_OK))
    };
    assert!(a.run().is_ok());
}

#[test]
fn every_outcome_explains_itself() {
    let outcomes = [
        Outcome::AlreadyDispatched,
        Outcome::NoAgentSession,
        Outcome::NoRepoRoot("why".to_string()),
        Outcome::PublishUnavailable("boom".to_string()),
        Outcome::PublishDeclined(Some(4)),
        Outcome::PublishUnparseable("junk".to_string()),
        Outcome::Renewing {
            host: "h".to_string(),
            sweep_id: "s".to_string(),
            loop_pid: None,
        },
        Outcome::RenewalFailed(None),
    ];
    for o in &outcomes {
        let line = o.describe(8193);
        assert!(!line.is_empty(), "{o:?} has no description");
        assert!(line.contains("8193"), "{o:?} does not name the issue: {line}");
    }
}

/// #10570: `worktree.sh`'s attended call site must use the same runtime-neutral
/// pid chain as the documented claim recipe, and must not swallow stderr (the
/// one-line outcome is the only observable publication/renewal result).
#[test]
fn worktree_sh_call_site_matches_documented_pid_chain() {
    let src = include_str!("../../../../defaults/scripts/worktree.sh");
    let line = src
        .lines()
        .find(|l| l.starts_with("_wt_lease_claim()"))
        .expect("_wt_lease_claim definition");
    assert!(
        line.contains(r#"--watch-pid "${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}""#),
        "pid chain drifted: {line}"
    );
    assert!(!line.contains("2>&1"), "stderr outcome must stay visible: {line}");
}

// ------------------------------------------------------------------
// #10570: a declined publish is retried by a bounded deferred publisher
// ------------------------------------------------------------------

/// Declines (exit 4, a peer's lease is still inside its TTL) on its first two
/// calls, then publishes — the #10161 timeline: a released sweep's leftover
/// lease blocks the attended claim until it ages out.
const PUBLISH_DECLINES_TWICE: &str = r#"#!/usr/bin/env bash
n=$(cat publish-attempts 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > publish-attempts
printf '%s\n' "$*" > publish-argv
if [ "$n" -le 2 ]; then echo "SKIP: fresh peer lease" >&2; exit 4; fi
echo "host-abc12345 sweep-insession-attended"
"#;

/// Publish exit 2: the `gh` write failed (transient forge trouble).
const PUBLISH_GH_FAILS: &str = r#"#!/usr/bin/env bash
n=$(cat publish-attempts 2>/dev/null || echo 0); echo "$((n + 1))" > publish-attempts
exit 2
"#;

/// #14376: `--require-ownership` tells a definitive peer refusal (publish exit
/// 4) from an admitted claim and from an availability failure (publish exit 2).
#[test]
fn ownership_verdict_separates_owned_peer_and_indeterminate() {
    let owned = args(&checkout(PUBLISH_OK, RENEW_OK)).ensure(&in_session());
    assert_eq!(owned.ownership(), Ownership::Owned);

    let peer = args(&checkout(PUBLISH_PEER_HOLDS, RENEW_OK)).ensure(&in_session());
    assert_eq!(peer.ownership(), Ownership::PeerOwned);

    let down = args(&checkout(PUBLISH_GH_FAILS, RENEW_OK)).ensure(&in_session());
    assert_eq!(down.ownership(), Ownership::Indeterminate);

    let no_session = args(&checkout(PUBLISH_OK, RENEW_OK)).ensure(&SessionEnv::default());
    assert_eq!(no_session.ownership(), Ownership::Indeterminate);

    let dispatched = SessionEnv {
        dispatched_issue: Some("8193".into()),
        ..Default::default()
    };
    let d = args(&checkout(PUBLISH_OK, RENEW_OK)).ensure(&dispatched);
    assert_eq!(d.ownership(), Ownership::Owned);
}

fn attempts(dir: &TempDir) -> u32 {
    argv(dir, "publish-attempts").map_or(0, |s| s.trim().parse().unwrap())
}

/// A fake clock driven by the loop's own sleeps.
struct FakeTime {
    now: std::cell::Cell<u64>,
    sleeps: std::cell::RefCell<Vec<u64>>,
}

impl FakeTime {
    fn new() -> Self {
        Self {
            now: std::cell::Cell::new(0),
            sleeps: std::cell::RefCell::new(Vec::new()),
        }
    }
    fn elapsed(&self) -> u64 {
        self.now.get()
    }
    fn sleep(&self, secs: u64) {
        self.now.set(self.now.get() + secs);
        self.sleeps.borrow_mut().push(secs);
    }
}

fn run_loop(a: &LeaseEnsureArgs, alive: impl FnMut() -> bool) -> (deferred::DeferredEnd, FakeTime) {
    run_loop_with_probe(a, alive, |_, _| OpenPrProbe::NoneOpen)
}

fn run_loop_with_probe(
    a: &LeaseEnsureArgs,
    alive: impl FnMut() -> bool,
    mut probe: impl FnMut(&FakeTime, u64) -> OpenPrProbe,
) -> (deferred::DeferredEnd, FakeTime) {
    let t = FakeTime::new();
    let end = deferred::retry_loop(
        a,
        &in_session(),
        || t.elapsed(),
        |s| t.sleep(s),
        alive,
        |remaining| Ok(probe(&t, remaining)),
        |_| {},
    );
    (end, t)
}

#[test]
fn only_a_peer_or_gh_failure_decline_is_retryable() {
    assert!(Outcome::PublishDeclined(Some(4)).is_retryable());
    assert!(Outcome::PublishDeclined(Some(2)).is_retryable());
    for settled in [
        Outcome::PublishDeclined(None),
        Outcome::PublishDeclined(Some(1)),
        Outcome::NoAgentSession,
        Outcome::AlreadyDispatched,
        Outcome::RenewalFailed(Some(1)),
        Outcome::PublishUnparseable(String::new()),
    ] {
        assert!(!settled.is_retryable(), "{settled:?} must not be retried");
    }
}

/// The #10161 shape end to end: declined while the leftover lease is fresh,
/// published once it ages out, and the renewer gets only what remains of the
/// original cap.
#[test]
fn a_deferred_publisher_publishes_once_the_peer_lease_ages_out() {
    let dir = checkout(PUBLISH_DECLINES_TWICE, RENEW_OK);
    let a = args(&dir);
    let (end, t) = run_loop(&a, || true);

    assert_eq!(
        end,
        deferred::DeferredEnd::Settled(Outcome::Renewing {
            host: "host-abc12345".to_string(),
            sweep_id: "sweep-insession-attended".to_string(),
            loop_pid: Some("424242".to_string()),
        })
    );
    assert_eq!(attempts(&dir), 3);
    assert_eq!(*t.sleeps.borrow(), vec![60, 60, 60]);
    let renew = argv(&dir, "renew-argv").unwrap();
    assert!(
        renew.contains(&format!("--max-age {}", DEFAULT_MAX_AGE_SECS - 180)),
        "renewal must inherit the remaining cap, not a fresh one: {renew}"
    );
}

#[test]
fn a_terminal_prerequisite_never_falls_through_to_publish() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let missing = Outcome::NoRepoRoot("no checkout".to_string());
    let time = FakeTime::new();
    let end = deferred::retry_loop(
        &args(&dir),
        &in_session(),
        || time.elapsed(),
        |s| time.sleep(s),
        || true,
        |_| Err(missing.clone()),
        |_| {},
    );
    assert_eq!(end, deferred::DeferredEnd::Settled(missing));
    assert_eq!(argv(&dir, "publish-argv"), None);
    assert_eq!(argv(&dir, "renew-argv"), None);
}

#[test]
fn a_late_linked_pr_ends_the_retry_before_publication_or_renewal() {
    let dir = checkout(PUBLISH_DECLINES_TWICE, RENEW_OK);
    let a = args(&dir);
    assert_eq!(a.ensure(&in_session()), Outcome::PublishDeclined(Some(4)));
    let (end, t) = run_loop_with_probe(&a, || true, |_, _| OpenPrProbe::Open(79));
    assert_eq!(end, deferred::DeferredEnd::LinkedPr(79));
    assert!(end.describe(a.issue).contains("linked PR #79"));
    assert_eq!(*t.sleeps.borrow(), vec![60]);
    assert_eq!(attempts(&dir), 1);
    assert_eq!(argv(&dir, "renew-argv"), None);
}

#[test]
fn indeterminate_wake_does_not_publish_but_later_absence_can_settle() {
    let dir = checkout(PUBLISH_DECLINES_TWICE, RENEW_OK);
    let a = args(&dir);
    assert_eq!(a.ensure(&in_session()), Outcome::PublishDeclined(Some(4)));
    let (end, t) = run_loop_with_probe(
        &a,
        || true,
        |time, _| match time.elapsed() {
            60 => OpenPrProbe::ProbeFailed,
            120 => {
                assert_eq!(attempts(&dir), 1);
                assert_eq!(argv(&dir, "renew-argv"), None);
                OpenPrProbe::NoneOpen
            }
            _ => OpenPrProbe::NoneOpen,
        },
    );
    assert!(matches!(end, deferred::DeferredEnd::Settled(Outcome::Renewing { .. })));
    assert_eq!(attempts(&dir), 3);
    assert_eq!(*t.sleeps.borrow(), vec![60, 60, 60]);
}

#[test]
fn indeterminate_probe_and_in_flight_session_or_cap_end_cannot_publish() {
    for (expected, cap, dies) in [
        (deferred::DeferredEnd::CapReached, 180, false),
        (deferred::DeferredEnd::CapReached, 61, false),
        (deferred::DeferredEnd::SessionEnded, 180, true),
    ] {
        let dir = checkout(PUBLISH_DECLINES_TWICE, RENEW_OK);
        let a = LeaseEnsureArgs {
            max_age: cap,
            ..args(&dir)
        };
        let alive = std::cell::Cell::new(true);
        let (end, _) = run_loop_with_probe(
            &a,
            || alive.get(),
            |t, _| {
                if cap == 61 {
                    t.now.set(61);
                    return OpenPrProbe::NoneOpen;
                }
                if dies {
                    alive.set(false);
                    return OpenPrProbe::NoneOpen;
                }
                OpenPrProbe::ProbeFailed
            },
        );
        assert_eq!(end, expected);
        assert_eq!(attempts(&dir), 0);
        assert_eq!(argv(&dir, "renew-argv"), None);
    }
}

#[test]
fn the_renewer_inherits_only_the_time_left_after_a_probe() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let a = args(&dir);
    let (end, _) = run_loop_with_probe(
        &a,
        || true,
        |t, remaining| {
            assert_eq!(remaining, DEFAULT_MAX_AGE_SECS - 60);
            t.now.set(80);
            OpenPrProbe::NoneOpen
        },
    );
    assert!(matches!(end, deferred::DeferredEnd::Settled(Outcome::Renewing { .. })));
    assert!(argv(&dir, "renew-argv")
        .unwrap()
        .contains(&format!("--max-age {}", DEFAULT_MAX_AGE_SECS - 80)));
}

/// A dead session stops the publisher before another attempt: it must never
/// publish a lease for a claim nobody is working.
#[test]
fn a_deferred_publisher_stops_when_the_session_dies() {
    let dir = checkout(PUBLISH_DECLINES_TWICE, RENEW_OK);
    let (end, _) = run_loop(&args(&dir), || attempts(&dir) == 0);

    assert_eq!(end, deferred::DeferredEnd::SessionEnded);
    assert_eq!(attempts(&dir), 1, "one attempt while alive");
    assert!(argv(&dir, "renew-argv").is_none());
}

/// A live peer that keeps its lease fresh is never superseded, and the
/// publisher gives up at the cap rather than polling forever.
#[test]
fn a_deferred_publisher_is_bounded_by_the_age_cap() {
    let dir = checkout(PUBLISH_GH_FAILS, RENEW_OK);
    let mut a = args(&dir);
    a.max_age = 150;
    let (end, t) = run_loop(&a, || true);

    assert_eq!(end, deferred::DeferredEnd::CapReached);
    assert_eq!(attempts(&dir), 2, "attempts at 60s and 120s, none at 180s");
    assert_eq!(t.elapsed(), 180);
    assert!(argv(&dir, "renew-argv").is_none());
}

/// `--max-age 0` means unbounded for a renewer, never for this publisher.
#[test]
fn a_deferred_publisher_is_bounded_even_when_max_age_is_zero() {
    let dir = checkout(PUBLISH_GH_FAILS, RENEW_OK);
    let mut a = args(&dir);
    a.max_age = 0;
    a.retry_interval = 3_600;
    let (end, t) = run_loop(&a, || true);

    assert_eq!(end, deferred::DeferredEnd::CapReached);
    assert!(t.elapsed() >= DEFAULT_MAX_AGE_SECS);
}

/// Past the lease TTL a still-fresh peer is being renewed, i.e. live: slow
/// down to the renewer's own cadence instead of polling every minute.
#[test]
fn a_deferred_publisher_backs_off_once_the_peer_is_provably_live() {
    let dir = checkout(PUBLISH_PEER_HOLDS, RENEW_OK);
    let ttl = (crate::claim_reconciliation::resolve_lease_ttl_minutes() * 60.0) as u64;
    let t = FakeTime::new();
    let end = deferred::retry_loop(
        &args(&dir),
        &in_session(),
        || t.elapsed(),
        |s| t.sleep(s),
        || t.elapsed() < ttl + 1_000,
        |_| Ok(OpenPrProbe::NoneOpen),
        |_| {},
    );

    assert_eq!(end, deferred::DeferredEnd::SessionEnded);
    let sleeps = t.sleeps.borrow();
    assert_eq!(sleeps.first(), Some(&60));
    assert_eq!(sleeps.last(), Some(&300));
}

/// Renewer failure after a deferred publish settles with an observable
/// outcome instead of retrying a publish that already succeeded.
#[test]
fn a_renewer_failure_after_a_deferred_publish_is_reported() {
    let dir = checkout(PUBLISH_OK, RENEW_REFUSES);
    let (end, _) = run_loop(&args(&dir), || true);
    assert_eq!(end, deferred::DeferredEnd::Settled(Outcome::RenewalFailed(Some(1))));
    assert!(end.describe(8193).contains("8193"));
}

#[test]
fn every_deferred_end_explains_itself() {
    for end in [
        deferred::DeferredEnd::SessionEnded,
        deferred::DeferredEnd::CapReached,
        deferred::DeferredEnd::Settled(Outcome::PublishDeclined(Some(4))),
    ] {
        assert!(end.describe(8193).contains("8193"), "{end:?}");
    }
}

/// One deferred publisher per issue per checkout.
#[test]
fn the_deferred_lock_admits_a_single_owner() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("logs/issue-1.deferred.lock");
    let held = deferred::try_lock(&lock).expect("first owner takes it");
    assert!(deferred::try_lock(&lock).is_none(), "second owner refused");
    drop(held);
    // `FileLock`'s `Drop` issues `LOCK_UN` on the open file description, so a
    // duplicate held by a concurrently forked child cannot delay the release
    // (#11544, #15620). Assert once; no retry.
    assert!(deferred::try_lock(&lock).is_some(), "released on drop");
}

/// Exit 4 (a peer's lease is fresh) until the test drops `peer-expired`, then
/// publish under whatever `--sweep-id` the caller passed. Every call's argv is
/// appended, so the test can tell which session ever published.
const PUBLISH_UNTIL_PEER_EXPIRES: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> publish-calls
[ -e peer-expired ] || { echo "SKIP: fresh peer lease" >&2; exit 4; }
echo "host-abc12345 ${4:-sweep-insession-fallback}"
"#;

/// A real process to stand in for a watched agent session.
fn session_process() -> std::process::Child {
    std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap()
}

/// Wait up to `secs` for `done`, polling.
fn eventually(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    done()
}

/// #10570 review: session A's deferred publisher holds the issue lock and is
/// asleep; A dies; session B is declined and calls `spawn` BEFORE A wakes and
/// releases. B must still get a publisher of its own, and it must publish
/// once the peer lease expires, with no further `lease ensure` call. Before
/// the fix, B's `spawn` saw A's lock, reported "already waiting" and launched
/// nothing; A then woke, saw its dead session and exited, leaving B leaseless
/// (the #10161 failure again). Drives the real `spawn_with` / `run_with`
/// lock wiring, with real processes as the two watched sessions; only the
/// launch is a thread rather than an exec of the daemon binary.
#[test]
fn a_dead_owners_lock_never_orphans_another_sessions_declined_publish() {
    let dir = checkout(PUBLISH_UNTIL_PEER_EXPIRES, RENEW_OK);
    let poll = std::time::Duration::from_millis(50);
    let mut session_a = session_process();
    let mut session_b = session_process();
    let session = |child: &std::process::Child, retry_interval| LeaseEnsureArgs {
        watch_pid: child.id(),
        force: true,
        retry_interval,
        ..args(&dir)
    };
    // A sleeps a full backed-off interval between attempts: it is "asleep"
    // for the whole test unless its sliced sleep notices its session died.
    let a = session(&session_a, 300);
    let b = session(&session_b, 1);
    let launch = |args: &LeaseEnsureArgs| {
        let args = LeaseEnsureArgs {
            workspace: args.workspace.clone(),
            ..*args
        };
        let handle = std::thread::spawn(move || {
            deferred::run_with(&args, &in_session(), poll, |_, _| OpenPrProbe::NoneOpen)
        });
        Ok::<_, std::io::Error>(handle)
    };

    let mut a_thread = None;
    let line = deferred::spawn_with(&a, |args| {
        a_thread = Some(launch(args)?);
        Ok(1)
    });
    assert!(line.contains("will retry"), "{line}");
    let a_id = session_sweep_id_with_conversation(a.watch_pid, None).expect("A's session identity");
    let b_id = session_sweep_id_with_conversation(b.watch_pid, None).expect("B's session identity");
    let log = || {
        let root = crate::repo_root::resolve_repo_root(&a.workspace).unwrap();
        fs::read_to_string(deferred::log_path(&root, 8193)).unwrap_or_default()
    };
    assert!(
        eventually(10, || log().contains("owns issue")),
        "A never took the lock: {}",
        log()
    );
    // A owns the lock and is asleep: its first attempt is 300 s out.

    // B is declined and arrives while A still holds the lock.
    let mut b_thread = None;
    let line = deferred::spawn_with(&b, |args| {
        b_thread = Some(launch(args)?);
        Ok(2)
    });
    assert!(
        line.contains("deferred publisher 2 will retry") && line.contains("another session"),
        "B must get its own publisher, not 'already waiting': {line}"
    );
    // Once B's publisher is waiting, a second call from the SAME session is
    // still deduplicated.
    assert!(eventually(10, || log().contains("waiting for another session")), "{}", log());
    let again = deferred::spawn_with(&b, |_| panic!("same session must not launch twice"));
    assert!(again.contains("already waiting"), "{again}");

    // A dies while asleep.
    session_a.kill().unwrap();
    session_a.wait().unwrap();
    assert_eq!(
        a_thread.unwrap().join().unwrap(),
        Some(deferred::DeferredEnd::SessionEnded),
        "A must release within a poll of its session ending, not after 300 s"
    );

    // The peer lease expires; B publishes with no further `lease ensure`.
    fs::write(dir.path().join("peer-expired"), "").unwrap();
    let b_end = b_thread.unwrap().join().unwrap();
    session_b.kill().unwrap();
    session_b.wait().unwrap();

    assert_eq!(
        b_end,
        Some(deferred::DeferredEnd::Settled(Outcome::Renewing {
            host: "host-abc12345".to_string(),
            sweep_id: b_id.clone(),
            loop_pid: Some("424242".to_string()),
        }))
    );
    let calls = fs::read_to_string(dir.path().join("publish-calls")).unwrap();
    assert!(!calls.contains(&a_id), "A's dead session must never publish: {calls}");
    assert!(argv(&dir, "renew-argv").unwrap().contains(&b_id));
}

/// While the owner's session is alive it keeps the issue lock: a waiting
/// publisher for another session gives up when its own session ends, never
/// running a second retry loop beside the owner.
#[test]
fn a_waiting_publisher_ends_with_its_own_session_while_the_owner_lives() {
    let dir = checkout(PUBLISH_PEER_HOLDS, RENEW_OK);
    let root = crate::repo_root::resolve_repo_root(&dir.path().to_string_lossy()).unwrap();
    let owner = deferred::try_lock(&deferred::lock_path(&root, 8193))
        .expect("stand-in owner takes the issue lock");
    let mut session = session_process();
    let a = LeaseEnsureArgs {
        watch_pid: session.id(),
        force: true,
        ..args(&dir)
    };
    let waiter = std::thread::spawn(move || {
        deferred::run_with(&a, &in_session(), std::time::Duration::from_millis(50), |_, _| {
            OpenPrProbe::NoneOpen
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    session.kill().unwrap();
    session.wait().unwrap();

    assert_eq!(waiter.join().unwrap(), Some(deferred::DeferredEnd::SessionEnded));
    assert!(argv(&dir, "publish-argv").is_none(), "no attempt without the issue lock");
    drop(owner);
}

/// Outcomes land in a per-issue log, since `worktree.sh` callers rarely read
/// stderr and the detached publisher has none.
#[test]
fn outcomes_are_recorded_in_the_per_issue_log() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    deferred::record(&dir.path().to_string_lossy(), 8193, "first line");
    deferred::record(&dir.path().to_string_lossy(), 8193, "second line");
    let root = crate::repo_root::resolve_repo_root(&dir.path().to_string_lossy()).unwrap();
    let log = fs::read_to_string(deferred::log_path(&root, 8193)).unwrap();
    assert!(log.contains(" first line\n") && log.contains(" second line\n"), "{log}");
}

// ------------------------------------------------------------------
// #10570: a session-stable attended lease identity
// ------------------------------------------------------------------

#[test]
fn the_session_identity_is_stable_for_a_live_process_and_absent_otherwise() {
    let me = std::process::id();
    let id = session_sweep_id(me).expect("this test process has a start identity");
    assert!(id.starts_with(&format!("sweep-insession-s{me}-")), "{id}");
    assert!(!id.contains(char::is_whitespace) && !id.contains("-->"), "{id}");
    assert_eq!(session_sweep_id(me), Some(id));
    assert_eq!(session_sweep_id(NO_SUCH_PID), None);
}

/// A session's second `lease ensure` (a `worktree.sh N` reuse) must publish
/// under the same identity, so the script sees its OWN fresh lease rather
/// than a peer's and re-attaches instead of declining.
#[test]
fn a_live_session_publishes_under_the_same_identity_every_time() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let mut a = args(&dir);
    a.watch_pid = std::process::id();

    let first_outcome = a.ensure(&in_session());
    assert!(
        matches!(first_outcome, Outcome::Renewing { .. }),
        "first ensure: {first_outcome:?}"
    );
    let first = argv(&dir, "publish-argv").unwrap();
    let second_outcome = a.ensure(&in_session());
    assert!(
        matches!(second_outcome, Outcome::Renewing { .. }),
        "second ensure: {second_outcome:?}"
    );
    let second = argv(&dir, "publish-argv").unwrap();

    assert!(first.contains("--sweep-id sweep-insession-s"), "{first}");
    assert_eq!(first, second);
}

/// An in-session `/loom:sweep` run's `LOOM_SWEEP_RUN_ID` keeps precedence.
#[test]
fn a_sweep_run_id_keeps_publish_on_its_own_identity() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let mut a = args(&dir);
    a.watch_pid = std::process::id();
    let env = SessionEnv {
        run_id_set: true,
        ..in_session()
    };

    let outcome = a.ensure(&env);
    assert!(matches!(outcome, Outcome::Renewing { .. }), "{outcome:?}");
    assert_eq!(argv(&dir, "publish-argv").unwrap().trim(), "publish 8193");
}

/// #15013's window at `lease ensure`'s own spawn. Under plain `cargo test` a
/// sibling test thread's `fork` briefly holds a copy of the write fd
/// `write_executable` opened, and the kernel refuses to exec the publish
/// script with `ETXTBSY` until that copy's `execve` closes it — which surfaced
/// as a missing `publish-argv` (#15635: `PublishUnavailable("Text file busy")`
/// in both captured failures). Holding the script open for writing stands in
/// for that copy; `ensure()` must wait it out, not report the lease lost.
///
/// The writer is let go on the refusal itself (#17894), not on a timer. A
/// timer races `ensure()`'s own preamble, and on a loaded runner the
/// preamble outlasted the 30 ms hold: the exec landed on a closed writer and
/// nothing was refused. Told by the refusal, the releaser cannot be early —
/// the kernel refuses only while a writer is open — so however long the
/// preamble takes, the wait is exercised.
#[test]
fn a_publish_script_a_sibling_is_still_writing_is_waited_for() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let writer = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(".loom/scripts/sweep-lease-publish.sh"))
        .unwrap();
    let (refusal, release) = std::sync::mpsc::channel::<()>();
    let releaser = std::thread::spawn(move || {
        // `Err` is the script dropped un-fired: no refusal ever came, and the
        // writer is let go all the same rather than held past the test.
        let _ = release.recv();
        drop(writer);
    });

    reset_refused_execs();
    let script = on_refused_exec(move || {
        let _ = refusal.send(());
    });
    let outcome = args(&dir).ensure(&in_session());
    // Un-installed before the join, so the releaser wakes whether or not a
    // refusal ever came.
    drop(script);
    let refusals = take_refused_execs();
    releaser.join().unwrap();

    assert!(refusals >= 1, "the publish script was never refused, so no wait was exercised");
    assert!(
        matches!(&outcome, Outcome::Renewing { loop_pid: Some(pid), .. } if pid == "424242"),
        "the waited-for script must run exactly once: {outcome:?}"
    );
    assert_eq!(argv(&dir, "publish-argv").unwrap(), "publish 8193\n");
}

fn lease_row(host: &str, sweep: &str, age_secs: i64) -> crate::cli::lease_co_occupancy::LeaseRow {
    crate::cli::lease_co_occupancy::LeaseRow {
        updated_at: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
        body: format!("<!-- loom:lease host={host} sweep={sweep} -->\nbody"),
    }
}

fn ttl() -> chrono::Duration {
    chrono::Duration::minutes(15)
}

fn mine() -> Vec<String> {
    vec!["h-me".to_string()]
}

#[test]
fn a_live_orchestrator_lease_on_this_host_is_reused() {
    let rows = [lease_row("h-me", "run-1", 30)];
    assert_eq!(
        reusable_lease(&rows, chrono::Utc::now(), ttl(), &mine(), Some("sweep-insession-s1-x")),
        Some(("h-me".to_string(), "run-1".to_string()))
    );
}

#[test]
fn a_stale_foreign_or_own_session_lease_is_not_reused() {
    let now = chrono::Utc::now();
    let stale = [lease_row("h-me", "run-1", 3600)];
    assert_eq!(reusable_lease(&stale, now, ttl(), &mine(), None), None);
    let foreign = [lease_row("h-other", "run-2", 30)];
    assert_eq!(reusable_lease(&foreign, now, ttl(), &mine(), None), None);
    let both = [
        lease_row("h-me", "run-1", 30),
        lease_row("h-other", "run-2", 30),
    ];
    assert_eq!(reusable_lease(&both, now, ttl(), &mine(), None), None);
    let own = [lease_row("h-me", "sweep-insession-s1-x", 30)];
    assert_eq!(
        reusable_lease(&own, now, ttl(), &mine(), Some("sweep-insession-s1-x")),
        None,
        "the session's own lease is publish's re-attach case"
    );
}

#[test]
fn ensure_with_a_live_orchestrator_lease_publishes_and_renews_nothing() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let a = args(&dir);
    // `reusable_lease` matches on this host's published id.
    let host = crate::cli::lease_release::my_host_ids().remove(0);
    let env = SessionEnv {
        lease_rows: Some(vec![lease_row(&host, "run-1", 30)]),
        ..in_session()
    };
    let out = a.ensure(&env);
    assert_eq!(
        out,
        Outcome::ReusedExisting {
            host,
            sweep_id: "run-1".into()
        }
    );
    assert!(argv(&dir, "publish-argv").is_none(), "no second lease");
    assert!(argv(&dir, "renew-argv").is_none(), "no second renewer");
}

#[test]
fn strict_admission_does_not_reuse_a_different_same_host_session() {
    let dir = checkout(PUBLISH_PEER_HOLDS, RENEW_OK);
    let mut a = args(&dir);
    a.require_ownership = true;
    let host = crate::cli::lease_release::my_host_ids().remove(0);
    let env = SessionEnv {
        lease_rows: Some(vec![lease_row(&host, "another-session", 30)]),
        ..in_session()
    };
    assert_eq!(a.ensure(&env), Outcome::PublishDeclined(Some(4)));
    assert!(argv(&dir, "publish-argv")
        .unwrap()
        .contains("--require-ownership"));
    assert!(argv(&dir, "renew-argv").is_none());
}

#[test]
#[serial_test::serial(loom_auto_update_env)]
fn the_reuse_decision_follows_the_lease_ttl_env() {
    let env_var = crate::claim_reconciliation::LEASE_TTL_MINUTES_ENV;
    // A lease aged 10 minutes: live under the 15 min default, expired under 5.
    let rows = [lease_row("h-me", "run-1", 600)];
    let reused = |ttl| reusable_lease(&rows, chrono::Utc::now(), ttl, &mine(), None).is_some();

    std::env::remove_var(env_var);
    assert_eq!(reuse_ttl(), chrono::Duration::minutes(15));
    assert!(reused(reuse_ttl()), "default TTL reuses a 10 min old lease");

    std::env::set_var(env_var, "5");
    assert_eq!(reuse_ttl(), chrono::Duration::minutes(5));
    assert!(!reused(reuse_ttl()), "a 5 min TTL treats it as expired");

    for bad in ["0", "junk", "-3"] {
        std::env::set_var(env_var, bad);
        assert_eq!(reuse_ttl(), chrono::Duration::minutes(15), "{bad:?} falls back");
    }
    std::env::remove_var(env_var);
}

// #14100: the detached deferred publisher is a long-lived `loom-daemon` child;
// its pid must be matchable to a kernel OOM line. Start line only: the parent
// returns at once, so there is deliberately no exit/`abandoned` line.
#[test]
fn spawning_the_deferred_publisher_logs_a_self_spawn_start_line_only() {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", "exit 0"]).env("SECRET_TOKEN", "hunter2");
    let mut pid = None;
    let logs = crate::test_log_capture::capture_logs(|| {
        pid = Some(deferred::spawn_detached(cmd).expect("spawns"));
    });
    let pid = pid.unwrap();
    let starts: Vec<_> = logs
        .iter()
        .filter(|(_, m)| m.contains("site=lease_ensure_deferred"))
        .collect();
    assert_eq!(starts.len(), 1, "{logs:?}");
    assert!(
        starts[0]
            .1
            .starts_with(&format!("self_spawn start pid={pid} ")),
        "{}",
        starts[0].1
    );
    assert!(!starts[0].1.contains("hunter2"), "{}", starts[0].1);
    assert!(!logs.iter().any(|(_, m)| m.starts_with("self_spawn exit")), "{logs:?}");
}

// --- Strict admission of a dispatched claim (#14376) ---------------------------

fn dispatched_outcome(rows: &[crate::cli::lease_co_occupancy::LeaseRow]) -> Outcome {
    dispatched_claimant_outcome(rows, chrono::Utc::now(), ttl(), &mine(), "original-session")
}

#[test]
fn a_dispatcher_that_still_owns_the_lease_is_admitted() {
    let rows = [lease_row("h-me", "original-session", 30)];
    assert_eq!(dispatched_outcome(&rows), Outcome::AlreadyDispatched);
}

#[test]
fn a_displaced_dispatcher_is_a_peer_owned_refusal() {
    // The original lease lapsed and a same-host sibling acquired the claim.
    let rows = [
        lease_row("h-me", "original-session", 3600),
        lease_row("h-me", "peer-session", 30),
    ];
    let outcome = dispatched_outcome(&rows);
    assert_eq!(
        outcome,
        Outcome::DispatchedDisplaced {
            host: "h-me".to_string(),
            sweep_id: "peer-session".to_string()
        }
    );
    assert_eq!(outcome.ownership(), Ownership::PeerOwned);
    // A live peer beside a live original is still a refusal.
    let both = [
        lease_row("h-me", "original-session", 30),
        lease_row("h-other", "peer-session", 30),
    ];
    assert_eq!(dispatched_outcome(&both).ownership(), Ownership::PeerOwned);
}

#[test]
fn a_dispatched_claim_with_no_live_own_lease_is_indeterminate() {
    assert_eq!(dispatched_outcome(&[]).ownership(), Ownership::Indeterminate);
    let expired = [lease_row("h-me", "original-session", 3600)];
    assert_eq!(dispatched_outcome(&expired).ownership(), Ownership::Indeterminate);
    // Same sweep id from another host is not the dispatched claimant.
    let other_host = [lease_row("h-other", "original-session", 30)];
    assert_eq!(dispatched_outcome(&other_host).ownership(), Ownership::PeerOwned);
}

#[test]
fn strict_dispatched_admission_without_evidence_is_indeterminate_but_plain_ensure_is_unchanged() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let env = SessionEnv {
        dispatched_issue: Some("8193".to_string()),
        session_present: true,
        ..Default::default()
    };
    let mut strict = args(&dir);
    strict.require_ownership = true;
    assert_eq!(strict.ensure(&env).ownership(), Ownership::Indeterminate);
    // Gitea trusts the matching dispatch marker. See
    // https://github.com/2AMLogic/loom/blob/main/defaults/docs/lease-record.md#builder-leases-on-a-gitea-checkout-14941
    let gitea = SessionEnv {
        lease_rows_unsupported: true,
        ..env
    };
    assert_eq!(strict.ensure(&gitea), Outcome::AlreadyDispatched);
}

#[test]
fn antigravity_markers_admit_publication_and_scope_sweep_id() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    assert!(matches!(
        args(&dir).ensure(&env_with("ANTIGRAVITY_AGENT", "1")),
        Outcome::Renewing { .. }
    ));
    assert_eq!(
        args(&dir).ensure(&env_with("ANTIGRAVITY_AGENT", "   ")),
        Outcome::NoAgentSession
    );
    assert!(matches!(
        args(&dir).ensure(&env_with(
            "ANTIGRAVITY_CONVERSATION_ID",
            "e4f0f6ac-2a3a-47c4-8f75-acce7a72056b"
        )),
        Outcome::Renewing { .. }
    ));

    let pid = std::process::id();
    let env_for = |conv: &'static str| {
        SessionEnv::from_lookup(move |k| match k {
            "ANTIGRAVITY_AGENT" => Some("1".to_string()),
            "ANTIGRAVITY_CONVERSATION_ID" => Some(conv.to_string()),
            _ => None,
        })
    };

    let dir_a = checkout(PUBLISH_OK, RENEW_OK);
    let mut a = args(&dir_a);
    a.watch_pid = pid;
    assert!(matches!(
        a.ensure_with_proc(&env_for("11111111-2222-3333-4444-555555555555"), |_| None),
        Outcome::Renewing { .. }
    ));
    let argv_a = argv(&dir_a, "publish-argv").unwrap();

    let dir_b = checkout(PUBLISH_OK, RENEW_OK);
    let mut b = args(&dir_b);
    b.watch_pid = pid;
    assert!(matches!(
        b.ensure_with_proc(&env_for("99999999-2222-3333-4444-555555555555"), |_| None),
        Outcome::Renewing { .. }
    ));
    let argv_b = argv(&dir_b, "publish-argv").unwrap();

    assert!(argv_a.contains(&format!("--sweep-id sweep-insession-s{pid}-")), "{argv_a}");
    assert!(argv_b.contains(&format!("--sweep-id sweep-insession-s{pid}-")), "{argv_b}");
    assert_ne!(
        argv_a, argv_b,
        "distinct conversations sharing one watch_pid must get distinct sweep IDs"
    );
}

#[test]
fn agy_ancestor_resolution_parses_ps_and_proc_stat_and_walks_bounded_hops() {
    use session::{
        conversation_tag, find_agy_ancestor_with, format_session_sweep_id, is_agy_comm,
        normalize_watch_pid_with, parse_proc_stat_ppid_comm, parse_ps_ppid_comm,
        resolve_optional_watch_pid_with, ProcInfo,
    };

    assert!(is_agy_comm("agy"));
    assert!(is_agy_comm("/Users/rwalters/.local/bin/agy"));
    assert!(is_agy_comm("/Applications/Antigravity.app/Contents/MacOS/Antigravity"));
    assert!(is_agy_comm("antigravity-cli"));
    assert!(is_agy_comm("-agy"));
    assert!(!is_agy_comm("zsh"));
    assert!(!is_agy_comm("bash"));

    assert_eq!(
        parse_ps_ppid_comm("  58174 /Users/rwalters/.local/bin/agy\n"),
        Some(ProcInfo {
            ppid: 58174,
            comm: "/Users/rwalters/.local/bin/agy".to_string()
        })
    );
    assert_eq!(parse_ps_ppid_comm("   \n"), None);

    assert_eq!(
        parse_proc_stat_ppid_comm("200 (agy) S 100 200 200 0 -1 4194304 1 0 0 0"),
        Some(ProcInfo {
            ppid: 100,
            comm: "agy".to_string(),
        })
    );
    assert_eq!(
        parse_proc_stat_ppid_comm("201 (my (sub) proc) S 200 201 201"),
        Some(ProcInfo {
            ppid: 200,
            comm: "my (sub) proc".to_string(),
        })
    );

    assert_eq!(
        session::parse_proc_cmdline_agy(b"agy\0--dangerously-skip-permissions\0"),
        Some("agy".to_string())
    );
    assert_eq!(
        session::parse_proc_cmdline_agy(b"bash\0/tmp/agy-sim/agy\0/tmp/agy-sim/child.pid\0"),
        Some("agy".to_string()),
        "#!/usr/bin/env bash agy wrapper on Linux must resolve as agy"
    );
    assert_eq!(
        session::parse_proc_cmdline_agy(
            b"/usr/bin/node\0--no-warnings\0/opt/bin/antigravity-cli\0"
        ),
        Some("agy".to_string()),
        "#!/usr/bin/env node antigravity-cli wrapper must resolve as agy"
    );
    assert_eq!(
        session::parse_proc_cmdline_agy(b"/bin/zsh\0-c\0/tmp/agy-sim/agy\0"),
        None,
        "shell -c command strings must never be mistaken for an agy host process"
    );
    assert_eq!(
        session::parse_proc_cmdline_agy(b"bash\0.loom/scripts/worktree.sh\x0042\0"),
        None
    );

    let tree = |pid: u32| -> Option<ProcInfo> {
        match pid {
            900 => Some(ProcInfo {
                ppid: 800,
                comm: "bash".into(),
            }),
            800 => Some(ProcInfo {
                ppid: 700,
                comm: "zsh".into(),
            }),
            700 => Some(ProcInfo {
                ppid: 600,
                comm: "/Users/rwalters/.local/bin/agy".into(),
            }),
            600 => Some(ProcInfo {
                ppid: 1,
                comm: "login".into(),
            }),
            // Exceeds MAX_AGY_ANCESTOR_HOPS (8): 20 -> 19 -> ... -> 10 (agy)
            11..=20 => Some(ProcInfo {
                ppid: pid - 1,
                comm: "zsh".into(),
            }),
            10 => Some(ProcInfo {
                ppid: 1,
                comm: "agy".into(),
            }),
            _ => None,
        }
    };

    assert_eq!(find_agy_ancestor_with(700, tree), Some(700));
    assert_eq!(find_agy_ancestor_with(800, tree), Some(700));
    assert_eq!(find_agy_ancestor_with(900, tree), Some(700));
    assert_eq!(find_agy_ancestor_with(20, tree), None, "must stop at 8 hops");
    assert_eq!(find_agy_ancestor_with(4_999_999, tree), None);

    let agy_env = |k: &str| match k {
        "ANTIGRAVITY_AGENT" => Some("1".into()),
        "ANTIGRAVITY_CONVERSATION_ID" => Some("e4f0f6ac-2a3a-47c4-8f75-acce7a72056b".into()),
        _ => None,
    };
    assert_eq!(normalize_watch_pid_with(900, agy_env, tree), 700);
    assert_eq!(normalize_watch_pid_with(700, agy_env, tree), 700);
    assert_eq!(
        normalize_watch_pid_with(4_999_999, agy_env, tree),
        4_999_999,
        "synthetic PID with no agy ancestor stays unchanged"
    );

    let explicit_env = |k: &str| match k {
        "ANTIGRAVITY_AGENT" => Some("1".into()),
        "LOOM_AGENT_SESSION_PID" => Some("900".into()),
        _ => None,
    };
    assert_eq!(
        normalize_watch_pid_with(900, explicit_env, tree),
        900,
        "explicit LOOM_AGENT_SESSION_PID suppresses ancestor normalization"
    );

    assert_eq!(resolve_optional_watch_pid_with(None, 900, true, agy_env, tree), Some(700));
    assert_eq!(resolve_optional_watch_pid_with(None, 900, false, agy_env, tree), None);

    assert_eq!(
        conversation_tag("e4f0f6ac-2a3a-47c4-8f75-acce7a72056b").as_deref(),
        Some("e4f0f6ac")
    );
    assert_ne!(conversation_tag("subagent-thread-1"), conversation_tag("subagent-thread-2"));
    assert_eq!(
        format_session_sweep_id(
            700,
            "lstart:MonDec7",
            Some("e4f0f6ac-2a3a-47c4-8f75-acce7a72056b")
        )
        .as_deref(),
        Some("sweep-insession-s700-MonDec7-ce4f0f6ac")
    );
    assert_eq!(
        format_session_sweep_id(700, "lstart:MonDec7", None).as_deref(),
        Some("sweep-insession-s700-MonDec7")
    );
}

#[test]
fn ensure_normalizes_direct_and_child_script_watch_pids_to_agy_ancestor() {
    use session::ProcInfo;

    // Real live process stands in for persistent `agy` so `start_identity`
    // succeeds while synthetic child PID `900001` simulates a transient `zsh -c`
    // subshell passed by a child script (`worktree.sh`).
    let agy_pid = std::process::id();
    let child_pid = agy_pid + 100_000;
    let fake_tree = |pid: u32| -> Option<ProcInfo> {
        if pid == child_pid {
            Some(ProcInfo {
                ppid: agy_pid,
                comm: "zsh".into(),
            })
        } else if pid == agy_pid {
            Some(ProcInfo {
                ppid: 1,
                comm: "agy".into(),
            })
        } else {
            None
        }
    };
    let env = SessionEnv::from_lookup(|k| match k {
        "ANTIGRAVITY_AGENT" => Some("1".into()),
        "ANTIGRAVITY_CONVERSATION_ID" => Some("e4f0f6ac-2a3a-47c4-8f75-acce7a72056b".into()),
        _ => None,
    });

    let dir_direct = checkout(PUBLISH_OK, RENEW_OK);
    let mut direct = args(&dir_direct);
    direct.watch_pid = agy_pid;
    assert!(matches!(direct.ensure_with_proc(&env, fake_tree), Outcome::Renewing { .. }));

    let dir_child = checkout(PUBLISH_OK, RENEW_OK);
    let mut from_script = args(&dir_child);
    from_script.watch_pid = child_pid;
    assert!(matches!(
        from_script.ensure_with_proc(&env, fake_tree),
        Outcome::Renewing { .. }
    ));

    assert_eq!(argv(&dir_direct, "publish-argv"), argv(&dir_child, "publish-argv"));
    assert_eq!(argv(&dir_direct, "renew-argv"), argv(&dir_child, "renew-argv"));
    let renew = argv(&dir_child, "renew-argv").unwrap();
    assert!(renew.contains(&format!("--watch-pid {agy_pid}")), "{renew}");
    let publish = argv(&dir_child, "publish-argv").unwrap();
    assert!(publish.contains("-ce4f0f6ac"), "{publish}");
}

// ---- #17628: an install without sweep-lease-publish.sh reaches the native publisher ----

use super::super::lease_publish::{LeaseForge, LeaseForgeFactory, LeaseRecord, PostFailure};
use crate::sweep_registry::SweepRegistry;
use std::cell::RefCell;
use std::rc::Rc;

/// A checkout that carries the renewal script but no publish script.
fn checkout_without_publish(renew: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let scripts = dir.path().join(".loom").join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    write_executable(&scripts.join("sweep-lease-renew.sh"), renew);
    dir
}

/// The native renewal starts a fake factory was asked for, as `(host, sweep,
/// watch pid)` (#17629).
type NativeStarts = Vec<(String, String, u32)>;

#[derive(Default)]
struct ForgeLog {
    /// What each read answers: forge N reads from entry N on, and the last
    /// entry repeats (so a later attempt meets a later listing).
    listings: Vec<Option<Vec<LeaseRecord>>>,
    post_failure: Option<PostFailure>,
    forges: usize,
    posts: usize,
    published: Option<(String, String)>,
    /// The native renewal starts asked of the factory (#17629).
    native_starts: NativeStarts,
}

/// Hands every publish an in-memory forge that shares one log.
#[derive(Default, Clone)]
struct FakeForges(Rc<RefCell<ForgeLog>>);

struct FakeLeaseForge {
    log: Rc<RefCell<ForgeLog>>,
    /// This forge's first listing.
    first: usize,
    reads: usize,
}

impl LeaseForgeFactory for FakeForges {
    fn forge(&mut self, _root: &Path, _issue: u64, _strict: bool) -> Box<dyn LeaseForge> {
        let mut log = self.0.borrow_mut();
        log.forges += 1;
        Box::new(FakeLeaseForge {
            log: Rc::clone(&self.0),
            first: log.forges - 1,
            reads: 0,
        })
    }

    fn start_renewal(
        &mut self,
        _args: &LeaseEnsureArgs,
        _root: &Path,
        host: &str,
        sweep_id: &str,
        watch_pid: u32,
    ) -> Outcome {
        self.0
            .borrow_mut()
            .native_starts
            .push((host.to_string(), sweep_id.to_string(), watch_pid));
        Outcome::Renewing {
            host: host.to_string(),
            sweep_id: sweep_id.to_string(),
            loop_pid: Some("native".to_string()),
        }
    }
}

impl LeaseForge for FakeLeaseForge {
    fn read(&mut self) -> Option<Vec<LeaseRecord>> {
        let log = self.log.borrow();
        let index = (self.first + self.reads).min(log.listings.len() - 1);
        self.reads += 1;
        log.listings[index].clone()
    }

    fn post(&mut self, body: &str) -> Result<Option<u64>, PostFailure> {
        let mut log = self.log.borrow_mut();
        if let Some(failure) = &log.post_failure {
            return Err(failure.clone());
        }
        log.posts += 1;
        let (host, sweep_id) = SweepRegistry::parse_lease_marker_line(body).unwrap();
        log.published = Some((host, sweep_id));
        Ok(Some(9001))
    }

    fn remove_own(&mut self, _id: u64) {}
}

fn native_record(host: &str, sweep: &str, age_secs: i64) -> LeaseRecord {
    LeaseRecord {
        id: Some(500),
        row: lease_row(host, sweep, age_secs),
    }
}

fn native(log: ForgeLog) -> FakeForges {
    FakeForges(Rc::new(RefCell::new(log)))
}

#[test]
fn without_the_publish_script_ensure_publishes_natively_and_renews_that_lease() {
    let dir = checkout_without_publish(RENEW_OK);
    let forges = native(ForgeLog {
        listings: vec![Some(Vec::new())],
        ..Default::default()
    });
    let outcome =
        args(&dir).ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    let Outcome::Renewing { host, sweep_id, .. } = &outcome else {
        panic!("unexpected outcome: {outcome:?}")
    };
    assert_eq!(outcome.ownership(), Ownership::Owned);
    let log = forges.0.borrow();
    assert_eq!((log.forges, log.posts), (1, 1), "the native publisher was reached exactly once");
    assert_eq!(log.published.as_ref(), Some(&(host.clone(), sweep_id.clone())));
    // The renewal threads the identity the native publisher resolved.
    let renew = argv(&dir, "renew-argv").unwrap();
    assert!(renew.contains(&format!("--host {host} --sweep-id {sweep_id}")), "{renew}");
    assert!(argv(&dir, "publish-argv").is_none(), "no script ran");
}

#[test]
fn with_the_publish_script_present_the_script_is_still_the_publisher() {
    let dir = checkout(PUBLISH_OK, RENEW_OK);
    let forges = native(ForgeLog::default());
    assert!(matches!(
        args(&dir).ensure_with(&in_session(), session::process_proc_info, &mut forges.clone()),
        Outcome::Renewing { host, .. } if host == "host-abc12345"
    ));
    assert_eq!(
        forges.0.borrow().forges,
        0,
        "the native publisher is not reached behind the script"
    );
    assert_eq!(argv(&dir, "publish-argv").unwrap().trim(), "publish 8193");
}

#[test]
fn a_native_peer_refusal_is_the_publishers_exit_four_and_starts_no_renewal() {
    let own = crate::cli::pr_lease::published_host();
    let forges = native(ForgeLog {
        listings: vec![Some(vec![
            native_record("peer-host", "sweep-peer", 60),
            native_record(&own, "sweep-own", 60),
        ])],
        ..Default::default()
    });
    let dir = checkout_without_publish(RENEW_OK);
    let outcome =
        args(&dir).ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    assert_eq!(outcome, Outcome::PublishDeclined(Some(4)));
    assert_eq!(outcome.ownership(), Ownership::PeerOwned);
    assert!(argv(&dir, "renew-argv").is_none());
    assert_eq!(forges.0.borrow().posts, 0, "a live peer outranks this host's own fresh record");
}

#[test]
fn a_failed_native_post_is_exit_two_and_indeterminate() {
    let forges = native(ForgeLog {
        listings: vec![Some(Vec::new())],
        post_failure: Some(PostFailure::Post("HTTP 502".to_string())),
        ..Default::default()
    });
    let dir = checkout_without_publish(RENEW_OK);
    let outcome =
        args(&dir).ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    assert_eq!(outcome, Outcome::PublishDeclined(Some(2)));
    assert_eq!(outcome.ownership(), Ownership::Indeterminate);
    assert!(argv(&dir, "renew-argv").is_none());
}

/// #17629: with neither lease script installed, ensure reaches this binary's
/// own publisher AND its own renewal loop; nothing is skipped.
#[test]
fn without_either_lease_script_ensure_publishes_and_renews_natively() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::create_dir_all(dir.path().join(".loom/scripts")).unwrap();
    let forges = native(ForgeLog {
        listings: vec![Some(Vec::new())],
        ..Default::default()
    });
    let outcome =
        args(&dir).ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    assert!(
        matches!(
            outcome,
            Outcome::Renewing {
                loop_pid: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(forges.0.borrow().forges, 1);
    assert_eq!(forges.0.borrow().native_starts.len(), 1);
    assert_eq!(forges.0.borrow().native_starts[0].2, NO_SUCH_PID);
}

#[test]
fn strict_ensure_without_the_publish_script_reports_ownership_and_never_defers() {
    let own = crate::cli::pr_lease::published_host();
    for (listings, expected, ownership) in [
        // A live peer, and this host's own fresh lease under ANOTHER sweep.
        (
            vec![
                Some(vec![native_record("peer-host", "sweep-peer", 60)]),
                Some(vec![native_record(&own, "sweep-other", 60)]),
            ],
            Outcome::PublishDeclined(Some(4)),
            Ownership::PeerOwned,
        ),
        (vec![None], Outcome::PublishDeclined(Some(2)), Ownership::Indeterminate),
    ] {
        for listings in listings {
            let forges = native(ForgeLog {
                listings: vec![listings],
                ..Default::default()
            });
            let dir = checkout_without_publish(RENEW_OK);
            let mut a = args(&dir);
            a.require_ownership = true;
            let outcome =
                a.ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
            assert_eq!(outcome, expected);
            assert_eq!(outcome.ownership(), ownership);
            assert!(!a.defers_retry(&outcome), "a strict verdict is final: no deferred publisher");
        }
    }
    // Held means this caller's exact identity: the session's own sweep id.
    let pid = std::process::id();
    let sweep = session_sweep_id_with_conversation(pid, None).unwrap();
    let forges = native(ForgeLog {
        listings: vec![Some(vec![native_record(&own, &sweep, 60)])],
        ..Default::default()
    });
    let dir = checkout_without_publish(RENEW_OK);
    let mut a = args(&dir);
    a.watch_pid = pid;
    a.require_ownership = true;
    let outcome = a.ensure_with(&in_session(), session::process_proc_info, &mut forges.clone());
    assert_eq!(
        outcome,
        Outcome::Renewing {
            host: own,
            sweep_id: sweep,
            loop_pid: Some("424242".to_string()),
        }
    );
    assert_eq!(forges.0.borrow().posts, 0, "a held lease is reused, never reposted");

    // The same declines do start one for an ordinary caller.
    let a = args(&checkout_without_publish(RENEW_OK));
    assert!(a.defers_retry(&Outcome::PublishDeclined(Some(4))));
    assert!(a.defers_retry(&Outcome::PublishDeclined(Some(2))));
    assert!(!a.defers_retry(&Outcome::PublishDeclined(Some(1))));
    assert!(!a.defers_retry(&Outcome::NoAgentSession));
}

#[test]
fn the_deferred_retry_reaches_the_native_publisher_once_the_peer_ages_out() {
    let peer = "peer-host";
    // The first attempt meets a fresh peer; by the retry its lease is stale.
    let forges = native(ForgeLog {
        listings: vec![
            Some(vec![native_record(peer, "sweep-peer", 60)]),
            Some(vec![native_record(peer, "sweep-peer", 1200)]),
        ],
        ..Default::default()
    });
    let dir = checkout_without_publish(RENEW_OK);
    let a = args(&dir);
    let t = FakeTime::new();
    let end = deferred::retry_loop_with(
        &a,
        &in_session(),
        || t.elapsed(),
        |s| t.sleep(s),
        || true,
        |_| Ok(OpenPrProbe::NoneOpen),
        |_| {},
        &mut forges.clone(),
    );
    assert!(
        matches!(end, deferred::DeferredEnd::Settled(Outcome::Renewing { .. })),
        "{end:?}"
    );
    let log = forges.0.borrow();
    assert_eq!(log.forges, 2, "the decline and the retry each reached the native publisher");
    assert_eq!(log.posts, 1, "only the retry published");
    assert!(argv(&dir, "renew-argv").unwrap().contains("--host"));
}
