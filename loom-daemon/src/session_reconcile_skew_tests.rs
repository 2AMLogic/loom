//! Issue #11727 Slice 2: the reconcile pass recreates an idle session
//! container whose `loom-daemon` is older than the host's, from an image
//! pinned to the host version, through the same fake runner as the drift
//! tests. Fake skewed containers: "after a host roll, no seat runs an older
//! daemon than the host's for longer than one idle window".

use super::*;
use skew::{pinned_image, refuse_downgrade, DaemonVersion, PullRetry, PULL_RETRY_MAX_SKIP};

/// The fake runner's version-skew behaviour (kept here so the shared fake in
/// `session_reconcile_tests.rs` stays smaller).
impl FakeState {
    /// `docker exec <c> loom-daemon --version`: what the container's daemon
    /// prints; a missing entry fails like an image without the binary.
    pub(super) fn version_probe(&self, c: &str) -> ExecOutput {
        self.log("version_probe");
        let printed = self.daemon_versions.lock().unwrap().get(c).cloned();
        ExecOutput {
            success: printed.is_some(),
            unavailable: false,
            timed_out: false,
            exit_code: Some(if printed.is_some() { 0 } else { 127 }),
            output: printed.unwrap_or_else(|| "exec: loom-daemon: not found".into()),
        }
    }

    /// A created container ships the daemon its image tag names.
    pub(super) fn ship_daemon(&self, container: &str, image: &str) {
        if let Some(tag) = DaemonVersion::from_image(image) {
            self.daemon_versions
                .lock()
                .unwrap()
                .insert(container.into(), format!("loom-daemon {tag} (commit abc1234)"));
        }
    }

    /// `ensure_image` (inspect, then pull): fails while `fail_pull` is set.
    pub(super) fn pull(&self, image: &str) -> Result<()> {
        self.log("ensure_image");
        if *self.fail_pull.lock().unwrap() {
            bail!("docker pull {image} failed: manifest unknown");
        }
        Ok(())
    }
}

fn v(text: &str) -> DaemonVersion {
    DaemonVersion::parse(text).unwrap()
}

fn seed(lifecycle: &SessionLifecycle<Fake>, host_ver: Option<&str>, container_ver: Option<&str>) {
    let fake = lifecycle.runner();
    fake.seed(&container_name("alice"), true, false, Some(Path::new("/srv/checkouts")));
    fake.mounts
        .lock()
        .unwrap()
        .insert(container_name("alice"), Vec::new());
    *fake.host_version.lock().unwrap() = host_ver.map(v);
    if let Some(ver) = container_ver {
        fake.daemon_versions.lock().unwrap().insert(
            container_name("alice"),
            format!("loom-daemon {ver} (commit 2d5fe17, built 2026-10-13T19:01:02Z)"),
        );
    }
}

fn skew_pass(
    lifecycle: &mut SessionLifecycle<Fake>,
    env: &Env,
    state: &mut ReconcileState,
    now: u64,
) -> Vec<Outcome> {
    pass(lifecycle, env, &host, state, now)
}

/// One pass with the resolved `accounts.session` settings (issue #14019).
fn skew_pass_with_config(
    lifecycle: &mut SessionLifecycle<Fake>,
    env: &Env,
    state: &mut ReconcileState,
    now: u64,
    session_config: &SessionImageConfig,
) -> Vec<Outcome> {
    pass_named_with_session_config(
        lifecycle,
        &env.accounts,
        &host,
        Path::new("/srv/checkouts"),
        state,
        now,
        session_config,
    )
    .into_iter()
    .map(|o| o.outcome)
    .collect()
}

#[test]
fn versions_compare_numerically_not_as_strings() {
    assert!(v("0.19.624") < v("0.19.1151"));
    assert!(v("0.19.1151") < v("0.20.0"));
    assert!(v("0.19.9") < v("0.19.10"));
    assert_eq!(v("0.19.1"), v("0.19.1.0"));
    assert_eq!(v("0.19.1151").to_string(), "0.19.1151");
}

#[test]
fn version_output_of_the_real_flag_parses() {
    let out = "loom-daemon 0.19.1152 (commit 2d5fe17, built 2026-10-13T19:01:02Z, source \
               2d5fe17958dca799058f16bdd74a12336990bec0 clean)";
    assert_eq!(DaemonVersion::from_version_output(out), Some(v("0.19.1152")));
    assert_eq!(DaemonVersion::from_version_output("error: unrecognized option"), None);
    assert_eq!(DaemonVersion::from_version_output(""), None);
    // A bare commit hash is not a version.
    assert_eq!(DaemonVersion::from_version_output("1234567"), None);
}

#[test]
fn images_are_pinned_by_tag_and_downgrades_refused() {
    let host = v("0.19.1151");
    assert_eq!(
        pinned_image("ghcr.io/2amlogic/loom-worker-session:latest", &host),
        "ghcr.io/2amlogic/loom-worker-session:0.19.1151"
    );
    assert_eq!(pinned_image("localhost:5000/s:0.19.1", &host), "localhost:5000/s:0.19.1151");
    assert_eq!(pinned_image("r/s@sha256:abc", &host), "r/s:0.19.1151");
    // Tag AND digest (#13479): what the last-start sidecar records for an
    // image pulled by tag. The repository ends before the tag; re-pinning
    // must not stack a second tag onto the first.
    assert_eq!(
        pinned_image("ghcr.io/2amlogic/loom-worker-session:0.19.1209@sha256:305364f5", &host),
        "ghcr.io/2amlogic/loom-worker-session:0.19.1151"
    );
    assert_eq!(
        pinned_image("localhost:5000/s:0.19.1@sha256:abc", &host),
        "localhost:5000/s:0.19.1151"
    );
    // The digest, not the tag, names a digest-pinned image: still unjudged.
    assert_eq!(DaemonVersion::from_image("r/s:0.19.624@sha256:abc"), None);
    assert!(refuse_downgrade("r/s:0.19.624@sha256:abc", &[&host]).is_ok());
    assert_eq!(DaemonVersion::from_image("r/s:0.19.624"), Some(v("0.19.624")));
    let floors = [&host];
    assert!(refuse_downgrade("r/s:0.19.624", &floors).is_err());
    assert!(refuse_downgrade("r/s:0.19.1151", &floors).is_ok());
    assert!(refuse_downgrade("r/s:0.19.1152", &floors).is_ok());
    // No version in the tag: cannot be judged, allowed.
    assert!(refuse_downgrade("r/s:latest", &floors).is_ok());
    assert!(refuse_downgrade("r/s", &floors).is_ok());
    // Older than the running container's daemon, though not the host's.
    let running = v("0.19.2000");
    assert!(refuse_downgrade("r/s:0.19.1500", &[&host, &running]).is_err());
}

#[test]
#[serial]
fn an_idle_skewed_container_is_recreated_from_the_host_pinned_image() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    let mut state = ReconcileState::default();
    assert_eq!(
        skew_pass(&mut lifecycle, &env, &mut state, 0),
        vec![Outcome::SkewRecreated {
            workspace: PathBuf::from("/srv/checkouts"),
            from: v("0.19.624"),
            to: v("0.19.1151"),
        }]
    );
    assert_eq!(lifecycle.runner().mutations(), ["stop_and_remove", "create"]);
    let calls = lifecycle.runner().calls();
    let at = |m: &str| calls.iter().position(|c| c == m).unwrap();
    assert!(at("ensure_image") < at("stop_and_remove"), "image first: {calls:?}");
    let creates = lifecycle.runner().creates.lock().unwrap().clone();
    assert_eq!(creates[0].1, "example/session:0.19.1151", "pinned to the host, not :latest");
    // The fresh container carries the host's daemon: confirmed, then left alone.
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 60), vec![Outcome::Running]);
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 120), vec![Outcome::Running]);
    assert_eq!(lifecycle.runner().count("create"), 1);
}

#[test]
#[serial]
fn a_busy_skewed_container_is_deferred_then_recreated_once_idle() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    let container = container_name("alice");
    lifecycle
        .runner()
        .busy
        .lock()
        .unwrap()
        .insert(container.clone(), true);
    let mut state = ReconcileState::default();
    let busy = vec![Outcome::SkewDeferred {
        reason: DeferReason::Busy,
    }];
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 0), busy);
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 60), busy);
    assert_eq!(lifecycle.runner().mutations(), Vec::<String>::new(), "never killed");
    lifecycle
        .runner()
        .busy
        .lock()
        .unwrap()
        .insert(container, false);
    let out = skew_pass(&mut lifecycle, &env, &mut state, 120);
    assert!(matches!(out[..], [Outcome::SkewRecreated { .. }]), "{out:?}");
    assert_eq!(lifecycle.runner().mutations(), ["stop_and_remove", "create"]);
}

#[test]
#[serial]
fn an_unreadable_host_version_means_no_action_and_no_probe() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, None, Some("0.19.624"));
    let mut state = ReconcileState::default();
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 0), vec![Outcome::Running]);
    assert_eq!(lifecycle.runner().count("version_probe"), 0);
    assert_eq!(lifecycle.runner().mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn an_unreadable_container_version_means_no_action() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), None);
    let mut state = ReconcileState::default();
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 0), vec![Outcome::Running]);
    assert_eq!(lifecycle.runner().count("version_probe"), 1);
    // Output that is not a version is not a finding either.
    lifecycle
        .runner()
        .daemon_versions
        .lock()
        .unwrap()
        .insert(container_name("alice"), "garbled".into());
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 60), vec![Outcome::Running]);
    assert_eq!(lifecycle.runner().mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn a_container_at_or_ahead_of_the_host_is_left_alone() {
    for container_ver in ["0.19.1151", "0.19.1200"] {
        let env = setup(&["alice"], &["alice"]);
        let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
        seed(&lifecycle, Some("0.19.1151"), Some(container_ver));
        let mut state = ReconcileState::default();
        assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 0), vec![Outcome::Running]);
        assert_eq!(lifecycle.runner().mutations(), Vec::<String>::new());
    }
}

#[test]
#[serial]
fn an_image_older_than_the_host_is_refused_not_started() {
    // The container's recorded image names a daemon older than the host: the
    // missing-container path refuses to start it (no downgrade).
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    let fake = lifecycle.runner().clone();
    *fake.host_version.lock().unwrap() = Some(v("0.19.1151"));
    // Seen once running on an old tagged image, then it vanished.
    fake.seed(&container_name("alice"), true, false, Some(Path::new("/srv/checkouts")));
    fake.containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .image = Some("example/session:0.19.624".into());
    fake.mounts
        .lock()
        .unwrap()
        .insert(container_name("alice"), Vec::new());
    let mut state = ReconcileState::default();
    assert_eq!(skew_pass(&mut lifecycle, &env, &mut state, 0), vec![Outcome::Running]);
    fake.containers
        .lock()
        .unwrap()
        .remove(&container_name("alice"));
    let out = skew_pass(&mut lifecycle, &env, &mut state, 60);
    assert!(matches!(out[..], [Outcome::Failed { .. }]), "{out:?}");
    assert_eq!(lifecycle.runner().count("create"), 0, "no downgrade");
}

#[test]
#[serial]
fn a_failed_pinned_recreate_is_not_retried_until_a_version_changes() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    *lifecycle.runner().fail_create.lock().unwrap() = true;
    let mut state = ReconcileState::default();
    let out = skew_pass(&mut lifecycle, &env, &mut state, 0);
    assert!(matches!(out[..], [Outcome::Failed { .. }]), "{out:?}");
    // Something (here: the test) brings back a skewed container; the same
    // (container, host) pair is not attempted again.
    *lifecycle.runner().fail_create.lock().unwrap() = false;
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    let attempts = lifecycle.runner().count("stop_and_remove");
    let _ = skew_pass(&mut lifecycle, &env, &mut state, 10_000);
    assert_eq!(lifecycle.runner().count("stop_and_remove"), attempts);
}

#[test]
#[serial]
fn an_unavailable_pinned_image_leaves_the_seat_running() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    *lifecycle.runner().fail_pull.lock().unwrap() = true;
    let mut state = ReconcileState::default();
    let out = skew_pass(&mut lifecycle, &env, &mut state, 0);
    assert!(
        !out.iter()
            .any(|o| matches!(o, Outcome::SkewRecreated { .. })),
        "{out:?}"
    );
    let fake = lifecycle.runner();
    assert_eq!(fake.count("ensure_image"), 1);
    assert_eq!(fake.count("stop_and_remove"), 0, "no teardown");
    assert_eq!(fake.count("create"), 0);
    let alice = fake
        .containers
        .lock()
        .unwrap()
        .get(&container_name("alice"))
        .cloned();
    assert!(alice.is_some_and(|c| c.running), "the seat is still running");
    // Nothing was torn down, so the pull is retried: one pass skipped after
    // the first failure (pass 2), two after the second (5), four after the
    // third (10) (#13493).
    let mut pulls = Vec::new();
    for pass_no in 1..=12u64 {
        let before = lifecycle.runner().count("ensure_image");
        let _ = skew_pass(&mut lifecycle, &env, &mut state, pass_no * 60);
        if lifecycle.runner().count("ensure_image") > before {
            pulls.push(pass_no);
        }
    }
    assert_eq!(pulls, [2, 5, 10], "pulls at passes 2, 5 and 10: {pulls:?}");
    assert_eq!(lifecycle.runner().count("stop_and_remove"), 0, "still no teardown");
    // The image is published: the next due pull succeeds and the seat is
    // recreated on the host version, with no roll in between.
    *lifecycle.runner().fail_pull.lock().unwrap() = false;
    let mut recreated = None;
    for pass_no in 13..=40u64 {
        let out = skew_pass(&mut lifecycle, &env, &mut state, pass_no * 60);
        if matches!(out[..], [Outcome::SkewRecreated { .. }]) {
            recreated = Some(pass_no);
            break;
        }
    }
    assert_eq!(recreated, Some(19), "fourth pull after 8 skipped passes");
    assert_eq!(lifecycle.runner().mutations(), ["stop_and_remove", "create"]);
}

#[test]
#[serial]
fn a_new_host_version_pulls_at_once_regardless_of_the_backoff() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    *lifecycle.runner().fail_pull.lock().unwrap() = true;
    let mut state = ReconcileState::default();
    let _ = skew_pass(&mut lifecycle, &env, &mut state, 0);
    let _ = skew_pass(&mut lifecycle, &env, &mut state, 60);
    let _ = skew_pass(&mut lifecycle, &env, &mut state, 120);
    assert_eq!(lifecycle.runner().count("ensure_image"), 2, "pulls at passes 1 and 3");
    // Mid-backoff, the host rolls again: the new pair is pulled on this pass.
    *lifecycle.runner().fail_pull.lock().unwrap() = false;
    *lifecycle.runner().host_version.lock().unwrap() = Some(v("0.19.1152"));
    let out = skew_pass(&mut lifecycle, &env, &mut state, 180);
    assert!(matches!(out[..], [Outcome::SkewRecreated { .. }]), "{out:?}");
    assert_eq!(lifecycle.runner().mutations(), ["stop_and_remove", "create"]);
}

#[test]
fn pull_backoff_doubles_and_caps() {
    let skips: Vec<u32> = (1..=8).map(PullRetry::skip_after).collect();
    assert_eq!(skips, [1, 2, 4, 8, 16, 30, 30, 30]);
    assert_eq!(PullRetry::skip_after(40), PULL_RETRY_MAX_SKIP, "no shift overflow");
}

// ---------------------------------------------------------------------------
// Issue #14019: an override seat is never recreated for skew.
// ---------------------------------------------------------------------------

#[test]
#[serial]
fn an_override_seat_is_never_recreated_for_skew_and_never_from_the_stock_tag() {
    let env = setup(&["alice"], &["alice"]);
    let mut lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
    seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
    // The seat runs the configured override image (what an operator start
    // with `accounts.session.image` records).
    lifecycle
        .runner()
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .expect("seeded")
        .image = Some("ghcr.io/example/session-mine@sha256:aa55".into());
    let config = SessionImageConfig {
        image: Some("ghcr.io/example/session-mine@sha256:aa55".into()),
        extra_mounts: Vec::new(),
        object_mirrors: false,
    };
    let mut state = ReconcileState::default();
    // The daemon rolled; the override seat is left running — never recreated
    // from its own digest pin (same skew) and never from the stock tag.
    let out = skew_pass_with_config(&mut lifecycle, &env, &mut state, 0, &config);
    assert_eq!(out, vec![Outcome::Running], "{out:?}");
    assert!(
        lifecycle.runner().mutations().is_empty(),
        "no stop, no create: {:?}",
        lifecycle.runner().mutations()
    );
    // Not re-attempted every pass either (one diagnostic per version pair).
    let again = skew_pass_with_config(&mut lifecycle, &env, &mut state, 60, &config);
    assert_eq!(again, vec![Outcome::Running], "{again:?}");
    assert!(lifecycle.runner().mutations().is_empty());
    // Once the host rolls again — a new (container, host) pair — and only
    // then without the override configured, the same seat recreates from the
    // pinned tag again.
    *lifecycle.runner().host_version.lock().unwrap() = Some(v("0.19.1152"));
    let out = skew_pass(&mut lifecycle, &env, &mut state, 120);
    assert!(matches!(out[..], [Outcome::SkewRecreated { .. }]), "{out:?}");
}

/// #17720: each decision of a host-mounted seat's roll is one
/// `loom.codex_session.image_rolls` record with both image versions, and an
/// outcome that stands across passes is one event.
mod records {
    use super::*;
    use crate::observability::ops::capture::{capture, Captured};
    use crate::telemetry::ops::MetricName;
    use std::collections::BTreeMap;

    type Labels = BTreeMap<String, String>;

    fn records_of(captured: &Captured) -> Vec<Labels> {
        captured
            .metrics
            .iter()
            .filter(|point| point.name == MetricName::CodexSessionImageRolls)
            .map(|point| point.labels.clone())
            .collect()
    }

    fn one(captured: &Captured) -> Labels {
        let records = records_of(captured);
        assert_eq!(records.len(), 1, "{records:?}");
        records.into_iter().next().unwrap()
    }

    fn seeded() -> (Env, SessionLifecycle<Fake>, ReconcileState) {
        let env = setup(&["alice"], &["alice"]);
        let lifecycle = SessionLifecycle::new(env.workspace.path(), Fake::default(), None);
        seed(&lifecycle, Some("0.19.1151"), Some("0.19.624"));
        (env, lifecycle, ReconcileState::default())
    }

    #[test]
    #[serial]
    fn a_recreated_seat_is_one_rolled_record_with_both_versions() {
        let (env, mut lifecycle, mut state) = seeded();
        let (outcomes, captured) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 0));
        assert!(matches!(outcomes[..], [Outcome::SkewRecreated { .. }]));
        let record = one(&captured);
        assert_eq!(record["account"], "alice");
        assert_eq!(record["container"], container_name("alice"));
        assert_eq!(record["outcome"], "rolled");
        assert_eq!(record["reason"], "daemon_skew");
        assert_eq!(record["version"], "pinned", "the image the seat ran");
        assert_eq!(record["expected"], "0.19.1151", "pinned to the host version");
        // A host-mounted seat has no private volume: unknown, never present.
        assert_eq!(record["volume"], "unknown");
        for check in ["profile", "credential"] {
            assert!(
                ["present", "absent", "unknown"].contains(&record[check].as_str()),
                "{check}={}",
                record[check]
            );
        }
        // The passes after it add nothing.
        let (_, again) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 60));
        assert!(records_of(&again).is_empty(), "{:?}", again.metrics);
    }

    #[test]
    #[serial]
    fn a_standing_busy_deferral_is_one_record_until_the_seat_is_rolled() {
        let (env, mut lifecycle, mut state) = seeded();
        let container = container_name("alice");
        lifecycle
            .runner()
            .busy
            .lock()
            .unwrap()
            .insert(container.clone(), true);
        let (outcomes, first) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 0));
        assert!(matches!(outcomes[..], [Outcome::SkewDeferred { .. }]));
        let record = one(&first);
        assert_eq!(record["outcome"], "deferred");
        assert_eq!(record["reason"], "busy");
        assert_eq!(record["version"], "pinned");
        assert_eq!(record["expected"], "0.19.1151");
        let (_, second) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 60));
        assert!(
            records_of(&second).is_empty(),
            "the same deferral on the next pass is not a new event: {:?}",
            second.metrics
        );
        lifecycle
            .runner()
            .busy
            .lock()
            .unwrap()
            .insert(container, false);
        let (_, rolled) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 120));
        let record = one(&rolled);
        assert_eq!(record["outcome"], "rolled");
        assert_eq!(record["reason"], "daemon_skew");
    }

    #[test]
    #[serial]
    fn a_failed_pull_and_a_failed_recreate_are_each_one_record() {
        let (env, mut lifecycle, mut state) = seeded();
        *lifecycle.runner().fail_pull.lock().unwrap() = true;
        let (_, first) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 0));
        let record = one(&first);
        assert_eq!(record["outcome"], "deferred");
        assert_eq!(record["reason"], "image_unavailable");
        assert_eq!(record["version"], "pinned");
        assert_eq!(record["expected"], "0.19.1151");
        // The backoff's later pulls of the same pair (passes 2 and 5, #13493)
        // repeat nothing.
        let (_, later) = capture(|| {
            for pass_no in 1..=9u64 {
                skew_pass(&mut lifecycle, &env, &mut state, pass_no * 60);
            }
        });
        assert!(records_of(&later).is_empty(), "{:?}", later.metrics);
        assert_eq!(lifecycle.runner().count("ensure_image"), 3, "two retried pulls");

        // The pinned image comes (the pull due at pass 10), the seat is torn
        // down, and its recreate fails: nothing restores it, which the record
        // says.
        *lifecycle.runner().fail_pull.lock().unwrap() = false;
        *lifecycle.runner().fail_create.lock().unwrap() = true;
        let (outcomes, failed) = capture(|| skew_pass(&mut lifecycle, &env, &mut state, 10 * 60));
        assert!(matches!(outcomes[..], [Outcome::Failed { .. }]), "{outcomes:?}");
        let record = one(&failed);
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["reason"], "recreate_failed");
        assert_eq!(record["version"], "pinned");
        assert_eq!(record["expected"], "0.19.1151");
    }

    #[test]
    #[serial]
    fn an_override_seat_is_recorded_kept_once_per_version_pair() {
        let (env, mut lifecycle, mut state) = seeded();
        lifecycle
            .runner()
            .containers
            .lock()
            .unwrap()
            .get_mut(&container_name("alice"))
            .unwrap()
            .image = Some("ghcr.io/example/session-mine@sha256:aa55".into());
        let config = SessionImageConfig {
            image: Some("ghcr.io/example/session-mine@sha256:aa55".into()),
            extra_mounts: Vec::new(),
            object_mirrors: false,
        };
        let (_, first) =
            capture(|| skew_pass_with_config(&mut lifecycle, &env, &mut state, 0, &config));
        let record = one(&first);
        assert_eq!(record["outcome"], "kept");
        assert_eq!(record["reason"], "override_image");
        // The digest, not a repository: the image the seat is kept on.
        assert_eq!(record["version"], "sha256:aa55");
        assert_eq!(record["expected"], "sha256:aa55");
        let (_, again) =
            capture(|| skew_pass_with_config(&mut lifecycle, &env, &mut state, 60, &config));
        assert!(records_of(&again).is_empty(), "{:?}", again.metrics);
    }
}
