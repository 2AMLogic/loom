use super::super::session_lifecycle::ContainerState;
use super::*;
use anyhow::bail;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// One `create_opencode_seat` the fake runner received.
struct Created {
    container: String,
    image: String,
    data: PathBuf,
    config: PathBuf,
    workspace: PathBuf,
}

#[derive(Default)]
struct FakeRunner {
    containers: Mutex<HashMap<String, ContainerState>>,
    busy: Mutex<bool>,
    /// What each create received.
    creates: Mutex<Vec<Created>>,
    extra_mounts: Mutex<Vec<Vec<ExtraMount>>>,
    probe_output: Mutex<Option<String>>,
    probed_images: Mutex<Vec<String>>,
    /// What `opencode --version` prints in a probed image; `Err` text when
    /// the image carries no runnable CLI. `None` is a guarded `1.19.6`.
    cli: Mutex<Option<Result<String, String>>>,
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
                started_at: Some("2026-11-30T00:00:00Z".into()),
                image: Some("img:seeded".into()),
                workspace: Some(workspace.to_path_buf()),
                extra_mounts: Vec::new(),
            },
        );
    }

    fn with_cli(self, cli: Result<&str, &str>) -> Self {
        *self.cli.lock().unwrap() = Some(cli.map(str::to_string).map_err(str::to_string));
        self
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
        bail!("an OpenCode seat must never take the Codex create path")
    }
    fn create_claude_seat(
        &self,
        _: &str,
        _: &str,
        _: &Path,
        _: &Path,
        _: &Path,
        _: &[ExtraMount],
    ) -> Result<()> {
        bail!("an OpenCode seat must never take the Claude create path")
    }
    fn create_opencode_seat(
        &self,
        container: &str,
        image: &str,
        homes: SeatHomes<'_>,
        workspace: &Path,
        _daemon_root: &Path,
        extra_mounts: &[ExtraMount],
    ) -> Result<()> {
        self.extra_mounts
            .lock()
            .unwrap()
            .push(extra_mounts.to_vec());
        self.creates.lock().unwrap().push(Created {
            container: container.into(),
            image: image.into(),
            data: homes.data.into(),
            config: homes.config.into(),
            workspace: workspace.into(),
        });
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
    fn probe_opencode_version(&self, image: &str) -> Result<String> {
        self.probed_images.lock().unwrap().push(image.to_string());
        self.cli
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Ok("1.19.6\n".into()))
            .map_err(|stderr| anyhow!("docker run {image} (opencode --version) failed: {stderr}"))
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

/// An OpenCode seat needs no pool: only a seat-state root.
fn fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    (tempfile::tempdir().unwrap(), tempfile::TempDir::new().unwrap())
}

fn lifecycle(
    workspace: &Path,
    root: &Path,
    image: Option<&str>,
) -> OpenCodeSeatLifecycle<FakeRunner> {
    OpenCodeSeatLifecycle::new(
        workspace,
        root,
        FakeRunner::default().with_cli(Ok("1.19.6\n")),
        image.map(str::to_string),
    )
}

#[test]
fn container_name_is_the_opencode_session_convention() {
    assert_eq!(container_name("alice"), "loom-opencode-session-alice");
}

#[test]
fn two_seats_have_disjoint_data_and_config_directories() {
    let root = Path::new("/seats");
    let (a_data, a_config) = (data_dir(root, "alice"), config_dir(root, "alice"));
    let (b_data, b_config) = (data_dir(root, "bob"), config_dir(root, "bob"));
    for a in [&a_data, &a_config] {
        for b in [&b_data, &b_config] {
            assert_ne!(a, b);
            assert!(!a.starts_with(b) && !b.starts_with(a));
        }
    }
    // Neither mount is the seat directory itself: the adoption marker sits
    // beside them, outside both mounts.
    assert_eq!(a_data.parent(), Some(seat_dir(root, "alice").as_path()));
    assert_eq!(a_config.parent(), Some(seat_dir(root, "alice").as_path()));
    assert_ne!(a_data, seat_dir(root, "alice"));
}

#[test]
fn run_args_mount_the_seat_homes_set_xdg_and_never_a_credential() {
    let args = opencode_seat_run_args(
        "loom-opencode-session-alice",
        "img:1",
        SeatHomes {
            data: Path::new("/seats/alice/data"),
            config: Path::new("/seats/alice/config"),
        },
        Path::new("/ws"),
        &[PathBuf::from("/ws/repo")],
        &[PathBuf::from("/ws/repo/.loom/gh-config")],
        &[],
        Some("2048m"),
    );
    let joined = args.join("\n");
    assert!(
        joined.contains("/seats/alice/data:/home/loom/.loom-opencode-seat/data"),
        "{joined}"
    );
    assert!(
        joined.contains("/seats/alice/config:/home/loom/.loom-opencode-seat/config"),
        "{joined}"
    );
    assert!(joined.contains("XDG_DATA_HOME=/home/loom/.loom-opencode-seat/data"), "{joined}");
    assert!(
        joined.contains("XDG_CONFIG_HOME=/home/loom/.loom-opencode-seat/config"),
        "{joined}"
    );
    assert!(joined.contains("OPENCODE_DISABLE_AUTOUPDATE=1"), "{joined}");
    assert!(joined.contains("loom.containment=opencode-session"), "{joined}");
    assert!(joined.contains("loom.session-runtime=opencode"), "{joined}");
    assert!(joined.contains("loom.workspace=/ws"), "{joined}");
    assert!(joined.contains("--cap-drop\nALL"), "{joined}");
    assert!(joined.contains("no-new-privileges"), "{joined}");
    // Issue #16274: the seat is memory-capped, swap denied, like every
    // session container.
    assert!(
        joined.contains("no-new-privileges\n--memory\n2048m\n--memory-swap\n2048m"),
        "{joined}"
    );
    assert!(joined.contains("--restart\nunless-stopped"), "{joined}");
    // No pool, no token, no API key and no socket ever reaches the container
    // at create time: the seat starts empty and is logged into inside.
    for forbidden in [
        "LOOM_NATIVE_AUTH_FILE",
        "auth.json",
        "api-keys",
        ".loom/tokens",
        "OPENCODE_CONFIG_CONTENT",
        "docker.sock",
        "--privileged",
        "LOOM_OPENCODE_SEAT_ACTIVE",
        "LOOM_SPAWN_CONTAINERIZED",
    ] {
        assert!(!joined.contains(forbidden), "{forbidden} in {joined}");
    }
    assert_eq!(args.last().map(String::as_str), Some("img:1"));
}

#[test]
fn run_args_keep_the_exact_order_and_extra_mounts() {
    let extra = ExtraMount {
        host: PathBuf::from("/opt/pdk"),
        container: PathBuf::from("/opt/pdk"),
    };
    let args = opencode_seat_run_args(
        "loom-opencode-session-alice",
        "img:1",
        SeatHomes {
            data: Path::new("/seats/alice/data"),
            config: Path::new("/seats/alice/config"),
        },
        Path::new("/ws"),
        &[PathBuf::from("/ws/repo")],
        &[PathBuf::from("/ws/repo/.loom/gh-config")],
        std::slice::from_ref(&extra),
        Some("2048m"),
    );
    assert_eq!(
        args,
        [
            "run",
            "-d",
            "--name",
            "loom-opencode-session-alice",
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
            "/seats/alice/data:/home/loom/.loom-opencode-seat/data",
            "-v",
            "/seats/alice/config:/home/loom/.loom-opencode-seat/config",
            "-e",
            "XDG_DATA_HOME=/home/loom/.loom-opencode-seat/data",
            "-e",
            "XDG_CONFIG_HOME=/home/loom/.loom-opencode-seat/config",
            "-e",
            "OPENCODE_DISABLE_AUTOUPDATE=1",
            "-v",
            "/ws/repo:/ws/repo",
            "-v",
            "/ws/repo/.loom/gh-config:/ws/repo/.loom/gh-config:ro",
            "--mount",
            "type=bind,src=/opt/pdk,dst=/opt/pdk,readonly",
            "--label",
            "loom.workspace=/ws",
            "--label",
            "loom.session-posture=container-boundary-v1",
            "--label",
            "loom.session-runtime=opencode",
            "--label",
            "loom.containment=opencode-session",
            "--label",
            "loom.extra-mounts=[{\"host\":\"/opt/pdk\",\"container\":\"/opt/pdk\"}]",
            "img:1",
        ]
        .map(String::from)
    );
}

#[test]
fn start_registers_the_seat_and_launches_from_the_given_image() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), Some("img:configured"));
    assert!(!is_seat(root.path(), "alice"));
    let status = lifecycle.start("alice", None).unwrap();
    assert!(status.running && status.seat_registered, "{status:?}");
    assert_eq!(status.container_name, "loom-opencode-session-alice");
    assert_eq!(status.image.as_deref(), Some("img:configured"));
    assert_eq!((status.runtime, status.containment), ("opencode", "opencode-session"));
    assert_eq!(status.data_mount, CONTAINER_DATA_HOME);
    assert_eq!(status.config_mount, CONTAINER_CONFIG_HOME);
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].data, data_dir(root.path(), "alice"));
    assert_eq!(creates[0].config, config_dir(root.path(), "alice"));
    assert_eq!(creates[0].workspace, workspace.path());
    assert!(data_dir(root.path(), "alice").is_dir());
    assert!(config_dir(root.path(), "alice").is_dir());
    assert!(is_seat(root.path(), "alice"));
    // The marker sits beside the mounted directories, not inside either.
    for mounted in [
        data_dir(root.path(), "alice"),
        config_dir(root.path(), "alice"),
    ] {
        assert!(!mounted.join(".session-managed.json").exists());
    }
}

#[test]
fn start_probes_the_image_cli_before_creating_and_defaults_to_the_stock_image() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    assert_eq!(
        lifecycle.runner.creates.lock().unwrap()[0].image.as_str(),
        DEFAULT_SESSION_IMAGE
    );
    assert_eq!(
        lifecycle.runner.probed_images.lock().unwrap().as_slice(),
        [DEFAULT_SESSION_IMAGE],
        "the image is probed exactly once, for its CLI"
    );
}

#[test]
fn an_image_without_the_cli_refuses_the_seat_and_registers_nothing() {
    let (workspace, root) = fixture();
    let lifecycle = OpenCodeSeatLifecycle::new(
        workspace.path(),
        root.path(),
        FakeRunner::default().with_cli(Err("docker: Error response from daemon: failed to create task for container: failed to create shim task: OCI runtime create failed: exec: \"opencode\": executable file not found in $PATH")),
        Some("ghcr.io/2amlogic/loom-worker-session:latest".into()),
    );
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("does not carry a runnable OpenCode CLI"), "{error}");
    assert!(error.contains("accounts.session.image"), "{error}");
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert!(!is_seat(root.path(), "alice"));
    assert!(!root.path().join("alice").exists(), "a refused create allocates no seat state");
}

#[test]
fn an_image_outside_the_guarded_range_refuses_the_seat() {
    for reported in ["2.0.10\n", "opencode v3.0.0\n", "garbage\n", ""] {
        let (workspace, root) = fixture();
        let lifecycle = OpenCodeSeatLifecycle::new(
            workspace.path(),
            root.path(),
            FakeRunner::default().with_cli(Ok(reported)),
            None,
        );
        let error = lifecycle.start("alice", None).unwrap_err().to_string();
        assert!(error.contains("does not carry a guarded OpenCode CLI"), "{reported:?}: {error}");
        assert!(lifecycle.runner.creates.lock().unwrap().is_empty(), "{reported:?}");
    }
}

#[test]
fn two_seats_get_two_containers_with_disjoint_directories() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    lifecycle.start("bob", None).unwrap();
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 2);
    assert_ne!(creates[0].container, creates[1].container);
    assert_ne!(creates[0].data, creates[1].data);
    assert_ne!(creates[0].config, creates[1].config);
}

#[test]
fn list_reports_every_registered_seat_and_nothing_else() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    assert!(lifecycle.list().unwrap().is_empty());
    lifecycle.start("alice", None).unwrap();
    // A directory under the seat root that was never adopted is not a seat.
    std::fs::create_dir_all(root.path().join("bob")).unwrap();
    let listed = lifecycle.list().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].name, "alice");
    assert!(listed[0].seat_registered && listed[0].running);
    assert!(listed[0].image.is_some());
    // Listing is read-only: it must not have created or started anything.
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
}

#[test]
fn start_rejects_a_name_docker_could_not_carry() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    for bad in ["alice@example.com", "../evil", "a/b", "", "."] {
        let error = lifecycle.start(bad, None).unwrap_err().to_string();
        assert!(error.contains("invalid OpenCode seat name"), "{bad:?}: {error}");
        let error = lifecycle.status(bad).unwrap_err().to_string();
        assert!(error.contains("invalid OpenCode seat name"), "{bad:?}: {error}");
    }
    assert!(lifecycle.runner.creates.lock().unwrap().is_empty());
    assert!(!root.path().join("evil").exists());
}

#[test]
#[serial_test::serial]
fn seat_secrets_cannot_overlap_either_opencode_home() {
    for home in [data_dir, config_dir] {
        let (workspace, root) = fixture();
        let lifecycle = lifecycle(workspace.path(), root.path(), None);
        let keys = home(root.path(), "alice").join("secrets");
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
}

#[test]
fn restart_of_a_running_seat_is_idempotent_and_resumes_a_stopped_one() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    lifecycle.start("alice", None).unwrap();
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
    assert!(lifecycle.runner.starts.lock().unwrap().is_empty());
    // A resumed seat was verified at its creation; it is not re-probed.
    let probes = lifecycle.runner.probed_images.lock().unwrap().len();
    lifecycle
        .runner
        .seed("loom-opencode-session-alice", false, workspace.path());
    let status = lifecycle.start("alice", None).unwrap();
    assert!(status.running, "{status:?}");
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
    assert_eq!(lifecycle.runner.starts.lock().unwrap().len(), 1);
    assert_eq!(lifecycle.runner.probed_images.lock().unwrap().len(), probes);
}

#[test]
fn a_crash_looping_seat_is_never_reused() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    lifecycle
        .runner
        .containers
        .lock()
        .unwrap()
        .get_mut("loom-opencode-session-alice")
        .unwrap()
        .restarting = true;
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("restarting"), "{error}");
    assert!(lifecycle.runner.starts.lock().unwrap().is_empty());
}

#[test]
fn a_different_workspace_than_the_running_seat_is_refused() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle
        .runner
        .seed("loom-opencode-session-alice", true, Path::new("/elsewhere"));
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("/elsewhere"), "{error}");
    assert!(error.contains("--provider opencode"), "{error}");
}

#[test]
fn stop_refuses_an_in_flight_exec_unless_forced_and_keeps_the_seat_registered() {
    let (workspace, root) = fixture();
    let lifecycle = lifecycle(workspace.path(), root.path(), None);
    lifecycle.start("alice", None).unwrap();
    *lifecycle.runner.busy.lock().unwrap() = true;
    let error = lifecycle.stop("alice", false).unwrap_err().to_string();
    assert!(error.contains("in-flight"), "{error}");
    assert!(lifecycle.runner.stops.lock().unwrap().is_empty());
    let status = lifecycle.stop("alice", true).unwrap();
    assert!(!status.running && status.container_id.is_none(), "{status:?}");
    assert!(status.seat_registered && data_dir(root.path(), "alice").is_dir());
    assert!(config_dir(root.path(), "alice").is_dir());
}

#[test]
fn a_runner_without_seat_support_refuses_rather_than_building_another_kind_of_container() {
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
    let (workspace, root) = fixture();
    let lifecycle = OpenCodeSeatLifecycle::new(workspace.path(), root.path(), Plain, None);
    let error = lifecycle.start("alice", None).unwrap_err().to_string();
    assert!(error.contains("does not carry a runnable OpenCode CLI"), "{error}");
    assert!(error.contains("cannot probe an image's OpenCode CLI"), "{error}");
    assert!(!is_seat(root.path(), "alice"), "a refused create must not register the seat");
}

fn homes_of(data: &Path) -> SeatHomes<'static> {
    let config: &'static Path =
        Box::leak(data.parent().unwrap().join(CONFIG_SUBDIR).into_boxed_path());
    let data: &'static Path = Box::leak(data.to_path_buf().into_boxed_path());
    SeatHomes { data, config }
}

#[test]
fn list_on_a_host_with_no_seat_root_is_empty() {
    let (workspace, root) = fixture();
    let missing = root.path().join("never-created");
    let lifecycle = OpenCodeSeatLifecycle::new(
        workspace.path(),
        &missing,
        FakeRunner::default().with_cli(Ok("1.19.6\n")),
        None,
    );
    assert!(lifecycle.list().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn a_symlinked_config_directory_is_refused() {
    let (workspace, seats) = fixture();
    let other = seats.path().join("bob").join(CONFIG_SUBDIR);
    std::fs::create_dir_all(&other).unwrap();
    let data = data_dir(seats.path(), "alice");
    std::fs::create_dir_all(&data).unwrap();
    let config = config_dir(seats.path(), "alice");
    std::os::unix::fs::symlink(&other, &config).unwrap();
    let homes = SeatHomes {
        data: &data,
        config: &config,
    };
    let err = check_mount_sources(homes, workspace.path(), std::iter::empty()).unwrap_err();
    assert!(err.to_string().contains("aliases"), "{err}");
    let err = ensure_seat_dirs(seats.path(), "alice").unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_symlinked_seat_directory_is_refused_before_any_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let (_workspace, seats) = fixture();
    // A world-readable directory aliased as alice's own seat directory, one
    // level above the state directories the mount check would refuse.
    let other = tempfile::tempdir().unwrap();
    std::fs::set_permissions(other.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(other.path(), seat_dir(seats.path(), "alice")).unwrap();
    let err = ensure_seat_dirs(seats.path(), "alice").unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
    let mode = std::fs::metadata(other.path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
}

#[test]
#[serial_test::serial]
fn a_mount_over_a_pool_or_the_seat_state_is_refused() {
    let (workspace, seats) = fixture();
    let data = data_dir(seats.path(), "alpha");
    std::fs::create_dir_all(&data).unwrap();
    let ws = workspace.path();
    let unrelated = tempfile::tempdir().unwrap();
    assert!(check_mount_sources(homes_of(&data), ws, [unrelated.path()].into_iter()).is_ok());
    // No pool anywhere: the per-repo fallback path is a phantom, and the
    // workspace itself stays mountable.
    assert!(
        check_mount_sources(homes_of(&data), ws, [ws].into_iter()).is_ok(),
        "a host with no token pool must still mount its workspace"
    );
    // The seat state tree itself: another seat, an ancestor, the seat's own
    // sibling — none may be mounted back in through any other mount.
    let err = check_mount_sources(homes_of(&data), ws, [seats.path()].into_iter()).unwrap_err();
    assert!(err.to_string().contains("overlapping seat state"), "{err}");
    let err =
        check_mount_sources(homes_of(&data), ws, [seats.path().join("beta").as_path()].into_iter())
            .unwrap_err();
    assert!(err.to_string().contains("overlapping seat state"), "{err}");
    // The effective Claude pool inside the mounted workspace.
    let pool = ws.join(".loom").join("tokens");
    std::fs::create_dir_all(&pool).unwrap();
    std::fs::write(pool.join("x.token"), "sk-ant-oat-FAKE").unwrap();
    let err = check_mount_sources(homes_of(&data), ws, [ws].into_iter()).unwrap_err();
    assert!(err.to_string().contains("credential pool"), "{err}");
    // A shared API-key pool is shielded like the Claude one.
    std::env::set_var(
        crate::api_keys_pool::paths::SHARED_API_KEYS_DIR_ENV,
        unrelated.path().join("api-keys"),
    );
    std::fs::create_dir_all(unrelated.path().join("api-keys")).unwrap();
    let err = check_mount_sources(homes_of(&data), ws, [unrelated.path()].into_iter()).unwrap_err();
    std::env::remove_var(crate::api_keys_pool::paths::SHARED_API_KEYS_DIR_ENV);
    assert!(err.to_string().contains("credential pool"), "{err}");
    let inner = ws.join(".loom");
    assert!(check_mount_sources(homes_of(&data), ws, [inner.as_path()].into_iter()).is_err());
}

#[test]
fn the_reserved_names_cover_the_seat_owned_and_host_only_variables() {
    for name in [
        ACTIVE_ENV,
        "LOOM_SPAWN_CONTAINERIZED",
        SEAT_ROOT_ENV,
        "LOOM_NATIVE_AUTH_FILE",
        "XDG_DATA_HOME",
        "HOME",
    ] {
        assert!(is_reserved_env(name), "{name}");
    }
    for name in ["ZAI_API_KEY", "LOOM_MODEL", "LOOM_ROLE", "GH_TOKEN"] {
        assert!(!is_reserved_env(name), "{name}");
    }
}
