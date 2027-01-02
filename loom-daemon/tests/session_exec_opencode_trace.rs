//! Exercise role output attribution through the OpenCode seat re-dispatch.
#![cfg(target_os = "linux")]

mod exec_support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;

use loom_daemon::observability::{
    lifecycle::{self, StepKeys},
    tracing,
};
use loom_daemon::telemetry::trace::{journal::Journal, store::TraceStore, SpanName};

const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");
const DOCKER: &str = r#"#!/usr/bin/python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
workspace = Path.cwd()
root = workspace.parent
seat = root / 'seats' / 'alpha'
cid = 'a' * 64
if args[0] == 'inspect':
    print(json.dumps([{
        'Id': cid, 'Image': 'sha256:' + 'b' * 64, 'State': {'Running': True},
        'Config': {'Image': 'session-opencode:test', 'Labels': {
            'loom.session-runtime': 'opencode', 'loom.containment': 'opencode-session',
            'loom.session-posture': 'container-boundary-v1'}},
        'HostConfig': {'Privileged': False, 'CapDrop': ['ALL'],
                       'SecurityOpt': ['no-new-privileges']},
        'Mounts': [
            {'Type': 'bind', 'Source': str(source), 'Destination': str(destination), 'RW': True}
            for source, destination in [
                (seat / 'data', '/home/loom/.loom-opencode-seat/data'),
                (seat / 'config', '/home/loom/.loom-opencode-seat/config'),
                (workspace, workspace),
            ]
        ],
    }]))
    sys.exit(0)

assert args.pop(0) == 'exec'
daemon = os.environ['TEST_SEAT_DAEMON']
env = {'PATH': os.environ['PATH'], 'HOME': str(root / 'image-home'),
       'LOOM_DAEMON_SELF_BIN': daemon,
       'XDG_DATA_HOME': str(seat / 'data'),
       'XDG_CONFIG_HOME': str(seat / 'config')}
Path(env['HOME']).mkdir(exist_ok=True)

def copy_path(value):
    if value.startswith('/tmp/loom-trace-journal/'):
        return str(root / 'container' / value.lstrip('/'))
    return value

while args[0].startswith('-'):
    opt = args.pop(0)
    if opt == '--workdir':
        os.chdir(args.pop(0))
    elif opt == '--env':
        key, sep, val = args.pop(0).partition('=')
        env[key] = copy_path(val if sep else os.environ[key])
    else:
        assert opt == '-i', opt
assert args.pop(0) in (cid, 'loom-opencode-session-alpha')
if args[0] == '/bin/sh':
    os.execve(args[0], [copy_path(arg) for arg in args], env)
assert args[:2] == ['loom-daemon', 'session-exec'], args
os.execve(daemon, args, env)
"#;

#[test]
fn opencode_seat_records_a_pr_on_the_completed_host_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let workspace = root.join("repo");
    let dot_loom = workspace.join(".loom");
    fs::create_dir_all(dot_loom.join("roles")).unwrap();
    fs::write(dot_loom.join("roles/builder.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    assert!(Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&workspace)
        .status()
        .unwrap()
        .success());
    fs::write(
        dot_loom.join("config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    symlink(&scripts, dot_loom.join("scripts")).unwrap();
    symlink(scripts.with_file_name("hooks"), dot_loom.join("hooks")).unwrap();
    let seat = root.join("seats/alpha");
    for path in [&seat, &seat.join("data"), &seat.join("config")] {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(seat.join(".session-managed.json"), "").unwrap();
    fs::create_dir(root.join("host-home")).unwrap();
    let bin = root.join("bin");
    exec_support::write_executable(&bin.join("docker"), DOCKER);
    exec_support::write_executable(
        &bin.join("opencode"),
        r#"#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo 1.19.6; exit 0; fi
test "$LOOM_ROLE" = builder
printf '%s\n' "${LOOM_OPENCODE_SEAT_ACTIVE:-host}" >> provider-runs
"$LOOM_DAEMON_SELF_BIN" forge journal-pr-opened 73
"#,
    );
    // The default fixture exercises today's worker. A deployed binary can
    // also run the same in-seat protocol and dispatcher for compatibility.
    let seat_daemon = std::env::var_os("LOOM_TEST_SEAT_DAEMON").unwrap_or_else(|| DAEMON.into());
    let mut outputs = Vec::new();
    for (execution, seated) in [
        ("step-builder-73-host", false),
        ("step-builder-73-seat", true),
    ] {
        let mut launch = Command::new(scripts.join("spawn-worker.sh"));
        launch
            .current_dir(&workspace)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", root.join("host-home"))
            .env("LOOM_WORKSPACE", &workspace)
            .env("LOOM_DAEMON_SELF_BIN", DAEMON)
            .env("LOOM_DOCKER_BIN", bin.join("docker"))
            .env("TEST_SEAT_DAEMON", &seat_daemon)
            .env("LOOM_OPENCODE_SEAT_ROOT", root.join("seats"))
            .env("LOOM_RUNTIME", "opencode")
            .env("LOOM_ROLE", "builder")
            .env("LOOM_SWEEP_NICE", "0")
            .env("LOOM_SWEEP_CPU_QUOTA", "0")
            .env("ZAI_API_KEY", "fixture-zai-key")
            .args(["--profile", "zai-flash", "-p", "hello"]);
        if seated {
            launch
                .env("LOOM_ACCOUNT_PROVIDER", "opencode")
                .env("LOOM_ACCOUNT_NAME", "alpha");
        }
        tracing::prepare_child(
            &mut launch,
            &workspace,
            execution,
            &StepKeys {
                role: Some("builder"),
                ..Default::default()
            },
        );
        let result = launch.output().unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{execution}: {stderr}");
        lifecycle::finish_execution(&workspace, execution, "completed", Default::default())
            .unwrap();
        let journal =
            Journal::for_context(&TraceStore::new(&workspace).path(&workspace, execution));
        let attempts: Vec<_> = journal
            .completed()
            .unwrap()
            .into_iter()
            .filter(|span| span.name == SpanName::RoleAttempt)
            .collect();
        let [attempt] = attempts.as_slice() else {
            panic!("{execution}: expected one completed role attempt, got {attempts:?}\n{stderr}");
        };
        if seated {
            let parent = format!("# LOOM_SESSION_TRACEPARENT {}", attempt.context.traceparent());
            let log = String::from_utf8_lossy(&result.stdout);
            assert!(
                log.lines().chain(stderr.lines()).any(|line| line == parent),
                "{log}\n{stderr}"
            );
        }
        outputs.push(attempt.attributes.get("loom.output.prs_opened").cloned());
    }
    assert_eq!(outputs, [Some("73".into()), Some("73".into())]);
    assert_eq!(fs::read_to_string(workspace.join("provider-runs")).unwrap(), "host\n1\n");
}
