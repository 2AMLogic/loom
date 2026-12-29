//! B1 (#11906): the step engine pre-takes a non-Builder step's role-keyed
//! lease (`--step`, under the step's sweep id), and the session it spawns
//! must read that lease as its own. Ownership is role, host and sweep; the
//! step is metadata (#11950), so the prompt's `lease pr` calls, which pass no
//! `--step`, re-attach.

use super::*;

const SWEEP: &str = "step-judge-77-1760000000";

fn daemon(role: Role, sweep: &str, step: StepRole) -> Identity {
    Identity::new(role, "host-a".into(), sweep.into(), Some(step)).unwrap()
}

/// The blocker: the session claims with no `--step`, under the step's sweep
/// id, and must re-attach to the daemon's lease rather than stand down.
#[test]
fn a_step_session_claims_its_daemons_pre_taken_lease_as_its_own() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let pre = daemon(Role::Judge, SWEEP, StepRole::Judge);
    assert_eq!(ctx(dir.path(), pre.clone()).claim(), EXIT_HELD);

    let session = Identity::new(Role::Judge, "host-a".into(), SWEEP.into(), None).unwrap();
    assert_eq!(ctx(dir.path(), session.clone()).claim(), EXIT_HELD, "the session's own lease");
    assert_eq!(posted(dir.path()), vec![pre.lease_marker()], "re-attached, never re-posted");
    assert_eq!(ctx(dir.path(), session.clone()).check(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), session).fence(), EXIT_HELD);

    // Another sweep is still a peer.
    let other = daemon(Role::Judge, "step-judge-77-1760000099", StepRole::Judge);
    assert_eq!(ctx(dir.path(), other).claim(), EXIT_PEER);
}

/// A timed-out step's lease is reaped by the dead claimant's sweep identity
/// (`lease pr reap` passes no step).
#[test]
fn a_timed_out_steps_lease_is_reaped_by_its_sweep_identity() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let pre = daemon(Role::Curator, "step-curator-77-1", StepRole::Curator);
    assert_eq!(ctx(dir.path(), pre).claim(), EXIT_HELD);
    let reaper =
        Identity::new(Role::Curator, "host-a".into(), "step-curator-77-1".into(), None).unwrap();
    assert_eq!(ctx(dir.path(), reaper).reap("timeout", None, None), EXIT_HELD);
    assert!(
        patched(dir.path()).contains("loom:pr-lease-released role=curator"),
        "{}",
        patched(dir.path())
    );
    let fresh = daemon(Role::Curator, "step-curator-77-2", StepRole::Curator);
    assert_eq!(ctx(dir.path(), fresh).claim(), EXIT_HELD, "the claim is free again");
}

use crate::env_test_support::EnvGuard;

/// A session in a Codex container has its own hostname. The step child
/// carries the daemon's `LOOM_LEASE_HOST_ID` (`apply_step_env`, forwarded by
/// `spawn-codex.sh`), so the session's published host is the daemon's and
/// it re-attaches to the pre-taken lease instead of reading it as a peer's.
#[test]
#[serial_test::serial]
fn a_containered_session_with_the_daemons_host_id_re_attaches() {
    let _env = EnvGuard::save(&["LOOM_LEASE_HOST_ID", "LOOM_HOST_ID", "HOSTNAME"]);
    std::env::remove_var("LOOM_HOST_ID");
    std::env::set_var("LOOM_LEASE_HOST_ID", "fleet-host-7");
    std::env::set_var("HOSTNAME", "robb-pro.local");
    let daemon_host = published_host();
    std::env::set_var("HOSTNAME", "codex-session-9f2c");
    let session_host = published_host();
    assert_eq!(session_host, daemon_host, "same LOOM_LEASE_HOST_ID, same lease host");
    std::env::remove_var("LOOM_LEASE_HOST_ID");
    assert_ne!(published_host(), daemon_host, "without it, the container is a peer");

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let pre = Identity::new(Role::Judge, daemon_host, SWEEP.into(), Some(StepRole::Judge)).unwrap();
    assert_eq!(ctx(dir.path(), pre.clone()).claim(), EXIT_HELD);
    let session = Identity::new(Role::Judge, session_host, SWEEP.into(), None).unwrap();
    assert_eq!(ctx(dir.path(), session).claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()), vec![pre.lease_marker()], "re-attached, never re-posted");
}

/// The step's renewal start is renew-only: it re-attaches to the step's own
/// live lease, and once that lease is released it posts nothing.
#[test]
fn attach_renews_only_a_live_own_lease_and_never_posts() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let pre = daemon(Role::Doctor, "step-doctor-77-1", StepRole::Doctor);
    assert_eq!(ctx(dir.path(), pre.clone()).attach(), EXIT_EXPIRED, "nothing to renew yet");
    assert!(posted(dir.path()).is_empty(), "attach never posts");
    assert_eq!(ctx(dir.path(), pre.clone()).claim(), EXIT_HELD);
    assert_eq!(ctx(dir.path(), pre.clone()).attach(), EXIT_HELD);
    let peer = daemon(Role::Doctor, "step-doctor-77-2", StepRole::Doctor);
    assert_eq!(ctx(dir.path(), peer).attach(), EXIT_PEER);
    assert_eq!(ctx(dir.path(), pre.clone()).release(None, None, None), EXIT_HELD);
    assert_eq!(ctx(dir.path(), pre).attach(), EXIT_EXPIRED, "a released lease stays gone");
    assert_eq!(posted(dir.path()).len(), 1, "only the pre-claim ever posted");
}

// ---- a deferred lease comment (#17576) -------------------------------------

/// A `lease pr` of a daemon-launched step: it inherits the step's lease
/// file (`apply_step_env`), beside which the daemon records a deferred
/// comment.
fn step_ctx(dir: &Path, me: Identity) -> Ctx {
    let mut c = ctx(dir, me);
    c.lease_file = Some(crate::pr_lease_reap::path_for(dir, &c.me.sweep.clone()));
    c
}

/// The daemon's pre-claim of a step whose comment is deferred.
fn pre_claim_ctx(dir: &Path, me: Identity) -> Ctx {
    let mut c = step_ctx(dir, me);
    c.common.lease_deferred = true;
    c
}

fn deferred_record(dir: &Path, pr: u64) -> bool {
    crate::pr_lease_reap::deferred_for(
        Some(&crate::pr_lease_reap::path_for(dir, SWEEP)),
        pr,
        "judge",
    )
}

fn deferred_line() -> Vec<String> {
    vec!["PR_LEASE_STATE=deferred".to_string()]
}

/// #17576: the pre-claim of a step that starts on the captain's grant runs
/// every check and writes nothing: a free PR exits 0, a peer's live lease
/// still stands it down, and an unreadable list is still unknown.
#[test]
fn a_deferred_pre_claim_checks_everything_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    let me = daemon(Role::Judge, SWEEP, StepRole::Judge);
    assert_eq!(pre_claim_ctx(dir.path(), me.clone()).claim(), EXIT_HELD, "free for the role");
    assert!(posted(dir.path()).is_empty(), "nothing written");
    // A peer's live lease still stands the pre-claim down, writing nothing.
    let peer = daemon(Role::Judge, "step-judge-77-1760000099", StepRole::Judge);
    assert_eq!(ctx(dir.path(), peer.clone()).claim(), EXIT_HELD);
    assert_eq!(pre_claim_ctx(dir.path(), me.clone()).claim(), EXIT_PEER);
    assert_eq!(posted(dir.path()), vec![peer.lease_marker()]);
    // An unreadable list is still unknown.
    let unreadable = TempDir::new().unwrap();
    fake_gh(unreadable.path());
    fs::write(unreadable.path().join("fail"), "").unwrap();
    assert_eq!(pre_claim_ctx(unreadable.path(), me).claim(), EXIT_UNVERIFIED);
    assert!(posted(unreadable.path()).is_empty());
}

/// #17576: until the daemon writes the deferred comment, the session's own
/// `lease pr` reads the claim as the captain's: `claim` exits 0 and posts
/// nothing, `check` says `deferred`, and `fence` has no evidence either
/// way, while a peer's live lease still refuses both. `release` spends the
/// record, and without it a session's claim posts as before.
#[test]
fn a_session_of_a_deferred_step_proceeds_on_the_captains_claim() {
    let session = Identity::new(Role::Judge, "host-a".into(), SWEEP.into(), None).unwrap();
    let pending = |dir: &Path| step_ctx(dir, session.clone());
    let report = |dir: &Path| pending(dir).check_report(Some(&[]));

    // No record: a session's claim is an ordinary one.
    let plain = TempDir::new().unwrap();
    fake_gh(plain.path());
    assert_eq!(pending(plain.path()).claim(), EXIT_HELD);
    assert_eq!(posted(plain.path()), vec![session.lease_marker()]);

    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    crate::pr_lease_reap::mark_deferred(dir.path(), SWEEP, 77, "judge").unwrap();

    assert_eq!(pending(dir.path()).claim(), EXIT_HELD, "the captain's claim stands in");
    assert!(posted(dir.path()).is_empty(), "the session posts nothing");
    assert_eq!(report(dir.path()), (deferred_line(), EXIT_HELD));
    assert_eq!(pending(dir.path()).fence(), EXIT_HELD, "no evidence either way");

    // A peer's live Judge lease still refuses the pending claimant.
    let peer = Identity::new(
        Role::Judge,
        "host-b".into(),
        "step-judge-77-1760000099".into(),
        Some(StepRole::Judge),
    )
    .unwrap();
    assert_eq!(ctx(dir.path(), peer).claim(), EXIT_HELD);
    assert_eq!(pending(dir.path()).claim(), EXIT_PEER);
    assert_eq!(pending(dir.path()).fence(), EXIT_PEER);

    // `release` spends the record; the claim reads free again.
    assert_eq!(pending(dir.path()).release(None, None, None), EXIT_HELD);
    assert!(!deferred_record(dir.path(), 77));
    assert_eq!(report(dir.path()), (vec!["PR_LEASE_STATE=free".to_string()], EXIT_HELD));
}

/// #17576: the record is for one PR and one role. A claim for another PR or
/// another role finds no deferral and is an ordinary one.
#[test]
fn a_deferred_record_applies_to_its_pr_and_role_alone() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    crate::pr_lease_reap::mark_deferred(dir.path(), SWEEP, 77, "judge").unwrap();
    let mut other_pr = step_ctx(
        dir.path(),
        Identity::new(Role::Judge, "host-a".into(), SWEEP.into(), None).unwrap(),
    );
    other_pr.common.pr = 78;
    assert_eq!(other_pr.claim(), EXIT_HELD, "another PR: an ordinary claim");
    assert_eq!(posted(dir.path()), vec![other_pr.me.lease_marker()]);

    let other_role = TempDir::new().unwrap();
    fake_gh(other_role.path());
    crate::pr_lease_reap::mark_deferred(other_role.path(), SWEEP, 77, "judge").unwrap();
    let doctor = Identity::new(Role::Doctor, "host-a".into(), SWEEP.into(), None).unwrap();
    assert_eq!(
        step_ctx(other_role.path(), doctor.clone()).claim(),
        EXIT_HELD,
        "another role: likewise"
    );
    assert_eq!(posted(other_role.path()), vec![doctor.lease_marker()]);
}

/// #17576: the daemon's writer posts the deferred comment as an ordinary
/// claim — the same marker — and spends the deferral record; a session of
/// the step then re-attaches to the landed lease, never re-posting it.
#[test]
fn the_deferred_write_lands_the_comment_and_spends_the_record() {
    let dir = TempDir::new().unwrap();
    fake_gh(dir.path());
    crate::pr_lease_reap::mark_deferred(dir.path(), SWEEP, 77, "judge").unwrap();
    let writer_identity = daemon(Role::Judge, SWEEP, StepRole::Judge);
    let mut writer = step_ctx(dir.path(), writer_identity.clone());
    writer.common.watch_pid = Some(std::process::id());
    writer.common.write_deferred = true;
    assert_eq!(writer.claim(), EXIT_HELD);
    assert_eq!(posted(dir.path()), vec![writer_identity.lease_marker()]);
    assert!(!deferred_record(dir.path(), 77), "the record is spent");

    let session = Identity::new(Role::Judge, "host-a".into(), SWEEP.into(), None).unwrap();
    assert_eq!(step_ctx(dir.path(), session).claim(), EXIT_HELD, "re-attached");
    assert_eq!(posted(dir.path()).len(), 1, "never re-posted");
}
