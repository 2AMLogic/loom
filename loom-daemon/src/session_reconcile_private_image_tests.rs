//! Issue #14112: the reconcile pass moves a running private-clone seat onto
//! the daemon's release image, through a caller-supplied roll (the shared
//! fake stands in for the pass's own reads). Fake stale seats: "after a host
//! roll, no private seat keeps a stock image the release did not ship for
//! longer than one idle window".

use super::*;
use crate::tokens_pool::private_workspace::{AccountBusy, ImageUnavailable, Rolled};
use crate::tokens_pool::session_hold::OperatorHeld;
use crate::tokens_pool::session_lifecycle::release_session_image;
use skew::DaemonVersion;
use std::cell::{Cell, RefCell};

const LATEST: &str = "ghcr.io/2amlogic/loom-worker-session:latest";
const LEGACY_LATEST: &str = "ghcr.io/rjwalters/loom-worker-session:latest";

fn release(host: &str) -> String {
    release_session_image(host)
}

fn v(text: &str) -> DaemonVersion {
    DaemonVersion::parse(text).unwrap()
}

/// Alice's seat: running, private-clone, created from `image`, on a host
/// daemon of `host`.
fn seed_stale(lifecycle: &SessionLifecycle<Fake>, host: &str, image: &str) {
    seed_stale_as(lifecycle, "alice", host, image);
}

/// [`seed_stale`] for the seat of `name`.
fn seed_stale_as(lifecycle: &SessionLifecycle<Fake>, name: &str, host: &str, image: &str) {
    let fake = lifecycle.runner();
    let container = container_name(name);
    fake.seed(&container, true, false, Some(Path::new(private_workspace::REPO)));
    fake.mounts
        .lock()
        .unwrap()
        .insert(container.clone(), Vec::new());
    fake.containers
        .lock()
        .unwrap()
        .get_mut(&container)
        .unwrap()
        .image = Some(image.into());
    *fake.host_version.lock().unwrap() = Some(v(host));
}

/// What the pass next reads as the seat's image.
fn set_image(lifecycle: &SessionLifecycle<Fake>, image: impl Into<String>) {
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .image = Some(image.into());
}

/// The name a roll leaves its stopped original under when it dies (#14112).
fn backup_name(id: &str) -> String {
    format!("{}-previous-{id}", container_name("alice"))
}

/// A roll's stopped original still under its backup name: what an interrupted
/// roll leaves behind, and the pass's only evidence that there is one to settle.
fn seed_backup(lifecycle: &SessionLifecycle<Fake>, id: &str) -> String {
    let backup = backup_name(id);
    lifecycle.runner().seed(&backup, false, false, None);
    backup
}

fn running_image(lifecycle: &SessionLifecycle<Fake>) -> String {
    lifecycle.runner().containers.lock().unwrap()[&container_name("alice")]
        .image
        .clone()
        .unwrap()
}

/// One pass over alice, positively configured private, with caller-supplied
/// private roll and recovery.
fn pass_with_roll(
    lifecycle: &mut SessionLifecycle<Fake>,
    env: &Env,
    private: &dyn Fn(&AccountDescriptor) -> anyhow::Result<bool>,
    recover: &PrivateRecovery<'_>,
    roll: &PrivateRoll<'_>,
    state: &mut ReconcileState,
    now: u64,
) -> Vec<Outcome> {
    pass_configured(lifecycle, env, private, recover, roll, state, now, None)
}

/// [`pass_with_roll`] with the pass's resolved `accounts.session` settings.
#[allow(clippy::too_many_arguments)]
fn pass_configured(
    lifecycle: &mut SessionLifecycle<Fake>,
    env: &Env,
    private: &dyn Fn(&AccountDescriptor) -> anyhow::Result<bool>,
    recover: &PrivateRecovery<'_>,
    roll: &PrivateRoll<'_>,
    state: &mut ReconcileState,
    now: u64,
    session_config: Option<&SessionImageConfig>,
) -> Vec<Outcome> {
    let index = AccountIndex::from_inventories(&[&env.accounts]);
    let fake = lifecycle.runner().clone();
    let registered = fake.registered.lock().unwrap().clone();
    let mut take = || fake.snapshot(&registered);
    let mut observe = PassSnapshot::new(&mut take);
    let inputs = PassInputs {
        recover_private: recover,
        roll_private: roll,
        host_version: fake.host_version.lock().unwrap().clone(),
        session_config,
        ..fake_inputs(&fake, &index, private, Path::new("/srv/checkouts"), &registered)
    };
    reconcile_accounts(lifecycle, &env.accounts, &inputs, &mut observe, state, now)
        .into_iter()
        .map(|o| o.outcome)
        .collect()
}

fn roll_pass(
    lifecycle: &mut SessionLifecycle<Fake>,
    env: &Env,
    private: &dyn Fn(&AccountDescriptor) -> anyhow::Result<bool>,
    roll: &PrivateRoll<'_>,
    state: &mut ReconcileState,
    now: u64,
) -> Vec<Outcome> {
    pass_with_roll(lifecycle, env, private, &|_, _, _| Ok(()), roll, state, now)
}

fn private() -> impl Fn(&AccountDescriptor) -> anyhow::Result<bool> {
    |_: &AccountDescriptor| Ok(true)
}

/// A roll that answers like the real one: a fresh container from `image`.
fn rolling<'a>(
    fake: Fake,
    asked: &'a Cell<usize>,
) -> impl Fn(&AccountDescriptor, &str, &dyn Fn() -> bool) -> Result<Rolled> + 'a {
    let fake = fake.clone();
    move |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        fake.containers
            .lock()
            .unwrap()
            .get_mut(&container_name("alice"))
            .unwrap()
            .image = Some(image.into());
        Ok(Rolled::Recreated)
    }
}

#[test]
#[serial]
fn an_idle_private_seat_on_a_stale_stock_image_is_rolled_once() {
    for stale in [LATEST, "ghcr.io/2amlogic/loom-worker-session:0.20.37"] {
        let env = setup(&["alice"], &["alice"]);
        let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
        seed_stale(&lifecycle, "0.20.41", stale);
        let expected = release("0.20.41");
        let asked = Cell::new(0);
        let roll = rolling(lifecycle.runner().clone(), &asked);
        let mut state = ReconcileState::default();
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 0),
            vec![Outcome::PrivateImageRecreated {
                from: stale.into(),
                to: expected.clone(),
            }]
        );
        assert_eq!(asked.get(), 1);
        assert_eq!(running_image(&lifecycle), expected);
        // On the release image now: confirmed, then left alone.
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 60),
            vec![Outcome::Running]
        );
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 120),
            vec![Outcome::Running]
        );
        assert_eq!(asked.get(), 1);
    }
}

#[test]
#[serial]
fn a_seat_on_the_legacy_repository_moves_to_the_release_repository() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LEGACY_LATEST);
    let asked = Cell::new(0);
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 0),
        vec![Outcome::PrivateImageRecreated {
            from: LEGACY_LATEST.into(),
            to: "ghcr.io/2amlogic/loom-worker-session:0.20.41".into(),
        }]
    );
}

#[test]
#[serial]
fn a_seat_that_does_not_stay_up_after_its_roll_is_a_failed_start() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let asked = Cell::new(0);
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 0);
    assert!(matches!(&out[..], [Outcome::PrivateImageRecreated { .. }]), "{out:?}");
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .running = false;
    let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 60);
    assert!(
        matches!(&out[..], [Outcome::Failed { error, .. }] if error.contains("did not stay running")),
        "{out:?}"
    );
}

#[test]
#[serial]
fn a_busy_private_seat_is_deferred_never_interrupted_and_never_counted_a_failure() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let asked = Cell::new(0);
    let busy = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        assert_eq!(image, release("0.20.41"));
        Err(AccountBusy("private session is busy").into())
    };
    let mut state = ReconcileState::default();
    let deferred = vec![Outcome::PrivateImageDeferred {
        reason: DeferReason::Busy,
    }];
    for now in [0, 60, 120, 180] {
        assert_eq!(roll_pass(&mut lifecycle, &env, &private(), &busy, &mut state, now), deferred);
    }
    assert_eq!(asked.get(), 4, "re-checked every pass, never backed off");
    assert!(lifecycle.runner().mutations().is_empty(), "never touched");
    assert_eq!(running_image(&lifecycle), LATEST, "still on its image");
    // Idle at last: rolled.
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 240);
    assert!(matches!(&out[..], [Outcome::PrivateImageRecreated { .. }]), "{out:?}");
}

#[test]
#[serial]
fn an_unavailable_release_image_leaves_the_seat_running_and_backs_the_pull_off() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let expected = release("0.20.41");
    let asked = Cell::new(0);
    let missing = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        Err(ImageUnavailable(expected.clone()).into())
    };
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &missing, &mut state, 0),
        vec![Outcome::Running]
    );
    assert_eq!(asked.get(), 1);
    // Nothing was torn down, so the pull is retried: one pass skipped after
    // the first failure, two after the second, four after the third (#13493).
    let mut pulls = Vec::new();
    for pass_no in 1..=12u64 {
        let before = asked.get();
        let out = roll_pass(&mut lifecycle, &env, &private(), &missing, &mut state, pass_no * 60);
        assert_eq!(out, vec![Outcome::Running], "pass {pass_no}: no failure is counted");
        if asked.get() > before {
            pulls.push(pass_no);
        }
    }
    assert_eq!(pulls, [2, 5, 10], "pulls at passes 2, 5 and 10: {pulls:?}");
    assert_eq!(running_image(&lifecycle), LATEST, "the seat is still running");
    // The image is published: the next due pull succeeds and the seat is
    // rolled, with no daemon roll in between.
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let mut rolled = None;
    for pass_no in 13..=40u64 {
        let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, pass_no * 60);
        if matches!(&out[..], [Outcome::PrivateImageRecreated { .. }]) {
            rolled = Some(pass_no);
            break;
        }
    }
    assert_eq!(rolled, Some(19), "fourth pull after 8 skipped passes");
    assert_eq!(running_image(&lifecycle), expected);
}

/// The steady state (#16053): every seat a roll has ever produced carries
/// `loom.roll-replaces` for good, and nothing removes it. An unavailable
/// release image must reach the pull backoff there too, through the same
/// arm as the label-free seat — never the pass's failure accounting.
#[test]
#[serial]
fn an_unavailable_release_image_backs_the_pull_off_on_a_roll_replacement_too() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "f".repeat(64));
    let expected = release("0.20.41");
    let asked = Cell::new(0);
    let missing = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        Err(ImageUnavailable(expected.clone()).into())
    };
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &missing, &mut state, 0),
        vec![Outcome::Running]
    );
    assert_eq!(asked.get(), 1);
    // The doubling pull backoff (1, 2, 4 passes skipped), not the account's
    // failure backoff.
    let mut pulls = Vec::new();
    for pass_no in 1..=12u64 {
        let before = asked.get();
        let out = roll_pass(&mut lifecycle, &env, &private(), &missing, &mut state, pass_no * 60);
        assert_eq!(out, vec![Outcome::Running], "pass {pass_no}: no failure is counted");
        if asked.get() > before {
            pulls.push(pass_no);
        }
    }
    assert_eq!(pulls, [2, 5, 10], "pulls at passes 2, 5 and 10: {pulls:?}");
    assert_eq!(running_image(&lifecycle), LATEST, "the seat is still running");
    assert!(
        lifecycle.runner().mutations().is_empty(),
        "nothing was torn down: {:?}",
        lifecycle.runner().mutations()
    );
}

#[test]
#[serial]
fn a_failed_replacement_is_attempted_once_per_pair_and_recovery_keeps_the_last_seen_image() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let rolls = Cell::new(0);
    let failing = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        rolls.set(rolls.get() + 1);
        Err(anyhow::anyhow!("docker run {image} failed").context(private_workspace::RollAttempted))
    };
    let hints = RefCell::new(Vec::new());
    let recover = |_: &AccountDescriptor, image: Option<&str>, _: &dyn Fn() -> bool| {
        hints.borrow_mut().push(image.map(str::to_owned));
        Ok(())
    };
    let mut state = ReconcileState::default();
    let mut run = |lifecycle: &mut SessionLifecycle<Fake>, now: u64| {
        pass_with_roll(lifecycle, &env, &private(), &recover, &failing, &mut state, now)
    };
    let out = run(&mut lifecycle, 0);
    assert!(
        matches!(&out[..], [Outcome::Failed { error, retry_at: 120 }] if error.contains("docker run")),
        "{out:?}"
    );
    assert!(matches!(run(&mut lifecycle, 60)[..], [Outcome::BackingOff { .. }]));
    assert_eq!(rolls.get(), 1);
    // If the seat disappears independently, the failed replacement never
    // became its last observed image.
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .remove(&container_name("alice"));
    assert_eq!(run(&mut lifecycle, 120), vec![Outcome::PrivateRecovered]);
    assert_eq!(*hints.borrow(), [Some(LATEST.to_owned())], "{:?}", hints.borrow());
    // The same (running, expected) pair is not attempted again while the seat
    // shows that stale image: a broken recreate must not churn it every pass.
    seed_stale(&lifecycle, "0.20.41", LATEST);
    assert_eq!(run(&mut lifecycle, 180), vec![Outcome::Running]);
    assert_eq!(run(&mut lifecycle, 240), vec![Outcome::Running]);
    assert_eq!(rolls.get(), 1);
    // A different stale image is another pair: attempted.
    seed_stale(&lifecycle, "0.20.41", LEGACY_LATEST);
    let out = run(&mut lifecycle, 300);
    assert!(matches!(&out[..], [Outcome::Failed { .. }]), "{out:?}");
    assert_eq!(rolls.get(), 2);
}

#[test]
#[serial]
fn a_private_seat_is_asked_to_roll_only_when_configured_private_and_off_the_release_image() {
    let never = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        bail!("the roll must not be asked for {image}")
    };
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let mut state = ReconcileState::default();

    // A container that says private-clone, but the account is not configured
    // for it, or its mode cannot be ruled out: never touched.
    let host_mode = |_: &AccountDescriptor| -> anyhow::Result<bool> { Ok(false) };
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &host_mode, &never, &mut state, 0),
        vec![Outcome::Running]
    );
    let unknown = |_: &AccountDescriptor| -> anyhow::Result<bool> { bail!("bad state") };
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &unknown, &never, &mut state, 60),
        vec![Outcome::Running]
    );

    // The host daemon's version could not be read: no image decision.
    let private = private();
    *lifecycle.runner().host_version.lock().unwrap() = None;
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private, &never, &mut state, 120),
        vec![Outcome::Running]
    );

    // On the release image — as Docker records it, with the digest of the
    // pull (#13479): nothing to do.
    *lifecycle.runner().host_version.lock().unwrap() = Some(v("0.20.41"));
    set_image(&lifecycle, format!("{}@sha256:{}", release("0.20.41"), "a".repeat(64)));
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private, &never, &mut state, 180),
        vec![Outcome::Running]
    );
}

#[test]
#[serial]
fn a_seat_on_a_newer_release_than_the_daemon_is_not_downgraded() {
    let never = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        bail!("the roll must not be asked for {image}")
    };
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    let newer = "ghcr.io/2amlogic/loom-worker-session:0.20.42";
    seed_stale(&lifecycle, "0.20.41", newer);
    let mut state = ReconcileState::default();
    for now in [0, 60] {
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &never, &mut state, now),
            vec![Outcome::Running]
        );
    }
    assert_eq!(running_image(&lifecycle), newer);
}

#[test]
#[serial]
fn a_seat_the_roll_keeps_is_asked_once_per_image_pair() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let asked = Cell::new(0);
    let kept = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        assert_eq!(image, release("0.20.41"));
        Ok(Rolled::Kept)
    };
    let mut state = ReconcileState::default();
    for now in [0, 60, 120] {
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &kept, &mut state, now),
            vec![Outcome::Running]
        );
    }
    assert_eq!(asked.get(), 1, "not re-asked every pass");
    set_image(&lifecycle, LEGACY_LATEST);
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &kept, &mut state, 180),
        vec![Outcome::Running]
    );
    assert_eq!(asked.get(), 2, "another image is another pair");
}

#[test]
#[serial]
fn a_seat_that_stopped_before_its_roll_is_left_to_the_recovery() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let asked = Cell::new(0);
    let gone = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        Ok(Rolled::Unchanged)
    };
    let mut state = ReconcileState::default();
    for now in [0, 60] {
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &gone, &mut state, now),
            vec![Outcome::Running]
        );
    }
    // Not remembered as attempted: the next pass asks again, and a stopped
    // seat is recovered in place from then on.
    assert_eq!(asked.get(), 2);
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .running = false;
    let recovered = Cell::new(0);
    let recover = |_: &AccountDescriptor, image: Option<&str>, _: &dyn Fn() -> bool| {
        recovered.set(recovered.get() + 1);
        assert_eq!(image, Some(LATEST));
        Ok(())
    };
    assert_eq!(
        pass_with_roll(&mut lifecycle, &env, &private(), &recover, &gone, &mut state, 120),
        vec![Outcome::PrivateRecovered]
    );
    assert_eq!(asked.get(), 2, "a stopped seat is not the roll's to touch");
}

#[test]
#[serial]
fn a_hold_at_the_roll_boundary_is_reported_held() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let held = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| Err(OperatorHeld.into());
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &held, &mut state, 0),
        vec![Outcome::Held]
    );
}

#[test]
#[serial]
fn a_timed_out_roll_ends_the_pass_as_docker_unavailable() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let slow = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        Err(DockerTimedOut {
            subcommand: "pull".into(),
            secs: 600,
        }
        .into())
    };
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &slow, &mut state, 0);
    assert!(matches!(&out[..], [Outcome::DockerUnavailable { .. }]), "{out:?}");
    assert!(matches!(
        roll_pass(&mut lifecycle, &env, &private(), &slow, &mut state, 60)[..],
        [Outcome::BackingOff { .. }]
    ));
    let asked = Cell::new(0);
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 120);
    assert!(matches!(out.as_slice(), [Outcome::PrivateImageRecreated { .. }]), "{out:?}");
    assert_eq!(asked.get(), 1);
}

/// A roll that settles the interrupted roll (restores the original under the
/// account lease, so the backup is gone) and counts how often the pass asked.
fn settling<'a>(
    fake: Fake,
    asked: &'a Cell<usize>,
    backup: &'a str,
) -> impl Fn(&AccountDescriptor, &str, &dyn Fn() -> bool) -> Result<Rolled> + 'a {
    move |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        let mut containers = fake.containers.lock().unwrap();
        let seat = containers.get_mut(&container_name("alice")).unwrap();
        seat.restarting = false;
        seat.running = true;
        containers.remove(backup);
        drop(containers);
        fake.replaces.lock().unwrap().clear();
        Ok(Rolled::Unchanged)
    }
}

#[test]
#[serial]
fn a_restarting_roll_replacement_is_settled_before_the_pass_reads_a_crash_loop() {
    for passes in [1, 6] {
        let env = setup(&["alice"], &["alice"]);
        let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
        seed_stale(&lifecycle, "0.20.41", &release("0.20.41"));
        let backup = seed_backup(&lifecycle, &"a".repeat(64));
        lifecycle
            .runner()
            .containers
            .lock()
            .unwrap()
            .get_mut(&container_name("alice"))
            .unwrap()
            .restarting = true;
        lifecycle
            .runner()
            .replaces
            .lock()
            .unwrap()
            .insert(container_name("alice"), "a".repeat(64));
        let asked = Cell::new(0);
        let roll = settling(lifecycle.runner().clone(), &asked, &backup);
        let mut state = ReconcileState::default();
        for now in 0..passes {
            roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, now * 60);
        }
        // The recovery ran on the first pass, before the restart streak could
        // reach a crash-loop verdict, and left one running owner.
        assert_eq!(asked.get(), 1, "settled once, then the backup is gone");
        let seat = lifecycle.runner().containers.lock().unwrap()[&container_name("alice")].clone();
        assert!(seat.running && !seat.restarting);
        assert!(
            !lifecycle
                .runner()
                .containers
                .lock()
                .unwrap()
                .contains_key(&backup),
            "the original is no longer behind a backup name"
        );
    }
}

#[test]
#[serial]
fn a_replacement_on_a_newer_image_still_settles_the_interrupted_roll() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    let newer = "ghcr.io/2amlogic/loom-worker-session:0.20.44";
    seed_stale(&lifecycle, "0.20.43", newer);
    let backup = seed_backup(&lifecycle, &"b".repeat(64));
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "b".repeat(64));
    let asked = Cell::new(0);
    let roll = settling(lifecycle.runner().clone(), &asked, &backup);
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 0),
        vec![Outcome::Running]
    );
    assert_eq!(asked.get(), 1, "settled before the no-downgrade decision");
    assert_eq!(running_image(&lifecycle), newer, "and the newer seat is not downgraded");
}

#[test]
#[serial]
fn a_failed_recovery_is_a_failed_pass_not_a_running_one() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", &release("0.20.41"));
    seed_backup(&lifecycle, &"c".repeat(64));
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "c".repeat(64));
    let refused = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        bail!("docker refused rollback removal")
    };
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &refused, &mut state, 0);
    assert!(
        matches!(&out[..], [Outcome::Failed { error, .. }] if error.contains("refused rollback")),
        "{out:?}"
    );
    assert!(
        matches!(
            roll_pass(&mut lifecycle, &env, &private(), &refused, &mut state, 1)[..],
            [Outcome::BackingOff { .. }]
        ),
        "the failure backs off instead of clearing the account's failure state"
    );
}

#[test]
#[serial]
fn a_running_seat_carrying_the_replaces_label_is_recreated_once_by_the_image_roll() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    // The label is permanent on a seat a roll produced, and the real roll
    // does not clear it. With no backup behind it, it is not evidence of an
    // interrupted roll (#16053): the image decision rolls the seat, once.
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "d".repeat(64));
    let asked = Cell::new(0);
    let roll = rolling(lifecycle.runner().clone(), &asked);
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &roll, &mut state, 0);
    assert!(matches!(out.as_slice(), [Outcome::PrivateImageRecreated { .. }]), "{out:?}");
    assert_eq!(asked.get(), 1, "one roll, not a settle plus a second ask");
}

#[test]
#[serial]
fn the_permanent_label_alone_never_asks_for_a_roll() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", &release("0.20.41"));
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "9".repeat(64));
    let never = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        bail!("the roll must not be asked for {image}")
    };
    let mut state = ReconcileState::default();
    for now in 0..4u64 {
        assert_eq!(
            roll_pass(&mut lifecycle, &env, &private(), &never, &mut state, now * 60),
            vec![Outcome::Running],
            "pass {now}"
        );
    }
}

#[test]
#[serial]
fn a_failed_replacement_from_the_settle_roll_consumes_the_pair() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    seed_backup(&lifecycle, &"e".repeat(64));
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "e".repeat(64));
    let rolls = Cell::new(0);
    let failing = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        rolls.set(rolls.get() + 1);
        Err(anyhow::anyhow!("docker run {image} failed").context(private_workspace::RollAttempted))
    };
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &failing, &mut state, 0);
    assert!(matches!(&out[..], [Outcome::Failed { .. }]), "{out:?}");
    assert_eq!(rolls.get(), 1);
    // Past the failure backoff the pair is already spent: not attempted again,
    // though the backup a failed roll leaves behind still shows in the pass.
    let out = roll_pass(&mut lifecycle, &env, &private(), &failing, &mut state, 100_000);
    assert_eq!(rolls.get(), 1, "not churned again");
    assert_eq!(out, vec![Outcome::Running]);
}

/// An interrupted roll behind a stale seat: the settle's `roll` settles it,
/// then pulls the release image. That pull failing is not a failure of the
/// settle — the seat is intact — so it backs off like any other seat's
/// (#16053).
#[test]
#[serial]
fn an_unavailable_release_image_after_a_settled_roll_is_left_to_the_pull_backoff() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    let backup = seed_backup(&lifecycle, &"1".repeat(64));
    lifecycle
        .runner()
        .replaces
        .lock()
        .unwrap()
        .insert(container_name("alice"), "1".repeat(64));
    let expected = release("0.20.41");
    let asked = Cell::new(0);
    // Answers like the real roll: the interrupted roll is settled (the backup
    // goes), then the pull of the release image fails.
    let settling_then_missing = {
        let fake = lifecycle.runner().clone();
        let asked = &asked;
        let backup = &backup;
        let expected = expected.clone();
        move |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
            asked.set(asked.get() + 1);
            fake.containers.lock().unwrap().remove(backup);
            fake.replaces.lock().unwrap().clear();
            Err(ImageUnavailable(expected.clone()).into())
        }
    };
    let mut state = ReconcileState::default();
    assert_eq!(
        roll_pass(&mut lifecycle, &env, &private(), &settling_then_missing, &mut state, 0),
        vec![Outcome::Running],
        "a failed pull is never the pass's failure"
    );
    assert_eq!(asked.get(), 1);
    assert!(
        !lifecycle
            .runner()
            .containers
            .lock()
            .unwrap()
            .contains_key(&backup),
        "the interrupted roll was settled"
    );
    assert_eq!(running_image(&lifecycle), LATEST, "the seat is still running");
    // From here on it is an ordinary stale seat: one pass skipped after the
    // next failed pull, two after the one after that.
    let missing = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| {
        asked.set(asked.get() + 1);
        Err(ImageUnavailable(expected.clone()).into())
    };
    let mut pulls = Vec::new();
    for pass_no in 1..=8u64 {
        let before = asked.get();
        let out = roll_pass(&mut lifecycle, &env, &private(), &missing, &mut state, pass_no * 60);
        assert_eq!(out, vec![Outcome::Running], "pass {pass_no}: no failure is counted");
        if asked.get() > before {
            pulls.push(pass_no);
        }
    }
    assert_eq!(pulls, [1, 3, 6], "pulls at passes 1, 3 and 6: {pulls:?}");
    assert!(
        lifecycle.runner().mutations().is_empty(),
        "nothing was torn down: {:?}",
        lifecycle.runner().mutations()
    );
}

/// A backup behind a seat that is not its replacement is `recover_interrupted`'s
/// refusal ("change nothing and refuse"), and the pass surfaces it as a failed
/// pass. With the label as the gate such an original was skipped silently
/// whenever the seat carried no label (#16053).
#[test]
#[serial]
fn an_original_behind_a_seat_that_is_not_its_replacement_is_refused_not_ignored() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", &release("0.20.41"));
    let backup = seed_backup(&lifecycle, &"2".repeat(64));
    let refused = |_: &AccountDescriptor, _: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        bail!("session name belongs to a container that is not this roll's replacement")
    };
    let mut state = ReconcileState::default();
    let out = roll_pass(&mut lifecycle, &env, &private(), &refused, &mut state, 0);
    assert!(
        matches!(
            &out[..],
            [Outcome::Failed { error, .. }] if error.contains("not this roll's replacement")
        ),
        "{out:?}"
    );
    let fake = lifecycle.runner();
    assert!(
        fake.containers.lock().unwrap().contains_key(&backup),
        "the original is left where it was"
    );
    assert!(fake.mutations().is_empty(), "nothing was touched: {:?}", fake.mutations());
}

/// #17720: the one decision the pass makes before a private seat's own roll
/// — a newer release is never downgraded — is one `kept` record.
#[test]
#[serial]
fn a_newer_release_is_one_kept_record_and_never_a_roll() {
    use crate::observability::ops::capture::capture;
    use crate::telemetry::ops::MetricName;

    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    let newer = "ghcr.io/2amlogic/loom-worker-session:0.20.42";
    seed_stale(&lifecycle, "0.20.41", newer);
    // The pass's snapshot shows the seat mounting its profile.
    lifecycle.runner().mounts.lock().unwrap().insert(
        container_name("alice"),
        vec![PathBuf::from(
            crate::tokens_pool::session_lifecycle::CONTAINER_CODEX_HOME,
        )],
    );
    let asked = Cell::new(0);
    let rolling = rolling(lifecycle.runner().clone(), &asked);
    let mut state = ReconcileState::default();
    let (outcomes, captured) =
        capture(|| roll_pass(&mut lifecycle, &env, &private(), &rolling, &mut state, 0));
    assert_eq!(outcomes, vec![Outcome::Running], "{outcomes:?}");
    assert_eq!(asked.get(), 0, "the roll is never asked for");
    let records: Vec<_> = captured
        .metrics
        .iter()
        .filter(|point| point.name == MetricName::CodexSessionImageRolls)
        .collect();
    assert_eq!(records.len(), 1, "{:?}", captured.metrics);
    let labels = &records[0].labels;
    assert_eq!(labels["account"], "alice");
    assert_eq!(labels["container"], container_name("alice"));
    assert_eq!(labels["outcome"], "kept");
    assert_eq!(labels["reason"], "newer_release");
    assert_eq!(labels["version"], "0.20.42");
    assert_eq!(labels["expected"], "0.20.41");
    // The pass reads its snapshot only: the profile bind is seen, the private
    // volume is not (no registration is readable), so it reads unknown.
    assert_eq!(labels["volume"], "unknown");
    assert_eq!(labels["profile"], "present");
    assert!(
        ["present", "absent", "unknown"].contains(&labels["credential"].as_str()),
        "{}",
        labels["credential"]
    );
    // The next pass repeats nothing.
    let (_, again) =
        capture(|| roll_pass(&mut lifecycle, &env, &private(), &rolling, &mut state, 60));
    assert!(again.metrics.is_empty(), "{:?}", again.metrics);
}

// ---- #17632: a seat recorded as following the configured pin -----------------

const PIN: &str =
    "ghcr.io/example/derived@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEXT_PIN: &str =
    "ghcr.io/example/derived@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const THIRD_PIN: &str =
    "ghcr.io/example/derived@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

/// Record the seat of `name` (a private account of `env`) with the image
/// provenance `choice`: `pin`, `explicit`, or `None` for a record written
/// before #17632.
fn record_choice(env: &Env, name: &str, choice: Option<&str>) {
    let account = env.accounts.iter().find(|a| a.id.name == name).unwrap();
    let profile = &account.credential_reference;
    let dir = profile
        .parent()
        .unwrap()
        .join(".private-sessions")
        .join(profile.file_name().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let mut record = serde_json::json!({
        "schema_version": 1,
        "account": name,
        "container": container_name(name),
        "engine": "engine-a",
        "repository": "https://forge.example/a/b",
        "base": "main",
        "volume": format!("loom-codex-workspace-{name}"),
        "profile": profile,
    });
    if let Some(choice) = choice {
        record["image_choice"] = serde_json::json!(choice);
    }
    std::fs::write(dir.join("workspace.json"), record.to_string()).unwrap();
}

/// The resolved `accounts.session` settings with `image` as the pin.
fn pinned(image: &str) -> SessionImageConfig {
    SessionImageConfig {
        image: Some(image.into()),
        ..SessionImageConfig::default()
    }
}

/// What the seat of `name` runs.
fn running_named(fake: &Fake, name: &str) -> String {
    fake.containers.lock().unwrap()[&container_name(name)]
        .image
        .clone()
        .unwrap()
}

/// A roll that answers like the real one for whichever seat it is asked
/// about, naming each `(account, image)` it was asked for.
fn rolling_named<'a>(
    fake: Fake,
    asked: &'a RefCell<Vec<(String, String)>>,
) -> impl Fn(&AccountDescriptor, &str, &dyn Fn() -> bool) -> Result<Rolled> + 'a {
    move |account: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        asked
            .borrow_mut()
            .push((account.id.name.clone(), image.into()));
        fake.containers
            .lock()
            .unwrap()
            .get_mut(&container_name(&account.id.name))
            .unwrap()
            .image = Some(image.into());
        Ok(Rolled::Recreated)
    }
}

fn no_recovery(_: &AccountDescriptor, _: Option<&str>, _: &dyn Fn() -> bool) -> anyhow::Result<()> {
    Ok(())
}

/// A seat recorded as following the pin is rolled onto it whatever it runs —
/// a stock image, or the previous digest of the pin's own repository — and
/// then left alone.
#[test]
#[serial]
fn a_seat_that_follows_the_pin_is_rolled_onto_it_whatever_it_runs() {
    for running in [LATEST, PIN] {
        let env = setup(&["alice"], &["alice"]);
        let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
        seed_stale(&lifecycle, "0.20.41", running);
        record_choice(&env, "alice", Some("pin"));
        let asked = Cell::new(0);
        let roll = rolling(lifecycle.runner().clone(), &asked);
        let mut state = ReconcileState::default();
        let config = pinned(NEXT_PIN);
        assert_eq!(
            pass_configured(
                &mut lifecycle,
                &env,
                &private(),
                &no_recovery,
                &roll,
                &mut state,
                0,
                Some(&config),
            ),
            vec![Outcome::PrivateImageRecreated {
                from: running.into(),
                to: NEXT_PIN.into(),
            }]
        );
        assert_eq!(asked.get(), 1);
        assert_eq!(running_image(&lifecycle), NEXT_PIN);
        // On the pin now: confirmed, then left alone.
        for now in [60, 120] {
            assert_eq!(
                pass_configured(
                    &mut lifecycle,
                    &env,
                    &private(),
                    &no_recovery,
                    &roll,
                    &mut state,
                    now,
                    Some(&config),
                ),
                vec![Outcome::Running]
            );
        }
        assert_eq!(asked.get(), 1);
    }
}

/// Only a seat whose record says so follows the pin: a record without
/// provenance, or one chosen with `--image`, is asked for today's target; and
/// a following seat with no pin configured this pass is too.
#[test]
#[serial]
fn only_a_seat_recorded_as_following_is_asked_for_the_pin() {
    let asked = RefCell::new(Vec::new());
    let noting = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        asked.borrow_mut().push(image.to_owned());
        Ok(Rolled::Kept)
    };
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    for choice in [None, Some("explicit")] {
        record_choice(&env, "alice", choice);
        asked.borrow_mut().clear();
        assert_eq!(
            pass_configured(
                &mut lifecycle,
                &env,
                &private(),
                &no_recovery,
                &noting,
                &mut ReconcileState::default(),
                0,
                Some(&pinned(NEXT_PIN)),
            ),
            vec![Outcome::Running]
        );
        assert_eq!(*asked.borrow(), vec![release("0.20.41")], "{choice:?}");
    }
    record_choice(&env, "alice", Some("pin"));
    asked.borrow_mut().clear();
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &noting,
            &mut ReconcileState::default(),
            0,
            None,
        ),
        vec![Outcome::Running]
    );
    assert_eq!(*asked.borrow(), vec![release("0.20.41")]);
}

/// The pin was refused for this daemon (its sealed control bundle does not
/// match): reported, nothing counted against the seat, and not asked again
/// until the pin changes.
#[test]
#[serial]
fn a_pin_refused_for_this_daemon_is_not_retried_until_it_changes() {
    let asked = RefCell::new(Vec::new());
    let refusing = |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        asked.borrow_mut().push(image.to_owned());
        Err(private_workspace::TargetRefused(image.to_owned()).into())
    };
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", LATEST);
    record_choice(&env, "alice", Some("pin"));
    let mut state = ReconcileState::default();
    for now in 0..3 {
        assert_eq!(
            pass_configured(
                &mut lifecycle,
                &env,
                &private(),
                &no_recovery,
                &refusing,
                &mut state,
                now * 60,
                Some(&pinned(NEXT_PIN)),
            ),
            vec![Outcome::Running],
            "the seat is intact and healthy: no failure is counted"
        );
    }
    assert_eq!(*asked.borrow(), vec![NEXT_PIN.to_owned()], "one attempt per pair");
    // Rebuilt and re-pinned: another pair, attempted.
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &refusing,
            &mut state,
            180,
            Some(&pinned(THIRD_PIN)),
        ),
        vec![Outcome::Running]
    );
    assert_eq!(*asked.borrow(), vec![NEXT_PIN.to_owned(), THIRD_PIN.to_owned()]);
    assert_eq!(running_image(&lifecycle), LATEST, "never touched");
    assert!(lifecycle.runner().mutations().is_empty());
}

/// The per-host limit: with more seats due than [`skew::PIN_ROLLS_PER_PASS`],
/// the ones past it keep serving on their image, each as one `deferred`
/// record, and a later pass takes its turn.
#[test]
#[serial]
fn rolls_onto_the_pin_are_limited_per_pass_and_the_seats_past_the_limit_keep_serving() {
    use crate::observability::ops::capture::capture;
    use crate::telemetry::ops::MetricName;

    let names = ["alice", "bob", "carol"];
    let env = setup(&names, &names);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    for name in names {
        seed_stale_as(&lifecycle, name, "0.20.41", LATEST);
        record_choice(&env, name, Some("pin"));
    }
    let asked = RefCell::new(Vec::new());
    let roll = rolling_named(lifecycle.runner().clone(), &asked);
    let mut state = ReconcileState::default();
    let config = pinned(NEXT_PIN);
    let (outcomes, captured) = capture(|| {
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            0,
            Some(&config),
        )
    });
    let recreated = Outcome::PrivateImageRecreated {
        from: LATEST.into(),
        to: NEXT_PIN.into(),
    };
    assert_eq!(
        outcomes,
        vec![
            recreated.clone(),
            recreated.clone(),
            Outcome::PrivateImageDeferred {
                reason: DeferReason::HostLimit,
            },
        ]
    );
    assert_eq!(
        RefCell::borrow(&asked)
            .iter()
            .map(|(name, image)| format!("{name}:{image}"))
            .collect::<Vec<_>>(),
        [format!("alice:{NEXT_PIN}"), format!("bob:{NEXT_PIN}")],
    );
    assert_eq!(running_named(lifecycle.runner(), "carol"), LATEST, "still in service");
    let deferred: Vec<_> = captured
        .metrics
        .iter()
        .filter(|point| point.name == MetricName::CodexSessionImageRolls)
        .map(|point| point.labels.clone())
        .collect();
    assert!(
        deferred.iter().any(|labels| labels["account"] == "carol"
            && labels["outcome"] == "deferred"
            && labels["reason"] == "host_limit"
            && labels["expected"]
                == "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            && labels["version"] == "latest"),
        "{deferred:?}"
    );
    // The next pass takes its turn.
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            60,
            Some(&config),
        ),
        vec![Outcome::Running, Outcome::Running, recreated]
    );
    assert_eq!(asked.borrow().len(), 3);
    assert_eq!(running_named(lifecycle.runner(), "carol"), NEXT_PIN);
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            120,
            Some(&config),
        ),
        vec![Outcome::Running, Outcome::Running, Outcome::Running]
    );
    assert_eq!(asked.borrow().len(), 3, "nothing is rolled twice");
}

/// A seat the roll never touches spends nothing of the limit.
#[test]
#[serial]
fn a_busy_seat_leaves_the_roll_limit_to_the_others() {
    let names = ["alice", "bob", "carol"];
    let env = setup(&names, &names);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    for name in names {
        seed_stale_as(&lifecycle, name, "0.20.41", LATEST);
        record_choice(&env, name, Some("pin"));
    }
    let asked = std::rc::Rc::new(RefCell::new(Vec::new()));
    let busy_alice = std::rc::Rc::clone(&asked);
    let fake = lifecycle.runner().clone();
    let roll = move |account: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| {
        busy_alice.borrow_mut().push(account.id.name.clone());
        if account.id.name == "alice" {
            return Err(AccountBusy("private session is busy").into());
        }
        fake.containers
            .lock()
            .unwrap()
            .get_mut(&container_name(&account.id.name))
            .unwrap()
            .image = Some(image.into());
        Ok(Rolled::Recreated)
    };
    let mut state = ReconcileState::default();
    let config = pinned(NEXT_PIN);
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            0,
            Some(&config),
        ),
        vec![
            Outcome::PrivateImageDeferred {
                reason: DeferReason::Busy,
            },
            Outcome::PrivateImageRecreated {
                from: LATEST.into(),
                to: NEXT_PIN.into(),
            },
            Outcome::PrivateImageRecreated {
                from: LATEST.into(),
                to: NEXT_PIN.into(),
            },
        ]
    );
    let asked = RefCell::borrow(&asked);
    assert_eq!(*asked, ["alice", "bob", "carol"]);
    // Idle at last: rolled, within the limit.
    let asked = Cell::new(0);
    let roll = rolling(lifecycle.runner().clone(), &asked);
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            60,
            Some(&config),
        ),
        vec![
            Outcome::PrivateImageRecreated {
                from: LATEST.into(),
                to: NEXT_PIN.into(),
            },
            Outcome::Running,
            Outcome::Running,
        ]
    );
}

/// An interrupted roll of a following seat is settled toward the pin, the
/// image its replacement would carry.
#[test]
#[serial]
fn an_interrupted_roll_of_a_following_seat_settles_toward_the_pin() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed_stale(&lifecycle, "0.20.41", &release("0.20.41"));
    let backup = seed_backup(&lifecycle, &"a".repeat(64));
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .restarting = true;
    record_choice(&env, "alice", Some("pin"));
    let fake = lifecycle.runner().clone();
    let gone = backup.clone();
    let roll = move |_: &AccountDescriptor, image: &str, _: &dyn Fn() -> bool| -> Result<Rolled> {
        assert_eq!(image, NEXT_PIN, "the settle names the seat's own target");
        let mut containers = fake.containers.lock().unwrap();
        let seat = containers.get_mut(&container_name("alice")).unwrap();
        seat.restarting = false;
        seat.running = true;
        containers.remove(&gone);
        Ok(Rolled::Unchanged)
    };
    let mut state = ReconcileState::default();
    assert_eq!(
        pass_configured(
            &mut lifecycle,
            &env,
            &private(),
            &no_recovery,
            &roll,
            &mut state,
            0,
            Some(&pinned(NEXT_PIN)),
        ),
        vec![Outcome::Restarting]
    );
    assert!(!lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .contains_key(&backup));
}
