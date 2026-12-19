//! Exercise the combined log through the actual host, worker and Claude launcher.
#![cfg(target_os = "linux")]

mod exec_support;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use loom_daemon::observability::pick_journal::Journal;
use loom_daemon::observability::step_verdict::{
    self, refusals::RefusalStore, Context, Source, StagedStep,
};
use loom_daemon::step_dispatch::outcome_ledger::{
    classify, effect_of, parse_champion_line, Effect, PostState,
};
use loom_daemon::step_role::StepRole;

#[test]
fn supervised_claude_holds_keep_the_evaluated_head_and_forge_ladder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    fs::create_dir(dir.join(".loom")).unwrap();
    symlink(&scripts, dir.join(".loom/scripts")).unwrap();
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
    let binary = env!("CARGO_BIN_EXE_loom-daemon");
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
        let status = Command::new(binary)
            .current_dir(dir)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("LOOM_DOCKER_BIN", dir.join("docker"))
            .env("LOOM_WORKSPACE", dir)
            .env("LOOM_SPAWN_NO_EXPORT", "1")
            .env("LOOM_SWEEP_NICE", "0")
            .env("LOOM_SHEPHERD_TASK_ID", "test")
            .env("TEST_DAEMON", binary)
            .args([
                "session-exec",
                "host",
                "--container",
                "fixture",
                "--workdir",
            ])
            .arg(dir)
            .arg("--")
            .arg(scripts.join("spawn-claude.sh"))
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
