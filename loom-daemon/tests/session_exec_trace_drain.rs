//! #18045: trace collection never costs a run its status or reply.
#![cfg(target_os = "linux")]

mod exec_support;

use std::fs::{self, File};
use std::process::Command;
use std::time::{Duration, Instant};

const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");

/// A running container whose trace read-back never answers in time. The
/// supervised worker is the real one.
const FAKE_DOCKER: &str = r#"#!/usr/bin/env bash
if [[ "$1" == inspect ]]; then
  printf '[{"State":{"Running":true},"Mounts":[{"Type":"bind","Source":"ROOT","Destination":"ROOT","RW":false}]}]'
  exit 0
fi
[[ "$1" == exec ]] || exit 125
shift
while [[ "$1" == -* ]]; do
  case "$1" in
    -i) shift ;;
    --env) [[ "$2" == *=* ]] && export "$2"; shift 2 ;;
    *) shift 2 ;;
  esac
done
shift
case "$*" in
  "loom-daemon session-exec protocol") exec "DAEMON" session-exec protocol ;;
  "loom-daemon session-exec worker "*) shift; exec "DAEMON" "$@" ;;
  *"head -c"*) : > "ROOT/draining"; exec sleep 8 ;;
  *) exit 0 ;;
esac
"#;

#[test]
fn a_signal_during_a_stalled_trace_drain_keeps_the_status_and_reply() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let docker = dir.join("docker");
    exec_support::write_executable(
        &docker,
        FAKE_DOCKER
            .replace("ROOT", &dir.display().to_string())
            .replace("DAEMON", DAEMON),
    );
    let context = dir.join("host/.loom/logs/trace-context/0a1b.json");
    let mut child = Command::new(DAEMON)
        .args(["session-exec", "host", "--container", "c", "--workdir"])
        .arg(&dir)
        .arg("--env")
        .arg(format!("LOOM_TRACE_CONTEXT_FILE={}", context.display()))
        .arg("--env")
        .arg(format!("LOOM_TRACEPARENT=00-{}-{}-01", "1".repeat(32), "2".repeat(16)))
        .args([
            "--codex-stdout-id",
            "fixture",
            "--",
            "sh",
            "-c",
            "echo the-reply",
        ])
        .env("LOOM_DOCKER_BIN", &docker)
        .env("LOOM_WORKSPACE", &dir)
        .env_remove("LOOM_PICK_JOURNAL")
        .env_remove("LOOM_SESSION_STDERR_FILE")
        .stdout(File::create(dir.join("stdout")).unwrap())
        .stderr(File::create(dir.join("stderr")).unwrap())
        .spawn()
        .unwrap();
    let stderr = || fs::read_to_string(dir.join("stderr")).unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("draining").exists() {
        assert!(Instant::now() < deadline, "no drain: {}", stderr());
        assert!(child.try_wait().unwrap().is_none(), "{}", stderr());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = child.wait().unwrap();

    assert_eq!(status.code(), Some(0), "{}", stderr());
    assert!(
        stderr().contains("# LOOM_CODEX_STDOUT_BEGIN fixture\nthe-reply\n"),
        "{}",
        stderr()
    );
}
