//! No credentials or model calls. Run explicitly with Docker and a Linux binary:
//! LOOM_TEST_SESSION_IMAGE=ubuntu:24.04 cargo test -p loom-daemon \
//!   --test session_exec_docker -- --ignored --nocapture
//! On macOS set LOOM_TEST_LINUX_BIN to a Linux build of the same source.

#[path = "common/hub_image.rs"]
mod hub_image;

use std::fs;
use std::io::Write;
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).output().unwrap()
}

struct Fixture {
    name: String,
    root: tempfile::TempDir,
    host_bin: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.name]);
    }
}

struct Adapter(Child);
impl Drop for Adapter {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }
}

impl Fixture {
    fn new(supervised: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let root_path = fs::canonicalize(root.path()).unwrap();
        let host_bin = std::env::var_os("LOOM_TEST_HOST_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_loom-daemon")));
        let linux_bin = std::env::var_os("LOOM_TEST_LINUX_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| host_bin.clone());
        let name = format!("loom-codex-session-test-{}", uuid::Uuid::new_v4());
        let profile = root_path.join(name.strip_prefix("loom-codex-session-").unwrap());
        fs::create_dir(&profile).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(profile.join("auth.json"), "{\"token\":\"synthetic-test-only\"}").unwrap();
        fs::set_permissions(profile.join("auth.json"), fs::Permissions::from_mode(0o600)).unwrap();
        // The profile's hook-control files, bound read-only as `accounts
        // session start` binds them; the posture gate requires the binds and
        // compares the container's copy with these.
        for (file, body) in [
            ("hooks.json", "{\"hooks\":{}}\n"),
            ("config.toml", ""),
            ("loom-codex-hooks.json", "{}\n"),
        ] {
            fs::write(profile.join(file), body).unwrap();
        }
        fs::write(
            profile.join(".session-managed.json"),
            serde_json::json!({
                "schema_version": 1, "container_name": name, "adopted_at_unix": 0
            })
            .to_string(),
        )
        .unwrap();
        fs::create_dir(root_path.join("bin")).unwrap();
        let worker = root_path.join("bin/codex");
        fs::write(&worker, r##"#!/bin/sh
if [ "$1" = login ]; then exit 0; fi
if [ "$1" = --version ]; then echo 'codex-cli 0.149.1'; exit 0; fi
for job in "$@"; do :; done
case "$job" in
normal) printf 'worker stdout\n'; printf 'session id: 11111111-1111-1111-1111-111111111111\nworker stderr\n' >&2; exit 23;;
journal)
  # #17083: journal two lines the way an in-container `forge verdict-gate --sha`
  # then `forge verdict-labels --sha` does, and name the file it was given.
  printf '%s\n' '{"kind":"reviewed","at":"2026-12-06T21:00:00Z","number":17083,"head_sha":"aaa111"}' >> "$LOOM_PICK_JOURNAL"
  printf '%s\n' '{"kind":"applied","at":"2026-12-06T21:00:01Z","number":17083,"is_pr":true,"action":"approved","by":"verdict-labels","head_sha":"aaa111"}' >> "$LOOM_PICK_JOURNAL"
  printf '%s\n' "$LOOM_PICK_JOURNAL" > /tmp/journal-seen
  exit 0;;
trace)
  # #18045: two writers as a session runs them, against whatever the launch gave.
  loom-daemon forge journal-pr-opened 18045
  printf 'rm -rf /' | loom-daemon guards verdict --verdict deny --rule rm-scope
  printf '%s\n' "$LOOM_TRACE_CONTEXT_FILE" > /tmp/trace-seen
  exit 0;;
*)
  trap '' TERM
  echo $$ > "/tmp/$job-root"
  setsid sh -c 'trap "" TERM; echo $$ > "/tmp/$1-child"; exec sleep 300' sh "$job" &
  wait
  ;;
esac
"##).unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
        let image = hub_image::resolve(
            &std::env::var("LOOM_TEST_SESSION_IMAGE").unwrap_or_else(|_| "ubuntu:24.04".into()),
        );
        let mount = format!("{}:{}:ro", root_path.display(), root_path.display());
        let binary_mount = format!("{}:/usr/local/bin/loom-daemon:ro", linux_bin.display());
        let path = format!("PATH={}/bin:/usr/local/bin:/usr/bin:/bin", root_path.display());
        let controls: Vec<String> = ["hooks.json", "config.toml", "loom-codex-hooks.json"]
            .iter()
            .map(|file| {
                format!(
                    "type=bind,src={},dst=/home/loom/.codex-profile/{file},readonly",
                    profile.join(file).display()
                )
            })
            .collect();
        let mut args = vec![
            "run",
            "-d",
            "--name",
            &name,
            "--network",
            "none",
            // The host-mode session posture spawn-codex.sh requires before
            // it dispatches with Codex's sandbox off (issue #9979): the
            // label AND the HostConfig it stands for.
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--label",
            "loom.session-posture=container-boundary-v1",
            "--entrypoint",
            "/bin/sh",
            "-v",
            &mount,
            "-e",
            &path,
        ];
        for control in &controls {
            args.extend(["--mount", control.as_str()]);
        }
        if supervised {
            args.extend(["-v", &binary_mount]);
        }
        args.extend([&image, "-c", "exec sleep 600"]);
        let output = docker(&args);
        if !output.status.success() {
            let _ = docker(&["rm", "-f", &name]);
        }
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        Self {
            name,
            root,
            host_bin,
        }
    }

    fn path(&self) -> PathBuf {
        fs::canonicalize(self.root.path()).unwrap()
    }

    fn adapter(&self, job: &str, capture: bool) -> Adapter {
        self.adapter_with_env(job, capture, &[])
    }

    /// [`Self::adapter`] with further variables in the adapter's environment,
    /// as a dispatcher's launch would carry them.
    fn adapter_with_env(&self, job: &str, capture: bool, env: &[(&str, &str)]) -> Adapter {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let root = self.path();
        let mut command = Command::new("bash");
        if job == "killed-owner" {
            // Stand-in daemon: its adapter shell and Rust child survive this
            // parent's SIGKILL, so the stable owner watch must revoke them.
            command.args(["-c", "bash \"$@\" & wait", "launcher"]);
        }
        command
            .arg(repo.join("defaults/scripts/spawn-codex.sh"))
            .args(["-p", job, "--skip-git-repo-check"])
            .current_dir(&root)
            .env("LOOM_DAEMON_SELF_BIN", &self.host_bin)
            .env(
                "LOOM_CODEX_HOME",
                root.join(self.name.strip_prefix("loom-codex-session-").unwrap()),
            )
            .env("LOOM_WORKSPACE", &root)
            .env("LOOM_CODEX_SANDBOX", "read-only")
            .env("LOOM_ROLE", "curator")
            .env("LOOM_SWEEP_NICE", "0")
            .env("HOME", &root)
            .env_remove("LOOM_PICK_JOURNAL")
            .env_remove("CODEX_HOME")
            .env_remove("LOOM_CODEX_PROFILE")
            .env_remove("LOOM_CODEX_NO_EXEC")
            .env_remove("LOOM_CODEX_MODEL")
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_CODEX_SESSION_EXEC")
            .stdin(Stdio::null())
            .stdout(fs::File::create(root.join(format!("{job}.out"))).unwrap())
            .stderr(fs::File::create(root.join(format!("{job}.err"))).unwrap())
            .process_group(0);
        for (key, value) in env {
            command.env(key, value);
        }
        if capture {
            command.env_remove("LOOM_CODEX_NO_CAPTURE");
        } else {
            command.env("LOOM_CODEX_NO_CAPTURE", "1");
        }
        Adapter(command.spawn().unwrap())
    }

    fn pids(&self, job: &str) -> (i32, i32) {
        let start = Instant::now();
        loop {
            let result = docker(&[
                "exec",
                &self.name,
                "sh",
                "-c",
                &format!("cat /tmp/{job}-root /tmp/{job}-child"),
            ]);
            let pids: Vec<i32> = String::from_utf8_lossy(&result.stdout)
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect();
            if result.status.success() && pids.len() == 2 {
                return (pids[0], pids[1]);
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "worker failed to start: {}",
                fs::read_to_string(self.path().join(format!("{job}.err"))).unwrap()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn exists(&self, pid: i32) -> bool {
        docker(&["exec", &self.name, "test", "-e", &format!("/proc/{pid}")])
            .status
            .success()
    }

    fn wait(&self, child: &mut Adapter) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                start.elapsed() < Duration::from_secs(6),
                "host did not complete bounded cleanup"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
#[ignore = "disposable real Docker smoke; no credentials or model calls"]
fn adapter_cancels_only_its_own_tree_and_recovers_after_host_death() {
    let fixture = Fixture::new(true);
    let mut normal = fixture.adapter("normal", true);
    assert_eq!(
        fixture.wait(&mut normal),
        23,
        "{}",
        fs::read_to_string(fixture.path().join("normal.err")).unwrap()
    );
    assert_eq!(fs::read(fixture.path().join("normal.out")).unwrap(), b"worker stdout\n");
    let stderr = fs::read_to_string(fixture.path().join("normal.err")).unwrap();
    assert!(stderr.contains("worker stderr"));
    assert!(stderr.contains("spawn-codex: session=11111111-1111-1111-1111-111111111111"));
    assert!(!stderr.contains("loom-session-clean:"));

    let mut sibling = fixture.adapter("sibling", true);
    let sibling_pids = fixture.pids("sibling");
    for capture in [true, false] {
        let job = if capture { "captured" } else { "uncaptured" };
        let mut child = fixture.adapter(job, capture);
        let pids = fixture.pids(job);
        let started = Instant::now();
        unsafe { libc::kill(-(child.0.id() as i32), libc::SIGTERM) };
        assert_eq!(fixture.wait(&mut child), 143);
        // Assert immediately after the caller completes: eventual cleanup is
        // insufficient for the role runner's timeout/slot-release contract.
        assert!(!fixture.exists(pids.0), "worker survived host completion");
        assert!(!fixture.exists(pids.1), "setsid descendant survived host completion");
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(fixture.exists(sibling_pids.0) && fixture.exists(sibling_pids.1));
        println!("cooperative {job}: cleanup acknowledged in {:?}", started.elapsed());
    }
    for (job, group) in [
        ("killed-group", true),
        ("killed-shell", false),
        ("killed-owner", false),
    ] {
        let mut child = fixture.adapter(job, true);
        let pids = fixture.pids(job);
        let started = Instant::now();
        let target = child.0.id() as i32 * if group { -1 } else { 1 };
        unsafe { libc::kill(target, libc::SIGKILL) };
        fixture.wait(&mut child);
        while fixture.exists(pids.0) || fixture.exists(pids.1) {
            assert!(started.elapsed() < Duration::from_secs(4), "lease recovery exceeded 4s");
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(fixture.exists(sibling_pids.0) && fixture.exists(sibling_pids.1));
        println!("abrupt {job}: tree reaped in {:?}", started.elapsed());
    }
    let mut stalled = fixture.adapter("stalled", true);
    let stalled_pids = fixture.pids("stalled");
    let started = Instant::now();
    unsafe { libc::kill(-(stalled.0.id() as i32), libc::SIGSTOP) };
    while fixture.exists(stalled_pids.0) || fixture.exists(stalled_pids.1) {
        assert!(started.elapsed() < Duration::from_secs(4), "heartbeat lease did not expire");
        std::thread::sleep(Duration::from_millis(40));
    }
    unsafe { libc::kill(-(stalled.0.id() as i32), libc::SIGCONT) };
    assert_eq!(fixture.wait(&mut stalled), 143);
    assert!(fixture.exists(sibling_pids.0) && fixture.exists(sibling_pids.1));
    println!("stalled heartbeat: tree reaped in {:?}", started.elapsed());
    // Cancellation while the shell/host endpoint is still starting must not
    // leave a delayed invocation after the caller has returned.
    for delay in [0, 10, 50, 150] {
        let job = format!("startup-{delay}");
        let mut child = fixture.adapter(&job, true);
        std::thread::sleep(Duration::from_millis(delay));
        unsafe { libc::kill(-(child.0.id() as i32), libc::SIGTERM) };
        fixture.wait(&mut child);
        std::thread::sleep(Duration::from_millis(150));
        let result = docker(&[
            "exec",
            &fixture.name,
            "sh",
            "-c",
            &format!("cat /tmp/{job}-root /tmp/{job}-child 2>/dev/null"),
        ]);
        for pid in String::from_utf8_lossy(&result.stdout).split_whitespace() {
            assert!(!fixture.exists(pid.parse().unwrap()), "startup cancellation leaked a worker");
        }
    }
    unsafe { libc::kill(-(sibling.0.id() as i32), libc::SIGTERM) };
    assert_eq!(fixture.wait(&mut sibling), 143);
    assert!(docker(&["inspect", "-f", "{{.State.Running}}", &fixture.name])
        .stdout
        .starts_with(b"true"));
}

#[test]
#[ignore = "disposable real Docker smoke; no credentials or model calls"]
fn worker_rejects_missing_expired_cancelled_leases_and_preserves_launch_failure() {
    let fixture = Fixture::new(true);
    for (lease, command, expected) in [
        ("".to_string(), "/bin/true", 143),
        ("1\n".to_string(), "/bin/true", 143),
        ("cancel\n".to_string(), "/bin/true", 143),
        (format!("{}\ncancel\n", epoch_ms() + 2000), "/bin/true", 143),
        (format!("{}\n", epoch_ms() + 2000), "/does-not-exist", 127),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let mut child = Command::new("docker")
            .args([
                "exec",
                "-i",
                &fixture.name,
                "loom-daemon",
                "session-exec",
                "worker",
                "--id",
                &id,
                "--",
                command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(lease.as_bytes()).unwrap();
        // Keep the channel open for a valid lease; EOF itself cancels.
        if lease.is_empty() {
            drop(input);
        } else {
            std::thread::sleep(Duration::from_millis(100));
            drop(input);
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&format!("loom-session-clean:{id}"))
        );
    }
}

/// #17083: a session container cannot reach the host's pick journal, so a
/// verdict journaled inside one was lost at the boundary. The transport hands
/// the container its own copy; what the run journals there is in the host's
/// file once the adapter returns, and the copy is gone from the container.
#[test]
#[ignore = "disposable real Docker smoke; no credentials or model calls"]
fn a_pick_journal_written_inside_the_session_lands_in_the_hosts_file() {
    let fixture = Fixture::new(true);
    // Outside every directory the fixture's container mounts, so the
    // container cannot reach it at its own path.
    let outside = tempfile::tempdir().unwrap();
    let journal = outside.path().join("step-judge-17083-1.jsonl");
    let mut child = fixture.adapter_with_env(
        "journal",
        true,
        &[("LOOM_PICK_JOURNAL", journal.to_str().unwrap())],
    );
    assert_eq!(
        fixture.wait(&mut child),
        0,
        "{}",
        fs::read_to_string(fixture.path().join("journal.err")).unwrap()
    );
    let relayed = fs::read_to_string(&journal).unwrap();
    assert_eq!(relayed.lines().count(), 2, "{relayed}");
    assert!(
        relayed.contains("\"by\":\"verdict-labels\""),
        "the verdict write crossed: {relayed}"
    );
    // The session was given the container's own copy, never the host's path.
    let seen = docker(&["exec", &fixture.name, "cat", "/tmp/journal-seen"]);
    assert!(seen.status.success(), "{}", String::from_utf8_lossy(&seen.stderr));
    assert_eq!(seen.stdout, b"/tmp/loom-pick-journal/step-judge-17083-1.jsonl\n");
    // …and the copy is dropped once read.
    assert!(!docker(&[
        "exec",
        &fixture.name,
        "test",
        "-e",
        "/tmp/loom-pick-journal/step-judge-17083-1.jsonl"
    ])
    .status
    .success());
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
#[ignore = "disposable real Docker smoke; no credentials or model calls"]
fn adapter_fails_closed_without_container_protocol() {
    let fixture = Fixture::new(false);
    let mut child = fixture.adapter("never-launched", true);
    assert_eq!(fixture.wait(&mut child), 78);
    assert!(fs::read_to_string(fixture.path().join("never-launched.err"))
        .unwrap()
        .contains("update/recreate the session image"));
    assert!(!docker(&[
        "exec",
        &fixture.name,
        "test",
        "-e",
        "/tmp/never-launched-root"
    ])
    .status
    .success());
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;

/// #18045: a session container cannot reach the host's trace journal either,
/// so no role attempt run in one recorded what it produced. What the run
/// writes inside is on the host's attempt once the adapter returns.
#[test]
#[ignore = "disposable real Docker smoke; no credentials or model calls"]
fn trace_writes_inside_the_session_reach_the_hosts_role_attempt() {
    use loom_daemon::telemetry::trace::journal::Journal;
    use loom_daemon::telemetry::trace::{SpanName, SpanStatus, TraceAttributes, TraceContext};

    let fixture = Fixture::new(true);
    let outside = tempfile::tempdir().unwrap();
    let context_file = outside.path().join("0a1b.json");
    let journal = Journal::for_context(&context_file);
    let root =
        TraceContext::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").unwrap();
    let attempt = journal
        .start(
            root.derived_child(&["attempt"]),
            Some(&root),
            SpanName::RoleAttempt,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let traceparent = attempt.record.context.traceparent();
    let mut child = fixture.adapter_with_env(
        "trace",
        true,
        &[
            ("LOOM_TRACEPARENT", &traceparent),
            ("LOOM_TRACE_CONTEXT_FILE", context_file.to_str().unwrap()),
        ],
    );
    assert_eq!(
        fixture.wait(&mut child),
        0,
        "{}",
        fs::read_to_string(fixture.path().join("trace.err")).unwrap()
    );
    let seen = docker(&["exec", &fixture.name, "cat", "/tmp/trace-seen"]);
    let seen = String::from_utf8_lossy(&seen.stdout).into_owned();
    assert!(seen.starts_with("/tmp/loom-trace-journal/"), "{seen}");
    journal
        .finish(&attempt, chrono::Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    let completed = journal.completed().unwrap();
    assert!(completed.iter().any(|s| s.name == SpanName::GuardVerdict), "{completed:?}");
    let closed = completed
        .iter()
        .find(|s| s.name == SpanName::RoleAttempt)
        .unwrap();
    assert_eq!(
        closed
            .attributes
            .get("loom.output.prs_opened")
            .map(String::as_str),
        Some("18045")
    );
    // …and the launch's copy is dropped once read.
    let left = docker(&["exec", &fixture.name, "ls", "/tmp/loom-trace-journal"]);
    assert!(left.stdout.is_empty(), "{}", String::from_utf8_lossy(&left.stdout));
}
