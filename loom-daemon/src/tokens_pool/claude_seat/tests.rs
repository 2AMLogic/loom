use super::super::session_lifecycle::ContainerState;
use super::*;
use anyhow::bail;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
struct FakeRunner {
    containers: Mutex<HashMap<String, ContainerState>>,
    busy: Mutex<bool>,
    /// `(container, image, claude_home, workspace)` per create.
    creates: Mutex<Vec<(String, String, PathBuf, PathBuf)>>,
    extra_mounts: Mutex<Vec<Vec<ExtraMount>>>,
    probe_output: Mutex<Option<String>>,
    probed_images: Mutex<Vec<String>>,
    starts: Mutex<Vec<String>>,
    stops: Mutex<Vec<String>>,
}

impl FakeRunner {
    fn seed(&self, container: &str, running: bool, workspace: &Path) {
        self.containers.lock().unwrap().insert(
            container.to_string(),
            ContainerState {
                id: format!("id-{container}"),
                running,
                restarting: false,
                started_at: Some("2026-11-19T00:00:00Z".into()),
                image: Some("img:seeded".into()),
                workspace: Some(workspace.to_path_buf()),
                extra_mounts: Vec::new(),
            },
        );
    }
}

impl session_image::BundleProbe for FakeRunner {
    fn run_image_script(&self, image: &str, _script: &str) -> Result<String> {
        self.probed_images.lock().unwrap().push(image.to_string());
        self.probe_output
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("this container runner cannot probe images"))
    }
}

impl ContainerRunner for FakeRunner {
    fn inspect(&self, container: &str) -> Result<Option<ContainerState>> {
        Ok(self.containers.lock().unwrap().get(container).cloned())
    }
    fn create(
        &self,
        _: &str,
        _: &str,
        _: &Path,
        _: &Path,
        _: &Path,
        _: &[ExtraMount],
    ) -> Result<()> {
        bail!("a Claude seat must never take the Codex create path")
    }
    fn create_claude_seat(
        &self,
        container: &str,
        image: &str,
        claude_home: &Path,
        workspace: &Path,
        _daemon_root: &Path,
        extra_mounts: &[ExtraMount],
    ) -> Result<()> {
        self.extra_mounts
            .lock()
            .unwrap()
            .push(extra_mounts.to_vec());
        self.creates.lock().unwrap().push((
            container.into(),
            image.into(),
            claude_home.into(),
            workspace.into(),
        ));
        self.containers.lock().unwrap().insert(
            container.to_string(),
            ContainerState {
                id: format!("id-{container}"),
                running: true,
                restarting: false,
                started_at: None,
                image: Some(image.to_string()),
                workspace: Some(workspace.to_path_buf()),
                extra_mounts: extra_mounts.to_vec(),
            },
        );
        Ok(())
    }
    fn start_existing(&self, container: &str) -> Result<()> {
        self.starts.lock().unwrap().push(container.into());
        if let Some(state) = self.containers.lock().unwrap().get_mut(container) {
            state.running = true;
        }
        Ok(())
    }
    fn has_active_exec(&self, _: &str) -> Result<bool> {
        Ok(*self.busy.lock().unwrap())
    }
    fn stop_and_remove(&self, container: &str, _: Duration) -> Result<()> {
        self.stops.lock().unwrap().push(container.into());
        self.containers.lock().unwrap().remove(container);
        Ok(())
    }
    fn attach_interactive(&self, _: &str, _: &str) -> Result<i32> {
        Ok(0)
    }
    fn exec_capture(
        &self,
        _: &str,
        _: &[&str],
        _: Duration,
    ) -> Result<super::super::session_lifecycle::ExecOutput> {
        bail!("unused")
    }
    fn window_exists(&self, _: &str, _: &str, _: &str) -> Result<bool> {
        Ok(false)
    }
    fn new_window(&self, _: &str, _: &str, _: &str, _: &Path, _: &[&str]) -> Result<()> {
        Ok(())
    }
    fn select_window(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}

/// A workspace whose per-repo token pool holds one `<name>.token` per name —
/// resolved without any environment variable, so these tests need no env guard.
fn fixture(names: &[&str]) -> (tempfile::TempDir, tempfile::TempDir) {
    let workspace = tempfile::tempdir().unwrap();
    let pool = workspace.path().join(".loom").join("tokens");
    std::fs::create_dir_all(&pool).unwrap();
    for name in names {
        std::fs::write(pool.join(format!("{name}.token")), "sk-ant-oat-FAKE-SECRET").unwrap();
    }
    (workspace, tempfile::tempdir().unwrap())
}

fn lifecycle(
    workspace: &Path,
    root: &Path,
    image: Option<&str>,
) -> ClaudeSeatLifecycle<FakeRunner> {
    ClaudeSeatLifecycle::new(workspace, root, FakeRunner::default(), image.map(str::to_string))
}

#[test]
fn container_name_is_the_claude_session_convention() {
    assert_eq!(container_name("alice"), "loom-claude-session-alice");
}

#[test]
fn two_seats_have_disjoint_state_directories() {
    let root = Path::new("/seats");
    let (a, b) = (home_dir(root, "alice"), home_dir(root, "bob"));
    assert_ne!(a, b);
    assert!(!a.starts_with(seat_dir(root, "bob")) && !b.starts_with(seat_dir(root, "alice")));
}

#[test]
fn run_args_mount_only_the_seat_home_and_never_the_token() {
    let args = claude_seat_run_args(
        "loom-claude-session-alice",
        "img:1",
        Path::new("/seats/alice/home"),
        Path::new("/ws"),
        &[PathBuf::from("/ws/repo")],
        &[PathBuf::from("/ws/repo/.loom/gh-config")],
        &[],
        Some("2048m"),
    );
    let joined = args.join("\n");
    assert!(joined.contains("/seats/alice/home:/home/loom/.claude"), "{joined}");
    assert!(joined.contains("CLAUDE_CONFIG_DIR=/home/loom/.claude"), "{joined}");
    assert!(joined.contains("loom.containment=claude-session"), "{joined}");
    assert!(joined.contains("loom.session-runtime=claude"), "{joined}");
    assert!(joined.contains("loom.workspace=/ws"), "{joined}");
    assert!(joined.contains("--cap-drop\nALL"), "{joined}");
    assert!(joined.contains("no-new-privileges"), "{joined}");
    // Issue #16274: the seat is memory-capped, swap denied, like every
    // session container.
    assert!(
        joined.contains("no-new-privileges\n--memory\n2048m\n--memory-swap\n2048m"),
        "{joined}"
    );
    // The token and its pool never reach the container at create time.
    for forbidden in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "sk-ant",
        ".loom/tokens",
        "docker.sock",
        "--privileged",
    ] {
        assert!(!joined.contains(forbidden), "{forbidden} in {joined}");
    }
    assert_eq!(args.last().map(String::as_str), Some("img:1"));
}

#[test]
fn start_registers_the_seat_and_launches_from_the_given_image() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), Some("img:configured"));
    assert!(!is_seat(root.path(), "alice"));
    let status = lifecycle.start("alice", None).unwrap();
    assert!(status.running && status.seat_registered, "{status:?}");
    assert_eq!(status.container_name, "loom-claude-session-alice");
    assert_eq!(status.image.as_deref(), Some("img:configured"));
    assert_eq!((status.runtime, status.containment), ("claude", "claude-session"));
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].2, home_dir(root.path(), "alice"));
    assert!(home_dir(root.path(), "alice").is_dir());
    assert!(is_seat(root.path(), "alice"));
    // The marker sits beside the mounted home, not inside it.
    assert!(!home_dir(root.path(), "alice")
        .join(".session-managed.json")
        .exists());
}

#[test]
fn start_defaults_to_the_stock_session_image() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    assert_eq!(lifecycle.runner.creates.lock().unwrap()[0].1, DEFAULT_SESSION_IMAGE);
}

#[test]
fn two_seats_get_two_containers_with_disjoint_homes() {
    let (workspace, root) = fixture(&["alice", "bob"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    lifecycle.start("bob", None).unwrap();
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 2);
    assert_ne!(creates[0].0, creates[1].0);
    assert_ne!(creates[0].2, creates[1].2);
}

#[test]
fn list_reports_every_pool_account_and_which_are_registered_seats() {
    let (workspace, root) = fixture(&["alice", "bob"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    let listed = lifecycle.list().unwrap();
    let by_name = |name: &str| listed.iter().find(|seat| seat.name == name).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(by_name("alice").seat_registered && by_name("alice").running);
    assert!(by_name("alice").image.is_some());
    assert!(!by_name("bob").seat_registered && by_name("bob").container_id.is_none());
    // Listing is read-only: it must not have created or started anything.
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
}

#[test]
fn start_rejects_an_account_that_is_not_in_the_pool() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    let error = lifecycle.start("mallory", None).unwrap_err().to_string();
    assert!(error.contains("not in the token pool"), "{error}");
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert!(!root.path().join("mallory").exists());
}

#[test]
#[serial_test::serial]
fn seat_secrets_cannot_overlap_the_claude_home() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    let keys = home_dir(root.path(), "alice").join("secrets");
    let _guard = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, keys);
    assert!(lifecycle.start("alice", None).is_err());
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    for running in [false, true] {
        lifecycle
            .runner
            .seed(&container_name("alice"), running, workspace.path());
        assert!(lifecycle.start("alice", None).is_err());
    }
    assert!(lifecycle.runner.starts.lock().unwrap().is_empty());
}

#[test]
fn restart_of_a_running_seat_is_idempotent() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    lifecycle.start("alice", None).unwrap();
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
    assert!(lifecycle.runner.starts.lock().unwrap().is_empty());
}

#[test]
fn a_stopped_seat_is_resumed_not_recreated() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle
        .runner
        .seed("loom-claude-session-alice", false, workspace.path());
    let status = lifecycle.start("alice", None).unwrap();
    assert!(status.running, "{status:?}");
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert_eq!(lifecycle.runner.starts.lock().unwrap().len(), 1);
}

#[test]
fn a_different_workspace_than_the_running_seat_is_refused() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle
        .runner
        .seed("loom-claude-session-alice", true, Path::new("/elsewhere"));
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("/elsewhere"), "{error}");
}

#[test]
fn a_crash_looping_seat_is_never_reused() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    // Docker reports `Running=true, Restarting=true` while it backs off a
    // crashed container, and a runner is free to surface that pair as-is.
    let mut containers = lifecycle.runner.containers.lock().unwrap();
    let state = containers.get_mut("loom-claude-session-alice").unwrap();
    state.running = true;
    state.restarting = true;
    drop(containers);
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("restarting"), "{error}");
    assert!(error.contains("--provider claude --force"), "{error}");
    assert!(lifecycle.runner.starts.lock().unwrap().is_empty());
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
}

#[test]
fn stop_refuses_an_in_flight_exec_unless_forced_and_keeps_the_seat_registered() {
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    *lifecycle.runner.busy.lock().unwrap() = true;
    let error = lifecycle.stop("alice", false).unwrap_err().to_string();
    assert!(error.contains("in-flight"), "{error}");
    assert!(lifecycle.runner.stops.lock().unwrap().is_empty());
    let status = lifecycle.stop("alice", true).unwrap();
    assert!(!status.running && status.container_id.is_none(), "{status:?}");
    assert!(status.seat_registered && home_dir(root.path(), "alice").is_dir());
}

#[test]
fn a_runner_without_seat_support_refuses_rather_than_building_a_codex_container() {
    struct Plain;
    impl session_image::BundleProbe for Plain {}
    impl ContainerRunner for Plain {
        fn inspect(&self, _: &str) -> Result<Option<ContainerState>> {
            Ok(None)
        }
        fn create(
            &self,
            _: &str,
            _: &str,
            _: &Path,
            _: &Path,
            _: &Path,
            _: &[ExtraMount],
        ) -> Result<()> {
            Ok(())
        }
        fn start_existing(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn has_active_exec(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
        fn stop_and_remove(&self, _: &str, _: Duration) -> Result<()> {
            Ok(())
        }
        fn attach_interactive(&self, _: &str, _: &str) -> Result<i32> {
            Ok(0)
        }
        fn exec_capture(
            &self,
            _: &str,
            _: &[&str],
            _: Duration,
        ) -> Result<super::super::session_lifecycle::ExecOutput> {
            bail!("unused")
        }
        fn window_exists(&self, _: &str, _: &str, _: &str) -> Result<bool> {
            Ok(false)
        }
        fn new_window(&self, _: &str, _: &str, _: &str, _: &Path, _: &[&str]) -> Result<()> {
            Ok(())
        }
        fn select_window(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }
    let (workspace, root) = fixture(&["alice"]);
    let lifecycle = ClaudeSeatLifecycle::new(workspace.path(), root.path(), Plain, None);
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("cannot create a Claude seat"), "{error}");
    assert!(!is_seat(root.path(), "alice"), "a failed create must not register the seat");
}

#[cfg(unix)]
#[test]
fn a_symlinked_home_directory_is_refused_before_any_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let (workspace, seats) = fixture(&["alice", "bob"]);
    // Another seat's home, world-readable, aliased as alice's own.
    let other = home_dir(seats.path(), "bob");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(seat_dir(seats.path(), "alice")).unwrap();
    std::os::unix::fs::symlink(&other, home_dir(seats.path(), "alice")).unwrap();
    let lifecycle = lifecycle(workspace.path(), seats.path(), None);
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("symlink"), "{error}");
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert!(!is_seat(seats.path(), "alice"));
    // `set_permissions` follows symlinks: the aliased directory keeps its mode.
    let mode = std::fs::metadata(&other).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
}

#[cfg(unix)]
#[test]
fn a_symlinked_seat_directory_is_refused_before_any_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let (workspace, seats) = fixture(&["alice"]);
    // A world-readable directory aliased as alice's own seat directory, one
    // level above the state directory the mount check would refuse.
    let other = tempfile::tempdir().unwrap();
    std::fs::set_permissions(other.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(other.path(), seat_dir(seats.path(), "alice")).unwrap();
    let lifecycle = lifecycle(workspace.path(), seats.path(), None);
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("symlink"), "{error}");
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert!(!is_seat(seats.path(), "alice"));
    let mode = std::fs::metadata(other.path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
}

#[test]
#[serial_test::serial]
fn a_mount_over_the_effective_legacy_pool_is_refused() {
    // A populated pool in a workspace outside Git is the effective pool, so
    // a mount of that workspace would expose every account's credential.
    let (workspace, seats) = fixture(&["alpha", "beta"]);
    let home = home_dir(seats.path(), "alpha");
    std::fs::create_dir_all(&home).unwrap();
    let ws = workspace.path();
    let unrelated = tempfile::tempdir().unwrap();
    assert!(check_mount_sources(&home, ws, [unrelated.path()].into_iter()).is_ok());
    let err = check_mount_sources(&home, ws, [ws].into_iter()).unwrap_err();
    assert!(err.to_string().contains("token pool"), "{err}");
    let inner = ws.join(".loom");
    assert!(check_mount_sources(&home, ws, [inner.as_path()].into_iter()).is_err());
}

#[test]
#[serial_test::serial]
fn a_mount_over_an_existing_api_key_pool_is_refused() {
    let (workspace, seats) = fixture(&["alpha", "beta"]);
    let home = home_dir(seats.path(), "alpha");
    std::fs::create_dir_all(&home).unwrap();
    let ws = workspace.path();
    let unrelated = tempfile::tempdir().unwrap();
    std::env::set_var(
        crate::api_keys_pool::paths::SHARED_API_KEYS_DIR_ENV,
        unrelated.path().join("api-keys"),
    );
    // An API-key pool that does not exist holds no credential and shields nothing.
    let absent = check_mount_sources(&home, ws, [unrelated.path()].into_iter());
    std::fs::create_dir_all(unrelated.path().join("api-keys")).unwrap();
    let existing = check_mount_sources(&home, ws, [unrelated.path()].into_iter());
    std::env::remove_var(crate::api_keys_pool::paths::SHARED_API_KEYS_DIR_ENV);
    assert!(absent.is_ok(), "an absent API-key pool must not shield: {absent:?}");
    let err = existing.unwrap_err();
    assert!(err.to_string().contains("refusing Claude seat mount"), "{err:#}");
}

#[test]
fn claude_seat_run_args_preserve_exact_order_and_extra_mounts() {
    let without_extra = claude_seat_run_args(
        "loom-claude-session-alice",
        "img:1",
        Path::new("/seats/alice/home"),
        Path::new("/ws"),
        &[PathBuf::from("/ws/repo"), PathBuf::from("/ws/other")],
        &[PathBuf::from("/ws/repo/.loom/gh-config")],
        &[],
        Some("2048m"),
    );
    assert_eq!(
        without_extra,
        vec![
            "run",
            "-d",
            "--name",
            "loom-claude-session-alice",
            "--restart",
            "unless-stopped",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "2048m",
            "--memory-swap",
            "2048m",
            "-v",
            "/seats/alice/home:/home/loom/.claude",
            "-e",
            "CLAUDE_CONFIG_DIR=/home/loom/.claude",
            "-v",
            "/ws/repo:/ws/repo",
            "-v",
            "/ws/other:/ws/other",
            "-v",
            "/ws/repo/.loom/gh-config:/ws/repo/.loom/gh-config:ro",
            "--label",
            "loom.workspace=/ws",
            "--label",
            "loom.session-posture=container-boundary-v1",
            "--label",
            "loom.session-runtime=claude",
            "--label",
            "loom.containment=claude-session",
            "img:1",
        ]
    );

    let extra = vec![
        ExtraMount {
            host: PathBuf::from("/opt/pdk"),
            container: PathBuf::from("/opt/pdk"),
        },
        ExtraMount {
            host: PathBuf::from("/data/models"),
            container: PathBuf::from("/srv/models"),
        },
    ];
    let with_extra = claude_seat_run_args(
        "loom-claude-session-alice",
        "img:1",
        Path::new("/seats/alice/home"),
        Path::new("/ws"),
        &[PathBuf::from("/ws/repo")],
        &[PathBuf::from("/ws/repo/.loom/gh-config")],
        &extra,
        Some("2048m"),
    );
    let expected_extra_label =
        format!("loom.extra-mounts={}", session_image::extra_mounts_label_json(&extra));
    assert_eq!(
        with_extra,
        vec![
            "run",
            "-d",
            "--name",
            "loom-claude-session-alice",
            "--restart",
            "unless-stopped",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "2048m",
            "--memory-swap",
            "2048m",
            "-v",
            "/seats/alice/home:/home/loom/.claude",
            "-e",
            "CLAUDE_CONFIG_DIR=/home/loom/.claude",
            "-v",
            "/ws/repo:/ws/repo",
            "-v",
            "/ws/repo/.loom/gh-config:/ws/repo/.loom/gh-config:ro",
            "--mount",
            "type=bind,src=/opt/pdk,dst=/opt/pdk,readonly",
            "--mount",
            "type=bind,src=/data/models,dst=/srv/models,readonly",
            "--label",
            "loom.workspace=/ws",
            "--label",
            "loom.session-posture=container-boundary-v1",
            "--label",
            "loom.session-runtime=claude",
            "--label",
            "loom.containment=claude-session",
            "--label",
            expected_extra_label.as_str(),
            "img:1",
        ]
    );
}

#[test]
#[serial_test::serial]
fn docker_create_seat_checks_mount_sources_before_launching_docker() {
    let (workspace_with_pool, seats) = fixture(&["alpha"]);
    std::fs::create_dir_all(workspace_with_pool.path().join(".git")).unwrap();
    let home = home_dir(seats.path(), "alpha");
    std::fs::create_dir_all(&home).unwrap();

    // Workspace root overlapping the populated legacy pool is refused before
    // `docker` is resolved or executed.
    let err = docker_create_seat(
        "loom-claude-session-alpha",
        "img:1",
        &home,
        workspace_with_pool.path(),
        workspace_with_pool.path(),
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("token pool"), "{err}");

    // Resolved credential directory overlapping seat state is also refused
    // before `docker` is resolved or executed.
    let clean_repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(clean_repo.path().join(".git")).unwrap();
    let daemon_in_seats = seats.path().join("daemon");
    std::fs::create_dir_all(daemon_in_seats.join(".loom/gh-config")).unwrap();
    let err = docker_create_seat(
        "loom-claude-session-alpha",
        "img:1",
        &home,
        clean_repo.path(),
        &daemon_in_seats,
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("seat state"), "{err}");
}

#[test]
fn start_verifies_configured_override_image_before_creating_and_skips_mismatch() {
    let override_image = format!("ghcr.io/example/session@sha256:{}", "a".repeat(64));
    let extra = vec![ExtraMount {
        host: PathBuf::from("/opt/pdk"),
        container: PathBuf::from("/opt/pdk"),
    }];
    let config = SessionImageConfig {
        image: Some(override_image.clone()),
        extra_mounts: extra.clone(),
        object_mirrors: false,
    };

    // 1. Matching configured override with a failing bundle probe prevents
    //    container creation and leaves the seat unregistered.
    let (workspace, root) = fixture(&["alice"]);
    let failing = ClaudeSeatLifecycle::new(
        workspace.path(),
        root.path(),
        FakeRunner::default(),
        Some(override_image.clone()),
    )
    .with_session_config(Some(config.clone()));
    let err = failing.start("alice", None).unwrap_err();
    assert!(err.to_string().contains("configured override image"), "{err:#}");
    assert_eq!(*failing.runner.probed_images.lock().unwrap(), vec![override_image.clone()]);
    assert!(failing.runner.creates.lock().unwrap().is_empty());
    assert!(!is_seat(root.path(), "alice"));

    // 2. Matching configured override with an intact bundle verifies and creates
    //    with the configured extra mounts.
    let (workspace, root) = fixture(&["alice"]);
    let runner = FakeRunner::default();
    *runner.probe_output.lock().unwrap() =
        Some(super::super::session_image::tests::intact_probe_output());
    let verified = ClaudeSeatLifecycle::new(
        workspace.path(),
        root.path(),
        runner,
        Some(override_image.clone()),
    )
    .with_session_config(Some(config.clone()));
    verified.start("alice", None).unwrap();
    assert_eq!(*verified.runner.probed_images.lock().unwrap(), vec![override_image]);
    assert_eq!(verified.runner.creates.lock().unwrap().len(), 1);
    assert_eq!(*verified.runner.extra_mounts.lock().unwrap(), vec![extra.clone()]);

    // 3. Explicit `--image` differing from the configured override skips the
    //    bundle check while still carrying `extra_mounts`.
    let (workspace, root) = fixture(&["alice"]);
    let explicit = ClaudeSeatLifecycle::new(
        workspace.path(),
        root.path(),
        FakeRunner::default(),
        Some("img:explicit".into()),
    )
    .with_session_config(Some(config));
    explicit.start("alice", None).unwrap();
    assert!(explicit.runner.probed_images.lock().unwrap().is_empty());
    assert_eq!(explicit.runner.creates.lock().unwrap()[0].1, "img:explicit");
    assert_eq!(*explicit.runner.extra_mounts.lock().unwrap(), vec![extra]);

    // 4. Absent configured image skips the bundle check.
    let (workspace, root) = fixture(&["alice"]);
    let unconfigured =
        ClaudeSeatLifecycle::new(workspace.path(), root.path(), FakeRunner::default(), None)
            .with_session_config(Some(SessionImageConfig::default()));
    unconfigured.start("alice", None).unwrap();
    assert!(unconfigured.runner.probed_images.lock().unwrap().is_empty());
    assert_eq!(unconfigured.runner.creates.lock().unwrap().len(), 1);
}

/// #17963: where a Claude launch runs, by `spawn-claude.sh`'s own transport
/// choice — the host, an adopted account's seat, or the ephemeral container.
#[test]
#[serial_test::serial]
fn launch_environment_follows_the_adapters_transport() {
    use crate::capability::LaunchEnvironment;
    let root = tempfile::tempdir().unwrap();
    let adapter = root.path().join("spawn-claude.sh");
    std::fs::write(&adapter, "#!/bin/sh\n").unwrap();
    let _env = crate::env_test_support::EnvGuard::clear(&[
        "LOOM_CLAUDE_SEAT_ROOT",
        "LOOM_SPAWN_CONTAINERIZED",
    ])
    .and_set("LOOM_CLAUDE_SEAT_ROOT", Some(root.path().join("seats").as_os_str()));
    // No seats registered, containment off: the host, with or without an account.
    assert_eq!(launch_environment(root.path(), &adapter, None), LaunchEnvironment::Host);
    assert_eq!(launch_environment(root.path(), &adapter, Some("any")), LaunchEnvironment::Host);
    // `runtimes.containment.enabled` puts every launch in the ephemeral container.
    std::fs::create_dir_all(root.path().join(".loom")).unwrap();
    std::fs::write(
        root.path().join(".loom/config.json"),
        r#"{"runtimes":{"containment":{"enabled":true}}}"#,
    )
    .unwrap();
    assert_eq!(launch_environment(root.path(), &adapter, Some("any")), LaunchEnvironment::Seat);
    std::fs::write(root.path().join(".loom/config.json"), "{}").unwrap();
    // One adopted account: its own launch enters the seat, another's stays on
    // the host, and with no account named yet the placement is undecided.
    let seat = root.path().join("seats/adopted");
    std::fs::create_dir_all(&seat).unwrap();
    std::fs::write(seat.join(super::super::session_lifecycle::SESSION_MARKER_FILE), "{}").unwrap();
    assert!(has_seats(&root.path().join("seats")));
    assert_eq!(
        launch_environment(root.path(), &adapter, Some("adopted")),
        LaunchEnvironment::Seat
    );
    assert_eq!(
        launch_environment(root.path(), &adapter, Some("plain")),
        LaunchEnvironment::Host
    );
    assert_eq!(launch_environment(root.path(), &adapter, None), LaunchEnvironment::Unresolved);
    // A daemon that is itself containerized launches nothing on the host.
    std::env::set_var("LOOM_SPAWN_CONTAINERIZED", "1");
    assert_eq!(
        launch_environment(root.path(), &adapter, Some("plain")),
        LaunchEnvironment::Seat
    );
}
