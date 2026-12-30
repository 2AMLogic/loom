//! #18045: each test starts from the environment `docker exec` would actually
//! give the container, derived from the command the transport builds, and
//! asserts what the host's journal holds after the drain.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use chrono::Utc;
use serial_test::serial;

use super::*;
use crate::env_test_support::EnvGuard;
use crate::gh_invocation::telemetry::set_test_ambient;
use crate::session_exec::journal_relay::Relays;
use crate::session_exec::HostArgs;
use crate::telemetry::trace::journal::forge_output::{self, ForgeOutput};
use crate::telemetry::trace::journal::ActiveSpan;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes};

/// A session container's double: `/tmp/loom-trace-journal` is under a root of
/// its own, and every `exec` otherwise runs unchanged.
const FAKE_DOCKER: &str = r#"[[ "$1" == exec ]] || { echo "unsupported: $1" >&2; exit 125; }
shift 2
args=()
for a in "$@"; do
  case "$a" in /tmp/loom-trace-journal*) args+=("ROOT$a") ;; *) args+=("$a") ;; esac
done
exec "${args[@]}"
"#;

#[derive(Debug, Clone, Copy, PartialEq)]
enum LaunchPath {
    /// `spawn-codex.sh` into a host-mode session container.
    CodexShared,
    /// The same launch into a private-clone seat.
    CodexPrivate,
    /// `session-exec claude` / `opencode`: `seat_context_env`.
    Seat,
}

const LAUNCH_PATHS: [LaunchPath; 3] = [
    LaunchPath::CodexShared,
    LaunchPath::CodexPrivate,
    LaunchPath::Seat,
];

/// The host side of one traced launch.
struct Host {
    dir: tempfile::TempDir,
    context_file: PathBuf,
    journal: Journal,
    attempt: ActiveSpan,
    run: ActiveSpan,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let context_file = dir.path().join("host/.loom/logs/trace-context/0a1b.json");
        let journal = Journal::for_context(&context_file);
        let root = TraceContext::root(true);
        let open = |parent: Option<&TraceContext>, name: SpanName| {
            let mut attributes = TraceAttributes::new();
            attributes.insert("loom.role".into(), "champion".into());
            journal
                .start(root.derived_child(&[name.as_str()]), parent, name, Utc::now(), attributes)
                .unwrap()
        };
        let sweep = open(None, SpanName::Sweep);
        let attempt = open(Some(&sweep.record.context), SpanName::RoleAttempt);
        let run = open(Some(&attempt.record.context), SpanName::RuntimeRun);
        Self {
            dir,
            context_file,
            journal,
            attempt,
            run,
        }
    }

    /// The daemon's environment for the launch it is about to make.
    fn env(&self) -> [EnvGuard; 2] {
        [
            EnvGuard::set(TRACEPARENT_ENV, self.run.record.context.traceparent()),
            EnvGuard::set(CONTEXT_FILE_ENV, &self.context_file),
        ]
    }

    fn container_root(&self) -> PathBuf {
        self.dir.path().join("container")
    }

    fn docker(&self, body: &str) -> EnvGuard {
        let docker = self.dir.path().join("bin/docker");
        let body = body.replace("ROOT", &self.container_root().display().to_string());
        crate::exec_test_support::write_executable(&docker, format!("#!/usr/bin/env bash\n{body}"));
        EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &docker)
    }

    /// The open attempt as the journal holds it now.
    fn open_attempt(&self) -> SpanRecord {
        self.journal
            .active()
            .unwrap()
            .into_iter()
            .find(|span| span.record.context == self.attempt.record.context)
            .unwrap()
            .record
    }

    /// Close the attempt as the host does and return the completed span.
    fn finish_attempt(&self) -> SpanRecord {
        self.journal
            .finish(&self.attempt, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();
        self.completed()
            .into_iter()
            .find(|span| span.name == SpanName::RoleAttempt)
            .unwrap()
    }

    fn completed(&self) -> Vec<SpanRecord> {
        self.journal.completed().unwrap()
    }
}

/// The names `spawn-codex.sh` forwards into a session container, read off the
/// script itself.
fn codex_forwarded_names() -> Vec<&'static str> {
    let script = include_str!("../../../../defaults/scripts/spawn-codex.sh");
    let line = script
        .lines()
        .find(|line| {
            line.trim_start().starts_with("for _v in ") && line.contains("LOOM_PICK_JOURNAL")
        })
        .expect("spawn-codex.sh's session env loop");
    line.trim_start()
        .trim_start_matches("for _v in ")
        .split(';')
        .next()
        .unwrap()
        .split_whitespace()
        .collect()
}

/// The `--env` entries each launch path builds from this process's env.
fn launch(path: LaunchPath) -> HostArgs {
    let codex = || -> Vec<String> {
        codex_forwarded_names()
            .into_iter()
            .filter_map(|name| {
                let value = std::env::var(name).ok().filter(|v| !v.is_empty())?;
                Some(format!("{name}={value}"))
            })
            .collect()
    };
    let env = match path {
        LaunchPath::CodexShared => codex(),
        LaunchPath::CodexPrivate => {
            crate::tokens_pool::private_workspace::transport::private_exec_env(&codex())
        }
        LaunchPath::Seat => crate::session_exec::host::seat_context_env(),
    };
    HostArgs {
        owner_pid: None,
        container: "c".into(),
        workdir: "/ws".into(),
        env,
        child_env: Vec::new(),
        stderr_file: None,
        codex_stdout_id: None,
        command: vec!["true".into()],
    }
}

/// What the container's process tree sees, as `docker exec` resolves it: an
/// `--env K=V` entry, or a bare `--env K` copied from the docker child's env.
fn container_env(args: &HostArgs) -> BTreeMap<String, String> {
    let command = crate::session_exec::exec_command(args, "id-1");
    let child: BTreeMap<_, _> = command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
        .collect();
    let argv: Vec<_> = command.get_args().filter_map(OsStr::to_str).collect();
    argv.windows(2)
        .filter(|pair| pair[0] == "--env")
        .filter_map(|pair| match pair[1].split_once('=') {
            Some((key, value)) => Some((key.to_owned(), value.to_owned())),
            None => {
                let value = child
                    .get(pair[1])
                    .cloned()
                    .or_else(|| std::env::var(pair[1]).ok())?;
                Some((pair[1].to_owned(), value))
            }
        })
        .collect()
}

/// A comment, a label change and a merge, through the writers' own entry
/// points.
fn write_outputs() {
    forge_output::record_ambient(&ForgeOutput::Comment(41));
    forge_output::record_labels(41, vec!["loom:issue".into()], vec!["loom:curated".into()]);
    forge_output::record_ambient(&ForgeOutput::Merged(52));
}

fn outputs(span: &SpanRecord) -> BTreeMap<&str, &str> {
    span.attributes
        .iter()
        .filter(|(key, _)| key.starts_with("loom.output."))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

/// Point this thread's writers at what the container was given.
fn enter_container(host: &Host, args: &HostArgs) -> PathBuf {
    let env = container_env(args);
    let context = &env[CONTEXT_FILE_ENV];
    assert!(context.starts_with("/tmp/loom-trace-journal/"), "{context}");
    let inside = host.container_root().join(context.trim_start_matches('/'));
    set_test_ambient(Some(&env[TRACEPARENT_ENV]), Some(inside.clone()));
    inside
}

/// Every launch path: the completed host attempt carries what the same writes
/// give it when made on the host.
#[test]
#[serial]
fn writes_inside_the_container_reach_the_completed_host_span_on_every_launch_path() {
    let control = {
        let host = Host::new();
        set_test_ambient(
            Some(&host.run.record.context.traceparent()),
            Some(host.context_file.clone()),
        );
        write_outputs();
        set_test_ambient(None, None);
        host.finish_attempt()
    };
    assert_eq!(
        outputs(&control),
        BTreeMap::from([
            (forge_output::COMMENTS, "41"),
            (forge_output::LABELS, "41:+loom:issue,-loom:curated"),
            (forge_output::MERGES, "52"),
        ])
    );

    for path in LAUNCH_PATHS {
        let host = Host::new();
        let _env = host.env();
        let _docker = host.docker(FAKE_DOCKER);

        let mut args = launch(path);
        let relays = Relays::bind(&mut args, &serde_json::json!({ "Mounts": [] }), false);
        relays.prepare("c", &|| false);
        let inside = enter_container(&host, &args);
        write_outputs();
        set_test_ambient(None, None);
        assert!(
            outputs(&host.open_attempt()).is_empty(),
            "{path:?}: nothing reaches the host before the drain"
        );
        relays.drain("c", &|| false);

        let completed = host.finish_attempt();
        assert_eq!(outputs(&completed), outputs(&control), "{path:?}");
        assert_eq!(completed.attributes["loom.role"], "champion", "{path:?}");
        assert!(!inside.parent().unwrap().exists(), "{path:?}: the copy is dropped");
    }
}

/// #17083's boundary: no launch hands the container the host's path, in argv,
/// env or the seeded copy, and the relay adds no mount.
#[test]
#[serial]
fn no_host_path_crosses_and_no_mount_is_added() {
    for path in LAUNCH_PATHS {
        let host = Host::new();
        let _env = host.env();
        let mut args = launch(path);
        let relay =
            TraceRelay::bind(&mut args, &serde_json::json!({ "Mounts": [] }), false).unwrap();
        assert_eq!(relay.host, host.context_file, "{path:?}");
        let host_dir = host.dir.path().display().to_string();
        let command = crate::session_exec::exec_command(&args, "id-1");
        let argv: Vec<_> = command.get_args().filter_map(OsStr::to_str).collect();
        assert!(!argv.iter().any(|a| a.contains(&host_dir)), "{path:?}: {argv:?}");
        assert!(!argv.iter().any(|a| *a == "-v" || *a == "--mount"), "{argv:?}");
        assert!(!container_env(&args).values().any(|v| v.contains(&host_dir)));
        let seed = relay.seed_argv("c");
        assert!(!seed.iter().any(|a| a.contains(&host_dir)), "{path:?}: {seed:?}");
        assert!(!relay.seed.lines().contains("loom.role\""), "no attribute crosses");
        assert!(!relay
            .read_back_argv("c")
            .iter()
            .any(|a| a.contains(&host_dir)));
    }
}

/// A host-mode container that binds the workspace writes the host's journal
/// itself: the launch keeps the host's path and nothing is relayed. An
/// untraced launch is left alone too, and two launches never share a copy.
#[test]
#[serial]
fn only_an_unreachable_journal_is_relayed_and_each_launch_has_its_own_copy() {
    let host = Host::new();
    let _env = host.env();
    let workspace = host.dir.path().join("host").display().to_string();
    let mounted = serde_json::json!({ "Mounts": [
        { "Type": "bind", "Source": workspace, "Destination": workspace, "RW": true }
    ] });
    for path in [LaunchPath::CodexShared, LaunchPath::Seat] {
        let mut args = launch(path);
        assert!(TraceRelay::bind(&mut args, &mounted, false).is_none(), "{path:?}");
        let env = container_env(&args);
        assert_eq!(env[CONTEXT_FILE_ENV], host.context_file.display().to_string());
        assert_eq!(env[TRACEPARENT_ENV], host.run.record.context.traceparent());
    }

    let unmounted = serde_json::json!({ "Mounts": [] });
    let copies: Vec<_> = (0..2)
        .map(|_| {
            TraceRelay::bind(&mut launch(LaunchPath::Seat), &unmounted, false)
                .unwrap()
                .in_container
        })
        .collect();
    assert_ne!(copies[0], copies[1]);

    let _untraced = EnvGuard::clear(&[TRACEPARENT_ENV]);
    let mut args = launch(LaunchPath::Seat);
    let before = args.env.clone();
    assert!(TraceRelay::bind(&mut args, &unmounted, false).is_none());
    assert_eq!(args.env, before);
}

/// Every other writer of the same journal appends a completed span; each one
/// made inside a container lands in the host's journal.
#[test]
#[serial]
fn spans_completed_inside_the_container_are_relayed() {
    use crate::guard_verdict::{self, Identity, Verdict};

    let host = Host::new();
    let _env = host.env();
    let _docker = host.docker(FAKE_DOCKER);
    let mut args = launch(LaunchPath::CodexPrivate);
    let relays = Relays::bind(&mut args, &serde_json::json!({ "Mounts": [] }), false);
    relays.prepare("c", &|| false);

    let env = container_env(&args);
    let inside = enter_container(&host, &args);
    let caller = TraceContext::parse(&env[TRACEPARENT_ENV]).unwrap();

    // Build gate, through its own publish path.
    crate::observability::ops::capture::without_global_sink(|| {
        let now = Utc::now();
        crate::observability::ops::build_gate::publish(
            &crate::observability::ops::build_gate::GateRun {
                stage: "preflight",
                tier: "fast",
                outcome: "pass",
                attempt: 1,
                started_at: now,
                ended_at: now,
            },
        );
        // A forge call, through the `gh` facade.
        let stub = host.dir.path().join("gh-stub");
        crate::exec_test_support::write_executable(&stub, "#!/bin/sh\necho ok\n");
        crate::gh_invocation::GhInvocation::new(
            crate::gh_invocation::Operation::new("issue.list"),
            crate::gh_invocation::AccessIntent::Read,
            crate::gh_invocation::GhTarget::repo("acme/widgets").unwrap(),
            std::time::Duration::from_secs(10),
        )
        .program(&stub)
        .execute()
        .unwrap();
        // Cargo-target denial, which reads the real environment.
        let _trace = [
            EnvGuard::set(TRACEPARENT_ENV, &env[TRACEPARENT_ENV]),
            EnvGuard::set(CONTEXT_FILE_ENV, &inside),
        ];
        let context = crate::cargo_target_guard::Context {
            cwd: "/work/repo/.loom/worktrees/issue-1".into(),
            home: Some("/home/agent".into()),
            tmpdir: None,
            inherited: None,
            worktree: Some("/work/repo/.loom/worktrees/issue-1".into()),
            main_root: Some("/work/repo".into()),
            owned: Vec::new(),
            configured: None,
            session_id: None,
            scratch_root_env: None,
        };
        let denial = crate::cargo_target_guard::evaluate(
            "CARGO_TARGET_DIR=/tmp/elsewhere cargo build",
            &context,
        )
        .expect("a denied cargo target");
        crate::cargo_target_guard::publish(&denial);
    });
    set_test_ambient(None, None);

    // Guard and shadow-guard verdicts, through their span builders.
    assert!(guard_verdict::journal(
        Verdict::Deny,
        "rm-scope",
        b"rm -rf /",
        &Identity::default(),
        &caller,
        &inside,
    ));
    Journal::for_context(&inside)
        .append_completed(crate::guard_shadow::enforced_span(
            &loom_guard::evaluate(&loom_guard::Request {
                command: "ls".into(),
                ..Default::default()
            }),
            "ls",
            7,
            &Identity::default(),
            Utc::now(),
            Some(&caller),
        ))
        .unwrap();

    let written = Journal::for_context(&inside).completed().unwrap();
    assert!(written.len() >= 5, "{written:?}");
    relays.drain("c", &|| false);

    let relayed = host.completed();
    assert_eq!(relayed.len(), written.len());
    for span in &written {
        assert!(relayed.iter().any(|r| r.context == span.context), "{:?} not relayed", span.name);
    }
    for name in [SpanName::BuildGateRun, SpanName::GuardVerdict] {
        assert!(relayed.iter().any(|span| span.name == name), "{name:?}");
    }
}

/// What the host journaled while the container ran is kept: the drain folds
/// into the host's current attempt, never over it, and concurrent host writers
/// corrupt nothing.
#[test]
#[serial]
fn the_drain_merges_with_what_the_host_wrote_meanwhile() {
    let host = Host::new();
    let _env = host.env();
    let _docker = host.docker(FAKE_DOCKER);
    let mut args = launch(LaunchPath::Seat);
    let relays = Relays::bind(&mut args, &serde_json::json!({ "Mounts": [] }), false);
    relays.prepare("c", &|| false);
    let caller = host.run.record.context.clone();

    enter_container(&host, &args);
    write_outputs();
    forge_output::record_ambient(&ForgeOutput::UnattributedWrite);
    set_test_ambient(None, None);

    // The host writes the same attempt, before and during the drain.
    host.journal
        .record_forge_output(&caller, &ForgeOutput::Comment(7))
        .unwrap();
    host.journal
        .record_forge_output(&caller, &ForgeOutput::UnattributedWrite)
        .unwrap();
    let writer = {
        let (journal, caller) = (host.journal.clone(), caller.clone());
        std::thread::spawn(move || {
            for n in 100..120 {
                journal
                    .record_forge_output(&caller, &ForgeOutput::PrOpened(n))
                    .unwrap();
            }
        })
    };
    relays.drain("c", &|| false);
    writer.join().unwrap();

    let completed = host.finish_attempt();
    let opened: Vec<_> = (100..120).map(|n| n.to_string()).collect();
    assert_eq!(completed.attributes[forge_output::PRS_OPENED], opened.join(","));
    assert_eq!(completed.attributes[forge_output::COMMENTS], "7,41");
    assert_eq!(completed.attributes[forge_output::MERGES], "52");
    assert_eq!(completed.attributes[forge_output::UNATTRIBUTED_WRITES], "2");
}

/// The host journal's size cap holds, a torn line is left out, and a span the
/// copy claims to close for the host is ignored.
#[test]
fn absorbing_keeps_the_size_cap_and_takes_only_whole_foreign_completions() {
    let host = Host::new();
    let caller = host.run.record.context.clone();
    let seed = host.journal.relay_seed(&caller, &|| false).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = Journal::from_path(dir.path().join("copy.jsonl"));
    std::fs::write(copy.path(), seed.lines()).unwrap();
    let mut span = host.run.record.clone();
    span.context = caller.derived_child(&["inner"]);
    copy.append_completed(span).unwrap();
    // A completion of a seeded span: the host's to close.
    copy.append_completed(host.attempt.record.clone()).unwrap();
    let mut bytes = std::fs::read(copy.path()).unwrap();
    bytes.extend_from_slice(b"{\"event\":\"Completed\",\"span\":");

    use crate::telemetry::trace::journal::MAX_ENTRY_BYTES;
    use std::io::{BufWriter, Write};

    let full = std::fs::OpenOptions::new()
        .append(true)
        .open(host.journal.path())
        .unwrap();
    let length = full.metadata().unwrap().len();
    // Fill to the cap with complete JSON entries. Trailing JSON whitespace
    // lets the fixture use the remaining bytes without exceeding the line cap.
    let room = (MAX_JOURNAL_BYTES - length) as usize;
    let count = room.div_ceil(MAX_ENTRY_BYTES);
    let mut record = seed.lines().lines().next().unwrap().as_bytes().to_vec();
    record.resize(MAX_ENTRY_BYTES - 1, b' ');
    let mut writer = BufWriter::new(&full);
    for index in 0..count {
        let size = room / count + usize::from(index < room % count);
        writer.write_all(&record[..size - 1]).unwrap();
        writer.write_all(b"\n").unwrap();
    }
    writer.flush().unwrap();
    assert_eq!(full.metadata().unwrap().len(), MAX_JOURNAL_BYTES);
    assert_eq!(
        host.journal
            .absorb_relayed(&seed, &bytes, &|| false)
            .unwrap(),
        0
    );
    assert_eq!(full.metadata().unwrap().len(), MAX_JOURNAL_BYTES);
    full.set_len(length).unwrap();

    assert_eq!(
        host.journal
            .absorb_relayed(&seed, &bytes, &|| false)
            .unwrap(),
        1
    );
    let completed = host.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].context, caller.derived_child(&["inner"]));
}

/// A relay that fails says so and does nothing else: no panic, nothing
/// appended, and the launch's own result is not touched.
#[test]
#[serial]
fn a_failed_relay_exec_leaves_the_host_journal_as_it_was() {
    let host = Host::new();
    let _env = host.env();
    let _docker = host.docker("echo 'container c is not running' >&2; exit 1");
    let before = std::fs::read(host.journal.path()).unwrap();
    let relays =
        Relays::bind(&mut launch(LaunchPath::Seat), &serde_json::json!({ "Mounts": [] }), false);
    relays.prepare("c", &|| false);
    relays.drain("c", &|| false);
    assert_eq!(std::fs::read(host.journal.path()).unwrap(), before);
}

/// An interrupted host write leaves a tail: a batch of completions alone must
/// cut it off, not append to it.
#[test]
fn absorbing_completions_recovers_the_host_tail_first() {
    let host = Host::new();
    let caller = host.run.record.context.clone();
    let seed = host.journal.relay_seed(&caller, &|| false).unwrap();
    let mut span = host.run.record.clone();
    span.context = caller.derived_child(&["inner"]);
    let dir = tempfile::tempdir().unwrap();
    let copy = Journal::from_path(dir.path().join("copy.jsonl"));
    copy.append_completed(span.clone()).unwrap();
    let mut tail = std::fs::OpenOptions::new()
        .append(true)
        .open(host.journal.path())
        .unwrap();
    std::io::Write::write_all(&mut tail, b"{\"event\":").unwrap();

    let bytes = std::fs::read(copy.path()).unwrap();
    assert_eq!(
        host.journal
            .absorb_relayed(&seed, &bytes, &|| false)
            .unwrap(),
        1
    );
    assert_eq!(host.completed().len(), 1);
    assert_eq!(host.completed()[0].context, span.context);
}

/// A completion under the id of a span the host holds, seeded or not, is
/// dropped: it would close or duplicate the host's span.
#[test]
fn a_relayed_completion_never_takes_a_host_span_id() {
    let host = Host::new();
    let caller = host.run.record.context.clone();
    let seed = host.journal.relay_seed(&caller, &|| false).unwrap();
    let mut sibling = host.run.record.clone();
    sibling.context = caller.derived_child(&["sibling"]);
    // Opened after the seed was taken.
    host.journal
        .start(
            sibling.context.clone(),
            Some(&host.attempt.record.context),
            SpanName::RuntimeRun,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = Journal::from_path(dir.path().join("copy.jsonl"));
    copy.append_completed(sibling.clone()).unwrap();

    let bytes = std::fs::read(copy.path()).unwrap();
    assert_eq!(
        host.journal
            .absorb_relayed(&seed, &bytes, &|| false)
            .unwrap(),
        0
    );
    assert!(host
        .journal
        .active()
        .unwrap()
        .iter()
        .any(|span| span.record.context == sibling.context));
}

/// Failed and skipped drains leave their copies in the seat. Later launches
/// reclaim them, and never one that a process still names.
#[cfg(target_os = "linux")]
#[test]
#[serial]
fn a_later_launch_reclaims_abandoned_copies_but_not_live_ones() {
    let host = Host::new();
    let _env = host.env();
    let _docker = host.docker(FAKE_DOCKER);
    let root = host.container_root().join("tmp/loom-trace-journal");
    let launch_one = || {
        let relays = Relays::bind(
            &mut launch(LaunchPath::Seat),
            &serde_json::json!({ "Mounts": [] }),
            false,
        );
        relays.prepare("c", &|| false);
        relays
    };
    let copies = || -> Vec<PathBuf> {
        std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    // Abandoned: seeded, never read back.
    for _ in 0..3 {
        launch_one();
    }
    let abandoned = copies();
    assert_eq!(abandoned.len(), 3);
    // One more, still running: a process names its copy.
    launch_one();
    let live = copies()
        .into_iter()
        .find(|dir| !abandoned.contains(dir))
        .unwrap();
    let mut worker = std::process::Command::new("sleep")
        .arg("60")
        .env(CONTEXT_FILE_ENV, live.join("trace.json"))
        .spawn()
        .unwrap();
    // A UUID-shaped sibling with a plausible journal still does not belong
    // to the relay. A real abandoned relay can also contain other files.
    let sibling = root.join("a".repeat(32));
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("trace.jsonl"), "unrelated").unwrap();
    let extra = abandoned[0].join("keep/other.jsonl");
    std::fs::create_dir(extra.parent().unwrap()).unwrap();
    std::fs::write(&extra, "keep").unwrap();
    // A first sight only marks: the launch may be about to be read back.
    launch_one().drain("c", &|| false);
    assert!(!sibling.join(".loom-relay").exists());
    assert!(!live.join(".loom-relay/idle").exists());
    // Age the marks, then a healthy launch reclaims.
    for dir in &abandoned {
        assert!(dir.join("trace.jsonl").is_file());
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::open(dir.join(".loom-relay/idle"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    launch_one().drain("c", &|| false);
    worker.kill().unwrap();
    worker.wait().unwrap();
    assert!(live.join("trace.jsonl").is_file());
    assert_eq!(std::fs::read_to_string(sibling.join("trace.jsonl")).unwrap(), "unrelated");
    assert_eq!(std::fs::read_to_string(extra).unwrap(), "keep");
    assert!(!abandoned[0].join("trace.jsonl").exists());
    assert!(abandoned[1..].iter().all(|dir| !dir.exists()));
}
