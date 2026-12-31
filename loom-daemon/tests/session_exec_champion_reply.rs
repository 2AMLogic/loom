//! Exercise the native capture and the launchers with real child processes.
#![cfg(unix)]

mod exec_support;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use loom_daemon::observability::pick_journal::{Journal, JournalEntry};
use loom_daemon::observability::step_verdict::{
    self, refusals::RefusalStore, Context, Source, StagedStep, StepEnd,
};
use loom_daemon::step_dispatch::outcome_ledger::{
    classify, effect_of, parse_champion_line, Effect, PostState, StepOutcome,
};
use loom_daemon::step_role::StepRole;
use loom_daemon::telemetry::kinds::pass::PassVerdictRecord;

const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");
const HELD: &str = "CHAMPION-STEP mode=pr item=7 outcome=held";

fn script(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../defaults/scripts")
        .join(name)
}

fn fixture_command(program: impl AsRef<std::ffi::OsStr>, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .env("LOOM_DAEMON_SELF_BIN", DAEMON)
        .env("LOOM_WORKSPACE", dir)
        .env("LOOM_SPAWN_NO_EXPORT", "1")
        .env("LOOM_SWEEP_NICE", "0")
        .env("LOOM_SHEPHERD_TASK_ID", "test");
    command
}

fn wait_for_exit(child: &mut Child) -> ExitStatus {
    wait_until_exit(child, Instant::now() + Duration::from_secs(10))
}

fn wait_until_exit(child: &mut Child, deadline: Instant) -> ExitStatus {
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Each caller started its fixture in a private group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.wait().unwrap();
    panic!("launcher fixture did not exit");
}

#[test]
fn direct_champion_capture_drains_stdout_without_reaping_its_group() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    exec_support::write_executable(
        &dir.join("claude"),
        "#!/bin/sh\n[ \"${1:-}\" != --help ] || exit 0\nsleep 60 &\necho $! > sleeper.pid\nprintf '%s\\n \\n\\t' \"$REPLY\"\nprintf 'CLI diagnostic\\n' >&2\n",
    );
    let mut launch = fixture_command(script("spawn-claude.sh"), dir);
    launch.args(["-p", "/loom:champion --pr 7"]);
    let mut child = launch
        .env("REPLY", HELD)
        .env("TMPDIR", dir.join("stdout"))
        .process_group(0)
        .stdout(File::create(dir.join("stdout")).unwrap())
        .stderr(File::create(dir.join("stderr")).unwrap())
        .spawn()
        .unwrap();
    let status = wait_for_exit(&mut child);
    let sleeper = fs::read_to_string(dir.join("sleeper.pid")).unwrap();
    let state = Command::new("ps")
        .args(["-o", "stat=", "-p", sleeper.trim()])
        .output()
        .unwrap();
    let alive = state.status.success()
        && !String::from_utf8_lossy(&state.stdout)
            .trim()
            .starts_with('Z');
    if alive {
        // This test owns the child that intentionally outlived the CLI.
        unsafe { libc::kill(sleeper.trim().parse().unwrap(), libc::SIGKILL) };
    }
    let stdout = fs::read_to_string(dir.join("stdout")).unwrap();
    let stderr = fs::read_to_string(dir.join("stderr")).unwrap();
    assert!(status.success(), "{stderr}");
    assert!(alive, "direct capture reaped the CLI's process group");
    assert_eq!(stdout, format!("{HELD}\n \n\t"));
    assert!(stderr.contains("CLI diagnostic\n"), "{stderr}");
    assert!(parse_champion_line(&stderr, StepRole::ChampionMerge, 7).is_some(), "{stderr}");

    // The spawner runs from the shipped scripts, while this workspace has
    // no installed wrapper. Only an explicit retry launch depends on it.
    let refused = fixture_command(script("spawn-claude.sh"), dir)
        .args(["--use-wrapper", "-p", "/loom:champion --pr 7"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{error}");
    assert!(error.contains("Cannot find executable claude-wrapper.sh at"), "{error}");
    assert!(!error.contains("# LOOM_CLI_START"), "{error}");

    exec_support::write_executable(&dir.join("claude"), "#!/bin/sh\nprintf '%s' \"$REPLY\"\n");
    let old_daemon = fixture_command(script("spawn-claude.sh"), dir)
        .env("LOOM_DAEMON_SELF_BIN", "/usr/bin/false")
        .env("REPLY", HELD)
        .args(["-p", "/loom:champion --pr 7"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&old_daemon.stderr);
    assert!(old_daemon.status.success(), "{stderr}");
    assert_eq!(old_daemon.stdout, HELD.as_bytes());
    assert!(
        stderr.contains("# LOOM_CLI_START runtime=claude output_format=text"),
        "{stderr}"
    );
    assert!(!stderr.contains("stdout_capture="), "{stderr}");
}

#[test]
fn native_capture_forwards_termination_and_never_completes_the_fence() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    exec_support::write_executable(
        &dir.join("claude"),
        "#!/bin/sh\nprintf '%s\\n' \"$REPLY\"\nexec sleep 60\n",
    );
    let stdout = dir.join("stdout");
    let stderr = dir.join("stderr");
    let mut child = fixture_command(DAEMON, dir)
        .args([
            "session-exec",
            "capture-claude",
            "--id",
            "fixture",
            "--",
            "-p",
            "fixture",
        ])
        .env("REPLY", HELD)
        .process_group(0)
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let started_reply = format!("{HELD}\n");
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(&stdout).unwrap() != started_reply {
        if Instant::now() >= deadline {
            let _ = wait_for_exit(&mut child);
            panic!("Claude stdout was not streamed");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Signal just the capture process and let it forward to its direct child.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(wait_for_exit(&mut child).code(), Some(143));
    let stderr = fs::read_to_string(stderr).unwrap();
    assert!(!stderr.contains("LOOM_CLAUDE_STDOUT_END"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn direct_claude_cancels_while_the_stdout_pipe_stays_full() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_blocked_writer(&dir.join("claude"), 0);
    let log = dir.join("stderr");
    let mut child = fixture_command(script("spawn-claude.sh"), dir)
        .args(["-p", "/loom:champion --pr 7"])
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    cancel_with_full_stdout(&mut child);
    assert!(dir.join("terminated").is_file());
    assert!(!fs::read_to_string(log)
        .unwrap()
        .contains("LOOM_CLAUDE_STDOUT_END"));
}

#[cfg(target_os = "linux")]
fn write_blocked_writer(path: &Path, lead: usize) {
    exec_support::write_executable(
        path,
        format!(
            r#"#!/usr/bin/env python3
import os, signal, sys
if "--help" in sys.argv:
    sys.exit(0)
def terminated(signum, frame):
    open("terminated", "w").close()
    os._exit(0)
signal.signal(signal.SIGTERM, terminated)
os.write(1, b"x" * {lead})
while True:
    os.write(1, b"x" * 65536)
"#
        ),
    );
}

#[cfg(target_os = "linux")]
fn stdout_fill(fd: std::os::fd::RawFd) -> (libc::c_int, libc::c_int) {
    let mut used: libc::c_int = 0;
    assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut used) }, 0);
    let capacity = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
    assert!(capacity > 0);
    (used, capacity)
}

#[cfg(target_os = "linux")]
fn wait_for_full_stdout(child: &mut Child) -> (libc::c_int, libc::c_int) {
    use std::os::fd::AsRawFd;

    // Leave the reader open and unread, including through child shutdown.
    let reader = child.stdout.as_ref().unwrap().as_raw_fd();
    // A pipe refuses data once every page-sized slot is in use, and a partly
    // filled slot keeps FIONREAD below the capacity. Only the writer's end
    // reports that state.
    let writer = OpenOptions::new()
        .write(true)
        .open(format!("/proc/{}/fd/1", child.id()))
        .unwrap_or_else(|error| {
            panic!(
                "cannot poll the CLI's stdout for writability: {error}; exit so far: {:?}",
                child.try_wait().unwrap()
            )
        });
    let mut writable = libc::pollfd {
        fd: writer.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ready = unsafe { libc::poll(&mut writable, 1, 0) };
        assert!(ready >= 0, "{}", std::io::Error::last_os_error());
        if ready == 0 {
            break;
        }
        assert_eq!(writable.revents, libc::POLLOUT);
        if Instant::now() >= deadline {
            let (used, capacity) = stdout_fill(reader);
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            child.wait().unwrap();
            panic!("CLI fixture never filled stdout: {used} of {capacity} bytes");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    stdout_fill(reader)
}

#[cfg(target_os = "linux")]
fn cancel_with_full_stdout(child: &mut Child) {
    wait_for_full_stdout(child);
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(wait_for_exit(child).code(), Some(143));
}

#[cfg(target_os = "linux")]
#[test]
fn full_stdout_is_detected_with_a_partly_filled_slot() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    // The page-aligned 64 KiB chunks never top up the slot this 12000-byte
    // lead leaves partly filled, so the writer blocks below the capacity.
    write_blocked_writer(&dir.join("claude"), 12_000);
    let mut child = fixture_command(dir.join("claude"), dir)
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (used, capacity) = wait_for_full_stdout(&mut child);
    assert!(used < capacity, "{used} of {capacity} bytes");
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait_for_exit(&mut child).success());
    assert!(dir.join("terminated").is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn retry_monitor_write_failure_keeps_the_reply_and_cli_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    exec_support::write_executable(
        &dir.join("claude"),
        "#!/bin/sh\nprintf '%s' \"$REPLY\"\nprintf 'CLI diagnostic\\n' >&2\nexit \"$CLI_STATUS\"\n",
    );
    let final_line_too_long = format!("{HELD}\n{}", "x".repeat(8193));
    let courtesy = format!("{HELD}\nThanks for reviewing.");
    for (status, reply, expect_hold) in [
        (0, HELD, true),
        (0, final_line_too_long.as_str(), false),
        (0, courtesy.as_str(), false),
        (23, HELD, false),
    ] {
        let output = fixture_command(DAEMON, dir)
            .args([
                "session-exec",
                "capture-claude",
                "--id",
                "fixture",
                "--monitor",
                "/dev/full",
                "--",
                "-p",
                "fixture",
            ])
            .env("REPLY", reply)
            .env("CLI_STATUS", status.to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(status), "{stderr}");
        assert_eq!(stdout.len(), reply.len() + "CLI diagnostic\n".len());
        assert!(stdout.contains("CLI diagnostic\n"), "{stdout}");
        assert!(stderr.contains("cannot write Claude retry monitor"), "{stderr}");
        assert_eq!(
            parse_champion_line(&stderr, StepRole::ChampionMerge, 7).is_some(),
            expect_hold,
            "{stderr}"
        );
        assert_eq!(stderr.contains("LOOM_CLAUDE_STDOUT_END"), status == 0, "{stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn supervised_claude_holds_keep_the_evaluated_head_and_forge_ladder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::create_dir(dir.join(".loom")).unwrap();
    std::os::unix::fs::symlink(
        script("spawn-claude.sh").parent().unwrap(),
        dir.join(".loom/scripts"),
    )
    .unwrap();
    exec_support::write_executable(&dir.join("curl"), "#!/bin/sh\nexit 0\n");
    exec_support::write_executable(&dir.join("claude"), "#!/bin/sh\ncat reply\n");
    write_session_transport(dir);
    const ID: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let held = format!("CHAMPION-STEP mode=pr item=7 outcome=held head={HEAD}");
    let text =
        format!("Previous log:\n==== loom-daemon dispatch: t sweep_id=old item=7 ====\n`{held}`");
    let json = serde_json::json!({"type":"result", "subtype":"success", "result":text});
    let stream = serde_json::json!({"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":text}]}});
    let role = StepRole::ChampionMerge;
    let log = dir.join("step.log");
    for (args, reply) in [
        (vec![], text.clone()),
        (vec!["--use-wrapper"], text),
        (vec!["--output-format", "json"], json.to_string()),
        (vec!["--output-format", "stream-json", "--verbose"], stream.to_string()),
    ] {
        fs::write(dir.join("reply"), format!("{reply}\n")).unwrap();
        let mut sink = File::create(&log).unwrap();
        writeln!(sink, "==== loom-daemon dispatch: t sweep_id={ID} item=7 ====").unwrap();
        let status = fixture_command(DAEMON, dir)
            .env("LOOM_DOCKER_BIN", dir.join("docker"))
            .env("TEST_DAEMON", DAEMON)
            .args([
                "session-exec",
                "host",
                "--container",
                "fixture",
                "--workdir",
            ])
            .arg(dir)
            .arg("--")
            .arg(script("spawn-claude.sh"))
            .args(["-p", "/loom:champion --pr 7"])
            .args(&args)
            .stdout(sink.try_clone().unwrap())
            .stderr(sink)
            .status()
            .unwrap();
        let output = fs::read_to_string(&log).unwrap();
        assert!(status.success(), "{args:?}: {output}");
        let (outcome, row) = project_log(&log, ID, vec![]);
        assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{args:?}: {output}");
        assert_eq!(
            effect_of(role, &outcome, Duration::from_secs(20), &Default::default()),
            Effect::ForgeLadder
        );
        assert_eq!(row.step.ledger_class.as_deref(), Some("noop"));
        assert_eq!(row.reason.as_deref(), Some("held"));
    }
}

#[cfg(target_os = "linux")]
fn write_session_transport(dir: &Path) {
    // Docker alone is a transport double. Execute the worker with the env the
    // host put on docker exec, in the directory reported mounted by inspect.
    exec_support::write_executable(
        &dir.join("docker"),
        r#"#!/bin/sh
set -eu
case "$1" in
    inspect) printf '[{"State":{"Running":true},"Mounts":[{"Destination":"%s"}]}]\n' "$PWD"; exit ;;
    exec) shift ;;
    *) exit 2 ;;
esac
while [ "$1" != fixture ] && [ "$1" != loom-codex-session-fixture ]; do
    case "$1" in
        --env)
            case "$2" in
                LOOM_PICK_JOURNAL=/tmp/loom-pick-journal/*) export LOOM_PICK_JOURNAL="$PWD/seat/${2##*/}" ;;
                *) export "$2" ;;
            esac
            shift 2 ;;
        --workdir) cd "$2"; shift 2 ;;
        -i) shift ;;
        *) exit 2 ;;
    esac
done
shift
if [ "$1" = /bin/mkdir ] && [ "$3" = /tmp/loom-pick-journal ]; then
    exec mkdir -p "$PWD/seat"
fi
if [ "$1" = /bin/sh ] && [ "$4" = loom-pick-journal ]; then
    exec "$1" "$2" "$3" "$4" "$PWD/seat/${5##*/}"
fi
if [ "$1" = /bin/sh ] && [ "$4" = loom-trace-journal ]; then
    case "$3" in
        *'head -c'*)
            touch draining
            if [ "$(cat drain-action)" = empty ]; then exit 0; fi
            if [ "$(cat drain-action)" = span ]; then cat span.jsonl; exit 0; fi
            if [ "$(cat drain-action)" = fail ]; then
                echo 'read-back failed' >&2
                exit 125
            fi
            # The CLI succeeds while a helper keeps its output pipe open.
            if [ "$(cat drain-action)" = held-pipe ]; then sleep 5 & exit 0; fi
            exec sleep 20 ;;
    esac
    if [ -f stall-seed ]; then exec sleep 20; fi
    printf %s "$7" > seed.jsonl
    exit 0
fi
test "$1" = loom-daemon
shift
if [ "$2" = worker ]; then
    status=0
    "$TEST_DAEMON" "$@" || status=$?
    # Docker may still have queued stdout to flush after the worker exits.
    if [ "$status" -eq 143 ] && [ -f transport-backlog ]; then cat transport-backlog; fi
    touch worker-exited
    exit "$status"
fi
exec "$TEST_DAEMON" "$@"
"#,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn supervised_codex_cancels_while_the_stdout_pipe_stays_full() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    write_blocked_writer(&dir.join("codex"), 0);
    fs::write(dir.join("transport-backlog"), vec![b'x'; 256 * 1024]).unwrap();
    let profile = dir.join("fixture");
    fs::create_dir(&profile).unwrap();
    fs::write(profile.join("auth.json"), "{}").unwrap();
    let log = dir.join("stderr");
    let mut launch = fixture_command(script("spawn-codex.sh"), dir);
    launch
        .env_remove("LOOM_SPAWN_NO_EXPORT")
        .env("CODEX_HOME", &profile)
        .env("LOOM_CODEX_CONTAINER_SANDBOX", "codex")
        .env("LOOM_CODEX_SESSION_EXEC", "1")
        .env("LOOM_DOCKER_BIN", dir.join("docker"))
        .env("TEST_DAEMON", DAEMON)
        .args(["-p", "/loom:champion --pr 7"])
        .process_group(0);
    let mut child = launch
        .stdout(Stdio::piped())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    cancel_with_full_stdout(&mut child);
    let stderr = fs::read_to_string(&log).unwrap();
    assert!(dir.join("terminated").is_file(), "{stderr}");
    assert!(dir.join("worker-exited").is_file(), "{stderr}");
    assert!(stderr.contains("# LOOM_SESSION_CODEX_STARTED"), "{stderr}");
    assert!(!stderr.contains("LOOM_CODEX_STDOUT_END"), "{stderr}");

    // With a completed worker, the host must deliver stdout and publish the
    // same terminal line as direct capture, including its evaluated head.
    let reply = format!("{HELD} head={}", "a".repeat(40));
    fs::write(dir.join("reply"), &reply).unwrap();
    exec_support::write_executable(&dir.join("codex"), "#!/bin/sh\ncat reply\n");
    let output = launch
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(output.stdout, reply.as_bytes());
    assert_eq!(
        parse_champion_line(&stderr, StepRole::ChampionMerge, 7)
            .unwrap()
            .0
            .evaluated_head,
        Some("a".repeat(40))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn codex_launcher_delivers_the_reply_when_trace_collection_fails_or_is_cancelled() {
    const ID: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    exec_support::write_executable(&dir.join("codex"), "#!/bin/sh\ncat reply\n");
    fs::write(dir.join("reply"), format!("{HELD} head={HEAD}\n")).unwrap();
    let profile = dir.join("fixture");
    fs::create_dir(&profile).unwrap();
    fs::write(profile.join("auth.json"), "{}").unwrap();
    let log = dir.join("step.log");

    for (action, signal_group) in [
        ("fail", None),
        ("group", Some(true)),
        ("shell", Some(false)),
        ("deadline", None),
    ] {
        let marker = dir.join("draining");
        if marker.exists() {
            fs::remove_file(&marker).unwrap();
        }
        fs::write(dir.join("drain-action"), action).unwrap();
        let mut sink = File::create(&log).unwrap();
        sink.write_all(dispatch_header(ID).as_bytes()).unwrap();
        let mut launch = fixture_command(script("spawn-codex.sh"), dir);
        launch
            .env_remove("LOOM_SPAWN_NO_EXPORT")
            .env("CODEX_HOME", &profile)
            .env("LOOM_CODEX_CONTAINER_SANDBOX", "codex")
            .env("LOOM_CODEX_SESSION_EXEC", "1")
            .env("LOOM_DOCKER_BIN", dir.join("docker"))
            .env("TEST_DAEMON", DAEMON)
            .env("LOOM_TRACE_CONTEXT_FILE", dir.join("trace.json"))
            .env("LOOM_TRACEPARENT", format!("00-{}-{}-01", "1".repeat(32), "2".repeat(16)))
            .args(["-p", "/loom:champion --pr 7"])
            .process_group(0)
            .stdout(sink.try_clone().unwrap())
            .stderr(sink);
        let start = Instant::now();
        let budget = Duration::from_secs(6);
        if action == "deadline" {
            let deadline = chrono::Utc::now() + budget;
            launch.env("LOOM_STEP_DEADLINE_UTC", deadline.to_rfc3339());
        }
        let mut child = launch.spawn().unwrap();
        if let Some(signal_group) = signal_group {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !marker.exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "{}",
                    fs::read_to_string(&log).unwrap()
                );
                assert!(Instant::now() < deadline, "trace drain did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
            let pid = child.id() as i32;
            let target = if signal_group { -pid } else { pid };
            assert_eq!(unsafe { libc::kill(target, libc::SIGTERM) }, 0);
        }
        let status = wait_for_exit(&mut child);
        let output = fs::read_to_string(&log).unwrap();
        if action == "deadline" {
            assert!(start.elapsed() < budget, "{action}: {output}");
        }
        assert!(marker.exists(), "{action}: {output}");
        assert_eq!(status.code(), Some(0), "{action}: {output}");
        let (outcome, row) = project_log(&log, ID, vec![]);
        assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{action}: {output}");
        assert_eq!(row.reason.as_deref(), Some("held"), "{action}: {output}");
        let fence = output.find("# LOOM_CODEX_STDOUT_END ").unwrap();
        let diagnostic = output.find("trace journal not relayed").unwrap();
        assert!(fence < diagnostic, "{action}: {output}");
    }
}

/// A host journal whose `fdatasync` blocks: a slow disk, injected into the
/// real adapter for that one file.
#[cfg(target_os = "linux")]
const STALL_SYNC: &str = r#"
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
static void stall_journal(int fd) {
    char link[64], path[4096] = {0};
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    if (readlink(link, path, sizeof path - 1) > 0 && strstr(path, "stalled-trace")) {
        close(open(getenv("STALL_MARKER"), O_CREAT | O_WRONLY, 0600));
        sleep(30);
    }
}
int fdatasync(int fd) {
    stall_journal(fd);
    return syscall(SYS_fdatasync, fd);
}
ssize_t read(int fd, void *buf, size_t count) {
    if (getenv("STALL_READ")) stall_journal(fd);
    return syscall(SYS_read, fd, buf, count);
}
"#;

#[cfg(target_os = "linux")]
fn install_journal_stall(dir: &Path) {
    fs::write(dir.join("stall.c"), STALL_SYNC).unwrap();
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(dir.join("stall.so"))
        .arg(dir.join("stall.c"))
        .status()
        .unwrap();
    assert!(built.success());
}

#[cfg(target_os = "linux")]
fn session_codex(dir: &Path, prompt: &str) -> Command {
    let profile = dir.join("fixture");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("auth.json"), "{}").unwrap();
    let mut launch = fixture_command(script("spawn-codex.sh"), dir);
    launch
        .env_remove("LOOM_SPAWN_NO_EXPORT")
        .env("CODEX_HOME", profile)
        .env("LOOM_CODEX_CONTAINER_SANDBOX", "codex")
        .env("LOOM_CODEX_SESSION_EXEC", "1")
        .env("LOOM_DOCKER_BIN", dir.join("docker"))
        .env("TEST_DAEMON", DAEMON)
        .args(["-p", prompt])
        .process_group(0);
    launch
}

#[cfg(target_os = "linux")]
#[test]
fn a_stalled_host_journal_sync_does_not_hold_the_result_past_the_deadline() {
    use chrono::Utc;
    use loom_daemon::telemetry::trace::journal::Journal as TraceJournal;
    use loom_daemon::telemetry::trace::{
        SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
    };

    const ID: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    exec_support::write_executable(&dir.join("codex"), "#!/bin/sh\ncat reply\n");
    fs::write(dir.join("reply"), format!("{HELD} head={HEAD}\n")).unwrap();
    fs::write(dir.join("drain-action"), "span").unwrap();

    // What the container hands back: one span it completed.
    let caller = TraceContext::derived("test", &["stalled-sync"]);
    let span = SpanRecord {
        context: caller.derived_child(&["inner"]),
        parent_span_id: Some(caller.span_id.clone()),
        name: SpanName::RuntimeRun,
        started_at: Utc::now(),
        ended_at: Utc::now(),
        status: SpanStatus::Ok,
        attributes: TraceAttributes::new(),
        events: Vec::new(),
        links: Vec::new(),
    };
    let copy = TraceJournal::for_context(&dir.join("copy.json"));
    copy.append_completed(span).unwrap();
    fs::copy(copy.path(), dir.join("span.jsonl")).unwrap();

    install_journal_stall(dir);

    let log = dir.join("step.log");
    let mut sink = File::create(&log).unwrap();
    sink.write_all(dispatch_header(ID).as_bytes()).unwrap();
    let context = dir.join("stalled-trace.json");
    let budget = Duration::from_secs(6);
    let mut launch = session_codex(dir, "/loom:champion --pr 7");
    launch
        .env("LOOM_TRACE_CONTEXT_FILE", &context)
        .env("LOOM_TRACEPARENT", caller.traceparent())
        .env("LD_PRELOAD", dir.join("stall.so"))
        .env("STALL_MARKER", dir.join("stalled"))
        .stdout(sink.try_clone().unwrap())
        .stderr(sink);
    let start = Instant::now();
    launch.env("LOOM_STEP_DEADLINE_UTC", (Utc::now() + budget).to_rfc3339());
    let mut child = launch.spawn().unwrap();
    let status = wait_for_exit(&mut child);
    let output = fs::read_to_string(&log).unwrap();
    assert!(dir.join("stalled").exists(), "the sync never stalled: {output}");
    assert!(start.elapsed() < budget, "{output}");
    assert_eq!(status.code(), Some(0), "{output}");
    let (outcome, row) = project_log(&log, ID, vec![]);
    assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{output}");
    assert_eq!(row.reason.as_deref(), Some("held"), "{output}");
    assert!(output.contains("host journal write not finished"), "{output}");
    // The line reached the file before the barrier that stalled.
    let journal = TraceJournal::for_context(&context);
    assert_eq!(journal.completed().unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_torn_or_stalled_host_journal_does_not_hold_up_worker_launch() {
    use loom_daemon::telemetry::trace::journal::Journal as TraceJournal;
    use loom_daemon::telemetry::trace::{SpanName, TraceAttributes, TraceContext};

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    install_journal_stall(dir);
    exec_support::write_executable(&dir.join("codex"), "#!/bin/sh\ncat reply\n");
    fs::write(dir.join("reply"), HELD).unwrap();
    fs::write(dir.join("drain-action"), "empty").unwrap();
    let context = dir.join("stalled-trace.json");
    let journal = TraceJournal::for_context(&context);
    let caller = TraceContext::derived("test", &["seed-before-launch"]);
    journal
        .start(
            caller.clone(),
            None,
            SpanName::RoleAttempt,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .open(journal.path())
        .unwrap();
    file.write_all(b"{unfinished").unwrap();
    drop(file);
    let before = fs::read(journal.path()).unwrap();

    for stall_read in [false, true] {
        let budget = Duration::from_secs(5);
        let log = dir.join("step.log");
        let sink = File::create(&log).unwrap();
        let marker = dir.join("stalled");
        let mut launch = session_codex(dir, "/loom:champion --pr 7");
        launch
            .env("LOOM_TRACE_CONTEXT_FILE", &context)
            .env("LOOM_TRACEPARENT", caller.traceparent())
            .env("LD_PRELOAD", dir.join("stall.so"))
            .env("STALL_MARKER", &marker)
            .stdout(sink.try_clone().unwrap())
            .stderr(sink);
        if stall_read {
            launch.env("STALL_READ", "1");
        }
        let deadline = Instant::now() + budget;
        launch.env("LOOM_STEP_DEADLINE_UTC", (chrono::Utc::now() + budget).to_rfc3339());
        let mut child = launch.spawn().unwrap();
        let status = wait_until_exit(&mut child, deadline);
        let output = fs::read_to_string(log).unwrap();
        assert!(status.success(), "{output}");
        assert!(dir.join("worker-exited").is_file(), "{output}");
        fs::remove_file(dir.join("worker-exited")).unwrap();
        assert!(parse_champion_line(&output, StepRole::ChampionMerge, 7).is_some(), "{output}");
        assert_eq!(fs::read(journal.path()).unwrap(), before, "seeding must not repair the tail");
        assert_eq!(marker.exists(), stall_read, "{output}");
        let seed = fs::read_to_string(dir.join("seed.jsonl")).unwrap();
        if stall_read {
            assert!(
                seed.is_empty() && output.contains("host journal read did not finish"),
                "{output}"
            );
        } else {
            assert!(seed.contains(caller.span_id.as_str()), "{seed}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_successful_worker_in_the_last_second_delivers_its_pick_verdict() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    let verdict = JournalEntry::Applied {
        at: chrono::Utc::now(),
        number: 7,
        is_pr: true,
        action: "approved".into(),
        by: "verdict-labels".into(),
        head_sha: Some("a".repeat(40)),
    };
    fs::write(dir.join("verdict"), serde_json::to_string(&verdict).unwrap() + "\n").unwrap();
    exec_support::write_executable(
        &dir.join("codex"),
        r#"#!/bin/sh
set -eu
cat verdict >> "$LOOM_PICK_JOURNAL"
touch ready
while [ ! -f finish ]; do sleep 0.02; done
echo reviewed
"#,
    );
    let budget = Duration::from_secs(6);
    let journal = dir.join("judge.jsonl");
    let log = dir.join("step.log");
    let sink = File::create(&log).unwrap();
    let mut launch = session_codex(dir, "/loom:judge 7");
    let deadline = Instant::now() + budget;
    let mut child = launch
        .env("LOOM_PICK_JOURNAL", &journal)
        .env("LOOM_STEP_DEADLINE_UTC", (chrono::Utc::now() + budget).to_rfc3339())
        .stdout(sink.try_clone().unwrap())
        .stderr(sink)
        .spawn()
        .unwrap();
    let release = deadline - Duration::from_millis(750);
    std::thread::sleep(release.saturating_duration_since(Instant::now()));
    let ready = dir.join("ready").exists();
    fs::write(dir.join("finish"), "").unwrap();
    let status = wait_until_exit(&mut child, deadline);
    let output = fs::read_to_string(log).unwrap();
    assert!(ready && status.success(), "{output}");
    let relayed = fs::read_to_string(journal).unwrap_or_else(|err| panic!("{err}: {output}"));
    assert_eq!(serde_json::from_str::<JournalEntry>(&relayed).unwrap(), verdict);
}

/// A stalled container seed, or a read-back whose output pipe never closes,
/// must not take a successful step past its deadline.
#[cfg(target_os = "linux")]
#[test]
fn a_stalled_trace_seed_or_held_read_back_pipe_keeps_the_step_inside_its_deadline() {
    use loom_daemon::telemetry::trace::TraceContext;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    exec_support::write_executable(
        &dir.join("codex"),
        "#!/bin/sh\ntouch ready\nwhile [ ! -f finish ]; do sleep 0.02; done\ncat reply\n",
    );
    fs::write(dir.join("reply"), HELD).unwrap();
    let caller = TraceContext::derived("test", &["bounded-collection"]);

    // The seed stalls under a short deadline; the read-back's pipe is held
    // with a little more than the trace reserve left.
    for (stall_seed, budget) in [(true, 3600), (false, 6000)] {
        let budget = Duration::from_millis(budget);
        fs::write(dir.join("drain-action"), if stall_seed { "empty" } else { "held-pipe" })
            .unwrap();
        if stall_seed {
            fs::write(dir.join("stall-seed"), "").unwrap();
            fs::write(dir.join("finish"), "").unwrap();
        }
        let log = dir.join("step.log");
        let sink = File::create(&log).unwrap();
        let mut launch = session_codex(dir, "/loom:champion --pr 7");
        launch
            .env("LOOM_TRACE_CONTEXT_FILE", dir.join("trace.json"))
            .env("LOOM_TRACEPARENT", caller.traceparent())
            .stdout(sink.try_clone().unwrap())
            .stderr(sink);
        let deadline = Instant::now() + budget;
        launch.env("LOOM_STEP_DEADLINE_UTC", (chrono::Utc::now() + budget).to_rfc3339());
        let mut child = launch.spawn().unwrap();
        if !stall_seed {
            let release = deadline - Duration::from_millis(1500);
            std::thread::sleep(release.saturating_duration_since(Instant::now()));
            fs::write(dir.join("finish"), "").unwrap();
        }
        let status = wait_until_exit(&mut child, deadline);
        let output = fs::read_to_string(log).unwrap();
        assert!(status.success(), "{output}");
        assert!(dir.join("worker-exited").is_file(), "{output}");
        assert!(parse_champion_line(&output, StepRole::ChampionMerge, 7).is_some(), "{output}");
        let diagnostic = if stall_seed {
            "trace journal not seeded"
        } else {
            "trace journal not relayed"
        };
        assert!(output.contains(diagnostic), "{output}");
        for name in ["worker-exited", "ready", "finish", "draining"] {
            let _ = fs::remove_file(dir.join(name));
        }
        let _ = fs::remove_file(dir.join("stall-seed"));
    }
}

/// The Claude launcher's plain-text fallback reads the last line that is not
/// a launcher trailer: a failed trace read-back must count as one.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_trace_read_back_keeps_a_plain_text_champion_reply() {
    const ID: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    write_session_transport(dir);
    exec_support::write_executable(&dir.join("claude"), "#!/bin/sh\ncat reply\n");
    fs::write(dir.join("reply"), format!("{HELD} head={HEAD}\n")).unwrap();
    fs::write(dir.join("drain-action"), "fail").unwrap();
    let log = dir.join("step.log");
    let mut sink = File::create(&log).unwrap();
    sink.write_all(dispatch_header(ID).as_bytes()).unwrap();
    let status = fixture_command(DAEMON, dir)
        .env("LOOM_DOCKER_BIN", dir.join("docker"))
        .env("TEST_DAEMON", DAEMON)
        // No `capture-claude`: the launcher announces plain text.
        .env("LOOM_DAEMON_SELF_BIN", "/usr/bin/false")
        .env("LOOM_TRACE_CONTEXT_FILE", dir.join("trace.json"))
        .env("LOOM_TRACEPARENT", format!("00-{}-{}-01", "1".repeat(32), "2".repeat(16)))
        .args(["session-exec", "host", "--container", "fixture", "--workdir"])
        .arg(dir)
        .args(["--env", "LOOM_TRACE_CONTEXT_FILE", "--env", "LOOM_TRACEPARENT", "--"])
        .arg(script("spawn-claude.sh"))
        .args(["-p", "/loom:champion --pr 7"])
        .stdout(sink.try_clone().unwrap())
        .stderr(sink)
        .status()
        .unwrap();
    let output = fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{output}");
    assert!(output.contains("output_format=text"), "{output}");
    assert!(output.contains("trace journal not relayed"), "{output}");
    let (outcome, row) = project_log(&log, ID, vec![]);
    assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{output}");
    assert_eq!(row.reason.as_deref(), Some("held"), "{output}");
}

fn project_log(
    log: &Path,
    sweep_id: &str,
    entries: Vec<JournalEntry>,
) -> (StepOutcome, PassVerdictRecord) {
    let role = StepRole::ChampionMerge;
    let staged = StagedStep {
        step: role,
        item: 7,
        end: StepEnd::Exited(Some(0)),
        log: log.to_owned(),
        sweep_id: sweep_id.into(),
        hold_auth_before: None,
    }
    .read();
    let parsed = staged
        .log_text
        .as_deref()
        .and_then(|line| parse_champion_line(line, role, 7));
    let outcome = classify(parsed.as_ref().map(|(line, _)| line), Some(PostState::default()));
    let ctx = Context {
        role: "champion",
        repo: "acme/app",
        host: "test",
        now: chrono::Utc::now(),
    };
    let journal = Journal {
        front_expected: true,
        read: true,
        entries,
    };
    let mut rows = step_verdict::records_for(
        &ctx,
        &Source::Step(staged),
        Some(&journal),
        &mut RefusalStore::default(),
    );
    assert_eq!(rows.len(), 1);
    (outcome, rows.pop().unwrap())
}

fn dispatch_header(sweep_id: &str) -> String {
    format!("==== loom-daemon dispatch: t sweep_id={sweep_id} item=7 ====\n")
}

// The CLI double writes only its final answer to stdout, as plain codex exec does.
#[test]
fn codex_stdout_drives_champion_verdict_and_settlement() {
    const ITEM: u32 = 7;
    const SWEEP: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    exec_support::write_executable(
        &dir.path().join("codex"),
        r#"#!/bin/sh
printf '%s\n' 'exec' 'cat previous-run.log' ' succeeded in 1ms:' \
    'LOOM_STEP_OUTCOME role=champion target=7 class=verdict reason=merged' >&2
if [ -n "$OLD_HEADER" ]; then printf '%s' "$OLD_HEADER" >&2; fi
printf '%s\n' 'codex' "$OLD_EVENT" >&2
if [ "$PLACEMENT" = empty ]; then exit 1; fi
printf 'tokens used\n' >&2
if [ "$PLACEMENT" = between ]; then printf '%s' "$REPLY"; fi
printf '2,502\n' >&2
if [ "$PLACEMENT" = after ]; then printf '%s' "$REPLY"; fi
"#,
    );
    let old_event = serde_json::json!({"type": "item.completed", "item": {
        "type": "agent_message", "text": "CHAMPION-STEP mode=pr item=7 outcome=held head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    }}).to_string();
    let release = vec![JournalEntry::Released {
        at: chrono::Utc::now(),
        number: ITEM,
        outcome: "skipped".into(),
        reason: Some("ci_pending".into()),
    }];
    let role = StepRole::ChampionMerge;
    let old_header = format!(
        "{}# LOOM_CLI_START runtime=codex stdout_capture=prior\n\n\
         # LOOM_CODEX_STDOUT_BEGIN prior\nCHAMPION-STEP mode=pr item=7 outcome=rejected\n\
         # LOOM_CODEX_STDOUT_END prior\n",
        dispatch_header("step-champion_merge-7-old")
    );
    for (placement, exit_code, quoted) in [
        ("empty", 1, false),
        ("between", 0, false),
        ("after", 0, false),
        ("empty", 1, true),
        ("between", 0, true),
    ] {
        let mut sink = fs::File::create(&log).unwrap();
        sink.write_all(dispatch_header(SWEEP).as_bytes()).unwrap();
        let exit = fixture_command(script("spawn-codex.sh"), dir.path())
            .args(["-p", "/loom:champion --pr 7"])
            .env("OLD_HEADER", if quoted { old_header.as_str() } else { "" })
            .env("OLD_EVENT", &old_event)
            .env("PLACEMENT", placement)
            .env(
                "REPLY",
                format!(
                    "Checked the PR.\nCHAMPION-STEP mode=pr item={ITEM} outcome=held head={HEAD}"
                ),
            )
            .stdout(sink.try_clone().unwrap())
            .stderr(sink)
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(exit_code), "{}", fs::read_to_string(&log).unwrap());
        let (outcome, row) = project_log(&log, SWEEP, release.clone());
        let effect = effect_of(role, &outcome, Duration::from_secs(20), &Default::default());
        assert_eq!(row.verdict, "noop", "{placement}");
        if placement == "empty" {
            assert_eq!(row.reason.as_deref(), Some("ci_pending"));
            assert_eq!(effect, Effect::FastFailWindow);
            let (_, no_release) = project_log(&log, SWEEP, vec![]);
            assert_eq!(no_release.detail.as_deref(), Some("no_step_line"));
        } else {
            assert_eq!(row.reason.as_deref(), Some("held"), "{placement}");
            assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{placement}");
            assert_eq!(effect, Effect::ForgeLadder, "{placement}");
        }
    }
}

#[test]
fn direct_codex_with_an_older_daemon_keeps_its_text_output_and_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    exec_support::write_executable(
        &dir.join("codex"),
        "#!/bin/sh\nprintf '%s' \"$REPLY\"\nexit 23\n",
    );
    let output = fixture_command(script("spawn-codex.sh"), dir)
        .env("LOOM_DAEMON_SELF_BIN", "/usr/bin/false")
        .env("REPLY", HELD)
        .args(["-p", "/loom:champion --pr 7"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    assert_eq!(output.stdout, HELD.as_bytes());
    assert!(stderr.contains("runtime=codex transport=direct output_format=text"), "{stderr}");
    assert!(!stderr.contains("LOOM_CODEX_STDOUT_END"), "{stderr}");
}

#[test]
fn headless_codex_streams_diagnostics_and_captures_a_late_session_while_running() {
    const SESSION: &str = "019fafeb-bdff-7fc1-a1c2-fba0ae4e5f29";
    for prompt in ["test", "/loom:champion --pr 7"] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // Keep evidence for the full-session classifier before both a large
        // batch of ordinary lines and a single line larger than 64 KiB.
        let diagnostics = format!(
            " exited 1 in 0ms:\nbwrap: denied\n{}{}\nsession id: {SESSION}\n",
            "ordinary progress\n".repeat(8192),
            "x".repeat(2 * 1024 * 1024),
        );
        fs::write(dir.join("diagnostics"), &diagnostics).unwrap();
        exec_support::write_executable(&dir.join("systemctl"), "#!/bin/sh\nexit 0\n");
        exec_support::write_executable(
            &dir.join("systemd-run"),
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in --version) exit 0 ;; --) shift; break ;; esac
    shift
done
export FIXTURE_IN_SCOPE=yes
exec "$@"
"#,
        );
        exec_support::write_executable(
            &dir.join("codex"),
            r#"#!/bin/sh
set -eu
[ "$FIXTURE_IN_SCOPE" = yes ]
echo 'first live diagnostic' >&2
i=0
until grep -qx 'first live diagnostic' stderr; do
    i=$((i+1)); [ "$i" -lt 200 ] || exit 41
    sleep 0.025
done
cat diagnostics >&2
i=0
until [ -s handle.json ]; do
    i=$((i+1)); [ "$i" -lt 200 ] || exit 42
    sleep 0.025
done
printf 'tokens used\n2,502\n' >&2
printf 'final reply\n'
"#,
        );
        let output = fixture_command(script("spawn-codex.sh"), dir)
            .args(["-p", prompt])
            .env("LOOM_SYSTEMD_FORCE", "1")
            .env("LOOM_RESUME_HANDLE_FILE", dir.join("handle.json"))
            .stderr(File::create(dir.join("stderr")).unwrap())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{prompt}");
        assert_eq!(output.stdout, b"final reply\n");
        let handle: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("handle.json")).unwrap()).unwrap();
        assert_eq!(handle["session_id"], SESSION);
        let stderr = fs::read_to_string(dir.join("stderr")).unwrap();
        assert!(stderr.contains(&diagnostics), "changed diagnostic bytes for {prompt}");
        assert!(stderr.contains(&format!("spawn-codex: session={SESSION}")));
        assert!(stderr.contains("spawn-codex: tokens_used=2502"));
        assert!(stderr.contains("category=SANDBOX_UNAVAILABLE exit_code=0"));
        assert_eq!(
            stderr.contains("# LOOM_CODEX_STDOUT_END "),
            prompt.starts_with("/loom:champion")
        );
    }
}

#[test]
fn older_daemon_codex_text_needs_a_completed_launch_before_recording_a_hold() {
    const SWEEP: &str = "step-champion_merge-7-1";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let log = dir.join("step.log");
    let head = "a".repeat(40);
    let held = format!("{HELD} head={head}");
    let quoted = format!("{HELD} head={}", "b".repeat(40));
    exec_support::write_executable(
        &dir.join("codex"),
        r#"#!/bin/sh
printf 'codex\nPrevious run reported:\n%s\n' "$QUOTED" >&2
if [ "$FINISH" != yes ]; then
    trap 'exit 143' TERM
    echo "$$" > ready
    while :; do sleep 0.05; done
fi
printf 'codex\n%s\ntokens used\n1,234\n' "$REPLY" >&2
printf '%s\n' "$REPLY"
"#,
    );
    for finish in [false, true] {
        let mut sink = File::create(&log).unwrap();
        sink.write_all(dispatch_header(SWEEP).as_bytes()).unwrap();
        let mut child = fixture_command(script("spawn-codex.sh"), dir)
            .env("LOOM_DAEMON_SELF_BIN", "/usr/bin/false")
            .env("FINISH", if finish { "yes" } else { "no" })
            .env("QUOTED", &quoted)
            .env("REPLY", &held)
            .args(["-p", "/loom:champion --pr 7"])
            .process_group(0)
            .stdout(sink.try_clone().unwrap())
            .stderr(sink)
            .spawn()
            .unwrap();
        if !finish {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !dir.join("ready").exists()
                || !fs::read_to_string(&log).unwrap().contains(&quoted)
            {
                assert!(Instant::now() < deadline, "missing commentary");
                std::thread::sleep(Duration::from_millis(20));
            }
            let cli_pid = fs::read_to_string(dir.join("ready")).unwrap();
            assert_eq!(unsafe { libc::kill(cli_pid.trim().parse().unwrap(), libc::SIGTERM) }, 0);
        }
        assert_eq!(wait_for_exit(&mut child).code(), Some(if finish { 0 } else { 143 }));
        let release = JournalEntry::Released {
            at: chrono::Utc::now(),
            number: 7,
            outcome: "skipped".into(),
            reason: Some("ci_pending".into()),
        };
        let (outcome, row) = project_log(&log, SWEEP, vec![release]);
        assert_eq!(outcome.evaluated_head.as_ref(), finish.then_some(&head));
        assert_eq!(row.reason.as_deref(), Some(if finish { "held" } else { "ci_pending" }));
    }
}

#[test]
fn codex_streams_a_file_limited_reply_and_finishes_while_a_descendant_holds_stdout() {
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SWEEP: &str = "step-champion_merge-7-1";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    exec_support::write_executable(
        &dir.join("codex"),
        r#"#!/bin/sh
set -eu
ulimit -f 1
cat prefix
# The reader acknowledges only after it has received the full first chunk.
i=0
while [ ! -f received ]; do
    i=$((i+1))
    [ "$i" -lt 200 ] || exit 42
    sleep 0.025
done
cat tail
# Keep stdout open until the test has observed the launcher's exit.
(trap '' PIPE
 i=0
 while [ ! -f release-writer ]; do
     i=$((i+1))
     [ "$i" -lt 400 ] || exit 43
     sleep 0.025
 done
 printf 'late descendant diagnostic\n' || :
 touch writer-finished) 2>/dev/null &
"#,
    );
    let prefix = vec![b'x'; 96 * 1024];
    fs::write(dir.join("prefix"), &prefix).unwrap();
    let tail = format!(
        "\nCHAMPION-STEP{}mode=pr item=7 outcome=held head={HEAD}\n \n\t",
        " ".repeat(9000)
    );
    fs::write(dir.join("tail"), &tail).unwrap();
    let log = dir.join("step.log");
    let mut sink = fs::File::create(&log).unwrap();
    sink.write_all(dispatch_header(SWEEP).as_bytes()).unwrap();
    let mut child = fixture_command(script("spawn-codex.sh"), dir)
        .args(["-p", "/loom:champion --pr 7"])
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(sink)
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut received = vec![0; prefix.len()];
    let first = stdout.read_exact(&mut received);
    fs::write(dir.join("received"), []).unwrap();
    let mut rest = vec![0; tail.len()];
    stdout.read_exact(&mut rest).unwrap();
    let status = wait_for_exit(&mut child);
    fs::write(dir.join("release-writer"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("writer-finished").exists() {
        assert!(Instant::now() < deadline, "descendant did not attempt its late write");
        std::thread::sleep(Duration::from_millis(20));
    }
    stdout.read_to_end(&mut rest).unwrap();
    assert!(status.success(), "{}", fs::read_to_string(&log).unwrap());
    first.unwrap();
    assert_eq!(received, prefix);
    assert_eq!(rest, tail.as_bytes());
    let (outcome, row) = project_log(&log, SWEEP, vec![]);
    assert_eq!(row.reason.as_deref(), Some("held"));
    assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD));
    assert_eq!(
        effect_of(StepRole::ChampionMerge, &outcome, Duration::from_secs(20), &Default::default()),
        Effect::ForgeLadder
    );
}
