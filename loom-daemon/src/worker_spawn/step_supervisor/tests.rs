//! #17984's regression tests: the production launch path, with a fixture in
//! place of the harness. Linux only — the boundary is a Linux subreaper, and
//! the launcher's entry point is re-run as a child process of this test
//! binary, exactly as `spawn-worker.sh` runs `loom-daemon spawn-worker`.
//!
//! Every process a test signals here is one the test's own fixture started:
//! the launcher it spawned (the leader of a process group it created) and,
//! by executable and argument, the detached `sleep` the fixture leaves.

use super::*;
use crate::env_test_support::EnvGuard;
use crate::sweep_registry::test_support::{
    insert_running_with_pid_at, install_runtime_admission_fixture, read_pid_file, track_spawned,
};
use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
use crate::types::{SweepKind, SweepState};
use serial_test::serial;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// This binary's path to the fixture process below.
const FIXTURE_TEST: &str = "worker_spawn::step_supervisor::tests::step_boundary_fixture_process";

/// The grace under test: short, so a leftover that ignores TERM is killed
/// quickly rather than after the production default.
const GRACE_MS: &str = "300";

/// Bounds an observation of a fixture that is still starting under load.
const START_TIMEOUT_MS: u64 = 60_000;

/// A fixture in place of the harness. It detaches a tool child whose
/// launching shell exits at once, records what it observes, keeps working
/// until released, and exits 7. The native arm is asked for its version
/// first (`opencode_version::detect`).
const HARNESS: &str = r#"#!/usr/bin/env bash
d="$LOOM_TEST_BOUNDARY_DIR"
if [[ "${1:-}" == --version ]]; then echo 1.18.31; exit 0; fi
if [[ -n "${LOOM_TEST_BOUNDARY_NEST:-}" ]]; then
    # A second launcher between this step's supervisor and the harness.
    nest="$LOOM_TEST_BOUNDARY_NEST"
    unset LOOM_TEST_BOUNDARY_NEST
    exec "$nest" --exact worker_spawn::step_supervisor::tests::step_boundary_fixture_process --nocapture
fi
printf '%s\n' "$$" >"$d/harness.pid"
printf '%s\n' "$PPID" >"$d/harness.ppid"
printf '%s\n' "${LOOM_AGENT_SCOPE_UNIT:-unset}" >"$d/scope-unit"
printf '%s\n' "$*" >"$d/argv"
case "${LOOM_TEST_BOUNDARY_TERM:-}" in
    ignore)
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; trap "" TERM; exec sleep 300' _ "$d" &)
        ;;
    spare)
        # A server, and a compile it runs for another step's client.
        (SCCACHE_START_SERVER=1 setsid "$LOOM_TEST_BOUNDARY_SPARE_EXE" -c 'echo "$$" >"$1/orphan.pid"
            env -u SCCACHE_START_SERVER bash -c "while [[ ! -e \$1/compile ]]; do sleep 0.05; done; echo ok >\$1/object" _ "$1" &
            echo "$!" >"$1/compiler.pid"; wait; exec sleep 300' _ "$d" &)
        while [[ ! -s "$d/compiler.pid" ]]; do sleep 0.02; done
        ;;
    slow-exit)
        # Outlasts the leftover timeout, waiting without a child process.
        mkfifo "$d/idle"
        exec 9<>"$d/idle"
        trap 'read -r -t 12 -u 9; exit 5' TERM
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; exec sleep 300' _ "$d" &)
        ;;
    checkpoint)
        # The handler restores the default disposition before saving work.
        # A second TERM during the save kills the process.
        trap 'trap - TERM; sleep 0.5; echo saved >"$d/checkpoint"; exit 5' TERM
        bash -c 'trap "trap - TERM; sleep 0.5; echo saved >$1/group-checkpoint; exit" TERM
            echo ready >"$1/group-ready"; while :; do sleep 0.05; done' _ "$d" &
        (setsid bash -c 'trap "trap - TERM; sleep 0.5; echo saved >$1/detached-checkpoint; exit" TERM
            echo "$$" >"$1/orphan.pid"; while :; do sleep 0.05; done' _ "$d" &)
        ;;
    delegate)
        # The handler waits on a helper that outlasts the leftover grace.
        trap 'bash -c "sleep 1.5; echo saved >$d/checkpoint"; exit 5' TERM
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; exec sleep 300' _ "$d" &)
        ;;
    interrupt)
        # A second INT during the save kills the process.
        mkfifo "$d/idle"
        exec 9<>"$d/idle"
        checkpoint_int() {
            trap - INT
            read -r -t 0.5 -u 9
            if [[ -e "$d/checkpoint" ]]; then echo saved >"$d/second-checkpoint"; exit 5; fi
            trap checkpoint_int INT
            echo saved >"$d/checkpoint"
        }
        trap checkpoint_int INT
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; exec sleep 300' _ "$d" &)
        ;;
    stubborn)
        trap "" TERM
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; exec sleep 300' _ "$d" &)
        ;;
    *)
        (setsid bash -c 'printf "%s\n" "$$" >"$1/orphan.pid"; exec sleep 300' _ "$d" &)
        ;;
esac
while [[ ! -e "$d/release" ]]; do printf 'x' >>"$d/progress"; sleep 0.05; done
exit 7
"#;

/// The launcher's entry point, run as a child process: what
/// `spawn-worker.sh` execs into, with `arm` selecting the harness.
#[test]
fn step_boundary_fixture_process() {
    let Ok(arm) = std::env::var("LOOM_TEST_BOUNDARY_ARM") else {
        return;
    };
    let scripts = PathBuf::from(std::env::var_os("LOOM_TEST_BOUNDARY_SCRIPTS").unwrap());
    let args: Vec<std::ffi::OsString> = match arm.as_str() {
        // The native harness: OpenCode's own profile and prompt contract.
        "native" => vec!["--profile", "started", "-p", "fixture"],
        // A shell adapter: `scripts/spawn-<runtime>.sh`.
        _ => vec!["-p", "fixture"],
    }
    .into_iter()
    .map(Into::into)
    .collect();
    crate::worker_spawn::cli(crate::worker_spawn::WorkerArgs {
        scripts_dir: Some(scripts),
        args,
    })
    .unwrap();
}

/// One supervised step a test launched, with what its fixture observed.
struct Step {
    /// The launcher: the daemon's tracked child, the step's process-group
    /// leader and, on Linux, its subreaper.
    pid: u32,
    /// Held when the test launched the step itself; a registry that
    /// launched it keeps the handle instead.
    child: Option<Child>,
    dir: PathBuf,
    harness: u32,
    orphan: u32,
}

impl Step {
    fn supervisor(&self) -> u32 {
        self.pid
    }

    /// `(ppid, pgid)` of a live process.
    fn stat(pid: u32) -> Option<(u32, u32)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_whitespace().skip(1);
        let ppid = fields.next()?.parse().ok()?;
        let pgid = fields.next()?.parse().ok()?;
        Some((ppid, pgid))
    }

    /// The detached child's parent is this step's supervisor.
    fn orphan_is_adopted(&self) -> bool {
        Self::stat(self.orphan) == Some((self.supervisor(), self.orphan))
    }

    /// The copied executable unique to the shared-server scenario.
    fn is_fixture_server(&self) -> bool {
        let expected = self.dir.parent().unwrap().join("sccache");
        std::fs::canonicalize(expected).is_ok_and(|exe| {
            std::fs::read_link(format!("/proc/{}/exe", self.orphan)).is_ok_and(|live| live == exe)
        })
    }

    fn progress(&self) -> usize {
        std::fs::read(self.dir.join("progress"))
            .map(|bytes| bytes.len())
            .unwrap_or(0)
    }

    fn release(&self) {
        std::fs::write(self.dir.join("release"), b"go\n").unwrap();
    }

    /// Wait until the fixture's detached child has been adopted by the
    /// step's supervisor: its launching shell is gone and its parent is the
    /// launcher the daemon tracks.
    fn wait_until_adopted(&self) -> bool {
        wait_up_to(|| self.orphan_is_adopted())
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        // The group this test created: the launcher and everything the
        // harness forked inside it. The detached child left that group on
        // purpose (`setsid`) and is addressed by what it is running.
        if let Some((ppid, pgid)) = Self::stat(self.pid) {
            if pgid == self.pid && ppid == std::process::id() {
                // SAFETY: the group's leader is this test's own live child.
                unsafe {
                    libc::kill(-i32::try_from(pgid).expect("valid Linux pgid"), libc::SIGKILL);
                }
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.orphan > 1 && (is_fixture_sleeper(self.orphan) || self.is_fixture_server()) {
            // SAFETY: the recorded pid still runs the fixture's sleeper or server.
            unsafe {
                libc::kill(i32::try_from(self.orphan).expect("valid Linux pid"), libc::SIGKILL);
            }
        }
    }
}

/// Whether `pid` is the fixture's `sleep 300` in its own session.
fn is_fixture_sleeper(pid: u32) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let fields: Vec<&[u8]> = cmdline
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    fields.len() == 2
        && fields[0].ends_with(b"sleep")
        && fields[1] == b"300"
        && Step::stat(pid).is_some_and(|(_, pgid)| pgid == pid)
}

fn wait_up_to(mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(START_TIMEOUT_MS) {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    condition()
}

/// Whether `pid` is gone from the process table: exited AND reaped.
fn is_gone(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

/// A directory holding the launcher's scripts: the fixture harness as a
/// shell adapter (`spawn-fixture.sh`) and as a native harness binary.
fn scripts(root: &Path) -> PathBuf {
    let dir = root.join("scripts");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["spawn-fixture.sh", "harness"] {
        let path = dir.join(name);
        std::fs::write(&path, HARNESS).unwrap();
        make_executable(&path);
    }
    dir
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

/// The environment every launch here gets: what the daemon hands a step,
/// minus the host. The per-launch native state root is moved under `root`
/// so nothing a launcher writes lands in `/tmp/loom-nt`.
fn daemon_environment(command: &mut Command, root: &Path) {
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("LOOM_WORKSPACE", root)
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("LOOM_SHARED_API_KEYS_DIR", "")
        // No systemd scope from a test: the boundary under test is the
        // subreaper, not the cgroup.
        .env("LOOM_AGENT_SCOPE", "0")
        .env(
            crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
            root.join("native-state"),
        )
        .env(GRACE_ENV, GRACE_MS);
}

/// The launcher as the daemon's `spawn-worker.sh` runs it: the fixture
/// process above in place of `loom-daemon spawn-worker`, in a process group
/// of its own.
fn launcher(arm: &str, dir: &Path, scripts: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", FIXTURE_TEST, "--nocapture"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(dir.join("driver.log")).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(dir.join("driver.err")).unwrap()))
        .process_group(0);
    // A `Command` applies its environment edits in call order: the clear
    // first, then everything this launch is given.
    daemon_environment(&mut command, dir.parent().unwrap());
    command
        .env("LOOM_TEST_BOUNDARY_ARM", arm)
        .env("LOOM_TEST_BOUNDARY_DIR", dir)
        .env("LOOM_TEST_BOUNDARY_SCRIPTS", scripts);
    match arm {
        "native" => command
            .env("LOOM_RUNTIME", "opencode")
            .env("LOOM_OPENCODE_BIN", scripts.join("harness")),
        _ => command.env("LOOM_RUNTIME", "fixture"),
    };
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// What the launcher and the harness wrote, for a failure message.
fn driver_log(dir: &Path) -> String {
    ["driver.log", "driver.err", "sweep.log"]
        .into_iter()
        .map(|name| {
            let text = std::fs::read_to_string(dir.join(name))
                .unwrap_or_default()
                .lines()
                .take(40)
                .collect::<Vec<_>>()
                .join("\n");
            format!("--- {name} ---\n{text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn observe(dir: &Path) -> (u32, u32) {
    let harness = read_pid_file(&dir.join("harness.pid"), START_TIMEOUT_MS)
        .unwrap_or_else(|| panic!("no harness started: {}", driver_log(dir)));
    let orphan = read_pid_file(&dir.join("orphan.pid"), START_TIMEOUT_MS)
        .unwrap_or_else(|| panic!("the fixture detached no child: {}", driver_log(dir)));
    (harness, orphan)
}

/// Launch one step through the production path and wait for its fixture's
/// detached child to be adopted by the step.
fn launch(root: &Path, arm: &str, env: &[(&str, &str)]) -> Step {
    let dir = root.join(arm);
    std::fs::create_dir_all(&dir).unwrap();
    let child = launcher(arm, &dir, &scripts(root), env).spawn().unwrap();
    let step = step_with(child.id(), Some(child), dir);
    assert!(
        step.wait_until_adopted(),
        "the detached child was not adopted by its step: {:?}; {}",
        Step::stat(step.orphan),
        driver_log(&step.dir)
    );
    step
}

/// A step whose launcher is `pid` (held by `child`, or by the registry that
/// spawned it), once its fixture has recorded itself.
fn step_with(pid: u32, child: Option<Child>, dir: PathBuf) -> Step {
    let (harness, orphan) = observe(&dir);
    Step {
        pid,
        child,
        dir,
        harness,
        orphan,
    }
}

/// The native arm's model profile: an OpenCode provider on the fixture.
fn native_profile(root: &Path) {
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(
        root.join(".loom/config.json"),
        r#"{"runtimes":{"modelProfiles":{"started":{"model":"fixture-model","providers":{"opencode":"fixture"}}}}}"#,
    )
    .unwrap();
}

/// AC1 and AC4 (normal exit): a tool process the step detaches is adopted by
/// the step's own supervisor while the step runs, ends with it, and the
/// step's result is still the harness's own. Both production launch paths.
#[test]
fn detached_tool_child_belongs_to_its_step_and_ends_with_it() {
    for arm in ["shell", "native"] {
        let root = tempfile::tempdir().unwrap();
        if arm == "native" {
            native_profile(root.path());
        }
        let mut step = launch(
            root.path(),
            arm,
            &[("LOOM_AGENT_SCOPE_UNIT", "loom-agent-step-builder-7.scope")],
        );
        let supervisor = step.supervisor();
        let (harness_ppid, harness_pgid) = Step::stat(step.harness).unwrap();
        assert_eq!(
            harness_ppid, supervisor,
            "{arm}: the harness runs under the launcher the daemon tracks"
        );
        assert_eq!(
            harness_pgid, supervisor,
            "{arm}: the harness stays in the step's process group, so the daemon's group signal reaches it"
        );
        assert_eq!(
            Step::stat(step.orphan),
            Some((supervisor, step.orphan)),
            "{arm}: the detached child's parent is its own step, in a session of its own"
        );
        assert_ne!(supervisor, 1, "{arm}: the user manager or init adopted nothing");
        let observed = std::fs::read_to_string(step.dir.join("scope-unit")).unwrap();
        let argv = std::fs::read_to_string(step.dir.join("argv")).unwrap();
        match arm {
            // The shell adapter names the scope; the boundary passes it through.
            "shell" => {
                assert_eq!(observed, "loom-agent-step-builder-7.scope\n");
                assert_eq!(argv, "-p fixture\n");
            }
            // The native harness: its argv is OpenCode's own, untouched.
            _ => assert!(argv.starts_with("run --format json --dir "), "{argv}"),
        }
        assert!(step.progress() > 0, "{arm}: the step is at work");

        step.release();
        let status = step.child.as_mut().unwrap().wait().unwrap();
        assert_eq!(
            status.code(),
            Some(7),
            "{arm}: the step's result is the harness's own exit; {}",
            driver_log(&step.dir)
        );
        assert!(
            is_gone(step.orphan),
            "{arm}: nothing the step started outlives it (the leftover honored TERM)"
        );
        assert!(is_gone(step.harness), "{arm}: the harness is reaped with its step");
    }
}

/// AC4 (normal exit, the escalation): a leftover that ignores TERM is killed
/// once the grace has passed, and only then is the step reported exited.
#[test]
fn a_leftover_that_ignores_term_is_killed_after_the_grace() {
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "ignore")]);
    assert!(step.orphan_is_adopted());

    step.release();
    let start = Instant::now();
    let status = step.child.as_mut().unwrap().wait().unwrap();
    assert_eq!(status.code(), Some(7), "{}", driver_log(&step.dir));
    assert!(
        start.elapsed() >= Duration::from_millis(300),
        "the grace was given before the kill"
    );
    assert!(start.elapsed() < Duration::from_secs(20), "the kill came soon after");
    assert!(is_gone(step.orphan), "the leftover was killed, not left behind");
}

/// AC4 (the shared build cache): neither the shared `sccache` server nor the
/// compile it is running for someone else is signalled when the step that
/// started it ends, however `RUSTC_WRAPPER` spells it.
#[test]
fn the_shared_sccache_server_and_its_compile_outlive_the_step() {
    for bare in [false, true] {
        let root = tempfile::tempdir().unwrap();
        // The copied shell stands in for the server's executable.
        let sccache = root.path().join("sccache");
        std::fs::copy("/bin/bash", &sccache).unwrap();
        make_executable(&sccache);
        let exe = sccache.display().to_string();
        let wrapper = if bare { "sccache" } else { &exe };
        let path = format!("{}:/usr/bin:/bin", root.path().display());
        let mut step = launch(
            root.path(),
            "shell",
            &[
                ("LOOM_TEST_BOUNDARY_TERM", "spare"),
                ("LOOM_TEST_BOUNDARY_SPARE_EXE", &exe),
                ("RUSTC_WRAPPER", wrapper),
                ("PATH", &path),
            ],
        );
        assert!(step.orphan_is_adopted());

        step.release();
        let status = step.child.as_mut().unwrap().wait().unwrap();
        assert_eq!(status.code(), Some(7), "{}", driver_log(&step.dir));
        let (ppid, _) = Step::stat(step.orphan).expect("the server survived its step's end");
        assert_ne!(ppid, step.supervisor(), "and was left to whatever adopts it next");
        assert!(step.is_fixture_server(), "the survivor is the fixture's server executable");
        std::fs::write(step.dir.join("compile"), b"go\n").unwrap();
        assert!(
            wait_up_to(|| step.dir.join("object").exists()),
            "bare={bare}: the server's compile finished after the step ended"
        );
    }
}

/// A group cancellation must not interrupt a one-shot handler with a second
/// TERM, and a TERM to the launcher alone (`docker stop`, a plain `kill`)
/// must reach members of its group too.
#[test]
fn cancellation_delivers_one_term_per_process_and_preserves_the_checkpoint() {
    for group in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut step = launch(
            root.path(),
            "shell",
            &[
                ("LOOM_TEST_BOUNDARY_TERM", "checkpoint"),
                (GRACE_ENV, "2000"),
            ],
        );
        assert!(wait_up_to(|| step.dir.join("group-ready").exists() && step.progress() > 0));
        if group {
            assert!(crate::sweep_registry::reaper::send_group_signal(step.pid, libc::SIGTERM));
        } else {
            assert!(crate::sweep_registry::reaper::send_signal(step.pid, libc::SIGTERM));
        }
        let child = step.child.as_mut().unwrap();
        assert!(wait_up_to(|| child.try_wait().unwrap().is_some()));
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(5), "group={group}: {}", driver_log(&step.dir));
        for name in ["checkpoint", "group-checkpoint", "detached-checkpoint"] {
            assert_eq!(
                std::fs::read_to_string(step.dir.join(name)).unwrap(),
                "saved\n",
                "group={group}, {name}"
            );
        }
        assert!(is_gone(step.orphan));
    }
}

/// Cancel a step the way the daemon does, TERM to its group, and wait past
/// the point where leftovers are given up on.
fn term_and_outwait(step: &mut Step) {
    // SAFETY: the group's leader is this test's own live child.
    unsafe { libc::kill(-i32::try_from(step.pid).unwrap(), libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(10_800));
    assert!(
        step.child.as_mut().unwrap().try_wait().unwrap().is_none(),
        "the launcher reported an exit while its harness was running; {}",
        driver_log(&step.dir)
    );
    assert!(Step::stat(step.harness).is_some());
}

/// A graceful shutdown longer than the leftover timeout is still reported by
/// the harness's own status.
#[test]
fn a_slow_harness_shutdown_is_waited_for() {
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "slow-exit")]);
    term_and_outwait(&mut step);
    let status = step.child.as_mut().unwrap().wait().unwrap();
    assert_eq!(status.code(), Some(5), "{}", driver_log(&step.dir));
    assert!(is_gone(step.orphan));
}

/// A harness that ignores TERM stays the daemon's to escalate.
#[test]
fn a_harness_ignoring_term_is_held_until_the_daemon_kills_the_group() {
    use std::os::unix::process::ExitStatusExt;
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "stubborn")]);
    term_and_outwait(&mut step);
    // SAFETY: as above.
    unsafe { libc::kill(-i32::try_from(step.pid).unwrap(), libc::SIGKILL) };
    let status = step.child.as_mut().unwrap().wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(wait_up_to(|| Step::stat(step.harness).is_none()));
}

/// The leftover grace does not cut short what a live harness is waiting on.
#[test]
fn a_checkpoint_delegated_to_a_child_keeps_the_daemon_s_grace() {
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "delegate")]);
    assert!(wait_up_to(|| step.progress() > 0));
    assert!(crate::sweep_registry::reaper::send_group_signal(step.pid, libc::SIGTERM));
    let status = step.child.as_mut().unwrap().wait().unwrap();
    assert_eq!(status.code(), Some(5), "{}", driver_log(&step.dir));
    assert_eq!(std::fs::read_to_string(step.dir.join("checkpoint")).unwrap(), "saved\n");
    assert!(is_gone(step.orphan));
}

/// An entry with no process group (recovered from the journal) escalates to
/// the launcher's pid alone; the harness must not outlive the cancellation.
#[test]
fn a_single_pid_escalation_ends_the_whole_step() {
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "stubborn")]);
    assert!(wait_up_to(|| step.progress() > 0));
    let mut registry = SweepRegistry::new(SweepRegistryConfig::new(root.path().to_path_buf()));
    let id = insert_running_with_pid_at(&mut registry, 17984, 1, step.pid, chrono::Utc::now());

    let outcome = registry.cancel(&id, Duration::from_secs(1)).unwrap();

    assert!(outcome.sigkill_sent);
    let ended = |pid| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map_or(true, |stat| stat.rsplit(')').next().unwrap().trim().starts_with('Z'))
    };
    assert!(ended(step.harness), "the harness outlived its cancellation");
    assert!(ended(step.orphan));
    step.child.as_mut().unwrap().wait().unwrap();
}

/// A group INT has reached the harness already; it is not sent again.
#[test]
fn a_group_interrupt_is_delivered_once() {
    let root = tempfile::tempdir().unwrap();
    let mut step = launch(root.path(), "shell", &[("LOOM_TEST_BOUNDARY_TERM", "interrupt")]);
    assert!(wait_up_to(|| step.progress() > 0));
    assert!(crate::sweep_registry::reaper::send_group_signal(step.pid, libc::SIGINT));
    assert!(wait_up_to(|| step.dir.join("checkpoint").exists()));
    // A later INT to the launcher alone still needs forwarding.
    assert!(crate::sweep_registry::reaper::send_signal(step.pid, libc::SIGINT));
    let child = step.child.as_mut().unwrap();
    assert!(wait_up_to(|| child.try_wait().unwrap().is_some()));
    assert_eq!(child.wait().unwrap().code(), Some(5), "{}", driver_log(&step.dir));
    assert_eq!(std::fs::read_to_string(step.dir.join("second-checkpoint")).unwrap(), "saved\n");
}

/// Two nested supervisors give each process one TERM between them.
#[test]
fn nested_supervisors_deliver_one_term_per_process() {
    for group in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shell");
        std::fs::create_dir_all(&dir).unwrap();
        let test_bin = std::env::current_exe().unwrap();
        let env = [
            ("LOOM_TEST_BOUNDARY_TERM", "checkpoint"),
            ("LOOM_TEST_BOUNDARY_NEST", test_bin.to_str().unwrap()),
            (GRACE_ENV, "2000"),
        ];
        let child = launcher("shell", &dir, &scripts(root.path()), &env)
            .spawn()
            .unwrap();
        let mut step = step_with(child.id(), Some(child), dir);
        assert!(wait_up_to(|| step.dir.join("group-ready").exists() && step.progress() > 0));
        if group {
            assert!(crate::sweep_registry::reaper::send_group_signal(step.pid, libc::SIGTERM));
        } else {
            assert!(crate::sweep_registry::reaper::send_signal(step.pid, libc::SIGTERM));
        }
        let child = step.child.as_mut().unwrap();
        assert!(wait_up_to(|| child.try_wait().unwrap().is_some()));
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(5), "group={group}: {}", driver_log(&step.dir));
        for name in ["checkpoint", "group-checkpoint", "detached-checkpoint"] {
            assert_eq!(
                std::fs::read_to_string(step.dir.join(name)).unwrap_or_default(),
                "saved\n",
                "group={group}, {name}"
            );
        }
    }
}

/// The daemon's cancel grace can be shorter than the leftover grace, and the
/// harness gone by the time the group is SIGKILLed: what it detached must
/// still end.
#[test]
fn a_group_escalation_ends_what_the_harness_detached() {
    let root = tempfile::tempdir().unwrap();
    let env = [("LOOM_TEST_BOUNDARY_TERM", "ignore"), (GRACE_ENV, "30000")];
    let mut step = launch(root.path(), "shell", &env);
    assert!(wait_up_to(|| step.progress() > 0));
    let mut registry = SweepRegistry::new(SweepRegistryConfig::new(root.path().to_path_buf()));
    let kind = SweepKind::PrSet(Vec::new());
    let log = step.dir.join("sweep.log");
    let child = step.child.take().unwrap();
    track_spawned(&mut registry, "escalated", &kind, child, &log);

    let outcome = registry
        .cancel("escalated", Duration::from_secs(1))
        .unwrap();

    assert!(outcome.sigkill_sent);
    assert!(matches!(
        registry.get("escalated").unwrap().state,
        SweepState::Exited { code: None, .. }
    ));
    assert!(!crate::live_claim::pid_is_live_process(step.harness));
    assert!(!crate::live_claim::pid_is_live_process(step.orphan));
}

/// A kernel that refuses the boundary fails the launch; nothing is started.
#[test]
fn a_refused_subreaper_starts_no_harness() {
    let refused =
        linux::Supervisor::arm_with(None, || Err(std::io::Error::from_raw_os_error(libc::EPERM)));
    let armed = refused.map(|inner| Some(Supervisor { inner }));
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("started");
    let mut command = Command::new("touch");
    command.arg(&marker);
    let error = crate::worker_spawn::launch_under(armed, command).unwrap_err();
    assert_eq!(error.code, 126);
    assert!(error.message.contains("subreaper"), "{}", error.message);
    assert!(!marker.exists());
}

/// AC2 and AC4 (cancellation): two steps are active; the first ends through
/// the daemon's ordinary cancellation. Its detached child — outside the
/// process group, ignoring TERM — ends with it, while the second step and
/// the supervising daemon fixture go on working.
#[test]
#[serial]
#[serial(native_state_reclaim_env)]
fn cancelling_one_step_ends_its_detached_child_and_leaves_the_other_step_running() {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    install_runtime_admission_fixture(&ws);
    // The daemon pins the runtime it admitted on the child: the fixture is
    // that runtime, with what a Builder role requires of it.
    std::fs::write(
        ws.join(".loom/runtimes/fixture.json"),
        r#"{"runtime":"fixture","capabilities":{"worktreeIsolation":"yes","mcp":"yes"}}"#,
    )
    .unwrap();
    // ... whose adapter the admission checks for by name.
    std::fs::create_dir_all(ws.join(".loom/scripts")).unwrap();
    let adapter_script = ws.join(".loom/scripts/spawn-fixture.sh");
    std::fs::write(&adapter_script, HARNESS).unwrap();
    make_executable(&adapter_script);
    let scripts = scripts(root.path());
    // The fixture launcher in place of `spawn-worker.sh`.
    let adapter = root.path().join("spawn-worker.sh");
    let test_bin = std::env::current_exe().unwrap();
    std::fs::write(
        &adapter,
        format!(
            "#!/usr/bin/env bash\nexec \"$LOOM_TEST_BOUNDARY_TEST_BIN\" --exact {FIXTURE_TEST} --nocapture\n"
        ),
    )
    .unwrap();
    make_executable(&adapter);

    let mut config = SweepRegistryConfig::new(ws.clone());
    config.spawn_bin = Some(adapter);
    config.skip_label_flip = true;
    config.journal_path = Some(ws.join("test-sweeps-journal.json"));
    config.outcomes_journal_path = Some(ws.join("test-sweep-outcomes.jsonl"));
    config.outcome_telemetry_path = Some(ws.join("test-sweep-outcome-telemetry.jsonl"));
    let mut registry = SweepRegistry::new(config);
    let admission =
        crate::runtime_admission::resolve_and_admit(&ws, "builder", Some("fixture")).unwrap();

    // What the daemon's environment hands a dispatch: no host cache shim to
    // stand in for, no scope, the fixture's grace, a leftover that ignores TERM.
    let _no_shim = EnvGuard::clear(&["RUSTC_WRAPPER", "LOOM_SCCACHE_BIN", "LOOM_ROLE"]);
    let _runtime = EnvGuard::set("LOOM_RUNTIME", "fixture");
    let _arm = EnvGuard::set("LOOM_TEST_BOUNDARY_ARM", "shell");
    let _bin = EnvGuard::set("LOOM_TEST_BOUNDARY_TEST_BIN", &test_bin);
    let _scripts = EnvGuard::set("LOOM_TEST_BOUNDARY_SCRIPTS", &scripts);
    let _grace = EnvGuard::set(GRACE_ENV, GRACE_MS);
    let _scope = EnvGuard::set("LOOM_AGENT_SCOPE", "0");
    let _defaults = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", "");
    let _keys = EnvGuard::set("LOOM_SHARED_API_KEYS_DIR", "");
    let _term = EnvGuard::set("LOOM_TEST_BOUNDARY_TERM", "ignore");
    let _native = EnvGuard::set(
        crate::native_state_reclaim::NATIVE_PINNED_TMPDIR_BASE_ENV,
        root.path().join("native-state"),
    );

    let spawn = |registry: &mut SweepRegistry, name: &str, sweep_id: &str, prs: Vec<u32>| -> Step {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let _dir = EnvGuard::set("LOOM_TEST_BOUNDARY_DIR", &dir);
        let log_path = dir.join("sweep.log");
        let (child, _) = registry
            .spawn_child_process(
                &SweepKind::PrSet(prs.clone()),
                &log_path,
                sweep_id,
                None,
                None,
                None,
                Some(&admission),
                None,
            )
            .unwrap();
        let step = step_with(child.id(), None, dir);
        assert!(step.wait_until_adopted(), "{name}: adopted by its own step");
        track_spawned(registry, sweep_id, &SweepKind::PrSet(prs), child, &log_path);
        step
    };
    let first = spawn(&mut registry, "first", "sweep-first-17984", vec![17984]);
    let second = spawn(&mut registry, "second", "sweep-second-17984", vec![17985]);
    assert_ne!(first.supervisor(), second.supervisor());
    assert!(second.orphan_is_adopted());
    assert!(second.progress() > 0);

    let outcome = registry
        .cancel("sweep-first-17984", Duration::from_secs(10))
        .unwrap();
    assert!(outcome.was_running);
    assert!(
        !outcome.sigkill_sent,
        "the step's own supervisor ended the tree inside the daemon's grace; {}",
        driver_log(&first.dir)
    );
    assert!(
        is_gone(first.orphan),
        "the first step's detached child — outside the group, ignoring TERM — ended with it"
    );
    assert!(is_gone(first.harness));
    assert!(matches!(
        registry.get_status("sweep-first-17984").unwrap().state,
        SweepState::Exited { code: None, .. }
    ));

    // The second step and the supervising daemon fixture go on.
    let before = second.progress();
    assert!(
        wait_up_to(|| second.progress() > before),
        "the second step keeps making progress after the first was cancelled"
    );
    assert!(second.orphan_is_adopted(), "the second step's detached child is still its own");
    assert!(matches!(
        registry.get_status("sweep-second-17984").unwrap().state,
        SweepState::Running
    ));

    // Normal exit reporting still works for the survivor: the daemon's
    // reaper observes its end on its tick, as it does for every sweep.
    second.release();
    assert!(
        wait_up_to(|| {
            registry.reap_once();
            !matches!(registry.get_status("sweep-second-17984").unwrap().state, SweepState::Running)
        }),
        "the daemon never reported the second step's end: {}",
        driver_log(&second.dir)
    );
    assert!(is_gone(second.orphan), "its leftover was killed after the grace");
    assert!(is_gone(second.pid), "the launcher is reaped, not left a zombie");
}

/// The grace: the environment's whole milliseconds, else the default.
#[test]
#[serial]
fn grace_is_the_environment_s_milliseconds_else_the_default() {
    let _none = EnvGuard::clear(&[GRACE_ENV]);
    assert_eq!(grace(), DEFAULT_GRACE);
    let _set = EnvGuard::set(GRACE_ENV, "450");
    assert_eq!(grace(), Duration::from_millis(450));
    let _zero = EnvGuard::set(GRACE_ENV, "0");
    assert_eq!(grace(), DEFAULT_GRACE, "zero is no grace at all");
    let _junk = EnvGuard::set(GRACE_ENV, "soon");
    assert_eq!(grace(), DEFAULT_GRACE);
}
