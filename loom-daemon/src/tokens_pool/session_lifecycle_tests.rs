use super::*;
use serial_test::serial;
use std::collections::HashMap;
use std::sync::Mutex;

use super::super::profile_root_env::ProfileRootEnv;

#[derive(Default)]
struct FakeRunner {
    containers: Mutex<HashMap<String, ContainerState>>,
    busy: Mutex<HashMap<String, bool>>,
    creates: Mutex<Vec<(String, String, PathBuf, PathBuf)>>,
    extra_mounts: Mutex<Vec<Vec<ExtraMount>>>,
    probe_output: Mutex<Option<String>>,
    probed_images: Mutex<Vec<String>>,
    /// The `daemon_root` each `create` received (issue #10103).
    daemon_roots: Mutex<Vec<PathBuf>>,
    stops: Mutex<Vec<String>>,
    attaches: Mutex<Vec<(String, String)>>,
    execs: Mutex<Vec<(String, Vec<String>)>>,
    exec_results: Mutex<HashMap<String, ExecOutput>>,
    /// `(container, tmux_session)` -> set of window names, simulating
    /// enough of tmux's window table for `shell`'s create-vs-reuse logic
    /// (issue #7389) without needing a real tmux/docker.
    windows: Mutex<HashMap<(String, String), std::collections::HashSet<String>>>,
    new_windows: Mutex<Vec<NewWindowCall>>,
    selected_windows: Mutex<Vec<(String, String, String)>>,
}

/// `(container, tmux_session, window, cwd, command)` recorded by
/// `FakeRunner::new_window`.
type NewWindowCall = (String, String, String, PathBuf, Vec<String>);

fn exec_ok(output: &str) -> ExecOutput {
    ExecOutput {
        success: true,
        unavailable: false,
        timed_out: false,
        exit_code: Some(0),
        output: output.into(),
    }
}

impl FakeRunner {
    fn set_exec_result(&self, container: &str, result: ExecOutput) {
        self.exec_results
            .lock()
            .unwrap()
            .insert(container.to_string(), result);
    }
}

impl FakeRunner {
    fn seed_running(&self, container: &str) {
        self.seed_running_with_workspace(container, None);
    }

    fn seed_running_with_workspace(&self, container: &str, workspace: Option<PathBuf>) {
        self.containers.lock().unwrap().insert(
            container.to_string(),
            ContainerState {
                id: format!("{container}-id"),
                running: true,
                restarting: false,
                started_at: Some("2026-09-05T00:00:00Z".into()),
                image: Some("ghcr.io/2amlogic/loom-worker-session:test".into()),
                workspace,
                extra_mounts: Vec::new(),
            },
        );
    }

    fn set_busy(&self, container: &str, busy: bool) {
        self.busy
            .lock()
            .unwrap()
            .insert(container.to_string(), busy);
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
        container: &str,
        image: &str,
        codex_home: &Path,
        workspace: &Path,
        daemon_root: &Path,
        extra_mounts: &[ExtraMount],
    ) -> Result<()> {
        let mut roots = self.daemon_roots.lock().unwrap();
        roots.push(daemon_root.to_path_buf());
        self.extra_mounts
            .lock()
            .unwrap()
            .push(extra_mounts.to_vec());
        self.creates.lock().unwrap().push((
            container.to_string(),
            image.to_string(),
            codex_home.to_path_buf(),
            workspace.to_path_buf(),
        ));
        self.seed_running_with_workspace(container, Some(workspace.to_path_buf()));
        Ok(())
    }

    fn start_existing(&self, container: &str) -> Result<()> {
        let mut containers = self.containers.lock().unwrap();
        let state = containers
            .get_mut(container)
            .ok_or_else(|| anyhow!("no such container"))?;
        state.running = true;
        Ok(())
    }

    fn has_active_exec(&self, container: &str) -> Result<bool> {
        Ok(*self.busy.lock().unwrap().get(container).unwrap_or(&false))
    }

    fn stop_and_remove(&self, container: &str, _grace: Duration) -> Result<()> {
        self.stops.lock().unwrap().push(container.to_string());
        self.containers.lock().unwrap().remove(container);
        Ok(())
    }

    fn attach_interactive(&self, container: &str, tmux_session_name: &str) -> Result<i32> {
        self.attaches
            .lock()
            .unwrap()
            .push((container.to_string(), tmux_session_name.to_string()));
        Ok(0)
    }

    fn exec_capture(
        &self,
        container: &str,
        argv: &[&str],
        _timeout: Duration,
    ) -> Result<ExecOutput> {
        self.execs
            .lock()
            .unwrap()
            .push((container.to_string(), argv.iter().map(|arg| (*arg).to_string()).collect()));
        Ok(self
            .exec_results
            .lock()
            .unwrap()
            .get(container)
            .cloned()
            .unwrap_or_else(|| exec_ok("Logged in using ChatGPT")))
    }

    fn window_exists(&self, container: &str, tmux_session: &str, window: &str) -> Result<bool> {
        Ok(self
            .windows
            .lock()
            .unwrap()
            .get(&(container.to_string(), tmux_session.to_string()))
            .is_some_and(|windows| windows.contains(window)))
    }

    fn new_window(
        &self,
        container: &str,
        tmux_session: &str,
        window: &str,
        cwd: &Path,
        command: &[&str],
    ) -> Result<()> {
        self.new_windows.lock().unwrap().push((
            container.to_string(),
            tmux_session.to_string(),
            window.to_string(),
            cwd.to_path_buf(),
            command.iter().map(|arg| (*arg).to_string()).collect(),
        ));
        self.windows
            .lock()
            .unwrap()
            .entry((container.to_string(), tmux_session.to_string()))
            .or_default()
            .insert(window.to_string());
        Ok(())
    }

    fn select_window(&self, container: &str, tmux_session: &str, window: &str) -> Result<()> {
        self.selected_windows.lock().unwrap().push((
            container.to_string(),
            tmux_session.to_string(),
            window.to_string(),
        ));
        Ok(())
    }
}

/// Fresh workspace + profile-root tempdirs, with `LOOM_CODEX_PROFILE_ROOT`
/// redirected at the root for as long as the returned guard lives. The guard
/// holds the crate-wide profile-root lock and restores the prior value on drop,
/// including on panic (issue #9964) — never a bare `set_var`/`remove_var`.
fn setup() -> (tempfile::TempDir, tempfile::TempDir, ProfileRootEnv) {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let env = ProfileRootEnv::set(root.path());
    (workspace, root, env)
}

fn import_account(workspace: &Path, root: &Path, name: &str) {
    import_account_with_email(workspace, root, name, None);
}

fn import_account_with_email(workspace: &Path, root: &Path, name: &str, email: Option<&str>) {
    // `setup()`'s guard owns the redirect; importing must land under `root`.
    assert_eq!(
        std::env::var_os("LOOM_CODEX_PROFILE_ROOT").as_deref(),
        Some(root.as_os_str()),
        "import_account needs setup()'s ProfileRootEnv guard alive"
    );
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("auth.json");
    std::fs::write(&source, "recognizable-fake-secret").unwrap();
    let service = super::super::account_lifecycle::AccountLifecycle::new(
        workspace,
        super::super::account_lifecycle::ProcessCodexRunner,
    )
    .unwrap();
    service.import_with_email(name, &source, email).unwrap();
}

#[test]
#[serial]
fn start_creates_a_fresh_container_and_adopts_the_profile() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle.start("alice").unwrap();
    assert!(status.running);
    assert!(status.session_managed);
    assert_eq!(status.container_name, container_name("alice"));
    assert_eq!(status.mount_path, CONTAINER_CODEX_HOME);
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].0, container_name("alice"));
    assert_eq!(creates[0].1, DEFAULT_SESSION_IMAGE);
    assert!(is_session_managed(&root.path().join("alice")));
}

#[test]
#[serial]
fn host_seat_secrets_are_disjoint_on_create_restart_and_reuse() {
    use crate::env_test_support::EnvGuard;
    use crate::seat_env::{checked_source, DIR_ENV};
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let profile = root.path().join("alice");
    let secrets = profile.join("seat-secrets");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key = secrets.join("claude.key");
    std::fs::write(&key, "fixture").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    checked_source(&secrets, None, &key).unwrap();
    let separate = tempfile::tempdir().unwrap();
    let _dir = EnvGuard::set(DIR_ENV, &secrets);
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let name = container_name("alice");
    for running in [None, Some(false), Some(true)] {
        if let Some(running) = running {
            lifecycle.runner.seed_running(&name);
            lifecycle
                .runner
                .containers
                .lock()
                .unwrap()
                .get_mut(&name)
                .unwrap()
                .running = running;
        }
        let error = lifecycle.start("alice").unwrap_err();
        assert!(error.to_string().contains("protected host path"), "{error:#}");
        assert_eq!(lifecycle.runner.inspect(&name).unwrap().map(|s| s.running), running);
        let _safe = EnvGuard::set(DIR_ENV, separate.path());
        assert!(lifecycle.start("alice").unwrap().running);
    }
    // A control is a separate read-only bind whose symlink target may
    // escape the otherwise disjoint profile.
    let _safe = EnvGuard::set(DIR_ENV, separate.path());
    let control = profile.join(PROFILE_CONTROLS[0]);
    std::fs::remove_file(&control).unwrap();
    let outside = separate.path().join("claude.key");
    std::fs::write(&outside, "fixture").unwrap();
    symlink(outside, control).unwrap();
    assert!(lifecycle.start("alice").is_err());
}

#[test]
#[serial]
fn host_seat_reuse_checks_actual_binds_even_if_configuration_changed() {
    use super::super::session_mount_gate::check_host_binds;
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let secrets = root.path().join("keys");
    std::fs::create_dir(&secrets).unwrap();
    let _dir = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, &secrets);
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&secrets, &alias).unwrap();
    for source in [root.path(), &alias, &alias.join("claude.key")] {
        let mounts = json!([{"Type":"bind","Source":source,"Destination":"/data","RW":false}]);
        assert!(check_host_binds(&mounts).is_err());
    }
    assert!(check_host_binds(&json!([{"Type":"bind"}])).is_err());
    check_host_binds(&json!([{"Type":"bind","Source":root.path().join("keys-other")}])).unwrap();
}

#[test]
#[serial]
fn start_is_idempotent_when_already_running() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    lifecycle.start("alice").unwrap();
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
}

#[test]
#[serial]
fn start_resumes_a_stopped_but_present_container() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    lifecycle.stop("alice", false).unwrap();
    // stop_and_remove in the fake fully removes the entry (mirrors a
    // real `docker rm`), so a subsequent `start` must go through
    // `create` again, not `start_existing` — both paths converge on the
    // same observable "running" outcome either way.
    let status = lifecycle.start("alice").unwrap();
    assert!(status.running);
}

/// #14500: an operator `accounts session start` is a state change the seat's
/// sandbox hold (`sandbox_seat_hold`, #14455) cannot outlive. A session the
/// operator just (re)started may well run commands, so the seat is drawable
/// again at once instead of idling until the hold aged out — on each start
/// path an operator takes: a fresh `create`, and the idempotent reuse of a
/// session that is already running.
#[test]
#[serial]
fn start_releases_the_seats_sandbox_hold() {
    use super::super::health::inventory_health_snapshot;
    use super::super::sandbox_seat_hold::hold_seat;
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let inventory = inventory(workspace.path());
    let id = crate::tokens_pool::AccountId {
        provider: AccountProvider::Codex,
        name: "alice".into(),
    };
    let now = crate::script_helpers::now_epoch_secs();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    for reuse in [false, true] {
        assert!(hold_seat(workspace.path(), &id, 600, now).unwrap());
        assert!(!inventory_health_snapshot(workspace.path(), &inventory, now)
            .unwrap()
            .is_empty());
        if reuse {
            lifecycle.runner.seed_running(&container_name("alice"));
        }
        assert!(lifecycle.start("alice").unwrap().running);
        assert!(
            inventory_health_snapshot(workspace.path(), &inventory, now)
                .unwrap()
                .is_empty(),
            "an operator start must release the seat's sandbox hold"
        );
    }
}

/// The session reconciler's start is not an operator's decision (#10453): a
/// container it brings back on its own says nothing about the seat's sandbox,
/// so the hold stays and ages out as designed (#14500).
#[test]
#[serial]
fn the_reconcilers_start_leaves_the_seats_sandbox_hold_alone() {
    use super::super::health::inventory_health_snapshot;
    use super::super::sandbox_seat_hold::hold_seat;
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let inventory = inventory(workspace.path());
    let id = crate::tokens_pool::AccountId {
        provider: AccountProvider::Codex,
        name: "alice".into(),
    };
    let now = crate::script_helpers::now_epoch_secs();
    assert!(hold_seat(workspace.path(), &id, 600, now).unwrap());
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    assert!(
        lifecycle
            .start_unless_held("alice", None, &|| false, UndoLock::Take(None))
            .unwrap()
            .running
    );
    assert!(!inventory_health_snapshot(workspace.path(), &inventory, now)
        .unwrap()
        .is_empty());
}

#[test]
#[serial]
fn stop_refuses_when_an_exec_is_in_flight_unless_forced() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    let container = container_name("alice");
    lifecycle.runner.set_busy(&container, true);

    let error = lifecycle.stop("alice", false).unwrap_err().to_string();
    assert!(error.contains("in-flight"));
    assert!(error.contains("--force"));
    assert!(lifecycle.status("alice").unwrap().running);

    let status = lifecycle.stop("alice", true).unwrap();
    assert!(!status.running);
    assert_eq!(lifecycle.runner.stops.lock().unwrap().len(), 1);
}

#[test]
#[serial]
fn stop_is_idempotent_when_already_stopped() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle.stop("alice", false).unwrap();
    assert!(!status.running);
    assert!(lifecycle.runner.stops.lock().unwrap().is_empty());
}

#[test]
#[serial]
fn status_reports_not_running_for_an_account_never_started() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle.status("alice").unwrap();
    assert!(!status.running);
    assert!(status.container_id.is_none());
    assert!(!status.session_managed);
    assert!(status.workspace.is_none());
}

#[test]
#[serial]
fn status_reports_no_workspace_for_a_container_created_before_the_label_existed() {
    // A container `seed_running` without a workspace models a real
    // pre-#7389 session container -- `inspect` finds no `loom.workspace`
    // label, and `status` must report `None`, not synthesize one.
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.runner.seed_running(&container_name("alice"));
    let status = lifecycle.status("alice").unwrap();
    assert!(status.running);
    assert!(status.workspace.is_none());
}

#[test]
#[serial]
fn status_and_start_reject_an_unknown_account() {
    let (workspace, _root, _env) = setup();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    assert!(lifecycle.status("ghost").is_err());
    assert!(lifecycle.start("ghost").is_err());
    assert!(lifecycle.stop("ghost", false).is_err());
    assert!(lifecycle.attach("ghost").is_err());
}

#[test]
#[serial]
fn attach_refuses_when_not_running() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let error = lifecycle.attach("alice").unwrap_err().to_string();
    assert!(error.contains("not running"));
}

#[test]
#[serial]
fn attach_execs_tmux_against_the_running_container() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    let code = lifecycle.attach("alice").unwrap();
    assert_eq!(code, 0);
    let attaches = lifecycle.runner.attaches.lock().unwrap();
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0].0, container_name("alice"));
    assert_eq!(attaches[0].1, DEFAULT_TMUX_SESSION_NAME);
}

// ---- workspace mount (#7389) -------------------------------------------

#[test]
#[serial]
fn start_mounts_the_requested_workspace_and_status_reports_it() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle
        .start_with_workspace("alice", Some(repo.path()))
        .unwrap();
    assert_eq!(status.workspace.as_deref(), Some(repo.path()));
    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].3, repo.path());

    // `status` on its own (no workspace argument -- it never takes one)
    // reports the same mounted workspace back.
    drop(creates);
    let status = lifecycle.status("alice").unwrap();
    assert_eq!(status.workspace.as_deref(), Some(repo.path()));
}

#[test]
#[serial]
fn start_without_a_workspace_defaults_to_the_lifecycles_own_workspace() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle.start("alice").unwrap();
    assert_eq!(status.workspace.as_deref(), Some(workspace.path()));
}

#[test]
#[serial]
fn starting_a_running_session_against_a_different_workspace_fails_naming_the_current_one() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let first_repo = tempfile::tempdir().unwrap();
    let second_repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle
        .start_with_workspace("alice", Some(first_repo.path()))
        .unwrap();

    let error = lifecycle
        .start_with_workspace("alice", Some(second_repo.path()))
        .unwrap_err()
        .to_string();
    assert!(error.contains(&first_repo.path().display().to_string()), "{error}");
    assert!(error.contains(&second_repo.path().display().to_string()), "{error}");
    // This is the workspace-mismatch message, not the exec-in-flight one.
    assert!(!error.contains("in-flight"));
    // Only the original `create` happened -- the mismatch is rejected
    // before any second `docker run`/`docker start`.
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
}

#[test]
#[serial]
fn restarting_a_stopped_session_against_a_different_workspace_also_fails() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let first_repo = tempfile::tempdir().unwrap();
    let second_repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle
        .start_with_workspace("alice", Some(first_repo.path()))
        .unwrap();
    // Stop the container's own `running` flag without removing it, so
    // the next `start` takes the `start_existing` branch, not `create`.
    lifecycle
        .runner
        .containers
        .lock()
        .unwrap()
        .get_mut(&container_name("alice"))
        .unwrap()
        .running = false;

    let error = lifecycle
        .start_with_workspace("alice", Some(second_repo.path()))
        .unwrap_err()
        .to_string();
    assert!(error.contains(&first_repo.path().display().to_string()), "{error}");
}

#[test]
#[serial]
fn restarting_the_same_workspace_succeeds() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle
        .start_with_workspace("alice", Some(repo.path()))
        .unwrap();
    // Re-running `start` against the identical workspace is the
    // ordinary idempotent path, not a mismatch.
    let status = lifecycle
        .start_with_workspace("alice", Some(repo.path()))
        .unwrap();
    assert!(status.running);
    assert_eq!(status.workspace.as_deref(), Some(repo.path()));
}

// ---- email -> short-name resolution (#7389) ----------------------------

#[test]
#[serial]
fn session_lifecycle_resolves_an_account_by_registered_email() {
    let (workspace, root, _env) = setup();
    import_account_with_email(
        workspace.path(),
        root.path(),
        "agent-1",
        Some("agent-1@example.com"),
    );
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let status = lifecycle.start("agent-1@example.com").unwrap();
    // The resolved identity -- and therefore the container name -- is
    // always the short profile name, never the raw email.
    assert_eq!(status.name, "agent-1");
    assert_eq!(status.container_name, container_name("agent-1"));
    assert!(!status.container_name.contains('@'));
}

#[test]
#[serial]
fn an_unregistered_email_is_rejected_with_a_clear_error() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    let error = lifecycle
        .start("nobody@example.com")
        .unwrap_err()
        .to_string();
    assert!(error.contains("does not exist"), "{error}");
}

// ---- shell: start-if-absent, run Codex, attach (#7389) -----------------

#[test]
#[serial]
fn shell_starts_an_absent_session_and_launches_codex_in_a_new_window() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);

    let code = lifecycle.shell("alice", Some(repo.path()), &[]).unwrap();
    assert_eq!(code, 0);

    // The container was started (not pre-existing).
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);

    let new_windows = lifecycle.runner.new_windows.lock().unwrap();
    assert_eq!(new_windows.len(), 1);
    assert_eq!(new_windows[0].0, container_name("alice"));
    assert_eq!(new_windows[0].1, DEFAULT_TMUX_SESSION_NAME);
    assert_eq!(new_windows[0].2, CODEX_WINDOW_NAME);
    assert_eq!(new_windows[0].3, repo.path());
    // Default args: `codex --yolo` (the operator's own bare-metal
    // invocation), since no explicit codex_args were passed.
    assert_eq!(new_windows[0].4, vec!["codex".to_string(), "--yolo".to_string()]);
    drop(new_windows);

    let selected = lifecycle.runner.selected_windows.lock().unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].2, CODEX_WINDOW_NAME);
    drop(selected);

    let attaches = lifecycle.runner.attaches.lock().unwrap();
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0].0, container_name("alice"));
}

#[test]
#[serial]
fn shell_passes_through_explicit_codex_args_instead_of_the_default() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);

    let args = vec!["--dangerously-bypass-approvals-and-sandbox".to_string()];
    lifecycle.shell("alice", Some(repo.path()), &args).unwrap();

    let new_windows = lifecycle.runner.new_windows.lock().unwrap();
    assert_eq!(
        new_windows[0].4,
        vec![
            "codex".to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string()
        ]
    );
}

#[test]
#[serial]
fn shell_reattaches_to_an_existing_codex_window_without_stacking_a_second_process() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);

    lifecycle.shell("alice", Some(repo.path()), &[]).unwrap();
    assert_eq!(lifecycle.runner.new_windows.lock().unwrap().len(), 1);

    // Detach (simulated by simply returning from the first `shell` call)
    // and run `shell` again against the same account/workspace.
    let code = lifecycle.shell("alice", Some(repo.path()), &[]).unwrap();
    assert_eq!(code, 0);

    // No second `docker run` (container reused) and no second
    // `new-window` call -- only a re-select + re-attach.
    assert_eq!(lifecycle.runner.creates.lock().unwrap().len(), 1);
    assert_eq!(lifecycle.runner.new_windows.lock().unwrap().len(), 1);
    assert_eq!(lifecycle.runner.selected_windows.lock().unwrap().len(), 2);
    assert_eq!(lifecycle.runner.attaches.lock().unwrap().len(), 2);
}

#[test]
#[serial]
fn shell_resolves_the_account_by_email_before_any_container_call() {
    let (workspace, root, _env) = setup();
    import_account_with_email(
        workspace.path(),
        root.path(),
        "agent-1",
        Some("agent-1@example.com"),
    );
    let repo = tempfile::tempdir().unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);

    lifecycle
        .shell("agent-1@example.com", Some(repo.path()), &[])
        .unwrap();

    let creates = lifecycle.runner.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].0, container_name("agent-1"));
    assert!(!creates[0].0.contains('@'));
}

#[test]
#[serial]
fn adopting_two_accounts_keeps_container_names_and_markers_distinct() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    import_account(workspace.path(), root.path(), "bob");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    assert!(is_session_managed(&root.path().join("alice")));
    assert!(!is_session_managed(&root.path().join("bob")));
}

#[test]
fn container_name_is_namespaced_per_account() {
    assert_eq!(container_name("alice"), "loom-codex-session-alice");
    assert_ne!(container_name("alice"), container_name("bob"));
}

// ---- pure baseline-process classification (issue #6925 acceptance
// criterion: unit tests, not just a manual docker run) -----------------

#[test]
fn baseline_processes_are_recognized() {
    for command in [
        "/usr/bin/tini -- /home/loom/.local/bin/loom-session-entrypoint.sh",
        "sleep infinity",
        "tmux new-session -d -s session",
        "-bash",
    ] {
        assert!(
            ProcessContainerRunner::is_baseline_process(command, "session"),
            "{command:?} should be classified as baseline"
        );
    }
}

#[test]
fn non_baseline_processes_are_flagged_busy() {
    for command in [
        "codex exec do the thing",
        "tmux attach -t session",
        "sh -c echo hi",
    ] {
        assert!(
            !ProcessContainerRunner::is_baseline_process(command, "session"),
            "{command:?} should NOT be classified as baseline"
        );
    }
}

// ---- in-container auth probe (issue #6927) ----------------------------

fn inventory(workspace: &Path) -> Vec<AccountDescriptor> {
    account_inventory(workspace, AccountProvider::Codex).unwrap()
}

fn health_of(workspace: &Path, name: &str) -> Option<super::super::health::AccountHealth> {
    health::account_health(
        workspace,
        &super::super::account_registry::AccountId {
            provider: AccountProvider::Codex,
            name: name.into(),
        },
    )
    .unwrap()
}

#[test]
#[serial]
fn probe_execs_codex_login_status_inside_the_container() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();

    assert_eq!(lifecycle.probe_login("alice").unwrap(), LoginState::LoggedIn);
    let execs = lifecycle.runner.execs.lock().unwrap();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].0, container_name("alice"));
    assert_eq!(execs[0].1, vec!["codex", "login", "status"]);
}

#[test]
#[serial]
fn probe_reports_not_logged_in_from_the_container_output() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    lifecycle
        .runner
        .set_exec_result(&container_name("alice"), exec_ok("Not logged in"));
    assert_eq!(lifecycle.probe_login("alice").unwrap(), LoginState::NotLoggedIn);
}

#[test]
#[serial]
fn probe_reports_session_unavailable_without_a_running_container() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    // Adopted (the ownership rule applies) but never started.
    mark_session_managed(&root.path().join("alice"), &container_name("alice")).unwrap();
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    assert_eq!(lifecycle.probe_login("alice").unwrap(), LoginState::SessionUnavailable);
    assert!(lifecycle.runner.execs.lock().unwrap().is_empty());
}

#[test]
#[serial]
fn probe_leaves_a_host_direct_profile_to_the_host_direct_path() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    assert_eq!(lifecycle.probe_login("alice").unwrap(), LoginState::NotChecked);
    assert!(lifecycle.runner.execs.lock().unwrap().is_empty());
}

#[test]
#[serial]
fn an_expired_probe_excludes_the_account_from_selection_before_any_dispatch() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    import_account(workspace.path(), root.path(), "bob");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    lifecycle
        .runner
        .set_exec_result(&container_name("alice"), exec_ok("Not logged in"));

    let accounts = inventory(workspace.path());
    let outcomes = lifecycle.refresh_health_at(&accounts, 1_000).unwrap();
    // Only the adopted account is probed at all.
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].name, "alice");
    assert_eq!(outcomes[0].login_state, LoginState::NotLoggedIn);
    assert_eq!(outcomes[0].effect, Some(ProbeEffect::MarkedReauthRequired));

    let health = health_of(workspace.path(), "alice").unwrap();
    assert_eq!(health.reason, super::super::health::HealthReason::ReauthRequired);
    assert_eq!(health.signal_provenance, SESSION_PROBE_PROVENANCE);
    assert_eq!(health.last_probe, Some(1_000));
    assert!(health.cooldown_until.is_none(), "a reauth hold is sticky, never a cooldown");

    // The exclusion is the existing `select_healthy_at` filter, not new
    // ranking logic — "alice" is simply no longer a candidate.
    let selected =
        health::select_healthy_at(workspace.path(), AccountProvider::Codex, &accounts, 1_001)
            .unwrap();
    assert_eq!(selected.id.name, "bob");
}

#[test]
#[serial]
fn a_healthy_probe_clears_an_existing_reauth_hold() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    let accounts = inventory(workspace.path());

    health::record_terminal_at(
        workspace.path(),
        &accounts[0].id,
        super::super::health::TerminalClassification::TokenExpired,
        "adapter_v1",
        1,
    )
    .unwrap();
    assert!(
        health::select_healthy_at(workspace.path(), AccountProvider::Codex, &accounts, 2).is_err()
    );

    let outcomes = lifecycle.refresh_health_at(&accounts, 3).unwrap();
    assert_eq!(outcomes[0].login_state, LoginState::LoggedIn);
    assert_eq!(outcomes[0].effect, Some(ProbeEffect::ClearedReauthHold));
    assert!(
        health::select_healthy_at(workspace.path(), AccountProvider::Codex, &accounts, 4).is_ok()
    );
}

#[test]
#[serial]
fn an_inconclusive_probe_never_marks_an_account_expired() {
    let inconclusive = [
        // Container stopped: nothing was probed.
        None,
        // `codex` missing inside the container.
        Some(ExecOutput {
            success: false,
            unavailable: false,
            timed_out: false,
            exit_code: Some(127),
            output: "exec: \"codex\": executable file not found in $PATH".into(),
        }),
        // Probe timed out.
        Some(ExecOutput {
            success: false,
            unavailable: false,
            timed_out: true,
            exit_code: None,
            output: String::new(),
        }),
        // Ran, but said nothing either way.
        Some(ExecOutput {
            success: false,
            unavailable: false,
            timed_out: false,
            exit_code: Some(1),
            output: "unexpected".into(),
        }),
    ];
    for result in inconclusive {
        let (workspace, root, _env) = setup();
        import_account(workspace.path(), root.path(), "alice");
        let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
        match result {
            Some(result) => {
                lifecycle.start("alice").unwrap();
                lifecycle
                    .runner
                    .set_exec_result(&container_name("alice"), result);
            }
            None => {
                mark_session_managed(&root.path().join("alice"), &container_name("alice")).unwrap();
            }
        }
        let accounts = inventory(workspace.path());
        let outcomes = lifecycle.refresh_health_at(&accounts, 10).unwrap();
        assert_eq!(outcomes[0].effect, None);
        assert!(
            health_of(workspace.path(), "alice").is_none(),
            "an inconclusive probe must not write health state at all"
        );
        assert!(
            health::select_healthy_at(workspace.path(), AccountProvider::Codex, &accounts, 11)
                .is_ok()
        );
    }
}

#[test]
#[serial]
fn a_fresh_conclusive_result_suppresses_re_probing_until_the_ttl_lapses() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    let lifecycle = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None);
    lifecycle.start("alice").unwrap();
    let accounts = inventory(workspace.path());

    lifecycle.refresh_health_at(&accounts, 1_000).unwrap();
    assert_eq!(lifecycle.runner.execs.lock().unwrap().len(), 1);

    // Within the TTL: no second `docker exec`.
    let skipped = lifecycle
        .refresh_health_at(&accounts, 1_000 + DEFAULT_SESSION_PROBE_TTL_SECS - 1)
        .unwrap();
    assert_eq!(skipped[0].login_state, LoginState::NotChecked);
    assert_eq!(skipped[0].effect, None);
    assert_eq!(lifecycle.runner.execs.lock().unwrap().len(), 1);

    // Once it lapses, the account is probed again.
    lifecycle
        .refresh_health_at(&accounts, 1_000 + DEFAULT_SESSION_PROBE_TTL_SECS)
        .unwrap();
    assert_eq!(lifecycle.runner.execs.lock().unwrap().len(), 2);
}

#[test]
#[serial]
fn refresh_is_a_no_op_when_no_account_is_session_managed() {
    let (workspace, root, _env) = setup();
    import_account(workspace.path(), root.path(), "alice");
    // Uses the REAL `ProcessContainerRunner`: the point of this test is
    // that the selection path costs zero `docker` invocations for a pool
    // that never opted into session containers — it must pass on a host
    // with no docker installed at all.
    let accounts = inventory(workspace.path());
    assert!(refresh_session_health(workspace.path(), &accounts, 1).is_empty());
    assert!(health_of(workspace.path(), "alice").is_none());
}

#[test]
fn a_missing_in_container_command_is_recognized_but_a_plain_failure_is_not() {
    assert!(is_command_missing(&ExecOutput {
        success: false,
        unavailable: false,
        timed_out: false,
        exit_code: Some(127),
        output: "exec: \"codex\": executable file not found in $PATH".into(),
    }));
    assert!(!is_command_missing(&ExecOutput {
        success: false,
        unavailable: false,
        timed_out: false,
        exit_code: Some(1),
        output: "Not logged in".into(),
    }));
    // Exit 127 alone is not enough — a command may legitimately exit 127.
    assert!(!is_command_missing(&ExecOutput {
        success: false,
        unavailable: false,
        timed_out: false,
        exit_code: Some(127),
        output: "some unrelated failure".into(),
    }));
}

// ---- marker file mechanics --------------------------------------------

#[test]
fn mark_session_managed_is_idempotent_and_preserves_first_adoption() {
    let profile = tempfile::tempdir().unwrap();
    assert!(!is_session_managed(profile.path()));
    mark_session_managed(profile.path(), "loom-codex-session-alice").unwrap();
    assert!(is_session_managed(profile.path()));
    let first = std::fs::read_to_string(profile.path().join(SESSION_MARKER_FILE)).unwrap();
    // A second `start` against an already-adopted profile (e.g. a
    // different container name after manual recovery) must not
    // overwrite the original adoption record.
    mark_session_managed(profile.path(), "some-other-name").unwrap();
    let second = std::fs::read_to_string(profile.path().join(SESSION_MARKER_FILE)).unwrap();
    assert_eq!(first, second);
}

#[cfg(unix)]
#[test]
fn uid_matches_image_reports_mismatch_for_a_tempdir_owned_by_the_test_process() {
    let profile = tempfile::tempdir().unwrap();
    // The result is host-dependent (the test process's own uid), but the
    // function must never panic and must return a definite answer for an
    // existing directory.
    assert!(uid_matches_image(profile.path()).is_some());
}

// ---------------------------------------------------------------------------
// Issue #9979: the container is Codex's boundary, so its posture and mounts
// are pinned here.
// ---------------------------------------------------------------------------

fn run_args_for(roots: &[PathBuf]) -> Vec<String> {
    host_session_run_args(
        "loom-codex-session-alice",
        "img:tag",
        Path::new("/profiles/alice"),
        Path::new("/home/u/GitHub"),
        roots,
        &[PathBuf::from("/home/u/loom-daemon/.loom/gh-config")],
        &[],
        Some("2048m"),
    )
}

#[test]
fn host_session_run_args_drop_capabilities_and_privilege_escalation() {
    let args = run_args_for(&[PathBuf::from("/home/u/GitHub/loom")]);
    let joined = args.join(" ");
    assert!(joined.contains("--cap-drop ALL"), "{joined}");
    assert!(joined.contains("--security-opt no-new-privileges"), "{joined}");
    // Docker's default seccomp/AppArmor stay in force: never overridden, and
    // nothing is added back.
    for forbidden in [
        "seccomp=unconfined",
        "apparmor=unconfined",
        "--privileged",
        "--cap-add",
        "--network host",
        "--pid",
        "docker.sock",
    ] {
        assert!(!joined.contains(forbidden), "{forbidden} in {joined}");
    }
    assert_eq!(args.last().map(String::as_str), Some("img:tag"), "image is the final arg");
}

#[test]
fn host_session_run_args_restart_unless_stopped() {
    // Issue #10452: a Docker engine restart or host reboot must bring the
    // session back on its own. `unless-stopped` (not `always`) because
    // `SessionLifecycle::stop` removes the container, and a policy must never
    // fight an operator's deliberate stop.
    let args = run_args_for(&[PathBuf::from("/home/u/GitHub/loom")]);
    let at = args
        .iter()
        .position(|a| a == "--restart")
        .expect("a restart policy is set");
    assert_eq!(args.get(at + 1).map(String::as_str), Some("unless-stopped"));
    assert_eq!(
        args.iter().filter(|a| *a == "--restart").count(),
        1,
        "exactly one restart policy: {args:?}"
    );
    assert!(at < args.len() - 1, "the policy precedes the image: {args:?}");
}

// ---------------------------------------------------------------------------
// Issue #16274: a session container gets the same `--memory` cap as a
// contained sweep worker, from the same rule — never a second sizing.
// ---------------------------------------------------------------------------

#[test]
fn host_session_run_args_cap_memory_and_swap_from_the_hardened_preamble() {
    // One value for both flags: `--memory-swap` equal to `--memory` is how
    // docker denies a container swap, so the cap is its real ceiling.
    let args = run_args_for(&[PathBuf::from("/home/u/GitHub/loom")]);
    let at = args
        .iter()
        .position(|a| a == "--security-opt")
        .expect("the hardened preamble is present");
    assert_eq!(
        args.iter()
            .skip(at + 2)
            .take(4)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["--memory", "2048m", "--memory-swap", "2048m"],
        "the cap follows the preamble, before any mount: {args:?}"
    );
    assert_eq!(
        args.iter().filter(|a| *a == "--memory").count(),
        1,
        "exactly one memory cap: {args:?}"
    );
    assert!(at + 4 < args.len() - 1, "the cap precedes the image: {args:?}");
}

#[test]
fn host_session_run_args_without_a_memory_cap_emit_no_memory_flag() {
    // `None` is the unbounded shape, and it emits neither flag — never a
    // dangling `--memory`. Only a caller that resolved no value produces it;
    // the production rule below always yields one.
    let args =
        host_session_run_args("c", "img", Path::new("/p"), Path::new("/ws"), &[], &[], &[], None);
    assert!(!args.iter().any(|a| a == "--memory" || a == "--memory-swap"), "{args:?}");
}

#[test]
#[serial]
fn session_memory_limit_is_the_worker_containment_rule() {
    // The rule behind `docker run --memory` for a contained sweep worker
    // (`worker_spawn::containment::resolve_memory`): env override → config
    // override → computed host share.
    for key in [
        "LOOM_SWEEP_CONTAINER_MEMORY",
        "LOOM_SWEEP_INFLIGHT_SWEEPS",
        "LOOM_SWEEP_CONTAINER_RESERVED_MEMORY_MB",
    ] {
        std::env::remove_var(key);
    }
    // The private defaults tier is off unless pointed at a file.
    std::env::set_var("LOOM_CONFIG_DEFAULTS_FILE", "");

    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".loom")).unwrap();

    // Unconfigured: the worker rule's own answer, whatever the host — a
    // session is always capped, by the same computation.
    let computed = session_memory_limit(workspace.path()).expect("a session is always capped");
    assert_eq!(
        Some(computed),
        crate::worker_spawn::containment::resolve_memory(&serde_json::json!({})),
        "no second sizing rule"
    );

    // The existing config override applies to session containers.
    std::fs::write(
        workspace.path().join(".loom/config.json"),
        r#"{"runtimes":{"containment":{"memory":"3g"}}}"#,
    )
    .unwrap();
    assert_eq!(session_memory_limit(workspace.path()).as_deref(), Some("3g"));

    // The existing env override outranks it.
    std::env::set_var("LOOM_SWEEP_CONTAINER_MEMORY", "7g");
    assert_eq!(session_memory_limit(workspace.path()).as_deref(), Some("7g"));

    std::env::remove_var("LOOM_SWEEP_CONTAINER_MEMORY");
    std::env::remove_var("LOOM_CONFIG_DEFAULTS_FILE");
}

#[test]
fn host_session_run_args_label_the_posture_spawn_codex_checks() {
    let args = run_args_for(&[PathBuf::from("/home/u/GitHub/loom")]);
    assert!(args.contains(&format!("{SESSION_POSTURE_LABEL}={SESSION_POSTURE}")));
    assert_eq!(SESSION_POSTURE_LABEL, "loom.session-posture");
    // spawn-codex.sh matches this literal; changing it there and here must
    // happen together.
    assert_eq!(SESSION_POSTURE, "container-boundary-v1");
    assert!(args.contains(&"loom.workspace=/home/u/GitHub".to_string()));
}

#[test]
fn host_session_run_args_mount_only_the_profile_and_the_given_roots() {
    let roots = vec![
        PathBuf::from("/home/u/GitHub/loom"),
        PathBuf::from("/home/u/GitHub/anvil"),
    ];
    let args = run_args_for(&roots);
    let mounts: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "-v" || pair[0] == "--mount")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(
        mounts,
        vec![
            "/profiles/alice:/home/loom/.codex-profile",
            "type=bind,src=/profiles/alice/hooks.json,dst=/home/loom/.codex-profile/hooks.json,readonly",
            "type=bind,src=/profiles/alice/config.toml,dst=/home/loom/.codex-profile/config.toml,readonly",
            "type=bind,src=/profiles/alice/loom-codex-hooks.json,dst=/home/loom/.codex-profile/loom-codex-hooks.json,readonly",
            "/home/u/GitHub/loom:/home/u/GitHub/loom",
            "/home/u/GitHub/anvil:/home/u/GitHub/anvil",
            "/home/u/loom-daemon/.loom/gh-config:/home/u/loom-daemon/.loom/gh-config:ro",
        ],
        "no Claude token pool, no personal gh config, no checkout parent; App token dir and profile controls read-only"
    );
}

// ---------------------------------------------------------------------------
// Issue #14019: configured extra read-only mounts.
// ---------------------------------------------------------------------------

#[test]
fn host_session_run_args_without_extra_mounts_are_unchanged() {
    // Unset = today's behaviour byte for byte: no extra `--mount`, and no
    // `loom.extra-mounts` label at all.
    let args = run_args_for(&[PathBuf::from("/home/u/GitHub/loom")]);
    let joined = args.join(" ");
    assert!(!joined.contains(EXTRA_MOUNTS_LABEL), "{joined}");
    assert_eq!(
        args.iter().filter(|a| **a == "--mount").count(),
        3,
        "only the three profile-control binds: {args:?}"
    );
    assert_eq!(
        args.iter().filter(|a| **a == "-v").count(),
        3,
        "the profile, the one root and the App-token dir, nothing else: {args:?}"
    );
}

#[test]
fn host_session_run_args_mount_extra_read_only_and_label_them() {
    let mounts = vec![
        ExtraMount {
            host: PathBuf::from("/opt/pdk"),
            container: PathBuf::from("/opt/pdk"),
        },
        ExtraMount {
            host: PathBuf::from("/data/models"),
            container: PathBuf::from("/srv/models"),
        },
    ];
    let args = host_session_run_args(
        "loom-codex-session-alice",
        "img:tag",
        Path::new("/profiles/alice"),
        Path::new("/home/u/GitHub"),
        &[PathBuf::from("/home/u/GitHub/loom")],
        &[],
        &mounts,
        Some("2048m"),
    );
    let joined = args.join(" ");
    assert!(joined.contains("type=bind,src=/opt/pdk,dst=/opt/pdk,readonly"), "{joined}");
    assert!(
        joined.contains("type=bind,src=/data/models,dst=/srv/models,readonly"),
        "{joined}"
    );
    let label = format!(
        "{EXTRA_MOUNTS_LABEL}={}",
        crate::tokens_pool::session_image::extra_mounts_label_json(&mounts)
    );
    assert!(args.contains(&label), "{args:?}");
    // Every extra bind carries `readonly`.
    for window in args.windows(2).filter(|pair| pair[0] == "--mount") {
        assert!(window[1].ends_with(",readonly"), "{}", window[1]);
    }
}

#[test]
fn parse_inspect_line_reads_the_extra_mounts_label() {
    let mounts = vec![ExtraMount {
        host: PathBuf::from("/opt/pdk"),
        container: PathBuf::from("/opt/pdk"),
    }];
    let line = format!(
        "id\ttrue\tfalse\tstarted\timg\t/workspace\t{}",
        crate::tokens_pool::session_image::extra_mounts_label_json(&mounts)
    );
    let state = parse_inspect_line(&line).expect("parses");
    assert_eq!(state.extra_mounts, mounts);
    // A container created before the feature has no label at all.
    let legacy = "id\ttrue\tfalse\tstarted\timg\t/workspace\t";
    let state = parse_inspect_line(legacy).expect("parses");
    assert!(state.extra_mounts.is_empty());
    let state = parse_inspect_line("id\ttrue\tfalse\tstarted\timg\t/workspace").expect("parses");
    assert!(state.extra_mounts.is_empty());
}

#[test]
fn workspace_mount_roots_narrows_a_checkout_parent_to_registered_repos() {
    let parent = tempfile::tempdir().unwrap();
    let base = crate::workspace_registry::normalize_path(parent.path());
    for name in ["loom", "anvil", "firewalled", "loom/nested"] {
        std::fs::create_dir_all(base.join(name)).unwrap();
    }
    let registered = vec![
        base.join("loom"),
        base.join("anvil"),
        base.join("loom/nested"),
        base.join("registered-but-missing"),
        PathBuf::from("/somewhere/else/entirely"),
    ];
    let roots = workspace_mount_roots(&base, &registered).unwrap();
    assert_eq!(roots, vec![base.join("anvil"), base.join("loom")]);
    assert!(!roots.contains(&base.join("firewalled")), "unregistered dirs are never mounted");
}

#[test]
fn workspace_mount_roots_keeps_a_single_repository_as_is() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    assert_eq!(
        workspace_mount_roots(repo.path(), &[]).unwrap(),
        vec![repo.path().to_path_buf()]
    );
    let registered_root = tempfile::tempdir().unwrap();
    let canonical = crate::workspace_registry::normalize_path(registered_root.path());
    assert_eq!(
        workspace_mount_roots(&canonical, std::slice::from_ref(&canonical)).unwrap(),
        vec![canonical]
    );
}

#[test]
fn workspace_mount_roots_refuses_a_parent_with_nothing_registered() {
    let parent = tempfile::tempdir().unwrap();
    std::fs::create_dir(parent.path().join("some-repo")).unwrap();
    let err = workspace_mount_roots(parent.path(), &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing to mount it whole"), "{err}");
}

#[test]
fn gh_credential_dirs_mounts_only_daemon_owned_app_token_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = tmp.path().join("loom-daemon");
    let repo = tmp.path().join("GitHub/loom");
    let personal = tmp.path().join(".config/gh");
    for dir in [
        daemon.join(".loom/gh-config"),
        daemon.join(".loom/gh-config-by-owner/2AMLogic"),
        repo.join(".loom/gh-config"),
        personal.clone(),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }

    // The daemon root named by a daemon-shaped GH_CONFIG_DIR is found.
    let dirs = gh_credential_dirs(
        &[tmp.path().join("GitHub")],
        Some(&daemon.join(".loom/gh-config-by-owner/2AMLogic")),
    );
    assert_eq!(
        dirs,
        vec![
            daemon.join(".loom/gh-config"),
            daemon.join(".loom/gh-config-by-owner")
        ]
    );

    // A personal GH_CONFIG_DIR is never mounted.
    assert!(gh_credential_dirs(&[], Some(&personal)).is_empty());

    // A token dir inside a mounted (read-write) repository is STILL returned,
    // so its `:ro` bind overlays the repository mount: the daemon's hosts.yml
    // must never be writable from a sandbox-off container (robb-studio's
    // daemon root is the registered `~/GitHub/loom`).
    assert_eq!(
        gh_credential_dirs(std::slice::from_ref(&repo), None),
        vec![repo.join(".loom/gh-config")]
    );
    let args = host_session_run_args(
        "c",
        "img",
        Path::new("/p"),
        &repo,
        std::slice::from_ref(&repo),
        &gh_credential_dirs(std::slice::from_ref(&repo), None),
        &[],
        Some("2048m"),
    );
    let token = repo.join(".loom/gh-config").display().to_string();
    assert!(args.contains(&format!("{token}:{token}:ro")), "{args:?}");
}

#[test]
fn gh_credential_dirs_mounts_gateway_dir_read_only_and_refuses_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = tmp.path().join("loom-daemon");
    let gw = daemon.join(".loom/gh-config-gateway");
    std::fs::create_dir_all(&gw).unwrap();
    std::fs::create_dir_all(daemon.join(".loom/gh-config")).unwrap();

    // Discovered from owners and from a gateway-shaped env path.
    assert_eq!(
        gh_credential_dirs(std::slice::from_ref(&daemon), None),
        vec![daemon.join(".loom/gh-config"), gw.clone()]
    );
    assert_eq!(
        gh_credential_dirs(&[], Some(&gw)),
        vec![daemon.join(".loom/gh-config"), gw.clone()]
    );

    // Mounted read-only in host_session_run_args.
    let args = host_session_run_args(
        "c",
        "img",
        Path::new("/p"),
        &daemon,
        std::slice::from_ref(&daemon),
        &gh_credential_dirs(std::slice::from_ref(&daemon), None),
        &[],
        Some("2048m"),
    );
    let gw_s = gw.display().to_string();
    assert!(args.contains(&format!("{gw_s}:{gw_s}:ro")), "{args:?}");

    // A symlinked gh-config-gateway is never mounted.
    #[cfg(unix)]
    {
        let planted = tmp.path().join("planted");
        std::fs::create_dir_all(planted.join(".loom")).unwrap();
        let target = tmp.path().join("secret");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, planted.join(".loom/gh-config-gateway")).unwrap();
        assert!(gh_credential_dirs(std::slice::from_ref(&planted), None).is_empty());
    }
}

#[test]
fn check_mount_denials_refuses_home_its_ancestors_and_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let home = crate::workspace_registry::normalize_path(tmp.path()).join("home/u");
    std::fs::create_dir_all(home.join("GitHub/loom")).unwrap();
    for bad in [
        home.clone(),
        home.parent().unwrap().to_path_buf(),
        PathBuf::from("/"),
    ] {
        let err = check_mount_denials(std::slice::from_ref(&bad), Some(&home), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("home directory"), "{bad:?}: {err}");
    }
    // A home reached through `..` is still the home directory.
    let dotted = home.join("GitHub/..");
    assert!(check_mount_denials(&[dotted], Some(&home), &[]).is_err());
    // Repositories under home are fine.
    assert!(check_mount_denials(&[home.join("GitHub/loom")], Some(&home), &[]).is_ok());
}

#[test]
fn check_mount_denials_refuses_any_root_overlapping_a_firewalled_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let base = crate::workspace_registry::normalize_path(tmp.path());
    let wall = vec![base.join("GitHub/notebook")];
    for bad in [
        base.join("GitHub/notebook"),     // the repo itself
        base.join("GitHub"),              // a parent that contains it
        base.join("GitHub/notebook/sub"), // a path inside it
    ] {
        let err = check_mount_denials(std::slice::from_ref(&bad), None, &wall)
            .unwrap_err()
            .to_string();
        assert!(err.contains("firewall: true"), "{bad:?}: {err}");
    }
    assert!(check_mount_denials(&[base.join("GitHub/loom")], None, &wall).is_ok());
    // A sibling whose name merely starts with the firewalled one is fine
    // (component-wise, not string-prefix, comparison).
    assert!(check_mount_denials(&[base.join("GitHub/notebook-public")], None, &wall).is_ok());
}

// ---------------------------------------------------------------------------
// Issue #14019: the configured extra read-only mounts are denied by the same
// denylist discipline — one function beside `check_mount_denials`.
// ---------------------------------------------------------------------------

fn extra_mount(host: &str, container: &str) -> ExtraMount {
    ExtraMount {
        host: PathBuf::from(host),
        container: PathBuf::from(container),
    }
}

#[test]
fn extra_mounts_with_clean_data_paths_are_accepted() {
    let mounts = vec![
        extra_mount("/opt/pdk", "/opt/pdk"),
        extra_mount("/data/models", "/srv/models"),
    ];
    assert!(crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
        &mounts,
        Some(Path::new("/home/u")),
        &[],
        &[],
        &[PathBuf::from("/home/u/GitHub/loom")],
        &[PathBuf::from("/home/u/loom-daemon/.loom/gh-config")],
    )
    .is_ok());
}

#[test]
fn extra_mount_sources_pass_the_workspace_denials() {
    // The home directory (or an ancestor of it) is refused as a source.
    let err = crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
        &[extra_mount("/home/u", "/data/home")],
        Some(Path::new("/home/u")),
        &[],
        &[],
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("protected host path /home/u/.ssh"), "{err}");
    // So is anything overlapping a firewalled repository.
    let err = crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
        &[extra_mount("/srv/notebook", "/data/notebook")],
        None,
        &[PathBuf::from("/srv/notebook")],
        &[],
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("firewall: true"), "{err}");
}

#[test]
#[serial]
fn extra_mount_sources_in_account_roots_are_refused_in_both_modes() {
    use crate::env_test_support::EnvGuard;
    use crate::tokens_pool::claude_seat::SEAT_ROOT_ENV;
    use crate::tokens_pool::paths::SHARED_TOKENS_DIR_ENV;
    use crate::tokens_pool::session_mount_gate::{check_extra_mounts, check_private_extra_mounts};

    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let profiles = tmp.path().join("profiles");
    let tokens = tmp.path().join("pool/tokens");
    let seats = tmp.path().join("seats");
    let _profiles = ProfileRootEnv::set(&profiles);
    let _tokens = EnvGuard::set(SHARED_TOKENS_DIR_ENV, &tokens);
    let _seats = EnvGuard::set(SEAT_ROOT_ENV, &seats);
    let local_pool = workspace.join(".loom/tokens");
    for (source, shield) in [
        (profiles.join("another-account"), &profiles),
        (tokens.clone(), &tokens),
        (tokens.join("nested"), &tokens),
        (tmp.path().join("pool"), &tokens),
        (seats.join("another-seat/home"), &seats),
        (local_pool.clone(), &local_pool),
    ] {
        let mounts = [ExtraMount {
            host: source,
            container: PathBuf::from("/data"),
        }];
        for result in [
            check_extra_mounts(&mounts, &workspace, &[], &[]),
            check_private_extra_mounts(&mounts, &workspace, &[]),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains(&format!("protected host path {}", shield.display())), "{err}");
        }
    }
}

#[test]
fn extra_mount_sources_overlapping_home_credentials_are_refused() {
    use crate::tokens_pool::session_mount_gate::check_extra_mount_denials;

    let home = Path::new("/home/u");
    for (source, shield) in [
        (".ssh", ".ssh"),
        (".aws/config", ".aws"),
        (".config/gh", ".config/gh"),
        (".config", ".config/gh"),
        (".local/share/loom", ".local/share/loom/seat-secrets"),
        (".local/share/loom/seat-secrets", ".local/share/loom/seat-secrets"),
        (".local/share/loom/seat-secrets/claude.key", ".local/share/loom/seat-secrets"),
    ] {
        let source = home.join(source);
        let mount = ExtraMount {
            host: source.clone(),
            container: "/data".into(),
        };
        let err = check_extra_mount_denials(&[mount], Some(home), &[], &[], &[], &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("protected host path {}", home.join(shield).display())),
            "{err}"
        );
        assert!(check_mount_denials(&[source], Some(home), &[]).is_ok());
    }
}

#[cfg(unix)]
#[test]
#[serial]
fn extra_mounts_cannot_expose_the_seat_secrets_override_through_aliases() {
    use crate::tokens_pool::session_mount_gate::{check_extra_mounts, check_private_extra_mounts};

    let (tmp, _profiles, _profile_env) = setup();
    let parent = tmp.path().join("private");
    let secrets = parent.join("keys");
    let file = secrets.join("claude.key");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(&file, "fixture").unwrap();
    let alias = tmp.path().join("alias");
    let file_alias = tmp.path().join("file-alias");
    std::os::unix::fs::symlink(&secrets, &alias).unwrap();
    std::os::unix::fs::symlink(&file, &file_alias).unwrap();
    let _guard = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, &alias);
    let shield = format!("protected host path {}", alias.display());
    for host in [
        parent,
        secrets,
        file,
        file_alias,
        alias.join("codex.key"),
        alias,
    ] {
        let mounts = [ExtraMount {
            host,
            container: "/data".into(),
        }];
        for result in [
            check_extra_mounts(&mounts, tmp.path(), &[], &[]),
            check_private_extra_mounts(&mounts, tmp.path(), &[]),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains(&shield), "{err}");
        }
    }
    let safe = [ExtraMount {
        host: tmp.path().join("private/keys-other"),
        container: "/data".into(),
    }];
    check_extra_mounts(&safe, tmp.path(), &[], &[]).unwrap();
    check_private_extra_mounts(&safe, tmp.path(), &[]).unwrap();
}

#[cfg(unix)]
#[test]
fn extra_mount_sources_resolve_aliases_without_a_home() {
    use crate::tokens_pool::session_mount_gate::check_extra_mount_denials;

    let tmp = tempfile::tempdir().unwrap();
    let shield = tmp.path().join("accounts");
    std::fs::create_dir(&shield).unwrap();
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&shield, &alias).unwrap();
    let mounts = [ExtraMount {
        host: alias.join("../alias/new-seat"),
        container: "/data".into(),
    }];
    let err =
        check_extra_mount_denials(&mounts, None, &[], std::slice::from_ref(&shield), &[], &[])
            .unwrap_err()
            .to_string();
    assert!(err.contains(&format!("protected host path {}", shield.display())), "{err}");
}

#[test]
fn extra_mount_paths_must_be_single_docker_fields() {
    use crate::tokens_pool::session_mount_gate::check_extra_mount_denials;
    for (host, container) in [("/data,other", "/data"), ("/data", "/data,other")] {
        let mount = ExtraMount {
            host: host.into(),
            container: container.into(),
        };
        let error = check_extra_mount_denials(&[mount], None, &[], &[], &[], &[]).unwrap_err();
        assert!(error.to_string().contains("Docker path"));
    }
}

#[test]
fn extra_mount_targets_shadowing_protected_paths_are_refused() {
    let mounts: Vec<ExtraMount> = [
        ("/opt/pdk", "/home/u/GitHub/loom/vendor"), // inside a workspace root
        ("/opt/pdk", "/home/u/GitHub/loom"),        // a workspace root itself
        ("/opt/pdk", "/home/u/GitHub"),             // an ancestor of it (path parity)
        ("/opt/pdk", "/home/loom/.codex-profile"),  // the profile
        ("/opt/pdk", "/home/loom/.codex-profile/hooks.json"), // a control mount
        ("/opt/pdk", "/home/loom/.claude"),
        ("/opt/pdk", "/home/loom/.claude/projects"),
        ("/opt/pdk", "/opt/loom/private-control"), // the sealed bundle
        ("/opt/pdk", "/opt/loom/private-control/hooks"), // inside the bundle
        ("/opt/pdk", "/home/u/loom-daemon/.loom/gh-config"), // a credential path
        ("/opt/pdk", "/"),                         // the container root
    ]
    .iter()
    .map(|(host, container)| extra_mount(host, container))
    .collect();
    for mount in mounts {
        let err = crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
            std::slice::from_ref(&mount),
            Some(Path::new("/home/u")),
            &[],
            &[],
            &[PathBuf::from("/home/u/GitHub/loom")],
            &[PathBuf::from("/home/u/loom-daemon/.loom/gh-config")],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&mount.container.display().to_string()),
            "{}: {err}",
            mount.container.display()
        );
    }
}

#[test]
fn extra_mount_targets_under_the_workspace_label_are_refused() {
    let _profiles = ProfileRootEnv::set("");
    // Issue #14420: the "parent of repositories" shape. The label is
    // `/home/u/GitHub`, only `/home/u/GitHub/loom` is registered, so a target
    // under the label but outside every root would read as workspace mount
    // drift to the reconciler unless the gate shields the label itself.
    let workspace = Path::new("/home/u/GitHub");
    let roots = [PathBuf::from("/home/u/GitHub/loom")];
    let credentials = [PathBuf::from("/home/u/loom-daemon/.loom/gh-config")];
    for container in [
        "/home/u/GitHub/data",      // under the label, outside every root
        "/home/u/GitHub",           // the label itself
        "/home/u/GitHub/data/deep", // nested under the label
        "/home/u/",                 // an ancestor of the label (trailing slash)
    ] {
        let err = crate::tokens_pool::session_mount_gate::check_extra_mounts(
            &[extra_mount("/opt/pdk", container)],
            workspace,
            &roots,
            &credentials,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(container), "{container}: {err}");
        assert!(err.contains("/home/u/GitHub"), "{container}: {err}");
    }
    // Targets outside the label stay accepted.
    assert!(crate::tokens_pool::session_mount_gate::check_extra_mounts(
        &[
            extra_mount("/opt/pdk", "/opt/pdk"),
            extra_mount("/data/models", "/data/models")
        ],
        workspace,
        &roots,
        &credentials,
    )
    .is_ok());
}

#[test]
fn extra_mount_targets_may_not_be_relative_and_may_not_overlap_each_other() {
    let relative = ExtraMount {
        host: PathBuf::from("/opt/pdk"),
        container: PathBuf::from("relative"),
    };
    let err = crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
        &[relative],
        None,
        &[],
        &[],
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("absolute"), "{err}");

    let overlapping = vec![
        extra_mount("/opt/pdk", "/data"),
        extra_mount("/data/models", "/data/models"),
    ];
    let err = crate::tokens_pool::session_mount_gate::check_extra_mount_denials(
        &overlapping,
        None,
        &[],
        &[],
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("overlapping"), "{err}");
}

/// Issue #14112: the stock session image follows the daemon's release tag.
#[test]
fn release_images_follow_the_daemon_version_and_are_recognised_by_repository() {
    use super::super::session_lifecycle::{
        image_reference, is_release_image, release_session_image, DAEMON_RELEASE_TAG,
        DEFAULT_SESSION_IMAGE, LEGACY_SESSION_IMAGE_REPOSITORY, SESSION_IMAGE_REPOSITORY,
    };
    assert_eq!(release_session_image("0.20.41"), "ghcr.io/2amlogic/loom-worker-session:0.20.41");
    assert_eq!(SESSION_IMAGE_REPOSITORY, "ghcr.io/2amlogic/loom-worker-session");
    assert_eq!(LEGACY_SESSION_IMAGE_REPOSITORY, "ghcr.io/rjwalters/loom-worker-session");
    // The running daemon's release image is its own version's tag: what the
    // release workflow publishes, never the mutable `:latest`.
    assert_eq!(
        release_session_image(DAEMON_RELEASE_TAG),
        format!("{SESSION_IMAGE_REPOSITORY}:{DAEMON_RELEASE_TAG}")
    );
    assert_ne!(release_session_image(DAEMON_RELEASE_TAG), DEFAULT_SESSION_IMAGE);
    assert!(DEFAULT_SESSION_IMAGE.starts_with(SESSION_IMAGE_REPOSITORY));

    for stock in [
        "ghcr.io/2amlogic/loom-worker-session:latest",
        "ghcr.io/2amlogic/loom-worker-session:0.20.41",
        "ghcr.io/2amlogic/loom-worker-session:0.20.41@sha256:305364f5",
        "ghcr.io/2amlogic/loom-worker-session",
        "ghcr.io/rjwalters/loom-worker-session:latest",
    ] {
        assert!(is_release_image(stock), "{stock}");
    }
    for other in [
        "ghcr.io/2amlogic/loom-worker-session-eda:2026-11-01",
        "ghcr.io/2amlogic/loom-worker-session-eda@sha256:0123abcd",
        "ghcr.io/2amlogic/loom-worker:latest",
        "ghcr.io/rjwalters/loom-worker:latest",
        "example/session:pinned",
        "loom-worker-session:latest",
        "",
    ] {
        assert!(!is_release_image(other), "{other}");
    }
    assert_eq!(image_reference("r/s:0.19.1209@sha256:305364f5"), "r/s:0.19.1209");
    assert_eq!(image_reference("r/s:0.19.1209"), "r/s:0.19.1209");
}

#[test]
fn host_session_run_args_preserve_exact_argument_order() {
    let extra = vec![ExtraMount {
        host: PathBuf::from("/opt/pdk"),
        container: PathBuf::from("/opt/pdk"),
    }];
    let args = host_session_run_args(
        "loom-codex-session-alice",
        "img:tag",
        Path::new("/profiles/alice"),
        Path::new("/home/u/GitHub"),
        &[PathBuf::from("/home/u/GitHub/loom")],
        &[PathBuf::from("/home/u/loom-daemon/.loom/gh-config")],
        &extra,
        Some("2048m"),
    );
    let expected_extra_label = format!(
        "loom.extra-mounts={}",
        crate::tokens_pool::session_image::extra_mounts_label_json(&extra)
    );
    assert_eq!(
        args,
        vec![
            "run",
            "-d",
            "--name",
            "loom-codex-session-alice",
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
            "/profiles/alice:/home/loom/.codex-profile",
            "--mount",
            "type=bind,src=/profiles/alice/hooks.json,dst=/home/loom/.codex-profile/hooks.json,readonly",
            "--mount",
            "type=bind,src=/profiles/alice/config.toml,dst=/home/loom/.codex-profile/config.toml,readonly",
            "--mount",
            "type=bind,src=/profiles/alice/loom-codex-hooks.json,dst=/home/loom/.codex-profile/loom-codex-hooks.json,readonly",
            "-v",
            "/home/u/GitHub/loom:/home/u/GitHub/loom",
            "-v",
            "/home/u/loom-daemon/.loom/gh-config:/home/u/loom-daemon/.loom/gh-config:ro",
            "--mount",
            "type=bind,src=/opt/pdk,dst=/opt/pdk,readonly",
            "--label",
            "loom.workspace=/home/u/GitHub",
            "--label",
            "loom.session-posture=container-boundary-v1",
            "--label",
            expected_extra_label.as_str(),
            "img:tag",
        ]
    );
}

#[test]
#[serial]
fn start_verifies_configured_override_image_before_creating_and_skips_mismatch() {
    let override_image = format!("ghcr.io/example/session@sha256:{}", "b".repeat(64));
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
    //    creation and leaves the profile unadopted.
    {
        let (workspace, root, _env) = setup();
        import_account(workspace.path(), root.path(), "alice");
        let failing = SessionLifecycle::new(
            workspace.path(),
            FakeRunner::default(),
            Some(override_image.clone()),
        )
        .with_session_config(Some(config.clone()));
        let err = failing.start("alice").unwrap_err();
        assert!(err.to_string().contains("configured override image"), "{err:#}");
        assert_eq!(*failing.runner.probed_images.lock().unwrap(), vec![override_image.clone()]);
        assert!(failing.runner.creates.lock().unwrap().is_empty());
        assert!(!is_session_managed(&root.path().join("alice")));
    }

    // 2. Matching configured override with an intact bundle verifies and creates
    //    with the configured extra mounts.
    {
        let (workspace, root, _env) = setup();
        import_account(workspace.path(), root.path(), "alice");
        let runner = FakeRunner::default();
        *runner.probe_output.lock().unwrap() =
            Some(super::session_image::tests::intact_probe_output());
        let verified =
            SessionLifecycle::new(workspace.path(), runner, Some(override_image.clone()))
                .with_session_config(Some(config.clone()));
        verified.start("alice").unwrap();
        assert_eq!(*verified.runner.probed_images.lock().unwrap(), vec![override_image]);
        assert_eq!(verified.runner.creates.lock().unwrap().len(), 1);
        assert_eq!(*verified.runner.extra_mounts.lock().unwrap(), vec![extra.clone()]);
        assert!(is_session_managed(&root.path().join("alice")));
    }

    // 3. Explicit `--image` differing from the configured override skips the
    //    bundle check while still carrying `extra_mounts`.
    {
        let (workspace, root, _env) = setup();
        import_account(workspace.path(), root.path(), "alice");
        let explicit = SessionLifecycle::new(
            workspace.path(),
            FakeRunner::default(),
            Some("img:explicit".into()),
        )
        .with_session_config(Some(config));
        explicit.start("alice").unwrap();
        assert!(explicit.runner.probed_images.lock().unwrap().is_empty());
        assert_eq!(explicit.runner.creates.lock().unwrap()[0].1, "img:explicit");
        assert_eq!(*explicit.runner.extra_mounts.lock().unwrap(), vec![extra]);
    }

    // 4. Absent configured image skips the bundle check.
    {
        let (workspace, root, _env) = setup();
        import_account(workspace.path(), root.path(), "alice");
        let unconfigured = SessionLifecycle::new(workspace.path(), FakeRunner::default(), None)
            .with_session_config(Some(SessionImageConfig::default()));
        unconfigured.start("alice").unwrap();
        assert!(unconfigured.runner.probed_images.lock().unwrap().is_empty());
        assert_eq!(unconfigured.runner.creates.lock().unwrap().len(), 1);
    }
}

#[path = "session_lifecycle_controls_tests.rs"]
mod controls;

/// Issue #10103: the accounts registry's daemon root owns App-token dirs.
#[path = "session_lifecycle_owner_tests.rs"]
mod owner;

#[path = "session_lifecycle_stop_tests.rs"]
mod stop_race;

#[path = "session_lifecycle_hold_roots_tests.rs"]
mod hold_roots;

#[path = "session_lifecycle_exec_capture_tests.rs"]
mod exec_capture;
