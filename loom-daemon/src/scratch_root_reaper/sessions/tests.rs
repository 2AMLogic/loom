use super::*;
use crate::env_test_support::EnvGuard;
use crate::step_dispatch::session_ledger::{note_session, take_session, NotedSession};
use crate::types::Event;
use serde_json::json;
use serial_test::serial;
use std::os::unix::fs::symlink;
use std::time::{Duration, SystemTime};

fn allocate(root: &Path, id: &str) -> PathBuf {
    session_scratch::create(None, None, Some(root.as_os_str()), Some(OsStr::new(id)), "build")
        .unwrap()
}

fn live_policy() -> Policy {
    Policy {
        enabled: true,
        dry_run: false,
        idle_secs: IDLE_WINDOW_SECS,
        interval_secs: 1800,
    }
}

fn age_allocation(child: &Path) {
    let old = SystemTime::now() - Duration::from_secs(48 * 3600);
    let dir = child.parent().unwrap();
    for path in [child, &dir.join(session_scratch::MARKER), dir] {
        File::open(path).unwrap().set_modified(old).unwrap();
    }
}

#[test]
fn recheck_preserves_reallocated_or_newly_written_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scratch");
    let id = "returning-session";
    let child = allocate(&root, id);
    let parent = File::open(&root).unwrap();
    let mount = mount_boundary::mount_id(&root).unwrap();
    let cutoff = Utc::now().timestamp() - IDLE_WINDOW_SECS;
    let inspect = || tree::IdleTree::inspect(&parent, id, mount, cutoff).unwrap();
    age_allocation(&child);
    let idle = inspect();
    let lock = File::open(root.join(id)).unwrap();
    lock.lock().unwrap();
    assert!(idle
        .remove(&root, &parent, id, mount, cutoff, &mut |_| Ok(true))
        .is_err());
    drop(lock);
    allocate(&root, id);
    assert!(idle
        .remove(&root, &parent, id, mount, cutoff, &mut |_| Ok(true))
        .is_err());
    assert!(tree::IdleTree::inspect(&parent, id, mount, cutoff).is_none());

    age_allocation(&child);
    let idle = inspect();
    std::fs::write(child.join("artifact"), b"new work").unwrap();
    assert!(idle
        .remove(&root, &parent, id, mount, cutoff, &mut |_| Ok(true))
        .is_err());
    assert_eq!(std::fs::read(child.join("artifact")).unwrap(), b"new work");
}

#[test]
#[serial]
fn preview_and_removal_require_an_idle_owned_unreferenced_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("repo");
    let root = tmp.path().join("scratch");
    let manifest = tmp.path().join("roll-manifest");
    let dead = allocate(&root, "dead-session");
    std::fs::write(dead.join("artifact"), b"123456").unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), b"untouched").unwrap();
    symlink(&outside, dead.join("linked")).unwrap();
    let expected_bytes = 6
        + std::fs::symlink_metadata(dead.join("linked"))
            .unwrap()
            .len()
        + std::fs::metadata(root.join("dead-session").join(session_scratch::MARKER))
            .unwrap()
            .len();

    for id in [
        "live-sweep",
        "live-step",
        "busy-session",
        "unknown-scan",
        "recent-write",
        "wrong-marker",
        "linked-marker",
        "unmarked",
    ] {
        allocate(&root, id);
    }
    std::fs::remove_file(root.join("unmarked").join(session_scratch::MARKER)).unwrap();
    let marker = root.join("linked-marker").join(session_scratch::MARKER);
    let external_marker = outside.join("marker");
    std::fs::rename(&marker, &external_marker).unwrap();
    symlink(&external_marker, marker).unwrap();
    std::fs::write(root.join("wrong-marker").join(session_scratch::MARKER), "session=another-id\n")
        .unwrap();
    let linked = allocate(tmp.path(), "linked-session");
    symlink(linked.parent().unwrap(), root.join("linked-session")).unwrap();
    let future = SystemTime::now() + Duration::from_secs(48 * 3600);
    File::create(root.join("recent-write/build/deep-file"))
        .unwrap()
        .set_modified(future)
        .unwrap();
    let now = chrono::DateTime::<Utc>::from(future).timestamp();

    let lock = ws.join(".loom/locks/issue-7");
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(lock.join("owner.json"), json!({
        "issue": 7, "owner_pid": std::process::id(), "sweep_id": "sweep-7", "acquired_at": "now",
        "resume_handle": {"runtime":"claude", "session_id":"live-sweep"}
    }).to_string()).unwrap();
    note_session(
        &ws,
        "pr-step",
        NotedSession {
            session_id: "live-step".into(),
            resumed: false,
        },
    );

    #[cfg(target_os = "linux")]
    let (_open_fd, procfs) = {
        let procfs = tmp.path().join("proc");
        std::fs::create_dir(&procfs).unwrap();
        symlink("/proc/self", procfs.join(std::process::id().to_string())).unwrap();
        (File::create(root.join("busy-session/build/open")).unwrap(), procfs)
    };
    let in_use = |path: &Path| match path.file_name()?.to_str()? {
        #[cfg(target_os = "linux")]
        "busy-session" => {
            let result = process_activity::scan_proc(&procfs, path);
            assert_eq!(result, Some(true), "real open file must be visible");
            result
        }
        #[cfg(not(target_os = "linux"))]
        "busy-session" => Some(true),
        "unknown-scan" => None,
        _ => Some(false),
    };
    let bus = EventBus::new();
    let mut events = bus.subscribe([EVENT_TOPIC]);
    for dry_run in [true, false] {
        let policy = Policy {
            dry_run,
            ..live_policy()
        };
        let logs = crate::test_log_capture::capture_logs(|| {
            sweep(
                directory_identity(&root).unwrap(),
                std::slice::from_ref(&root),
                policy,
                now,
                std::slice::from_ref(&ws),
                &manifest,
                &in_use,
                &bus,
            )
            .unwrap();
        });
        assert!(logs
            .iter()
            .any(|(_, line)| line
                .contains(&format!("count=1 bytes={expected_bytes} dry_run={dry_run}"))));
        let Event::Generic { topic, payload } = events.try_recv().unwrap() else {
            panic!("missing summary")
        };
        assert_eq!(topic, EVENT_TOPIC);
        assert_eq!(
            payload,
            json!({"root":root,"count":1,"bytes":expected_bytes,"dry_run":dry_run,"unknown_process":1})
        );
        assert_eq!(dead.exists(), dry_run);
        for id in [
            "live-sweep",
            "live-step",
            "busy-session",
            "unknown-scan",
            "recent-write",
            "wrong-marker",
            "linked-marker",
            "unmarked",
            "linked-session",
        ] {
            assert!(root.join(id).join("build").is_dir(), "{id}");
        }
        assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"untouched");
    }
    assert!(take_session(&ws, "pr-step").is_some());
}

#[test]
#[serial]
fn a_roll_or_unreadable_owner_defers_an_otherwise_eligible_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("repo");
    let root = tmp.path().join("scratch");
    let session = allocate(&root, "paused-session");
    let manifest = tmp
        .path()
        .join(crate::auto_update::pause_manifest::MANIFEST_FILE);
    let bus = EventBus::new();
    let pass = || {
        sweep(
            directory_identity(&root).unwrap(),
            std::slice::from_ref(&root),
            live_policy(),
            Utc::now().timestamp() + 48 * 3600,
            std::slice::from_ref(&ws),
            &manifest,
            &|_| Some(false),
            &bus,
        )
    };
    let paused = serde_json::from_value(json!({
        "schema_version": crate::auto_update::pause_manifest::SCHEMA_VERSION,
        "manifest_id":"test-roll", "phase":"paused", "written_by":{"version":"test"},
        "roll":{"to_version":"test","pause_started_at":Utc::now(),"max_age_secs":900},
        "items":[{"id":"step-7","kind":"sweep","repo":ws,"disposition":"resume","status":"paused",
            "resume_handle":{"runtime":"claude","session_id":"paused-session"}}]
    }))
    .unwrap();
    crate::auto_update::pause_manifest::save(&manifest, &paused).unwrap();
    pass().unwrap();
    assert!(session.is_dir());
    std::fs::remove_file(&manifest).unwrap();
    let lock = ws.join(".loom/locks/issue-7");
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(lock.join("owner.json"), "{").unwrap();
    assert!(pass().is_err());
    assert!(session.is_dir());
}

#[test]
#[serial]
fn shared_and_configured_roots_get_distinct_policies_and_one_pass_each() {
    use crate::workspace_registry::REGISTRY_PATH_ENV;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let shared = session_scratch::default_root(home);
    let custom = home.join("custom");
    let registry_file = home.join("workspaces.json");
    let _env = EnvGuard::clear(&[
        session_scratch::ROOT_ENV,
        scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV,
        scratch_reclaim::SCRATCH_RECLAIM_MAX_AGE_HOURS_ENV,
        scratch_reclaim::SCRATCH_RECLAIM_DRY_RUN_ENV,
    ])
    .and_set("HOME", Some(home.as_os_str()))
    .and_set(crate::auto_update::AUTO_UPDATE_STATE_DIR_ENV, Some(home.as_os_str()))
    .and_set(REGISTRY_PATH_ENV, Some(registry_file.as_os_str()))
    .and_set(crate::config_resolver::PRIVATE_DEFAULTS_ENV, Some(OsStr::new("")));
    let workspaces = [home.join("a"), home.join("b"), home.join("c")];
    let mut registry = WorkspaceRegistry::default();
    for (ws, config) in workspaces.iter().zip([
        json!({"autonomous":{"worktreeReaper":{"scratchReclaim":{"dryRun":false}}}}),
        json!({}),
        json!({"guards":{"scratchRoot":custom},"autonomous":{"worktreeReaper":{"scratchReclaim":{"dryRun":false}}}}),
    ]) {
        std::fs::create_dir_all(ws.join(".loom")).unwrap();
        std::fs::write(ws.join(".loom/config.json"), config.to_string()).unwrap();
        registry.add(ws, None).unwrap();
    }
    registry.save(&registry_file).unwrap();
    for root in [&shared, &custom] {
        let child = allocate(root, "dead-session");
        age_allocation(&child);
    }
    let bus = EventBus::new();
    let mut events = bus.subscribe([EVENT_TOPIC]);
    for ws in &workspaces {
        run_with(ws, &bus, &|_| Some(false)).unwrap();
    }
    let mut reports = BTreeMap::new();
    while let Ok(Event::Generic { payload, .. }) = events.try_recv() {
        assert_eq!(payload["count"], 1);
        assert!(reports
            .insert(
                PathBuf::from(payload["root"].as_str().unwrap()),
                payload["dry_run"].as_bool().unwrap()
            )
            .is_none());
    }
    assert_eq!(
        reports,
        BTreeMap::from([
            (custom.canonicalize().unwrap(), false),
            (shared.canonicalize().unwrap(), true)
        ])
    );
    assert!(shared.join("dead-session").is_dir());
    assert!(!custom.join("dead-session").exists());

    let _live = EnvGuard::set(scratch_reclaim::SCRATCH_RECLAIM_DRY_RUN_ENV, "0");
    std::fs::write(
        workspaces[1].join(".loom/config.json"),
        json!({
            "autonomous":{"worktreeReaper":{"scratchReclaim":{"enabled":false, "dryRun":true}}}
        })
        .to_string(),
    )
    .unwrap();
    let identity = directory_identity(&shared).unwrap();
    let shared_policy =
        policies(&workspaces, Some(home), None, &directory_identity).unwrap()[&identity].policy;
    assert!(!shared_policy.enabled);
    assert!(
        shared_policy.dry_run,
        "a peer's explicit preview survives the environment override"
    );
}

/// Two configured names for one directory, as two bind mounts of it have.
#[test]
#[serial]
fn aliases_of_one_directory_share_one_policy_and_unknown_policy_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = EnvGuard::clear(&[scratch_reclaim::SCRATCH_RECLAIM_DRY_RUN_ENV])
        .and_set(crate::config_resolver::PRIVATE_DEFAULTS_ENV, Some(OsStr::new("")));
    let home = tmp.path().canonicalize().unwrap();
    let workspaces = [home.join("a"), home.join("b")];
    for (ws, (mount, dry_run)) in workspaces.iter().zip([("one", false), ("two", true)]) {
        std::fs::create_dir_all(ws.join(".loom")).unwrap();
        std::fs::create_dir_all(home.join("mnt").join(mount)).unwrap();
        let config = json!({"guards":{"scratchRoot":home.join("mnt").join(mount)},
            "autonomous":{"worktreeReaper":{"scratchReclaim":{"dryRun":dry_run}}}});
        std::fs::write(ws.join(".loom/config.json"), config.to_string()).unwrap();
    }
    let roots = policies(&workspaces, Some(&home), None, &|_| Ok((1, 2))).unwrap();
    let shared = &roots[&(1, 2)];
    assert_eq!(roots.len(), 1);
    assert_eq!(shared.paths.len(), 2);
    assert!(shared.policy.dry_run);
    let seen = |path: &Path| Some(path.starts_with(home.join("mnt/two")));
    let paths: Vec<PathBuf> = shared.paths.iter().cloned().collect();
    assert_eq!(any_path_in_use(&paths, "some-session", &seen), Some(true));

    std::fs::write(workspaces[1].join(".loom/config.json"), "{").unwrap();
    assert!(policies(&workspaces, Some(&home), None, &directory_identity).is_err());
}

#[test]
#[serial]
fn a_user_arriving_after_the_process_scan_keeps_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scratch");
    let id = "returning-session";
    let child = allocate(&root, id);
    std::fs::write(child.join("artifact"), b"keep").unwrap();
    let manifest = tmp.path().join("roll-manifest");
    let bus = EventBus::new();
    let pass = |in_use: &dyn Fn(&Path) -> Option<bool>| {
        sweep(
            directory_identity(&root).unwrap(),
            std::slice::from_ref(&root),
            live_policy(),
            Utc::now().timestamp() + 48 * 3600,
            &[],
            &manifest,
            in_use,
            &bus,
        )
        .unwrap();
        assert_eq!(std::fs::read(child.join("artifact")).unwrap(), b"keep");
    };
    // A reader that opened the issued path just after the first scan.
    pass(&|path| {
        let held = path.ends_with(format!("{}{id}", session_scratch::QUARANTINE_PREFIX));
        assert_eq!(child.exists(), !held, "the issued path is gone during the final scan");
        Some(held)
    });
    // The session asks for its directory again during the final scan.
    pass(&|path| {
        if !path.ends_with(id) {
            allocate(&root, id);
        }
        Some(false)
    });
    // An interrupted pass left it quarantined.
    std::fs::rename(root.join(id), root.join(".reaping-returning-session")).unwrap();
    pass(&|_| Some(true));
}

#[test]
#[serial]
fn live_pr_claims_and_surviving_groups_hold_their_sessions() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    let lock = ws.join(".loom/locks/pr-9");
    std::fs::create_dir_all(&lock).unwrap();
    let mut leader = std::process::Command::new("true").spawn().unwrap();
    let dead = leader.id();
    leader.wait().unwrap();
    let holds = |pid: u32, pgid: Option<u32>, session: Option<&str>, id: &str| {
        let mut owner = json!({"issue":9, "owner_pid":pid, "pgid":pgid,
            "sweep_id":"step-doctor-9-1", "acquired_at":"now"});
        if let Some(session) = session {
            owner["resume_handle"] = json!({"runtime":"claude", "session_id":session});
        }
        std::fs::write(lock.join("owner.json"), owner.to_string()).unwrap();
        daemon_holds_session(std::slice::from_ref(&ws), id).unwrap()
    };
    let me = std::process::id();
    assert!(holds(me, None, Some("adopted-session"), "adopted-session"));
    assert!(!holds(me, None, Some("adopted-session"), "another-session"));
    assert!(holds(me, None, None, "another-session"), "unresolved live owner");
    let mut member = std::process::Command::new("sh")
        .args(["-c", "sleep 30 >/dev/null 2>&1 & exit 0"])
        .process_group(0)
        .spawn()
        .unwrap();
    let orphaned = member.id();
    member.wait().unwrap();
    assert!(holds(dead, Some(orphaned), Some("orphan-session"), "orphan-session"));
    assert!(!holds(dead, None, Some("orphan-session"), "orphan-session"));
    crate::sweep_registry::libc_kill(-i32::try_from(orphaned).unwrap(), libc::SIGKILL);
}

#[test]
fn recovery_and_removal_require_the_directory_the_evidence_names() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scratch");
    std::fs::create_dir(&root).unwrap();
    for (id, marker) in [
        ("unmarked-session", None),
        ("mismatch-session", Some("session=another-id\n")),
    ] {
        let held = root.join(format!("{}{id}", session_scratch::QUARANTINE_PREFIX));
        std::fs::create_dir(&held).unwrap();
        if let Some(marker) = marker {
            std::fs::write(held.join(session_scratch::MARKER), marker).unwrap();
        }
        session_scratch::restore_quarantined(&root.join(id)).unwrap();
        assert!(held.is_dir(), "{id}");
        assert!(!root.join(id).exists(), "{id}");
    }

    // The policy was read for a directory other than the one now at the path.
    let child = allocate(&root, "dead-session");
    age_allocation(&child);
    let (dev, ino) = directory_identity(&root).unwrap();
    let pass = |identity| {
        sweep(
            identity,
            std::slice::from_ref(&root),
            live_policy(),
            Utc::now().timestamp(),
            &[],
            &tmp.path().join("roll-manifest"),
            &|_| Some(false),
            &EventBus::new(),
        )
    };
    assert!(pass((dev, ino.wrapping_add(1))).is_err());
    assert!(child.is_dir());
}

#[test]
#[serial]
fn a_host_root_keeps_the_preview_of_a_peer_with_a_malformed_root() {
    let tmp = tempfile::tempdir().unwrap();
    let _env = EnvGuard::clear(&[scratch_reclaim::SCRATCH_RECLAIM_DRY_RUN_ENV])
        .and_set(crate::config_resolver::PRIVATE_DEFAULTS_ENV, Some(OsStr::new("")));
    let home = tmp.path().canonicalize().unwrap();
    let root = home.join("mnt/scratch");
    std::fs::create_dir_all(&root).unwrap();
    let workspaces = [home.join("a"), home.join("b")];
    let reclaim = |dry_run| json!({"worktreeReaper":{"scratchReclaim":{"dryRun":dry_run}}});
    for (ws, config) in workspaces.iter().zip([
        json!({"autonomous": reclaim(false)}),
        json!({"guards":{"scratchRoot":5}, "autonomous": reclaim(true)}),
    ]) {
        std::fs::create_dir_all(ws.join(".loom")).unwrap();
        std::fs::write(ws.join(".loom/config.json"), config.to_string()).unwrap();
    }
    let roots =
        policies(&workspaces, Some(&home), Some(root.as_os_str()), &directory_identity).unwrap();
    assert!(roots[&directory_identity(&root).unwrap()].policy.dry_run);
}
