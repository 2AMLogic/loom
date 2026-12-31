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
    assert!(!still_held());
    assert!(!is_held());
    request_reclaim();
    assert!(!take_reclaim_request(), "no request survives the hold");
    drop(pinned);
}

#[test]
fn still_held_never_engages_a_hold() {
    let dir = tempfile::tempdir().unwrap();
    let _pinned = pin(single_volume(1));
    assert!(!still_held());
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
        "unix:///run/user/1000/forwarded/docker.sock",
    ] {
        assert!(!endpoint_is_local(elsewhere), "{elsewhere}");
    }
}

#[test]
fn reserved_blocks_do_not_make_recovery_unreachable() {
    // 12.5 GiB with 5% reserved: at most 11.875 GiB can ever be free.
    let mut reserved = volume("/", 1, 9, 13);
    reserved.capacity.usable_bytes = Some(11 * GIB + 7 * GIB / 8);
    assert!(Latch::default().update(&[reserved], 10).is_empty());
}

#[test]
#[serial_test::serial]
fn an_unusable_worktree_override_probes_the_default_root() {
    let repo = tempfile::tempdir().unwrap();
    let file = repo.path().join("file");
    std::fs::write(&file, "").unwrap();
    let previous = std::env::var_os("LOOM_WORKTREE_ROOT");
    std::env::set_var("LOOM_WORKTREE_ROOT", file.join("worktrees"));
    let probed = worktree_probe_path(repo.path());
    match previous {
        Some(value) => std::env::set_var("LOOM_WORKTREE_ROOT", value),
        None => std::env::remove_var("LOOM_WORKTREE_ROOT"),
    }
    assert_eq!(probed, repo.path().join(".loom").join("worktrees"));
}

#[test]
#[cfg(unix)]
#[serial_test::serial]
fn a_disabled_retention_pass_never_runs_docker() {
    use std::os::unix::fs::PermissionsExt;
    let repo = tempfile::tempdir().unwrap();
    let calls = repo.path().join("calls");
    let docker = repo.path().join("docker");
    std::fs::write(&docker, format!("#!/bin/sh\necho \"$@\" >> '{}'\n", calls.display())).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(repo.path().join(".loom")).unwrap();
    std::fs::write(
        repo.path().join(".loom/config.json"),
        r#"{"autonomous":{"dockerImageRetention":{"enabled":false}}}"#,
    )
    .unwrap();
    std::env::set_var(crate::docker_bin::DOCKER_BIN_ENV, &docker);
    let report = crate::docker_image_clean::run_for(repo.path());
    std::env::remove_var(crate::docker_bin::DOCKER_BIN_ENV);
    assert!(!report.enabled);
    assert!(!calls.exists());
}

#[test]
#[cfg(target_os = "linux")]
#[serial_test::serial]
fn pressure_removal_stays_on_the_measured_engine() {
    use std::os::unix::fs::PermissionsExt;
    let _slots = crate::build_slot::test_support::BuildSlotEnvGuard::isolated();
    let dir = tempfile::tempdir().unwrap();
    let (calls, docker) = (dir.path().join("calls"), dir.path().join("docker"));
    let write_docker = |endpoint: &str, host: &str| {
        let script = format!(
            r#"#!/bin/sh
printf '%s\0' "$#" "$@" >> '{calls}'
case "$*" in
  "context inspect"*) echo '{endpoint}' ;;
  *info*) printf '%s\n%s\n' '{host}' '{root}' ;;
  *"image ls"*) echo sha256:aaa ;;
  *"image inspect"*) echo '[{{"Id":"sha256:aaa","RepoTags":["third/party:1"],"Created":"2020-01-01T00:00:00Z","Size":5}}]' ;;
esac
"#,
            calls = calls.display(),
            root = dir.path().display(),
        );
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&calls, "").unwrap();
    };
    let env = [
        crate::docker_bin::DOCKER_BIN_ENV,
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
    ];
    let previous = env.map(std::env::var_os);
    std::env::set_var(env[0], &docker);
    std::env::remove_var(env[1]);
    std::env::remove_var(env[2]);
    crate::disk_headroom::set_free_gb_override(Some(1));
    // Model the peer's /proc/<pid>/root. Identical absolute paths in
    // separate mount namespaces can name entirely different directories.
    let peer = dir.path().join("peer");
    std::fs::create_dir(&peer).unwrap();
    let root = peer.join("root");
    std::fs::create_dir(&root).unwrap();
    assert!(verified_storage(&peer, dir.path()).is_err(), "no ancestor fallback");
    let other = root.join(dir.path().strip_prefix("/").unwrap());
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(dir.path(), &other).unwrap();
    assert!(
        verified_storage(&peer, dir.path()).is_err(),
        "an absolute link stays in the peer root"
    );
    std::fs::rename(&other, peer.join("link")).unwrap();
    std::fs::create_dir(&other).unwrap();
    let run = || {
        crate::docker_image_clean::reset_state_for_test();
        crate::docker_image_clean::run_with_engine(dir.path(), || {
            query_engine_with(|_| Ok(peer.clone())).flatten()
        })
    };

    let this_host = crate::watchdog::escalate::hostname();
    // A remote engine forwarded onto the stock socket reports its own name.
    write_docker("unix:///var/run/docker.sock", "another-host");
    let forwarded = run();
    write_docker("unix:///var/run/docker.sock", &this_host);
    let other_mount = run();
    let other_calls = std::fs::read_to_string(&calls).unwrap();
    std::fs::rename(&root, peer.join("other")).unwrap();
    std::os::unix::fs::symlink("/", &root).unwrap();
    write_docker("unix:///var/run/docker.sock", &this_host);
    let local = run();
    let local_calls = std::fs::read_to_string(&calls).unwrap();
    // A daemon that is not root cannot read a root dockerd's `/proc` entry:
    // the data root is still measured, and the pressure tier still removes.
    write_docker("unix:///var/run/docker.sock", &this_host);
    crate::docker_image_clean::reset_state_for_test();
    let denied = || -> std::io::Result<std::path::PathBuf> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    };
    let measured = query_engine_with(|_| denied()).flatten();
    let unprivileged = crate::docker_image_clean::run_with_engine(dir.path(), || {
        query_engine_with(|_| denied()).flatten()
    });
    // The context moves to an engine whose storage cannot be measured.
    write_docker("tcp://10.0.0.2:2376", &this_host);
    let remote = run();
    let remote_calls = std::fs::read_to_string(&calls).unwrap();

    crate::disk_headroom::set_free_gb_override(None);
    crate::docker_image_clean::reset_state_for_test();
    for (name, value) in env.into_iter().zip(previous) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }

    let measured = measured.expect("an unreadable peer is still an engine");
    assert_eq!((measured.data_root.as_path(), measured.free_gb), (dir.path(), Some(1)));
    assert_eq!(unprivileged.removed.len(), 1, "{unprivileged:?}");
    assert!(forwarded.removed.is_empty(), "{forwarded:?}");
    assert_eq!(local.removed.len(), 1, "{local_calls}");
    let mut fields = local_calls.split_terminator('\0');
    let mut saw_info = false;
    let mut saw_removal = false;
    while let Some(argc) = fields.next() {
        let count = argc.parse::<usize>().unwrap();
        let args: Vec<_> = fields.by_ref().take(count).collect();
        assert_eq!(args.len(), count);
        if args.first() == Some(&"context") {
            continue;
        }
        assert_eq!(&args[..2], ["--host", "unix:///var/run/docker.sock"], "{args:?}");
        saw_info |= args[2..] == ["info", "--format", "{{.Name}}\n{{.DockerRootDir}}"];
        saw_removal |= args[2] == "rmi";
    }
    assert!(saw_info && saw_removal, "{local_calls:?}");
    assert!(other_mount.removed.is_empty(), "{other_calls:?}");
    assert!(!other_calls.contains("rmi"), "{other_calls:?}");
    assert!(remote.removed.is_empty(), "{remote_calls}");
    assert!(!remote_calls.contains("rmi"), "{remote_calls}");
}

#[test]
#[cfg(target_os = "linux")]
fn an_unreadable_peer_is_told_apart_from_another_program() {
    use std::os::unix::fs::PermissionsExt;
    // This test binary: readable, and not dockerd.
    let own = dockerd_process("/proc/self".into()).unwrap_err();
    assert_eq!(own.kind(), std::io::ErrorKind::InvalidData);

    let dir = tempfile::tempdir().unwrap();
    let process = dir.path().join("1234");
    std::fs::create_dir(&process).unwrap();
    std::fs::set_permissions(&process, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root ignores the mode, so there is nothing to observe there.
    if std::fs::read_dir(&process).is_err() {
        let denied = dockerd_process(process.clone()).unwrap_err();
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
        let storage = verified_storage(&process, dir.path()).unwrap_err();
        assert_eq!(storage.kind(), std::io::ErrorKind::PermissionDenied);
    }
    std::fs::set_permissions(&process, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn every_evaluation_reads_the_floor_from_the_first_root() {
    let config = |floor: u64| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        let json = format!(r#"{{"autonomous":{{"diskAdmissionFloorGb":{floor}}}}}"#);
        std::fs::write(dir.path().join(".loom/config.json"), json).unwrap();
        dir
    };
    let (daemon, other) = (config(10), config(0));
    let _pinned = pin(single_volume(4));
    assert!(evaluate(daemon.path()));
    // Another root that disables the floor neither lifts the hold nor flaps it.
    assert!(evaluate(other.path()));
    assert!(still_held());
}

#[test]
fn an_older_docker_lookup_cannot_replace_a_newer_answer() {
    let mut cache = DockerRootCache::new();
    let older = cache.begin();
    let newer = cache.begin();
    // The newer lookup found an engine elsewhere.
    cache.publish(newer, Some(None));
    cache.publish(older, Some(Some("/var/lib/docker".into())));
    assert_eq!(cache.root, None);
}

#[test]
#[serial_test::serial]
fn ephemeral_containment_puts_a_host_on_docker() {
    let previous = std::env::var_os("LOOM_NATIVE_CONTAINERIZED");
    std::env::remove_var("LOOM_NATIVE_CONTAINERIZED");
    let none = serde_json::json!({});
    let claude = serde_json::json!({"runtimes": {"containment": {"enabled": true}}});
    let native = serde_json::json!({"runtimes": {"containment": {"native": "ephemeral"}}});
    assert!(!launches_in_containers(None, &none));
    assert!(launches_in_containers(None, &claude));
    assert!(launches_in_containers(None, &native));
    assert!(launches_in_containers(Some("1"), &none));
    assert!(!launches_in_containers(Some("0"), &claude));
    if let Some(value) = previous {
        std::env::set_var("LOOM_NATIVE_CONTAINERIZED", value);
    }
}
