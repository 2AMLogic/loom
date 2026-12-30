use super::test_override::{pin, volume};
use super::*;

/// A single-volume EC2 layout: every path on device 1.
fn single_volume(free_gb: u64) -> Vec<Sample> {
    ["worktree root", "/", "/tmp", "Docker data root"]
        .into_iter()
        .map(|label| volume(label, 1, free_gb, 200))
        .collect()
}

/// A split LAN layout: a healthy `$HOME` workspace volume, `/` and `/tmp` on
/// one filesystem and Docker on a third.
fn split(root_free_gb: u64, docker_free_gb: u64) -> Vec<Sample> {
    vec![
        volume("worktree root", 2, 197, 400),
        volume("/", 1, root_free_gb, 100),
        volume("/tmp", 1, root_free_gb, 100),
        volume("Docker data root", 3, docker_free_gb, 100),
    ]
}

#[test]
fn single_volume_below_the_floor_holds_and_names_it_once() {
    let mut latch = Latch::default();
    let low = latch.update(&single_volume(9), DEFAULT_FLOOR_GB);
    assert!(latch.held());
    assert_eq!(low.len(), 1, "one filesystem is judged once: {low:?}");
    assert_eq!(low[0].paths.matches('(').count(), 4, "{low:?}");
}

#[test]
fn a_volume_with_hundreds_of_paths_names_a_few_and_counts_the_rest() {
    let samples: Vec<Sample> = (0..250)
        .map(|i| {
            let mut sample = volume("worktree root", 1, 1, 200);
            sample.path = format!("/repo-{i}").into();
            sample
        })
        .collect();
    let low = Latch::default().update(&samples, 10);
    assert!(low[0].paths.ends_with(" and 246 more"), "{}", low[0].paths);
    assert!(low[0].paths.len() < 200, "{}", low[0].paths);
}

#[test]
fn the_floor_itself_does_not_hold() {
    let mut latch = Latch::default();
    assert!(latch.update(&single_volume(10), 10).is_empty());
    assert!(!latch.held());
}

#[test]
fn split_layout_holds_on_a_low_root_or_docker_volume() {
    for samples in [split(3, 80), split(80, 3)] {
        let mut latch = Latch::default();
        assert_eq!(latch.update(&samples, 10).len(), 1);
        assert!(latch.held());
    }
    let mut latch = Latch::default();
    assert!(latch.update(&split(80, 80), 10).is_empty());
}

#[test]
fn hysteresis_lifts_only_above_floor_plus_two() {
    let mut latch = Latch::default();
    // Not yet held: 11 GiB is above the floor, so it does not engage.
    latch.update(&single_volume(11), 10);
    assert!(!latch.held());
    latch.update(&single_volume(9), 10);
    assert!(latch.held());
    for free in [10, 11, 12] {
        latch.update(&single_volume(free), 10);
        assert!(latch.held(), "{free}G is not above floor + hysteresis");
    }
    latch.update(&single_volume(13), 10);
    assert!(!latch.held());
}

#[test]
fn a_volume_that_never_went_low_does_not_keep_the_hold() {
    let mut latch = Latch::default();
    latch.update(&split(3, 11), 10);
    // `/` recovers; Docker sits inside the hysteresis band it never entered.
    assert!(latch.update(&split(50, 11), 10).is_empty());
}

#[test]
fn an_unmeasurable_or_read_only_volume_never_holds() {
    let mut unknown = volume("/", 1, 0, 100);
    unknown.capacity.free_bytes = None;
    let mut read_only = volume("/", 2, 0, 100);
    read_only.capacity.read_only = true;
    let mut latch = Latch::default();
    assert!(latch.update(&[unknown.clone(), read_only], 10).is_empty());

    // A volume that goes unmeasurable while low stops holding too.
    latch.update(&[volume("/", 1, 1, 100)], 10);
    assert!(latch.held());
    latch.update(&[unknown], 10);
    assert!(!latch.held());
}

#[test]
fn paths_with_no_device_id_are_judged_separately() {
    let mut a = volume("/", 1, 1, 100);
    let mut b = volume("/tmp", 1, 1, 100);
    a.capacity.device = None;
    b.capacity.device = None;
    assert_eq!(Latch::default().update(&[a, b], 10).len(), 2);
}

#[test]
fn a_small_volume_is_judged_against_a_quarter_of_its_size() {
    let mut latch = Latch::default();
    // An 8 GiB tmpfs could never hold 10 GiB: its floor is 2 GiB.
    assert!(latch.update(&[volume("/tmp", 1, 8, 8)], 10).is_empty());
    let low = latch.update(&[volume("/tmp", 1, 1, 8)], 10);
    assert_eq!(low[0].floor_bytes, 2 * GIB);
    // And it can still recover: above 2 GiB plus a fifth of it.
    assert!(latch.update(&[volume("/tmp", 1, 3, 8)], 10).is_empty());
}

#[test]
fn a_zero_floor_disables_and_releases() {
    let mut latch = Latch::default();
    latch.update(&single_volume(0), 10);
    assert!(latch.held());
    assert!(latch.update(&single_volume(0), 0).is_empty());
    assert!(!latch.held());
}

#[test]
fn floor_precedence_is_env_then_config_then_default() {
    assert_eq!(floor_from(None, None), DEFAULT_FLOOR_GB);
    assert_eq!(floor_from(None, Some(25)), 25);
    assert_eq!(floor_from(Some("5"), Some(25)), 5);
    assert_eq!(floor_from(Some("0"), Some(25)), 0);
    assert_eq!(floor_from(Some("junk"), Some(25)), 25);
}

#[test]
fn the_config_key_sets_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"autonomous":{"diskAdmissionFloorGb":0}}"#,
    )
    .unwrap();
    let _pinned = pin(single_volume(0));
    assert!(!evaluate(dir.path()), "a disabled floor never holds");
}

#[test]
fn entering_requests_one_reclaim_and_recovery_after_it_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let pinned = pin(single_volume(4));
    assert!(evaluate(dir.path()));
    assert!(is_held() && take_reclaim_request());
    // Staying held is not a new entry.
    assert!(evaluate(dir.path()));
    assert!(!take_reclaim_request());
    // A request whose pass could not run is kept while the hold stands.
    request_reclaim();
    assert!(take_reclaim_request());

    // The reclaim freed space: the next evaluation resumes dispatch.
    test_override::SAMPLES.with(|s| *s.borrow_mut() = single_volume(60));
    assert!(!still_held(dir.path()));
    assert!(!is_held());
    request_reclaim();
    assert!(!take_reclaim_request(), "no request survives the hold");
    drop(pinned);
}

#[test]
fn still_held_never_engages_a_hold() {
    let dir = tempfile::tempdir().unwrap();
    let _pinned = pin(single_volume(1));
    assert!(!still_held(dir.path()));
    assert!(!is_held() && !take_reclaim_request());
}

#[test]
fn a_floor_the_volume_can_recover_from_is_kept_whole() {
    // 32 GiB can exceed 12 GiB free, so the 10 GiB floor stands.
    let low = Latch::default().update(&[volume("/", 1, 9, 32)], 10);
    assert_eq!(low[0].floor_bytes, 10 * GIB);
    // 12 GiB never can, so it is judged against a quarter.
    assert!(Latch::default()
        .update(&[volume("/", 1, 9, 12)], 10)
        .is_empty());
}

#[test]
fn an_older_healthy_reading_cannot_clear_a_newer_hold() {
    let mut state = State::default();
    let older = state.begin();
    let newer = state.begin();
    assert!(state.publish(newer, &[volume("/", 1, 2, 200)], 10));
    assert!(state.publish(older, &[volume("/", 1, 40, 200)], 10));
    assert!(state.latch.held() && state.reclaim_requested);
    let next = state.begin();
    assert!(!state.publish(next, &[volume("/", 1, 40, 200)], 10));
}

#[test]
fn only_an_engine_on_this_host_has_a_readable_data_root() {
    for local in [
        "unix:///var/run/docker.sock",
        "unix:///run/docker.sock",
        "unix:///run/user/1000/docker.sock",
    ] {
        assert!(endpoint_is_local(local), "{local}");
    }
    for elsewhere in [
        "tcp://10.0.0.2:2376",
        "ssh://user@builder",
        "unix:///home/u/.docker/desktop/docker.sock",
        "unix:///Users/u/.colima/default/docker.sock",
    ] {
        assert!(!endpoint_is_local(elsewhere), "{elsewhere}");
    }
}
