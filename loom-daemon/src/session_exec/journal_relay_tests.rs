use super::*;
use crate::env_test_support::EnvGuard;
use crate::observability::pick_journal::{self, JournalEntry};
use serial_test::serial;

/// A host temp base that is not `/tmp`, so the host's path and the
/// container's copy never coincide by accident.
const HOST_TMP: &str = "/var/folders/ab/T/loom-pick-journal";

fn launch(env: &[&str]) -> super::super::HostArgs {
    super::super::HostArgs {
        owner_pid: None,
        container: "c".into(),
        workdir: "/ws".into(),
        env: env.iter().map(|e| (*e).to_string()).collect(),
        child_env: Vec::new(),
        stderr_file: None,
        codex_stdout_id: None,
        command: vec!["true".into()],
    }
}

/// An inspected container binding each `(source, destination, rw)`.
fn state(mounts: &[(&str, &str, bool)]) -> Value {
    serde_json::json!({ "Mounts": mounts
        .iter()
        .map(|(source, destination, rw)| serde_json::json!({
            "Type": "bind", "Source": source, "Destination": destination, "RW": rw
        }))
        .collect::<Vec<_>>() })
}

/// The Codex adapter's launch names the host's file explicitly. The exec
/// is pointed at the container's copy instead: the host's path never
/// reaches the container.
#[test]
fn an_explicit_host_journal_becomes_the_containers_copy() {
    let host = format!("{HOST_TMP}/step-6f1-sweep.jsonl");
    let mut args = launch(&["LOOM_WORKSPACE=/ws", &format!("LOOM_PICK_JOURNAL={host}")]);
    let relay = Relay::bind_with(&mut args, &state(&[]), None).unwrap();
    assert_eq!(relay.host, Path::new(&host));
    assert_eq!(relay.in_container, Path::new("/tmp/loom-pick-journal/step-6f1-sweep.jsonl"));
    assert_eq!(
        args.env,
        [
            "LOOM_WORKSPACE=/ws",
            "LOOM_PICK_JOURNAL=/tmp/loom-pick-journal/step-6f1-sweep.jsonl"
        ]
    );
    assert!(args.child_env.is_empty());
}

/// A seat forwards the journal by name. The entry stays a bare name and
/// the copy's path is set on the `docker` child alone (#13916) — where
/// docker copies it from — so no value rides on argv.
#[test]
fn a_by_name_journal_is_set_on_the_docker_child_only() {
    let own = format!("{HOST_TMP}/judge-1.jsonl");
    let mut args = launch(&["LOOM_ROLE=judge", "LOOM_PICK_JOURNAL"]);
    let relay = Relay::bind_with(&mut args, &state(&[]), Some(OsStr::new(&own))).unwrap();
    assert_eq!(relay.host, Path::new(&own));
    assert_eq!(relay.in_container, Path::new("/tmp/loom-pick-journal/judge-1.jsonl"));
    assert_eq!(args.env, ["LOOM_ROLE=judge", "LOOM_PICK_JOURNAL"]);
    assert_eq!(
        args.child_env,
        [(PICK_JOURNAL_ENV.to_owned(), "/tmp/loom-pick-journal/judge-1.jsonl".to_owned())]
    );
    let command = super::super::exec_command(&args, "id-1");
    let argv: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--env" && w[1] == "LOOM_PICK_JOURNAL"),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.contains("loom-pick-journal/")),
        "no value on argv: {argv:?}"
    );
    let value = command
        .get_envs()
        .map(|(k, v)| {
            (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
        })
        .find(|(k, _)| k == PICK_JOURNAL_ENV)
        .and_then(|(_, v)| v);
    assert_eq!(value.as_deref(), Some("/tmp/loom-pick-journal/judge-1.jsonl"));
}

/// A private-clone launch already carries the copy (its env builder
/// drops host paths), so the host's file is the journal the transport's
/// own process was launched with. With no such journal, the entry is the
/// host's file itself.
#[test]
fn a_private_clone_entry_already_naming_the_copy_takes_its_host_file_from_the_process() {
    let own = format!("{HOST_TMP}/step-6f1-sweep.jsonl");
    let entry = "LOOM_PICK_JOURNAL=/tmp/loom-pick-journal/step-6f1-sweep.jsonl";
    let mut args = launch(&["LOOM_PRIVATE_WORKSPACE=1", entry]);
    let relay = Relay::bind_with(&mut args, &state(&[]), Some(OsStr::new(&own))).unwrap();
    assert_eq!(relay.host, Path::new(&own));
    assert_eq!(args.env, ["LOOM_PRIVATE_WORKSPACE=1", entry]);
    assert!(args.child_env.is_empty());

    let mut args = launch(&[entry]);
    let relay = Relay::bind_with(&mut args, &state(&[]), None).unwrap();
    assert_eq!(relay.host, Path::new("/tmp/loom-pick-journal/step-6f1-sweep.jsonl"));
    assert_eq!(args.env, [entry]);
}

/// A launch that names no journal, or none that can be copied, keeps the
/// entries it gave: nothing is invented for it.
#[test]
fn a_launch_naming_no_usable_journal_is_left_alone() {
    let hidden = format!("LOOM_PICK_JOURNAL={HOST_TMP}/.hidden");
    let control = format!("LOOM_PICK_JOURNAL={HOST_TMP}/no\u{1}te.jsonl");
    for env in [
        vec!["LOOM_ROLE=builder"],
        vec!["LOOM_PICK_JOURNAL"],
        vec!["LOOM_PICK_JOURNAL="],
        vec!["LOOM_PICK_JOURNAL=relative.jsonl"],
        vec![hidden.as_str()],
        vec![control.as_str()],
    ] {
        let mut args = launch(&env);
        let before = args.env.clone();
        assert!(Relay::bind_with(&mut args, &state(&[]), None).is_none(), "{env:?}");
        assert_eq!(args.env, before, "{env:?}");
        assert!(args.child_env.is_empty(), "{env:?}");
    }
    // A process value that is not an absolute path is no journal either.
    let mut args = launch(&["LOOM_PICK_JOURNAL"]);
    assert!(Relay::bind_with(&mut args, &state(&[]), Some(OsStr::new("j.jsonl"))).is_none());
    assert_eq!(args.env, ["LOOM_PICK_JOURNAL"]);
    assert!(args.child_env.is_empty());
}

/// Only what the container cannot reach is relayed. A read-write bind of
/// a host directory at the same path inside, covering the host's file,
/// leaves the launch exactly as it was: its writes already land.
#[test]
fn a_journal_the_container_can_already_write_is_not_relayed() {
    let entry = format!("LOOM_PICK_JOURNAL={HOST_TMP}/step-6f1-sweep.jsonl");
    for (mounts, relayed) in [
        (state(&[(HOST_TMP, HOST_TMP, true)]), false),
        (state(&[("/var/folders/ab/T", "/var/folders/ab/T", true)]), false),
        (state(&[("/var/folders/ab", "/var/folders/ab", true)]), false),
        (state(&[(HOST_TMP, HOST_TMP, false)]), true),
        (state(&[("/srv/journals", HOST_TMP, true)]), true),
        (
            state(&[(
                "/var/folders/ab/T/loom-pick-journa",
                "/var/folders/ab/T/loom-pick-journa",
                true,
            )]),
            true,
        ),
    ] {
        let mut args = launch(&[entry.as_str()]);
        assert_eq!(Relay::bind_with(&mut args, &mounts, None).is_some(), relayed, "{mounts}");
        if !relayed {
            assert_eq!(args.env, [entry.as_str()], "untouched: {mounts}");
            assert!(args.child_env.is_empty());
        }
    }
}

/// Docker resolves a duplicated name to its last entry; so does the
/// relay, and every entry then names the same copy.
#[test]
fn a_duplicated_name_resolves_like_docker_to_its_last_entry() {
    let own = format!("{HOST_TMP}/judge-2.jsonl");
    let first = format!("LOOM_PICK_JOURNAL={HOST_TMP}/step-a.jsonl");
    let mut args = launch(&["LOOM_PICK_JOURNAL", first.as_str(), "LOOM_PICK_JOURNAL"]);
    let relay = Relay::bind_with(&mut args, &state(&[]), Some(OsStr::new(&own))).unwrap();
    assert_eq!(relay.host, Path::new(&own));
    assert_eq!(
        args.env,
        [
            "LOOM_PICK_JOURNAL",
            "LOOM_PICK_JOURNAL=/tmp/loom-pick-journal/judge-2.jsonl",
            "LOOM_PICK_JOURNAL"
        ]
    );
    assert_eq!(
        args.child_env,
        [(PICK_JOURNAL_ENV.to_owned(), "/tmp/loom-pick-journal/judge-2.jsonl".to_owned())]
    );
}

/// Each relay exec runs one fixed program and names one file: the
/// directory before, the copy alone after, read no further than the
/// journal cap.
#[test]
fn the_relay_execs_touch_one_file_and_nothing_else() {
    assert_eq!(prepare_argv("c"), ["c", "/bin/mkdir", "-p", "/tmp/loom-pick-journal"]);
    let argv = read_back_argv("c", Path::new("/tmp/loom-pick-journal/step-a b.jsonl"));
    assert_eq!(&argv[..3], ["c", "/bin/sh", "-c"]);
    assert_eq!(
        argv[3],
        "if [ -f \"$1\" ]; then head -c 1048577 -- \"$1\" && rm -f -- \"$1\"; fi"
    );
    // The path is the script's argument, never part of its text.
    assert_eq!(&argv[4..], ["loom-pick-journal", "/tmp/loom-pick-journal/step-a b.jsonl"]);
    assert_eq!(
        container_entry("/var/folders/j/step-a.jsonl").as_deref(),
        Some("LOOM_PICK_JOURNAL=/tmp/loom-pick-journal/step-a.jsonl")
    );
    assert_eq!(container_entry("step-a.jsonl"), None);
}

/// A session container's double: a root of its own, so its `/tmp` is not
/// the host's. Every `exec` runs unchanged, against that root.
const FAKE_CONTAINER: &str = r#"root='ROOT'
[[ "$1" == exec ]] || { echo "unsupported: $1" >&2; exit 125; }
shift
shift
path="${!#}"
n=$(( $# - 1 ))
set -- "${@:1:$n}" "$root$path"
exec "$@"
"#;

/// A `docker` double at `<bin>/bin/docker`: the session container's when
/// `container` is given, else `body` for every call.
fn fake_docker(bin: &Path, container: Option<&Path>, body: &str) -> PathBuf {
    let docker = bin.join("bin/docker");
    let body = match container {
        Some(root) => FAKE_CONTAINER.replace("ROOT", &root.display().to_string()),
        None => body.to_string(),
    };
    crate::exec_test_support::write_executable(&docker, format!("#!/usr/bin/env bash\n{body}"));
    docker
}

fn journal_launch(host: &Path) -> Relay {
    Relay::bind_with(
        &mut launch(&[&format!("LOOM_PICK_JOURNAL={}", host.display())]),
        &state(&[]),
        None,
    )
    .unwrap()
}

/// #17083: the hermetic container. Inside it a Judge's `forge verdict-gate
/// --sha`, a refused `post-verdict.sh`'s `forge journal-ci-refusal`, a
/// `forge verdict-labels --sha` and a Doctor's `forge doctor-handback` journal
/// into the copy; the transport's prepare and drain land every write in the
/// host's file, in order, and leave no copy behind. The host's own projection
/// then reads what it would have read on a bare-metal run: `judge_v1`, with
/// the reviewed head.
#[test]
#[serial]
fn journal_writes_inside_the_container_land_in_the_hosts_file() {
    use crate::observability::step_verdict::{self, judge, StagedStep};
    use crate::step_role::StepRole;

    const HEAD: &str = "aaa111";
    let root = tempfile::tempdir().unwrap();
    let container_root = root.path().join("container");
    let docker = fake_docker(root.path(), Some(&container_root), "");
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);

    let host = root
        .path()
        .join("host-journal")
        .join("step-judge-31-1.jsonl");
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    let relay = journal_launch(&host);
    assert_eq!(relay.host, host);
    let parent = unsafe { libc::getppid() };

    relay.prepare("c", parent);
    let in_container = container_root
        .join("tmp/loom-pick-journal")
        .join("step-judge-31-1.jsonl");
    assert!(
        in_container.parent().unwrap().is_dir(),
        "the copy's directory exists inside the container"
    );

    // The container's process tree: the subcommands' own journal writes.
    pick_journal::set_test_journal(Some(in_container.clone()));
    pick_journal::record_review(31, HEAD);
    pick_journal::record_ci_refusal(31, "ci_red", Some(HEAD));
    pick_journal::record_verdict(31, "approved", Some(HEAD));
    crate::cli::forge_verdict_cmd::journal_handback(
        7,
        &crate::doctor_handback::Outcome::HandedBack,
        Some(HEAD),
        false,
    );
    pick_journal::set_test_journal(None);
    assert!(!host.exists(), "nothing of the container's has reached the host yet");

    relay.drain("c", parent);
    assert!(!in_container.exists(), "the copy is dropped once read");
    let entries = pick_journal::parse(&std::fs::read_to_string(&host).unwrap());
    let wrote = |index: usize, number: u32, action: &str, writer: &str| {
        matches!(
            entries.get(index),
            Some(JournalEntry::Applied {
                number: n,
                is_pr: true,
                action: a,
                by: b,
                head_sha: Some(sha),
                ..
            }) if *n == number && a == action && b == writer && sha == HEAD
        )
    };
    assert!(
        matches!(
            entries.first(),
            Some(JournalEntry::Reviewed {
                number: 31,
                head_sha,
                ..
            }) if head_sha == HEAD
        ),
        "{entries:?}"
    );
    assert!(
        matches!(
            entries.get(1),
            Some(JournalEntry::Marker {
                number: 31,
                is_pr: true,
                marker,
                head_sha: Some(sha),
                ..
            }) if marker == "<!-- judge:ci-refused:ci_red -->" && sha == HEAD
        ),
        "{entries:?}"
    );
    assert!(wrote(2, 31, "approved", pick_journal::VERDICT_LABELS_BY), "{entries:?}");
    assert!(
        wrote(3, 7, "handback_succeeded", pick_journal::DOCTOR_HANDBACK_BY),
        "{entries:?}"
    );
    assert_eq!(entries.len(), 4);

    // The host's step end, on the relayed file alone.
    let journal = pick_journal::Journal {
        entries,
        front_expected: false,
        read: true,
    };
    let of_record = step_verdict::judge_verdict_of_record(
        StagedStep {
            sweep_id: "step-judge-31-1".into(),
            step: StepRole::Judge,
            item: 31,
            end: crate::sweep_registry::step_spawn::capture::StepEnd::Exited(Some(0)),
            log: root.path().join("no-such.log"),
            hold_auth_before: None,
        },
        Some(&journal),
    )
    .unwrap();
    assert_eq!(of_record.class, "verdict");
    assert_eq!(of_record.reason, "approved");
    assert_eq!(of_record.reason_set, judge::VERDICT_REASON_SET);
    assert_eq!(of_record.head_sha.as_deref(), Some(HEAD));
}

/// A copy the run never wrote is no failure: the read-back answers zero
/// and prints nothing, and the host's file stays as it was.
#[test]
#[serial]
fn a_run_that_journaled_nothing_relays_nothing() {
    let root = tempfile::tempdir().unwrap();
    let container_root = root.path().join("container");
    let docker = fake_docker(root.path(), Some(&container_root), "");
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);
    let host = root
        .path()
        .join("host-journal")
        .join("step-builder-7-1.jsonl");
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    let relay = journal_launch(&host);
    let parent = unsafe { libc::getppid() };
    relay.prepare("c", parent);
    relay.drain("c", parent);
    assert!(!host.exists(), "an unobserved run leaves no file behind");
}

/// A relay exec that fails is named with docker's own last stderr line, and
/// whatever it still printed is kept for the drain to relay; a wedged one is
/// given up at its deadline, and one whose launcher is gone at once. Through
/// the transport's own calls a failed read-back relays nothing.
#[test]
#[serial]
fn a_failed_relay_exec_is_named_and_keeps_what_it_printed() {
    let root = tempfile::tempdir().unwrap();
    let parent = unsafe { libc::getppid() };
    for (body, stdout, why) in [
        (
            "echo 'Error response from daemon: container c is not running' >&2; exit 1",
            "",
            "docker exec exited 1: Error response from daemon: container c is not running",
        ),
        ("echo discarded; exit 125", "discarded\n", "docker exec exited 125"),
        ("sleep 30", "", "no answer within 1s"),
    ] {
        let docker = fake_docker(root.path(), None, body);
        let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);
        assert_eq!(
            exec(&prepare_argv("c"), parent, Duration::from_secs(1)),
            Answer::Failed {
                why: why.into(),
                stdout: stdout.as_bytes().to_vec(),
            },
            "{body}"
        );
    }

    // The launcher is gone: nothing waits on the journal.
    let docker = fake_docker(root.path(), None, "sleep 30");
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);
    let started = std::time::Instant::now();
    let Answer::Failed { why, stdout } =
        exec(&prepare_argv("c"), parent + 1, Duration::from_secs(30))
    else {
        panic!("a gone launcher must not be waited out");
    };
    assert!(stdout.is_empty());
    assert!(why.contains("execution cancelled"), "{why}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

    // Through the transport's own calls: a run journaled a verdict inside
    // the container, the read-back then fails, and nothing is relayed.
    let container_root = root.path().join("container");
    let docker = fake_docker(root.path(), Some(&container_root), "");
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker);
    let host = root
        .path()
        .join("host-journal")
        .join("step-judge-31-1.jsonl");
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    let relay = journal_launch(&host);
    relay.prepare("c", parent);
    pick_journal::set_test_journal(Some(
        container_root
            .join("tmp/loom-pick-journal")
            .join("step-judge-31-1.jsonl"),
    ));
    pick_journal::record_verdict(31, "approved", Some("aaa111"));
    pick_journal::set_test_journal(None);
    fake_docker(root.path(), None, "exit 1");
    relay.drain("c", parent);
    assert!(!host.exists(), "a failed read-back relays nothing");
}
