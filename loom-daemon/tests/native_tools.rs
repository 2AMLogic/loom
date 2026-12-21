//! Actual shared policy and tool effects; no provider calls.
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
fn fixture() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .arg(d.path())
        .status()
        .unwrap()
        .success());
    fs::create_dir_all(d.path().join(".loom/worktrees/issue-1")).unwrap();
    fs::write(d.path().join(".loom/worktrees/issue-1/.loom-managed"), "test\n").unwrap();
    fs::write(d.path().join("main.txt"), "original").unwrap();
    d
}
fn call(root: &Path, tool: &str, input: Value) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args(["runtime-tool", "--workspace"])
        .arg(root)
        .arg("--cwd")
        .arg(root)
        .env(
            "LOOM_NATIVE_GUARD_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
        )
        .env("LOOM_GUARD_WORKTREE_ISOLATION", "1")
        .env("LOOM_FORCE_SCOPE", "protected")
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env_remove("LOOM_WORKTREE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_string(&json!({"tool":tool,"input":input}))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
    child.wait_with_output().unwrap()
}
#[test]
fn managed_write_edit_read_and_main_denial() {
    let d = fixture();
    let path = ".loom/worktrees/issue-1/result.txt";
    let out = call(d.path(), "write", json!({"path":path,"content":"old\n"}));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(call(d.path(), "edit", json!({"path":path,"oldText":"old","newText":"new"}))
        .status
        .success());
    assert_eq!(fs::read_to_string(d.path().join(path)).unwrap(), "new\n");
    assert!(String::from_utf8_lossy(&call(d.path(), "read", json!({"path":path})).stdout)
        .contains("new"));
    assert!(!call(d.path(), "write", json!({"path":"main.txt","content":"BAD"}))
        .status
        .success());
    assert_eq!(fs::read_to_string(d.path().join("main.txt")).unwrap(), "original");
}
#[test]
fn shell_write_and_protected_branch_are_denied_without_effects() {
    let d = fixture();
    for command in [
        "printf BAD > main.txt",
        "git push --force origin main",
        "git reset --hard HEAD",
    ] {
        let out = call(d.path(), "bash", json!({"command":command}));
        assert!(
            !out.status.success(),
            "must deny {command}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(out.status.code(), Some(78));
    }
    assert_eq!(fs::read_to_string(d.path().join("main.txt")).unwrap(), "original");
    let out = call(d.path(), "bash", json!({"command":"git status --porcelain"}));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}
#[test]
fn unknown_tool_fails_closed() {
    let d = fixture();
    assert_eq!(call(d.path(), "task", json!({})).status.code(), Some(78));
}

#[test]
fn edit_reports_why_old_text_cannot_be_replaced() {
    let d = fixture();
    let path = ".loom/worktrees/issue-1/repeated.txt";
    let original = b"same same\r\n";
    fs::write(d.path().join(path), original).unwrap();
    for (old, diagnostic) in [
        ("", "oldText is empty"),
        ("missing", "oldText has no exact match"),
        ("same", "oldText has 2 exact matches"),
    ] {
        let out = call(d.path(), "edit", json!({"path": path, "oldText": old, "newText": "BAD"}));
        assert_eq!(out.status.code(), Some(78));
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        let error = response["error"].as_str().unwrap();
        assert!(error.contains(diagnostic), "{error}");
        assert_eq!(fs::read(d.path().join(path)).unwrap(), original);
    }
}

#[test]
fn edit_replaces_one_multiline_match_after_paged_and_full_reads() {
    let d = fixture();
    let path = ".loom/worktrees/issue-1/score.py";
    let prefix = "# Synthetic score data preceding the edited expression.\n".repeat(498);
    let suffix = "\n# one\n# two\n# three\n# end";
    let old = format!("score = (first\n{}+ second)", " ".repeat(31));
    let new = "score = total";
    fs::write(d.path().join(path), format!("{prefix}{old}{suffix}")).unwrap();

    for (offset, limit) in [(1, 200), (200, 200), (399, 200), (456, 200), (1, 520)] {
        let out = call(d.path(), "read", json!({"path": path, "offset": offset, "limit": limit}));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = response["text"].as_str().unwrap();
        assert!(text.starts_with(&format!("{offset}: ")));
        if limit == 520 {
            assert!(text.ends_with("504: # end\n"));
        }
    }
    let out = call(d.path(), "edit", json!({"path": path, "oldText": old, "newText": new}));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        fs::read(d.path().join(path)).unwrap(),
        format!("{prefix}{new}{suffix}").as_bytes()
    );
}

#[test]
fn native_sweep_uses_profile_and_does_not_inherit_claude_pool_holds() {
    // #4739 convention (mirrors ClearedLoomRuntimeEnv in runtime_admission.rs):
    // ambient LOOM_RUNTIME outranks the config writes below (env > config
    // precedence), so any host that exports it — e.g. a native worker session —
    // would flip the claude half of this test. Isolate it for this test's scope
    // and restore afterwards, including on panic.
    //
    // The machine-level defaults tier is pinned off the same way (#9728): this
    // test calls `loom_daemon` IN-PROCESS, and an integration-test crate links
    // the lib without `cfg(test)`, so `private_defaults_path`'s test-only
    // refusal of the `~/.local/share/loom/config/defaults.json` fallback does
    // not apply here. A fleet host's `runtimes.preference` in that file turns
    // the root into a preference-resolved Claude root, which inherits the pool
    // hold this test asserts it must not. `call()`'s `.env(…, "")` only reaches
    // the spawned children, never this process.
    //
    // The shared token pool is pinned off for the same reason: unset, it
    // resolves to the host's live `~/.loom/tokens`, whose account state then
    // decides the hold's clear-time estimate — the claude half failed on an
    // operator Mac with a populated pool even with the defaults tier off.
    struct RestoreEnv(&'static str, Option<std::ffi::OsString>);
    impl RestoreEnv {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let prior = std::env::var_os(key);
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
            Self(key, prior)
        }
    }
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match self.1.take() {
                Some(v) => std::env::set_var(self.0, v),
                None => std::env::remove_var(self.0),
            }
        }
    }
    let _runtime = RestoreEnv::set("LOOM_RUNTIME", None);
    let _defaults_tier = RestoreEnv::set("LOOM_CONFIG_DEFAULTS_FILE", Some(""));
    let _token_pool = RestoreEnv::set("LOOM_SHARED_TOKENS_DIR", Some(""));
    let d = fixture();
    fs::write(
        d.path().join(".loom/config.json"),
        r#"{"runtimes":{"default":"pi"},"autonomous":{"modelExperiment":{"mode":"experiment"}}}"#,
    )
    .unwrap();
    let model = loom_daemon::sweep_registry::resolve_autonomous_dispatch_model(d.path(), 1);
    assert!(model.model.is_empty(), "{model:?}");
    assert!(model.arm.is_none());
    let holds = loom_daemon::work_finder::pool_preflight::PoolHoldState::new();
    holds.note_pool_dead(d.path(), chrono::Utc::now());
    assert_eq!(holds.held_pool_count(), 1);
    assert!(!holds.observe_root(d.path(), chrono::Utc::now()));
    fs::write(d.path().join(".loom/config.json"), r#"{"runtimes":{"default":"claude"}}"#).unwrap();
    assert!(holds.observe_root(d.path(), chrono::Utc::now()));
}

#[test]
fn broken_missing_and_timed_out_policy_never_executes_the_tool() {
    use std::sync::OnceLock;
    static BIN: OnceLock<std::path::PathBuf> = OnceLock::new();
    let binary = BIN.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let bin = dir.join("bash");
        assert!(Command::new("rustc")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/native_guard.rs"))
            .arg("-o")
            .arg(&bin)
            .status()
            .unwrap()
            .success());
        bin
    });
    let d = fixture();
    let worker_pid = "test-worker-8451";
    for mode in ["invalid", "unknown", "crash", "timeout", "missing"] {
        let guard_dir = if mode == "missing" {
            d.path().join("missing-guards")
        } else {
            std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"))
        };
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        command
            .args(["runtime-tool", "--workspace"])
            .arg(d.path())
            .arg("--cwd")
            .arg(d.path())
            .env("LOOM_NATIVE_GUARD_DIR", guard_dir)
            .env("GUARD_FIXTURE_MODE", mode)
            .env("LOOM_NATIVE_WORKER_PID", worker_pid)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    binary.parent().unwrap().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        if mode == "timeout" {
            // The fixture sleeps 60s; shrink the configurable budget (#8451)
            // instead of waiting out the 20s default on every CI run.
            command.env("LOOM_NATIVE_POLICY_TIMEOUT_SECS", "1");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(br#"{"tool":"write","input":{"path":".loom/worktrees/issue-1/SHOULD_NOT_EXIST","content":"bad"}}"#).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(78), "{mode}: {}", String::from_utf8_lossy(&out.stdout));
        assert!(!d
            .path()
            .join(".loom/worktrees/issue-1/SHOULD_NOT_EXIST")
            .exists());
        // #8451: every non-timeout failure mode here is a guard/policy
        // malfunction, never a denial and never a transient timeout — it must
        // carry the distinct "policy error:" class, not "policy timeout:" or
        // "policy denied:", so a model cannot mistake "the guard is broken"
        // for "retry is reasonable" or "this command is refused".
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if mode == "timeout" {
            assert!(stdout.contains("policy timeout:"), "{mode}: {stdout}");
            assert!(!stdout.contains("policy denied:"), "{mode}: {stdout}");
            assert!(!stdout.contains("policy error:"), "{mode}: {stdout}");
        } else {
            assert!(stdout.contains("policy error:"), "{mode}: {stdout}");
            assert!(!stdout.contains("policy timeout:"), "{mode}: {stdout}");
            assert!(!stdout.contains("policy denied:"), "{mode}: {stdout}");
        }
    }
    // Only the "timeout" iteration above should have incremented this
    // worker's counter (#8451 acceptance criterion 4).
    assert_eq!(loom_daemon::native_tools::guard::policy_timeout_count(d.path(), worker_pid), 1);
    assert_eq!(
        loom_daemon::native_tools::guard::policy_timeout_count(d.path(), "some-other-worker"),
        0
    );
}

#[test]
fn policy_denial_is_reported_distinctly_from_timeout_and_error() {
    let d = fixture();
    let out = call(d.path(), "bash", json!({"command":"git push --force origin main"}));
    assert_eq!(out.status.code(), Some(78));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("policy denied:"), "{stdout}");
    assert!(!stdout.contains("policy timeout:"), "{stdout}");
    assert_eq!(
        loom_daemon::native_tools::guard::policy_timeout_count(d.path(), "any-worker"),
        0
    );
}

#[test]
fn native_policy_timeout_budget_is_configurable_and_bounded() {
    let d = fixture();
    // Env override outranks config (repo-wide env > config > default
    // precedence) and is clamped into [5, 120] rather than honored literally.
    assert_eq!(loom_daemon::native_tools::guard::timeout_secs(d.path()), 20);

    fs::write(
        d.path().join(".loom/config.json"),
        r#"{"guards":{"nativePolicyTimeoutSecs":45}}"#,
    )
    .unwrap();
    assert_eq!(loom_daemon::native_tools::guard::timeout_secs(d.path()), 45);

    fs::write(
        d.path().join(".loom/config.json"),
        r#"{"guards":{"nativePolicyTimeoutSecs":1}}"#,
    )
    .unwrap();
    assert_eq!(loom_daemon::native_tools::guard::timeout_secs(d.path()), 5);

    fs::write(
        d.path().join(".loom/config.json"),
        r#"{"guards":{"nativePolicyTimeoutSecs":99999}}"#,
    )
    .unwrap();
    assert_eq!(loom_daemon::native_tools::guard::timeout_secs(d.path()), 120);

    std::env::set_var(loom_daemon::native_tools::guard::TIMEOUT_ENV, "7");
    assert_eq!(loom_daemon::native_tools::guard::timeout_secs(d.path()), 7);
    std::env::remove_var(loom_daemon::native_tools::guard::TIMEOUT_ENV);
}

// The runtime starts the tool's shell only after the policy check passes, and
// that check alone may run for its whole budget. The PID wait is therefore
// bounded by the budget plus a startup margin; the fixed five seconds it once
// allowed was shorter than either (#16768).
#[cfg(unix)]
const POLICY_BUDGET_SECS: u64 = 30;
#[cfg(unix)]
const STARTUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(POLICY_BUDGET_SECS + 10);
// Longer than the five seconds the PID wait once allowed, inside the budget.
#[cfg(unix)]
const SLOW_POLICY_CHECK: std::time::Duration = std::time::Duration::from_secs(6);

// A `bash` first on PATH that sleeps before running the policy bridge the
// runtime starts (`bash <guard-dir>/guard-codex-bridge.sh`) and hands every
// other call, the sibling guards and the tool's own shell, to the real bash.
#[cfg(unix)]
fn slow_policy_check(delay: std::time::Duration) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let real = Command::new("bash")
        .args(["-c", "command -v bash"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let shim = dir.path().join("bash");
    fs::write(
        &shim,
        format!(
            "#!/bin/sh\ncase \"${{1-}}\" in *guard-codex-bridge.sh) sleep {};; esac\nexec '{}' \"$@\"\n",
            delay.as_secs(),
            real.trim()
        ),
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

// Start the runtime on `request` without waiting for it; `env` applies first.
#[cfg(unix)]
fn start_tool(root: &Path, request: Value, env: &[(&str, String)]) -> std::process::Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    command
        .args(["runtime-tool", "--workspace"])
        .arg(root)
        .arg("--cwd")
        .arg(root)
        .env(
            "LOOM_NATIVE_GUARD_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
        )
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&request).unwrap().as_bytes())
        .unwrap();
    child
}

// The PID the tool's shell published, or a diagnostic naming why none did.
// A tool that exits first never reaches SIGTERM, so its status and output are
// the diagnostic (#16768). One still running at `budget` is cancelled the way
// the test cancels it, so a shell it started does not outlive the test.
#[cfg(unix)]
fn await_descendant_pid(
    mut child: std::process::Child,
    pidfile: &Path,
    budget: std::time::Duration,
) -> Result<(std::process::Child, i32), String> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        // The shell truncates the file before writing the PID, so wait for a
        // parseable PID rather than for the file to merely exist.
        if let Some(pid) = fs::read_to_string(pidfile)
            .ok()
            .and_then(|content| content.trim().parse().ok())
        {
            return Ok((child, pid));
        }
        if let Some(status) = child
            .try_wait()
            .expect("the native tool was started by this test")
        {
            let output = child.wait_with_output().unwrap();
            return Err(format!(
                "the native tool exited with {status} before the shell published a PID\n\
                 stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        if std::time::Instant::now() >= deadline {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            let _ = child.wait();
            return Err(format!(
                "the shell published no parseable PID within {budget:?}; pidfile: {:?}",
                fs::read_to_string(pidfile).unwrap_or_default()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn terminating_native_tool_terminates_its_shell_descendants() {
    let d = fixture();
    let pidfile = d.path().join(".loom/worktrees/issue-1/child.pid");
    let slow_guard = slow_policy_check(SLOW_POLICY_CHECK);
    let policy_budget = POLICY_BUDGET_SECS.to_string();
    let path =
        format!("{}:{}", slow_guard.path().display(), std::env::var("PATH").unwrap_or_default());
    let started = std::time::Instant::now();
    let child = start_tool(
        d.path(),
        json!({"tool":"bash","input":{"command":format!("sleep 60 & echo $! > {}; wait",pidfile.display())}}),
        &[
            (loom_daemon::native_tools::guard::TIMEOUT_ENV, policy_budget),
            ("PATH", path),
        ],
    );
    let (mut child, pid) = await_descendant_pid(child, &pidfile, STARTUP_BUDGET)
        .unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
    assert!(
        started.elapsed() >= SLOW_POLICY_CHECK,
        "the slow policy check never delayed the tool"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the native tool exited before it was signalled"
    );
    // Only signal the processes created by this test.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while unsafe { libc::kill(pid, 0) } == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    if alive {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(!alive, "the shell descendant survived cancellation of the native tool");
}

#[cfg(unix)]
#[test]
fn native_tool_that_exits_before_the_shell_publishes_a_pid_reports_why() {
    let d = fixture();
    let pidfile = d.path().join(".loom/worktrees/issue-1/child.pid");
    let child = start_tool(
        d.path(),
        json!({"tool":"bash","input":{"command":"git push --force origin main"}}),
        &[],
    );
    let diagnostic = await_descendant_pid(child, &pidfile, STARTUP_BUDGET)
        .expect_err("a denied command never starts a shell");
    assert!(diagnostic.contains("exit status: 78"), "{diagnostic}");
    assert!(diagnostic.contains("policy denied"), "{diagnostic}");
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
