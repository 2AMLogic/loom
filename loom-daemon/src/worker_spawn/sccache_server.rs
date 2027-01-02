//! A temp root that outlives one run for the host's shared `sccache` server
//! (#15139, #17211).
//!
//! `sccache` is a per-user server that the first `cargo` client starts lazily,
//! with that client's environment. A guarded worker runs under a per-run
//! `TMPDIR` (`<pinned_tmp_base>/<16 hex>`) that
//! [`crate::native_state_reclaim::sweep_pinned_tmp`] removes once the run's
//! session directory is gone. A server started by a worker's own `cargo`
//! therefore keeps creating its per-compile temp dirs under a root that no
//! longer exists, and every later `rustc` call through it — for every sweep on
//! the host — dies with `Failed to create temp dir`.
//!
//! Before the worker execs, this seam makes sure the server is up *with a
//! stable temp root*: it runs `sccache --start-server` with `TMPDIR` set to
//! [`crate::native_state_reclaim::shared_sccache_tmp`] (a non-hex leaf the
//! reaper never removes). Measured against `sccache 0.17.0`:
//! `--start-server` starts a server that inherits that `TMPDIR` (exit 0), and
//! against a live server it is **not** idempotent — it exits non-zero with
//! `Address in use`, which this seam reads as "already running". (`--show-stats`
//! is no substitute: it exits 0 whether or not a server is up and starts none.)
//! The worker's own `TMPDIR` is not touched.
//!
//! That start covers only the moment of launch (#17211). The server exits on
//! its idle timeout (600 s by default), and the next `rustc` any worker runs
//! starts a new one *from that worker's environment*, under its per-run
//! `TMPDIR` — a Builder whose first `cargo` comes ten minutes after launch is
//! the ordinary case, not an edge. So the worker's `RUSTC_WRAPPER` is pointed
//! at a **shim** instead: a link named `sccache` to this very executable
//! ([`install_shim`]), under which `loom-daemon` lands in [`dispatch_if_shim`]
//! before clap, puts `TMPDIR` back on the stable root and execs the real
//! `sccache` named by [`REAL_WRAPPER_ENV`] with argv, streams and exit status
//! untouched. Every server a worker starts, however late, inherits the stable
//! root; the shim lives beside it under
//! [`crate::native_state_reclaim::shared_sccache_shim_dir`], another non-hex
//! leaf the reaper never removes. Unlike the `gh` front it is never put on
//! `PATH`: it is only named as `RUSTC_WRAPPER`, so a bare `sccache` on the
//! worker's command line still resolves to the real one.
//!
//! On Linux a server also inherits the starting client's cgroup. A scoped
//! worker's clients connect to the launcher's private socket instead. The
//! launcher relays the stream and starts a missing server from outside the
//! disposable scope, including after idle shutdown (#17984).
//!
//! Limits, stated plainly:
//!
//! * a server that is *already* running keeps the environment it was started
//!   with — this seam cannot move it, only prevent the next one from being
//!   started badly;
//! * only a `RUSTC_WRAPPER` whose file name is `sccache` is acted on; an
//!   absent or different wrapper is a no-op;
//! * a failed or hung probe is logged once and never fails the launch, so the
//!   worker is not blocked by a cache — and so is a shim that cannot be
//!   installed, which leaves `RUSTC_WRAPPER` as it was;
//! * the shim is unix-only: elsewhere the launch seam is the whole of it, as
//!   before #17211.

use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub(super) mod relay;

/// The wrapper variable this seam keys on.
pub const WRAPPER_ENV: &str = "RUSTC_WRAPPER";
/// Names the real `sccache` the shim execs, set on the worker beside the
/// `RUSTC_WRAPPER` that points at the shim.
pub const REAL_WRAPPER_ENV: &str = "LOOM_SCCACHE_BIN";
/// Longest the start-and-probe call may take before it is killed and reported.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest stderr excerpt carried into the log line.
const STDERR_EXCERPT_BYTES: usize = 300;

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `RUSTC_WRAPPER` is not `sccache`: nothing was done.
    Skipped,
    /// No server was up; this call started one under the stable root.
    Started,
    /// A server was already up. Its environment is whatever it was started
    /// with — this seam did not and cannot change it.
    AlreadyRunning,
    /// The root could not be prepared or the probe failed; carries the reason.
    Unhealthy(String),
}

/// `value` as an sccache wrapper path, or `None` when it is unset, empty, or
/// names some other tool.
#[must_use]
pub fn sccache_wrapper(value: Option<&OsStr>) -> Option<PathBuf> {
    let path = Path::new(value.filter(|v| !v.is_empty())?);
    let name = path.file_name()?.to_str()?;
    matches!(name, "sccache" | "sccache.exe").then(|| path.to_path_buf())
}

/// Create `dir` (and parents) owner-only if absent, and require it to be a
/// real directory we own — a symlink or another user's directory under the
/// shared `/tmp` is refused rather than followed. An existing directory of
/// ours with looser bits is tightened to `0700` (the shared
/// [`private_directory_with`] sequence, #15187).
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        crate::native_tools::provision::private_directory_with(
            dir,
            crate::native_tools::provision::OnLoose::Tighten,
        )
        .map_err(std::io::Error::other)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn server_command(wrapper: &Path, stable: &Path) -> Command {
    let mut command = Command::new(wrapper);
    command
        .arg("--start-server")
        .env("TMPDIR", stable)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    // Own process group: a server this call starts must not share the
    // worker's group, or cancelling that one sweep (`kill(-pgid)`) would take
    // the host-shared server, and every other sweep's compiles, down with it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// Run `<wrapper> --start-server` with `TMPDIR=<stable>`, bounded by `timeout`.
/// Zero exit is [`Outcome::Started`]; a non-zero exit whose stderr says
/// `Address in use` is [`Outcome::AlreadyRunning`]; anything else is the reason.
fn probe(wrapper: &Path, stable: &Path, timeout: Duration) -> Result<Outcome, String> {
    let mut stderr = tempfile::tempfile().map_err(|e| format!("no scratch file: {e}"))?;
    let mut child = server_command(wrapper, stable)
        .stderr(
            stderr
                .try_clone()
                .map_err(|e| format!("no scratch file: {e}"))?,
        )
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", wrapper.display()))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("`--start-server` did not return in {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("cannot wait for `--start-server`: {e}")),
        }
    };
    if status.success() {
        return Ok(Outcome::Started);
    }
    let mut text = String::new();
    let _ = stderr.seek(SeekFrom::Start(0));
    let _ = stderr.take(4096).read_to_string(&mut text);
    let excerpt: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(STDERR_EXCERPT_BYTES)
        .collect();
    if excerpt.contains("Address in use") {
        return Ok(Outcome::AlreadyRunning);
    }
    Err(format!("`--start-server` exited {status}: {excerpt}"))
}

/// The seam with every input explicit, so a test needs no process env.
pub fn ensure_in(
    wrapper_env: Option<&OsStr>,
    stable: &Path,
    timeout: Duration,
    log: &mut dyn Write,
) -> Outcome {
    let Some(wrapper) = sccache_wrapper(wrapper_env) else {
        return Outcome::Skipped;
    };
    let result = ensure_private_dir(stable)
        .map_err(|e| format!("temp root {} unusable: {e}", stable.display()))
        .and_then(|()| probe(&wrapper, stable, timeout));
    match result {
        Ok(Outcome::Started) => {
            let _ =
                writeln!(log, "# LOOM_SCCACHE_SERVER started tmpdir={} (#15139)", stable.display());
            Outcome::Started
        }
        Ok(outcome) => {
            let _ = writeln!(
                log,
                "# LOOM_SCCACHE_SERVER already running (environment not changed by this launch) (#15139)"
            );
            outcome
        }
        Err(reason) => {
            let _ = writeln!(
                log,
                "# LOOM_SCCACHE_SERVER unhealthy: {reason} (#15139) — compiles through \
                 sccache may fail; not retried per crate"
            );
            Outcome::Unhealthy(reason)
        }
    }
}

/// The worker-spawn entry: acts on the ambient `RUSTC_WRAPPER`, with the
/// host's stable root, and points the worker's own `RUSTC_WRAPPER` at the
/// shim ([`install_shim`]) so a server its `cargo` starts later does not keep
/// the per-run `TMPDIR`. The worker's `TMPDIR` is not touched.
pub fn ensure(command: &mut Command, log: &mut dyn Write) -> Outcome {
    let real = shared_server_executable();
    #[cfg(target_os = "linux")]
    let nested = relay::inherited();
    #[cfg(not(target_os = "linux"))]
    let nested = false;
    // A nested launch already reaches the outer launcher's relay. Starting
    // another server here would put it inside the enclosing agent scope.
    let outcome = if nested && real.is_some() {
        Outcome::Skipped
    } else {
        ensure_in(
            real.as_deref().map(Path::as_os_str),
            &crate::native_state_reclaim::shared_sccache_tmp(),
            PROBE_TIMEOUT,
            log,
        )
    };
    let Some(real) = real else {
        return outcome;
    };
    #[cfg(unix)]
    {
        match install_shim() {
            Ok(link) => {
                command.env(WRAPPER_ENV, &link);
                command.env(REAL_WRAPPER_ENV, &real);
                let _ = writeln!(
                    log,
                    "# LOOM_SCCACHE_WRAPPER {} -> {} (#17211)",
                    link.display(),
                    real.display()
                );
            }
            Err(reason) => {
                let _ = writeln!(
                    log,
                    "# LOOM_SCCACHE_WRAPPER not installed: {reason} (#17211) — a server this \
                     worker's cargo starts lazily keeps this launch's TMPDIR"
                );
            }
        }
    }
    outcome
}

/// The `sccache` the host shares, as [`ensure`] acts on it: the real
/// wrapper behind the ambient `RUSTC_WRAPPER`. A step's process boundary
/// (`super::step_supervisor`) never signals a server running this
/// executable, and it is what [`ensure`] runs.
#[must_use]
pub fn shared_server_executable() -> Option<PathBuf> {
    real_wrapper(
        std::env::var_os(WRAPPER_ENV).as_deref(),
        std::env::var_os(REAL_WRAPPER_ENV).as_deref(),
        &shim_link(),
    )
}

/// The `sccache` the worker's compiles should reach: the ambient
/// `RUSTC_WRAPPER` itself, except when that already *is* the shim (`link`, a
/// launch nested in a dispatched worker's environment re-entering the seam),
/// in which case it is the one the enclosing launch named in
/// [`REAL_WRAPPER_ENV`]. `None` when `RUSTC_WRAPPER` is unset, empty or not
/// `sccache`: a contained launch that lost `RUSTC_WRAPPER` at its container
/// boundary but kept the `LOOM_*` name is left exactly as it was.
#[must_use]
pub fn real_wrapper(
    ambient: Option<&OsStr>,
    named: Option<&OsStr>,
    link: &Path,
) -> Option<PathBuf> {
    let wrapper = sccache_wrapper(ambient)?;
    if wrapper == link {
        sccache_wrapper(named)
    } else {
        Some(wrapper)
    }
}

/// Where the shim link lives: `sccache` under
/// [`crate::native_state_reclaim::shared_sccache_shim_dir`].
#[must_use]
pub fn shim_link() -> PathBuf {
    crate::native_state_reclaim::shared_sccache_shim_dir().join("sccache")
}

/// [`install_shim_in`] the host's shim directory.
///
/// # Errors
///
/// As [`install_shim_in`].
#[cfg(unix)]
pub fn install_shim() -> std::io::Result<PathBuf> {
    install_shim_in(&crate::native_state_reclaim::shared_sccache_shim_dir())
}

/// Make `dir/sccache` ([`shim_link`]'s shape) a symlink to this executable,
/// atomically, and return it. The directory is created owner-only first: a
/// link another user could swap would run their program on every compile.
///
/// # Errors
///
/// When the executable's path cannot be resolved, the directory cannot be
/// made private, or the link cannot be written.
#[cfg(unix)]
pub fn install_shim_in(dir: &Path) -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    ensure_private_dir(dir)?;
    let link = dir.join("sccache");
    if std::fs::read_link(&link).ok().as_deref() == Some(exe.as_path()) {
        return Ok(link);
    }
    let tmp = dir.join(format!(".sccache-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(&exe, &tmp)?;
    std::fs::rename(&tmp, &link)?;
    Ok(link)
}

/// When this process is the shim — `loom-daemon` started under the name
/// `sccache` — run the real `sccache` under the stable root and never
/// return. Called before clap parsing, like
/// [`crate::agent_gh::dispatch_if_front`], so `sccache`'s own flags never
/// meet `loom-daemon`'s parser.
pub fn dispatch_if_shim() {
    #[cfg(unix)]
    {
        let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let Some(argv0) = argv.first() else {
            return;
        };
        if sccache_wrapper(Some(argv0)).is_none() {
            return;
        }
        std::process::exit(run_shim(&argv[1..]));
    }
}

/// The shim's body on unix: `TMPDIR=<stable root> exec <real> args…`. Returns
/// only with an error status, never after `sccache` has run.
#[cfg(unix)]
fn run_shim(args: &[std::ffi::OsString]) -> i32 {
    use std::os::unix::process::CommandExt;
    /// `EX_CONFIG`: the shim was started with no real `sccache` to run, or
    /// with itself as the one to run.
    const EX_CONFIG: i32 = 78;
    /// The conventional "cannot execute" status, as the `gh` front reports it.
    const EX_CANNOT_EXEC: i32 = 127;
    let Some(real) = std::env::var_os(REAL_WRAPPER_ENV).filter(|value| !value.is_empty()) else {
        eprintln!(
            "loom-daemon: started as the sccache shim without {REAL_WRAPPER_ENV}; \
             run the real sccache directly"
        );
        return EX_CONFIG;
    };
    let real = PathBuf::from(real);
    if names_this_executable(&real) {
        eprintln!(
            "loom-daemon: {REAL_WRAPPER_ENV} names the shim itself ({}); not re-exec'ing it",
            real.display()
        );
        return EX_CONFIG;
    }
    let mut command = Command::new(&real);
    command.args(args);
    match shim_tmpdir(&crate::native_state_reclaim::shared_sccache_tmp()) {
        Some(stable) => {
            command.env("TMPDIR", stable);
        }
        None => {
            command.env_remove("TMPDIR");
        }
    }
    // `exec` keeps the pid, process group and fds, so cargo's cancel of the
    // compile and the exit status are the real sccache's own.
    let error = command.exec();
    eprintln!("sccache (loom shim): failed to exec {}: {error}", real.display());
    EX_CANNOT_EXEC
}

/// The `TMPDIR` the shim hands the real `sccache`: the stable root, made a
/// private directory if it is not one yet. A root that cannot be made one
/// yields `None` — the variable is dropped, so a lazily started server lands
/// on the platform default (`/tmp`) rather than back on the per-run
/// directory the reaper removes. Never a swept root, and never a failed
/// compile over a cache.
#[cfg(unix)]
fn shim_tmpdir(stable: &Path) -> Option<std::ffi::OsString> {
    ensure_private_dir(stable)
        .ok()
        .map(|()| stable.as_os_str().to_owned())
}

/// Whether `real` is this process's own executable — a shim whose real
/// `sccache` is the shim would `exec` itself without end. Both sides are
/// resolved, so a link to the executable counts as the executable.
#[cfg(unix)]
fn names_this_executable(real: &Path) -> bool {
    fn resolved(path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }
    resolved(real) == std::env::current_exe().ok().and_then(|exe| resolved(&exe))
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// A stand-in `sccache` that records the `TMPDIR` and argv it saw, then
    /// runs `body`.
    fn fake(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let path = bin.join("sccache");
        let script = format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"$TMPDIR\" \"$*\" > '{}'\n{body}\n",
            dir.join("seen").display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn run(wrapper: &Path, stable: &Path, log: &mut Vec<u8>) -> Outcome {
        ensure_in(Some(wrapper.as_os_str()), stable, Duration::from_secs(5), log)
    }

    #[test]
    fn wrapper_detection_matches_only_sccache() {
        assert!(sccache_wrapper(Some(OsStr::new("sccache"))).is_some());
        assert!(sccache_wrapper(Some(OsStr::new("/opt/homebrew/bin/sccache"))).is_some());
        assert!(sccache_wrapper(Some(OsStr::new("/usr/bin/ccache"))).is_none());
        assert!(sccache_wrapper(Some(OsStr::new("/x/sccache/rustc-wrap"))).is_none());
        assert!(sccache_wrapper(Some(OsStr::new(""))).is_none());
        assert!(sccache_wrapper(None).is_none());
    }

    #[test]
    fn a_non_sccache_wrapper_is_a_noop() {
        let temp = tempfile::tempdir().unwrap();
        let stable = temp.path().join("sccache-root");
        let mut log = Vec::new();
        let outcome = ensure_in(
            Some(OsStr::new("/usr/bin/ccache")),
            &stable,
            Duration::from_secs(1),
            &mut log,
        );
        assert_eq!(outcome, Outcome::Skipped);
        assert!(log.is_empty());
        assert!(!stable.exists(), "nothing is created when the wrapper is not sccache");
        assert_eq!(ensure_in(None, &stable, Duration::from_secs(1), &mut log), Outcome::Skipped);
    }

    #[test]
    fn the_server_is_started_with_the_stable_root_not_the_run_tmpdir() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(temp.path(), "exit 0");
        let stable = temp.path().join("loom-nt/sccache");
        let mut log = Vec::new();

        let outcome = run(&wrapper, &stable, &mut log);

        assert_eq!(outcome, Outcome::Started);
        let seen = std::fs::read_to_string(temp.path().join("seen")).unwrap();
        assert_eq!(seen.trim(), format!("{} --start-server", stable.display()));
        assert_eq!(std::fs::metadata(&stable).unwrap().permissions().mode() & 0o777, 0o700);
        let line = String::from_utf8(log).unwrap();
        assert!(line.contains("# LOOM_SCCACHE_SERVER started"), "{line}");
    }

    #[test]
    fn address_in_use_means_a_server_is_already_running() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(
            temp.path(),
            "echo 'sccache: error: Server startup failed: Address in use' >&2; exit 2",
        );
        let stable = temp.path().join("sccache-root");
        let mut log = Vec::new();

        assert_eq!(run(&wrapper, &stable, &mut log), Outcome::AlreadyRunning);
        let text = String::from_utf8(log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("already running"), "{text}");
        assert!(!text.contains("unhealthy"), "{text}");
    }

    #[test]
    fn a_failing_probe_logs_one_clear_line_and_is_not_retried() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(temp.path(), "echo 'sccache: boom' >&2; exit 2");
        let stable = temp.path().join("sccache-root");
        let mut log = Vec::new();

        let outcome = run(&wrapper, &stable, &mut log);

        let Outcome::Unhealthy(reason) = outcome else {
            panic!("expected Unhealthy");
        };
        assert!(reason.contains("sccache: boom"), "{reason}");
        let text = String::from_utf8(log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("unhealthy"), "{text}");
    }

    #[test]
    fn a_hung_probe_is_killed_at_the_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(temp.path(), "exec sleep 30");
        let stable = temp.path().join("sccache-root");
        let mut log = Vec::new();

        let started = Instant::now();
        let outcome =
            ensure_in(Some(wrapper.as_os_str()), &stable, Duration::from_millis(300), &mut log);

        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(matches!(outcome, Outcome::Unhealthy(r) if r.contains("did not return")));
    }

    #[test]
    fn a_symlinked_root_is_refused_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(temp.path(), "exit 0");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let stable = temp.path().join("sccache-root");
        std::os::unix::fs::symlink(&elsewhere, &stable).unwrap();
        let mut log = Vec::new();

        let outcome = run(&wrapper, &stable, &mut log);

        assert!(matches!(outcome, Outcome::Unhealthy(r) if r.contains("unusable")));
        assert!(!temp.path().join("seen").exists(), "the probe never ran");
    }

    #[test]
    fn a_loose_existing_root_is_tightened() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = fake(temp.path(), "exit 0");
        let stable = temp.path().join("sccache-root");
        std::fs::create_dir_all(&stable).unwrap();
        std::fs::set_permissions(&stable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut log = Vec::new();

        assert_eq!(run(&wrapper, &stable, &mut log), Outcome::Started);
        assert_eq!(std::fs::metadata(&stable).unwrap().permissions().mode() & 0o777, 0o700);
    }

    // #17211 — the worker-side shim: a server the worker's own `cargo`
    // starts after the seam's one has idled out must not keep the per-run
    // `TMPDIR`.

    fn this_executable() -> PathBuf {
        std::env::current_exe().unwrap().canonicalize().unwrap()
    }

    #[test]
    fn the_real_wrapper_is_the_ambient_sccache_unless_that_is_already_the_shim() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("sccache-shim/sccache");
        let real = OsStr::new("/opt/homebrew/bin/sccache");

        assert_eq!(
            real_wrapper(Some(real), None, &link),
            Some(PathBuf::from(real)),
            "an ordinary launch: the ambient wrapper is the real sccache"
        );
        assert_eq!(
            real_wrapper(Some(link.as_os_str()), Some(real), &link),
            Some(PathBuf::from(real)),
            "a launch nested in a worker reaches the sccache the enclosing one named"
        );
        assert_eq!(
            real_wrapper(Some(link.as_os_str()), None, &link),
            None,
            "the shim with nothing behind it is not wrapped again"
        );
        assert_eq!(
            real_wrapper(None, Some(real), &link),
            None,
            "a launch that lost RUSTC_WRAPPER at a container boundary is left alone"
        );
        assert_eq!(real_wrapper(Some(OsStr::new("")), Some(real), &link), None);
        assert_eq!(
            real_wrapper(Some(OsStr::new("/usr/bin/ccache")), Some(real), &link),
            None,
            "a non-sccache wrapper is never replaced"
        );
    }

    #[test]
    #[serial(native_state_reclaim_env)]
    fn the_shim_link_lives_beside_the_stable_root_under_a_name_the_sweep_skips() {
        let temp = tempfile::tempdir().unwrap();
        let _base = crate::env_test_support::EnvGuard::set(
            crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
            temp.path().join("loom-nt"),
        );

        let link = shim_link();

        assert_eq!(link, temp.path().join("loom-nt/sccache-shim/sccache"));
        let stable = crate::native_state_reclaim::shared_sccache_tmp();
        assert_eq!(
            link.parent().unwrap().parent(),
            stable.parent(),
            "under the same base as the server's stable root"
        );
        assert_ne!(link.parent().unwrap(), stable.parent().unwrap());
        assert!(!crate::native_state_reclaim::is_pinned_tmp_entry_id(
            link.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        ));
        assert!(!stable.parent().unwrap().exists(), "resolving either path creates nothing");
    }

    #[test]
    fn the_shim_link_is_a_private_symlink_to_this_executable() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("sccache-shim");

        let link = install_shim_in(&dir).unwrap();

        assert_eq!(link, dir.join("sccache"));
        assert_eq!(std::fs::read_link(&link).unwrap(), this_executable());
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let before = std::fs::symlink_metadata(&link).unwrap().ino();
        assert_eq!(install_shim_in(&dir).unwrap(), link);
        assert_eq!(
            std::fs::symlink_metadata(&link).unwrap().ino(),
            before,
            "an installed shim is left in place"
        );
    }

    #[test]
    fn a_stale_shim_link_is_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("sccache-shim");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("/nonexistent/loom-daemon", dir.join("sccache")).unwrap();

        let link = install_shim_in(&dir).unwrap();

        assert_eq!(std::fs::read_link(&link).unwrap(), this_executable());
    }

    #[test]
    fn a_symlinked_shim_directory_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let dir = temp.path().join("sccache-shim");
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();

        assert!(install_shim_in(&dir).is_err());
        assert!(!elsewhere.join("sccache").exists(), "nothing is written through the link");
    }

    #[test]
    fn the_shim_hands_sccache_the_stable_root_as_tmpdir() {
        let temp = tempfile::tempdir().unwrap();
        let stable = temp.path().join("loom-nt/sccache");

        let tmpdir = shim_tmpdir(&stable).unwrap();

        assert_eq!(tmpdir, stable.as_os_str());
        assert_eq!(
            std::fs::metadata(&stable).unwrap().permissions().mode() & 0o777,
            0o700,
            "created owner-only for the server to use"
        );
    }

    #[test]
    fn an_unusable_stable_root_drops_tmpdir_rather_than_keep_the_per_run_one() {
        let temp = tempfile::tempdir().unwrap();
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let stable = temp.path().join("sccache");
        std::os::unix::fs::symlink(&elsewhere, &stable).unwrap();

        assert_eq!(shim_tmpdir(&stable), None);
    }

    #[test]
    fn a_shim_never_re_executes_itself() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("sccache");
        std::os::unix::fs::symlink(this_executable(), &alias).unwrap();

        assert!(names_this_executable(&this_executable()));
        assert!(names_this_executable(&alias), "through a link to it too");
        assert!(!names_this_executable(Path::new("/nonexistent/sccache")));
    }

    #[test]
    #[serial(native_state_reclaim_env)]
    fn a_dispatched_worker_gets_the_shim_as_its_rustc_wrapper() {
        let temp = tempfile::tempdir().unwrap();
        let _base = crate::env_test_support::EnvGuard::set(
            crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
            temp.path().join("loom-nt"),
        );
        let wrapper = fake(temp.path(), "exit 0");
        let _wrapper = crate::env_test_support::EnvGuard::set(WRAPPER_ENV, &wrapper);
        let _named = crate::env_test_support::EnvGuard::clear(&[REAL_WRAPPER_ENV]);
        let mut command = Command::new("true");
        let mut log = Vec::new();

        let outcome = ensure(&mut command, &mut log);

        assert_eq!(outcome, Outcome::Started);
        let env: std::collections::HashMap<_, _> = command.get_envs().collect();
        let shim = temp.path().join("loom-nt/sccache-shim/sccache");
        assert_eq!(
            env.get(OsStr::new(WRAPPER_ENV)),
            Some(&Some(shim.as_os_str())),
            "the worker's cargo reaches sccache through the shim"
        );
        assert_eq!(
            env.get(OsStr::new(REAL_WRAPPER_ENV)),
            Some(&Some(wrapper.as_os_str())),
            "and the shim reaches the real sccache the host provisioned"
        );
        assert_eq!(std::fs::read_link(&shim).unwrap(), this_executable());
        let seen = std::fs::read_to_string(temp.path().join("seen")).unwrap();
        assert_eq!(
            seen.trim(),
            format!("{} --start-server", temp.path().join("loom-nt/sccache").display()),
            "the seam's own start still runs under the stable root"
        );
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("# LOOM_SCCACHE_SERVER started"), "{text}");
        assert!(text.contains("# LOOM_SCCACHE_WRAPPER"), "{text}");
    }

    #[test]
    #[serial(native_state_reclaim_env)]
    fn a_nested_launch_keeps_one_shim_and_the_real_sccache_behind_it() {
        let temp = tempfile::tempdir().unwrap();
        let _base = crate::env_test_support::EnvGuard::set(
            crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
            temp.path().join("loom-nt"),
        );
        let wrapper = fake(temp.path(), "exit 0");
        let shim = temp.path().join("loom-nt/sccache-shim/sccache");
        let _wrapper = crate::env_test_support::EnvGuard::set(WRAPPER_ENV, &shim);
        let _named = crate::env_test_support::EnvGuard::set(REAL_WRAPPER_ENV, &wrapper);
        let mut command = Command::new("true");
        let mut log = Vec::new();

        let outcome = ensure(&mut command, &mut log);

        assert_eq!(outcome, Outcome::Started);
        let env: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(env.get(OsStr::new(WRAPPER_ENV)), Some(&Some(shim.as_os_str())));
        assert_eq!(env.get(OsStr::new(REAL_WRAPPER_ENV)), Some(&Some(wrapper.as_os_str())));
    }

    #[test]
    #[serial(native_state_reclaim_env)]
    fn a_launch_without_an_sccache_wrapper_gets_no_shim_even_when_one_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let _base = crate::env_test_support::EnvGuard::set(
            crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
            temp.path().join("loom-nt"),
        );
        let wrapper = fake(temp.path(), "exit 0");
        let _wrapper = crate::env_test_support::EnvGuard::clear(&[WRAPPER_ENV]);
        let _named = crate::env_test_support::EnvGuard::set(REAL_WRAPPER_ENV, &wrapper);
        let mut command = Command::new("true");
        let mut log = Vec::new();

        assert_eq!(ensure(&mut command, &mut log), Outcome::Skipped);
        assert!(command.get_envs().next().is_none(), "RUSTC_WRAPPER stays unset");
        assert!(log.is_empty());
        assert!(!temp.path().join("seen").exists(), "nothing is started");
        assert!(!temp.path().join("loom-nt/sccache-shim").exists(), "no shim is installed");
    }
}
