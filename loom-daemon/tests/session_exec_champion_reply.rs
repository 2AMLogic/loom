//! Exercise the native capture and the Claude launcher with real child processes.
#![cfg(target_os = "linux")]

mod exec_support;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::{fs::symlink, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use loom_daemon::observability::pick_journal::Journal;
use loom_daemon::observability::step_verdict::{
    self, refusals::RefusalStore, Context, Source, StagedStep,
};
use loom_daemon::step_dispatch::outcome_ledger::{
    classify, effect_of, parse_champion_line, Effect, PostState,
};
use loom_daemon::step_role::StepRole;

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
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Each caller started its fixture in a private group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.wait().unwrap();
    panic!("Claude fixture did not exit");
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

#[test]
fn supervised_claude_holds_keep_the_evaluated_head_and_forge_ladder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::create_dir(dir.join(".loom")).unwrap();
    symlink(script("spawn-claude.sh").parent().unwrap(), dir.join(".loom/scripts")).unwrap();
    exec_support::write_executable(&dir.join("curl"), "#!/bin/sh\nexit 0\n");
    exec_support::write_executable(&dir.join("claude"), "#!/bin/sh\ncat reply\n");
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
while [ "$1" != fixture ]; do
    case "$1" in
        --env) export "$2"; shift 2 ;;
        --workdir) cd "$2"; shift 2 ;;
        -i) shift ;;
        *) exit 2 ;;
    esac
done
shift
test "$1" = loom-daemon
shift
exec "$TEST_DAEMON" "$@"
"#,
    );
    const ID: &str = "step-champion_merge-7-1";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let held = format!("CHAMPION-STEP mode=pr item=7 outcome=held head={HEAD}");
    let text =
        format!("Previous log:\n==== loom-daemon dispatch: t sweep_id=old item=7 ====\n`{held}`");
    let json = serde_json::json!({"type":"result", "subtype":"success", "result":text});
    let stream =
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}});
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
        let staged = StagedStep {
            step: role,
            item: 7,
            log: log.clone(),
            sweep_id: ID.into(),
            hold_auth_before: None,
        }
        .read();
        let parsed = staged
            .log_text
            .as_deref()
            .and_then(|line| parse_champion_line(line, role, 7));
        let outcome = classify(parsed.as_ref().map(|(line, _)| line), Some(PostState::default()));
        assert_eq!(outcome.evaluated_head.as_deref(), Some(HEAD), "{args:?}: {output}");
        assert_eq!(
            effect_of(role, &outcome, Duration::from_secs(20), &Default::default()),
            Effect::ForgeLadder
        );
        let ctx = Context {
            role: "champion",
            repo: "acme/app",
            host: "test",
            now: chrono::Utc::now(),
        };
        let journal = Journal {
            front_expected: true,
            read: true,
            entries: vec![],
        };
        let rows = step_verdict::records_for(
            &ctx,
            &Source::Step(staged),
            Some(&journal),
            &mut RefusalStore::default(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].step.ledger_class.as_deref(), Some("noop"));
        assert_eq!(rows[0].reason.as_deref(), Some("held"));
    }
}
